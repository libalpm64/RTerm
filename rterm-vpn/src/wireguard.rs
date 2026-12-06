use std::{
    net::{IpAddr, SocketAddr},
    time::Duration,
};

use boringtun::{
    noise::{Tunn, TunnResult},
    x25519::{PublicKey, StaticSecret},
};
use tokio::{net::UdpSocket, sync::mpsc};

use crate::{
    crypto_util,
    netstack::{NetStackConfig, NetStackHandle, spawn_netstack},
    protocol::{ParsedCidr, StatusEvent, WireGuardConfig, emit_status, parse_cidr},
};

pub struct StartedTunnel {
    pub stack: NetStackHandle,
    pub tunnel_ip: String,
    pub dns: Vec<String>,
    pub task: tokio::task::JoinHandle<()>,
}

fn decode_key32(b64: &str, label: &str) -> Result<[u8; 32], String> {
    let raw = crypto_util::decode_base64(b64.trim())
        .map_err(|e| format!("Invalid base64 for {label}: {e}"))?;
    raw.try_into()
        .map_err(|_| format!("{label} must decode to exactly 32 bytes"))
}

pub async fn start_wireguard(cfg: WireGuardConfig) -> Result<StartedTunnel, String> {
    let priv_bytes = decode_key32(&cfg.private_key, "WireGuard private key")?;
    let peer_bytes = decode_key32(&cfg.peer_public_key, "WireGuard peer public key")?;
    let psk = match cfg.preshared_key.as_deref().map(str::trim) {
        Some(s) if !s.is_empty() => Some(decode_key32(s, "WireGuard preshared key")?),
        _ => None,
    };

    if cfg.addresses.is_empty() {
        return Err("WireGuard config requires at least one Address".into());
    }
    let cidrs: Vec<ParsedCidr> = cfg
        .addresses
        .iter()
        .map(|s| parse_cidr(s))
        .collect::<Result<Vec<_>, _>>()?;

    let dns_servers: Vec<IpAddr> = cfg
        .dns
        .iter()
        .filter(|s| !s.trim().is_empty())
        .map(|s| {
            s.trim()
                .parse::<IpAddr>()
                .map_err(|_| format!("Invalid WireGuard DNS IP '{s}'"))
        })
        .collect::<Result<Vec<_>, _>>()?;

    // Default to 1200 so outer WireGuard UDP packets (<=1260 bytes) stay under
    // IPv6/WARP/PPPoE 1280-byte path MTUs and never blackhole large SSH KEX packets.
    let mtu = cfg.mtu.unwrap_or(1200).clamp(576, 1500) as usize;
    let keepalive = cfg.keepalive.or(Some(25));

    emit_status(&StatusEvent::Connecting {
        detail: format!("Resolving WireGuard endpoint {}", cfg.endpoint),
    });

    let endpoint_addr: SocketAddr = tokio::net::lookup_host(cfg.endpoint.trim())
        .await
        .map_err(|e| {
            format!(
                "Failed to resolve WireGuard endpoint '{}': {e}",
                cfg.endpoint
            )
        })?
        .next()
        .ok_or_else(|| {
            format!(
                "WireGuard endpoint '{}' resolved to no addresses",
                cfg.endpoint
            )
        })?;

    let bind_addr = if endpoint_addr.is_ipv6() {
        "[::]:0"
    } else {
        "0.0.0.0:0"
    };
    let udp = UdpSocket::bind(bind_addr)
        .await
        .map_err(|e| format!("Failed to bind local UDP socket: {e}"))?;
    let sock_ref = socket2::SockRef::from(&udp);
    let _ = sock_ref.set_recv_buffer_size(1024 * 1024);
    let _ = sock_ref.set_send_buffer_size(1024 * 1024);
    udp.connect(endpoint_addr)
        .await
        .map_err(|e| format!("Failed to connect UDP socket to {endpoint_addr}: {e}"))?;

    let secret = StaticSecret::from(priv_bytes);
    let peer_pub = PublicKey::from(peer_bytes);
    let index: u32 = crypto_util::random_u32() & 0x00ff_ffff;

    let mut tunn = Tunn::new(secret, peer_pub, psk, keepalive, index, None);

    emit_status(&StatusEvent::Connecting {
        detail: format!("Performing WireGuard handshake with {endpoint_addr}"),
    });

    // Perform initial handshake before declaring Ready so bad keys / unreachable peers fail fast.
    // WireGuard packets are bounded by MTU + overhead (<= 2 KiB); 4 KiB covers any valid datagram
    // and is moved directly into the background task instead of allocating twice.
    let mut out_buf = vec![0u8; 4096];
    let mut recv_buf = vec![0u8; 4096];
    if let TunnResult::WriteToNetwork(pkt) = tunn.format_handshake_initiation(&mut out_buf, false) {
        udp.send(pkt)
            .await
            .map_err(|e| format!("Failed to send WireGuard handshake initiation: {e}"))?;
    }

    let handshake_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut timer = tokio::time::interval(Duration::from_millis(250));
    let mut early_packets: Vec<Vec<u8>> = Vec::new();
    let mut handshake_ok = false;
    let mut rx_packets: u32 = 0;
    let mut last_err: Option<String> = None;

    while tokio::time::Instant::now() < handshake_deadline {
        tokio::select! {
            recv = udp.recv(&mut recv_buf) => {
                let n = recv.map_err(|e| format!("WireGuard UDP receive error: {e}"))?;
                rx_packets += 1;
                match tunn.decapsulate(None, &recv_buf[..n], &mut out_buf) {
                    TunnResult::WriteToNetwork(pkt) => {
                        let _ = udp.send(pkt).await;
                        // Drain any queued follow-up packets
                        while let TunnResult::WriteToNetwork(more) = tunn.decapsulate(None, &[], &mut out_buf) {
                            let _ = udp.send(more).await;
                        }
                    }
                    TunnResult::WriteToTunnelV4(pkt, _) | TunnResult::WriteToTunnelV6(pkt, _) => {
                        early_packets.push(pkt.to_vec());
                    }
                    TunnResult::Done => {}
                    TunnResult::Err(err) => {
                        last_err = Some(format!("{err:?}"));
                    }
                }
                if tunn.time_since_last_handshake().is_some() {
                    handshake_ok = true;
                    break;
                }
            }
            _ = timer.tick() => {
                if let TunnResult::WriteToNetwork(pkt) = tunn.update_timers(&mut out_buf) {
                    let _ = udp.send(pkt).await;
                }
                if tunn.time_since_last_handshake().is_some() {
                    handshake_ok = true;
                    break;
                }
            }
        }
    }

    if !handshake_ok {
        let diag = match (rx_packets, last_err) {
            (0, _) => "no UDP response received".to_owned(),
            (n, Some(e)) => format!("received {n} UDP packet(s), last error: {e}"),
            (n, None) => format!("received {n} UDP packet(s), handshake incomplete"),
        };
        return Err(format!(
            "WireGuard handshake timed out with {endpoint_addr} ({diag})"
        ));
    }

    let (to_tunnel_tx, mut to_tunnel_rx) = mpsc::channel::<Vec<u8>>(256);
    let (from_tunnel_tx, from_tunnel_rx) = mpsc::channel::<Vec<u8>>(256);
    for pkt in early_packets {
        let _ = from_tunnel_tx.try_send(pkt);
    }

    let tunnel_ip = cidrs
        .iter()
        .map(|c| c.addr.to_string())
        .collect::<Vec<_>>()
        .join(", ");
    let dns_strings: Vec<String> = dns_servers.iter().map(ToString::to_string).collect();

    let stack = spawn_netstack(
        NetStackConfig {
            cidrs,
            dns_servers,
            mtu,
        },
        to_tunnel_tx,
        from_tunnel_rx,
    )?;

    let task = tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_millis(250));
        let mut last_rx = tokio::time::Instant::now();
        let mut last_tx_data: Option<tokio::time::Instant> = None;
        let mut last_forced_rekey = tokio::time::Instant::now();
        loop {
            tokio::select! {
                recv = udp.recv(&mut recv_buf) => {
                        let Ok(mut n) = recv else { break };
                        for _ in 0..32 {
                            match tunn.decapsulate(None, &recv_buf[..n], &mut out_buf) {
                                TunnResult::WriteToTunnelV4(pkt, _) | TunnResult::WriteToTunnelV6(pkt, _) => {
                                    last_rx = tokio::time::Instant::now();
                                    last_tx_data = None;
                                    if from_tunnel_tx.try_send(pkt.to_vec()).is_err() && from_tunnel_tx.is_closed() {
                                        return;
                                    }
                                }
                                TunnResult::WriteToNetwork(pkt) => {
                                    last_rx = tokio::time::Instant::now();
                                    let _ = udp.send(pkt).await;
                                    while let TunnResult::WriteToNetwork(more) = tunn.decapsulate(None, &[], &mut out_buf) {
                                        let _ = udp.send(more).await;
                                    }
                                }
                                TunnResult::Done => {
                                    last_rx = tokio::time::Instant::now();
                                }
                                TunnResult::Err(_) => {}
                            }
                            match udp.try_recv(&mut recv_buf) {
                                Ok(next_n) => n = next_n,
                                Err(_) => break,
                            }
                        }
                    }
                outbound = to_tunnel_rx.recv() => {
                    let Some(ip_pkt) = outbound else { break };
                    if last_tx_data.is_none() {
                        last_tx_data = Some(tokio::time::Instant::now());
                    }
                    if let TunnResult::WriteToNetwork(enc) = tunn.encapsulate(&ip_pkt, &mut out_buf) {
                        let _ = udp.send(enc).await;
                    }
                }
                _ = tick.tick() => {
                    // Auto-heal stale sessions (e.g. NAT rebind or peer reset):
                    // if outbound traffic gets no inbound WireGuard response for 10s,
                    // force a fresh handshake initiation.
                    let stale = last_tx_data.is_some_and(|sent| {
                        sent.elapsed() > Duration::from_secs(10)
                            && last_rx < sent
                            && last_forced_rekey.elapsed() > Duration::from_secs(10)
                    });
                    if stale {
                        last_forced_rekey = tokio::time::Instant::now();
                        if let TunnResult::WriteToNetwork(pkt) =
                            tunn.format_handshake_initiation(&mut out_buf, true)
                        {
                            let _ = udp.send(pkt).await;
                            continue;
                        }
                    }
                    if let TunnResult::WriteToNetwork(pkt) = tunn.update_timers(&mut out_buf) {
                        let _ = udp.send(pkt).await;
                    }
                }
            }
        }
    });

    Ok(StartedTunnel {
        stack,
        tunnel_ip,
        dns: dns_strings,
        task,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use smoltcp::{
        iface::{Config as IfaceConfig, Interface, SocketSet},
        phy::{Device, DeviceCapabilities, Medium, RxToken, TxToken},
        socket::tcp,
        time::Instant as SmolInstant,
        wire::{HardwareAddress, IpAddress, IpCidr, Ipv4Address},
    };
    use std::{collections::VecDeque, net::Ipv4Addr, sync::Arc};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use zeroize::Zeroizing;

    fn encode_b64(input: &[u8]) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for chunk in input.chunks(3) {
            let b0 = chunk[0] as u32;
            let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
            let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
            let triple = (b0 << 16) | (b1 << 8) | b2;
            out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
            out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
            out.push(if chunk.len() > 1 {
                TABLE[((triple >> 6) & 0x3F) as usize] as char
            } else {
                '='
            });
            out.push(if chunk.len() > 2 {
                TABLE[(triple & 0x3F) as usize] as char
            } else {
                '='
            });
        }
        out
    }

    struct LoopDevice {
        rx: VecDeque<Vec<u8>>,
        tx: VecDeque<Vec<u8>>,
    }
    struct LoopRx(Vec<u8>);
    impl RxToken for LoopRx {
        fn consume<R, F>(self, f: F) -> R
        where
            F: FnOnce(&[u8]) -> R,
        {
            f(&self.0)
        }
    }
    struct LoopTx<'a>(&'a mut VecDeque<Vec<u8>>);
    impl<'a> TxToken for LoopTx<'a> {
        fn consume<R, F>(self, len: usize, f: F) -> R
        where
            F: FnOnce(&mut [u8]) -> R,
        {
            let mut b = vec![0u8; len];
            let r = f(&mut b);
            self.0.push_back(b);
            r
        }
    }
    impl Device for LoopDevice {
        type RxToken<'a> = LoopRx;
        type TxToken<'a> = LoopTx<'a>;
        fn receive(&mut self, _: SmolInstant) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
            let pkt = self.rx.pop_front()?;
            Some((LoopRx(pkt), LoopTx(&mut self.tx)))
        }
        fn transmit(&mut self, _: SmolInstant) -> Option<Self::TxToken<'_>> {
            Some(LoopTx(&mut self.tx))
        }
        fn capabilities(&self) -> DeviceCapabilities {
            let mut c = DeviceCapabilities::default();
            c.medium = Medium::Ip;
            c.max_transmission_unit = 1420;
            c
        }
    }

    #[tokio::test]
    async fn end_to_end_usermode_wireguard_smoltcp_socks5_echo() {
        let mut client_priv_bytes = [0u8; 32];
        let mut server_priv_bytes = [0u8; 32];
        let mut psk_bytes = [0u8; 32];
        crypto_util::fill_random(&mut client_priv_bytes);
        crypto_util::fill_random(&mut server_priv_bytes);
        crypto_util::fill_random(&mut psk_bytes);

        let client_secret = StaticSecret::from(client_priv_bytes);
        let client_pub = PublicKey::from(&client_secret);
        let server_secret = StaticSecret::from(server_priv_bytes);
        let server_pub = PublicKey::from(&server_secret);

        let server_udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let _ = socket2::SockRef::from(&server_udp).set_recv_buffer_size(1024 * 1024);
        let _ = socket2::SockRef::from(&server_udp).set_send_buffer_size(1024 * 1024);
        let server_addr = server_udp.local_addr().unwrap();

        // Spawn simulated WireGuard peer + smoltcp TCP echo server at 10.99.0.1:8080
        let peer_task = tokio::spawn(async move {
            let mut server_tunn =
                Tunn::new(server_secret, client_pub, Some(psk_bytes), None, 2, None);
            let mut dev = LoopDevice {
                rx: VecDeque::new(),
                tx: VecDeque::new(),
            };
            let epoch = tokio::time::Instant::now();
            let now = || SmolInstant::from_micros(epoch.elapsed().as_micros() as i64);
            let mut iface = Interface::new(IfaceConfig::new(HardwareAddress::Ip), &mut dev, now());
            iface.update_ip_addrs(|addrs| {
                addrs
                    .push(IpCidr::new(
                        IpAddress::Ipv4(Ipv4Address::new(10, 99, 0, 1)),
                        24,
                    ))
                    .unwrap();
            });
            let mut sockets = SocketSet::new(Vec::new());
            let mut sock = tcp::Socket::new(
                tcp::SocketBuffer::new(vec![0u8; 65536]),
                tcp::SocketBuffer::new(vec![0u8; 65536]),
            );
            sock.listen(8080).unwrap();
            let handle = sockets.add(sock);

            let mut recv_buf = vec![0u8; 65536];
            let mut out_buf = vec![0u8; 65536];
            let mut client_udp_addr = None;
            let mut tick = tokio::time::interval(Duration::from_millis(5));

            loop {
                tokio::select! {
                    res = server_udp.recv_from(&mut recv_buf) => {
                        let Ok((n, from)) = res else { break };
                        client_udp_addr = Some(from);
                        match server_tunn.decapsulate(None, &recv_buf[..n], &mut out_buf) {
                            TunnResult::WriteToNetwork(pkt) => {
                                let _ = server_udp.send_to(pkt, from).await;
                                while let TunnResult::WriteToNetwork(more) = server_tunn.decapsulate(None, &[], &mut out_buf) {
                                    let _ = server_udp.send_to(more, from).await;
                                }
                            }
                            TunnResult::WriteToTunnelV4(ip_pkt, _) => {
                                dev.rx.push_back(ip_pkt.to_vec());
                            }
                            _ => {}
                        }
                    }
                    _ = tick.tick() => {}
                }

                let _ = iface.poll(now(), &mut dev, &mut sockets);
                let s = sockets.get_mut::<tcp::Socket>(handle);
                if s.can_recv() && s.can_send() {
                    let mut tmp = [0u8; 4096];
                    if let Ok(n) = s.recv_slice(&mut tmp)
                        && n > 0
                    {
                        let _ = s.send_slice(&tmp[..n]);
                    }
                }
                let _ = iface.poll(now(), &mut dev, &mut sockets);
                if let Some(peer) = client_udp_addr {
                    while let Some(ip_pkt) = dev.tx.pop_front() {
                        if let TunnResult::WriteToNetwork(enc) =
                            server_tunn.encapsulate(&ip_pkt, &mut out_buf)
                        {
                            let _ = server_udp.send_to(enc, peer).await;
                        }
                    }
                }
            }
        });

        let wg_cfg = WireGuardConfig {
            private_key: encode_b64(&client_priv_bytes),
            addresses: vec!["10.99.0.2/24".into()],
            dns: vec![],
            mtu: Some(1420),
            peer_public_key: encode_b64(server_pub.as_bytes()),
            preshared_key: Some(encode_b64(&psk_bytes)),
            endpoint: server_addr.to_string(),
            keepalive: Some(25),
        };
        let started = start_wireguard(wg_cfg).await.unwrap();
        let auth = Arc::new(crate::socks5::SocksAuth {
            user: Zeroizing::new("wg-user".into()),
            pass: Zeroizing::new("wg-pass".into()),
        });
        let (socks_addr, socks_task) =
            crate::socks5::start_socks5("127.0.0.1:0", auth, started.stack)
                .await
                .unwrap();

        // Speak SOCKS5 + RFC 1929 auth to reach 10.99.0.1:8080 through encrypted WireGuard!
        let mut client = tokio::net::TcpStream::connect(socks_addr).await.unwrap();
        client.write_all(&[0x05, 0x01, 0x02]).await.unwrap();
        let mut resp = [0u8; 2];
        client.read_exact(&mut resp).await.unwrap();
        assert_eq!(resp, [0x05, 0x02]);

        let mut auth_msg = vec![0x01, 7];
        auth_msg.extend_from_slice(b"wg-user");
        auth_msg.push(7);
        auth_msg.extend_from_slice(b"wg-pass");
        client.write_all(&auth_msg).await.unwrap();
        client.read_exact(&mut resp).await.unwrap();
        assert_eq!(resp, [0x01, 0x00]);

        let mut req = vec![0x05, 0x01, 0x00, 0x01];
        req.extend_from_slice(&Ipv4Addr::new(10, 99, 0, 1).octets());
        req.extend_from_slice(&8080u16.to_be_bytes());
        client.write_all(&req).await.unwrap();
        let mut connect_reply = [0u8; 10];
        client.read_exact(&mut connect_reply).await.unwrap();
        assert_eq!(connect_reply[1], 0x00);

        let payload = b"hello-usermode-wireguard-over-socks5";
        client.write_all(payload).await.unwrap();
        let mut echoed = vec![0u8; payload.len()];
        client.read_exact(&mut echoed).await.unwrap();
        assert_eq!(&echoed, payload);

        socks_task.abort();
        started.task.abort();
        peer_task.abort();
    }

    #[tokio::test]
    async fn stress_wireguard_concurrent_streams_and_throughput() {
        const STREAMS: usize = 12;
        const BYTES_PER_STREAM: usize = 64 * 1024;

        let mut client_priv_bytes = [0u8; 32];
        let mut server_priv_bytes = [0u8; 32];
        let mut psk_bytes = [0u8; 32];
        crypto_util::fill_random(&mut client_priv_bytes);
        crypto_util::fill_random(&mut server_priv_bytes);
        crypto_util::fill_random(&mut psk_bytes);

        let client_secret = StaticSecret::from(client_priv_bytes);
        let client_pub = PublicKey::from(&client_secret);
        let server_secret = StaticSecret::from(server_priv_bytes);
        let server_pub = PublicKey::from(&server_secret);

        let server_udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let _ = socket2::SockRef::from(&server_udp).set_recv_buffer_size(1024 * 1024);
        let _ = socket2::SockRef::from(&server_udp).set_send_buffer_size(1024 * 1024);
        let server_addr = server_udp.local_addr().unwrap();

        let peer_task = tokio::spawn(async move {
            let mut server_tunn =
                Tunn::new(server_secret, client_pub, Some(psk_bytes), None, 2, None);
            let mut dev = LoopDevice {
                rx: VecDeque::new(),
                tx: VecDeque::new(),
            };
            let epoch = tokio::time::Instant::now();
            let now = || SmolInstant::from_micros(epoch.elapsed().as_micros() as i64);
            let mut iface = Interface::new(IfaceConfig::new(HardwareAddress::Ip), &mut dev, now());
            iface.update_ip_addrs(|a| {
                let _ = a.push(IpCidr::new(
                    IpAddress::Ipv4(Ipv4Address::new(10, 99, 0, 1)),
                    24,
                ));
            });
            let mut sockets = SocketSet::new(Vec::new());
            let mut handles = Vec::with_capacity(STREAMS);
            for i in 0..STREAMS {
                let mut sock = tcp::Socket::new(
                    tcp::SocketBuffer::new(vec![0u8; 65536]),
                    tcp::SocketBuffer::new(vec![0u8; 65536]),
                );
                sock.listen(8100 + i as u16).unwrap();
                handles.push(sockets.add(sock));
            }
            let mut recv_buf = vec![0u8; 4096];
            let mut out_buf = vec![0u8; 4096];
            let mut client_udp_addr: Option<SocketAddr> = None;
            let mut echo_buf = vec![0u8; 16384];
            loop {
                tokio::select! {
                    res = server_udp.recv_from(&mut recv_buf) => {
                        let Ok((n, from)) = res else { break };
                        let mut batch = vec![(recv_buf[..n].to_vec(), from)];
                        while batch.len() < 64 {
                            match server_udp.try_recv_from(&mut recv_buf) {
                                Ok((m, f)) => batch.push((recv_buf[..m].to_vec(), f)),
                                Err(_) => break,
                            }
                        }
                        for (pkt_in, from) in batch {
                            client_udp_addr = Some(from);
                            match server_tunn.decapsulate(None, &pkt_in, &mut out_buf) {
                                TunnResult::WriteToNetwork(pkt) => {
                                    let _ = server_udp.send_to(pkt, from).await;
                                    while let TunnResult::WriteToNetwork(more) =
                                        server_tunn.decapsulate(None, &[], &mut out_buf)
                                    {
                                        let _ = server_udp.send_to(more, from).await;
                                    }
                                }
                                TunnResult::WriteToTunnelV4(pkt, _) => dev.rx.push_back(pkt.to_vec()),
                                _ => {}
                            }
                        }
                    }
                    _ = tokio::time::sleep(Duration::from_millis(1)) => {}
                }
                let _ = iface.poll(now(), &mut dev, &mut sockets);
                for &h in &handles {
                    let s = sockets.get_mut::<tcp::Socket>(h);
                    while s.can_recv() && s.can_send() {
                        let avail = s
                            .recv_queue()
                            .min(s.send_capacity() - s.send_queue())
                            .min(echo_buf.len());
                        if avail == 0 {
                            break;
                        }
                        if let Ok(n) = s.recv_slice(&mut echo_buf[..avail])
                            && n > 0
                        {
                            let _ = s.send_slice(&echo_buf[..n]);
                        } else {
                            break;
                        }
                    }
                }
                let _ = iface.poll(now(), &mut dev, &mut sockets);
                if let Some(peer) = client_udp_addr {
                    while let Some(ip_pkt) = dev.tx.pop_front() {
                        if let TunnResult::WriteToNetwork(enc) =
                            server_tunn.encapsulate(&ip_pkt, &mut out_buf)
                        {
                            let _ = server_udp.send_to(enc, peer).await;
                        }
                    }
                }
            }
        });

        let wg_cfg = WireGuardConfig {
            private_key: encode_b64(&client_priv_bytes),
            addresses: vec!["10.99.0.2/24".into()],
            dns: vec![],
            mtu: Some(1200),
            peer_public_key: encode_b64(server_pub.as_bytes()),
            preshared_key: Some(encode_b64(&psk_bytes)),
            endpoint: server_addr.to_string(),
            keepalive: Some(25),
        };
        let started = start_wireguard(wg_cfg).await.unwrap();
        let auth = Arc::new(crate::socks5::SocksAuth {
            user: Zeroizing::new("stress-u".into()),
            pass: Zeroizing::new("stress-p".into()),
        });
        let (socks_addr, socks_task) =
            crate::socks5::start_socks5("127.0.0.1:0", auth, started.stack)
                .await
                .unwrap();

        let t0 = std::time::Instant::now();
        let mut join_handles = Vec::with_capacity(STREAMS);
        for i in 0..STREAMS {
            let mut stream = tokio::net::TcpStream::connect(socks_addr).await.unwrap();
            stream.write_all(&[0x05, 0x01, 0x02]).await.unwrap();
            let mut resp = [0u8; 2];
            stream.read_exact(&mut resp).await.unwrap();
            assert_eq!(resp, [0x05, 0x02]);

            let mut auth_msg = vec![0x01, 8];
            auth_msg.extend_from_slice(b"stress-u");
            auth_msg.push(8);
            auth_msg.extend_from_slice(b"stress-p");
            stream.write_all(&auth_msg).await.unwrap();
            stream.read_exact(&mut resp).await.unwrap();
            assert_eq!(resp, [0x01, 0x00]);

            let mut req = vec![0x05, 0x01, 0x00, 0x01];
            req.extend_from_slice(&Ipv4Addr::new(10, 99, 0, 1).octets());
            req.extend_from_slice(&(8100 + i as u16).to_be_bytes());
            stream.write_all(&req).await.unwrap();
            let mut reply = [0u8; 10];
            stream.read_exact(&mut reply).await.unwrap();
            assert_eq!(reply[1], 0x00);

            join_handles.push(tokio::spawn(async move {
                let payload: Vec<u8> = (0..BYTES_PER_STREAM)
                    .map(|k| ((k + i * 31) & 0xFF) as u8)
                    .collect();
                let (mut r, mut w) = stream.into_split();
                let expected = payload.clone();
                let writer = tokio::spawn(async move {
                    w.write_all(&payload).await.unwrap();
                });
                let mut got = vec![0u8; BYTES_PER_STREAM];
                r.read_exact(&mut got).await.unwrap();
                writer.await.unwrap();
                assert_eq!(got, expected);
            }));
        }
        for j in join_handles {
            tokio::time::timeout(Duration::from_secs(15), j)
                .await
                .expect("stress stream timed out")
                .unwrap();
        }
        let elapsed = t0.elapsed();
        let total_bytes = STREAMS * BYTES_PER_STREAM * 2;
        let mbps = (total_bytes as f64 / (1024.0 * 1024.0)) / elapsed.as_secs_f64().max(1e-6);
        eprintln!(
            "STRESS OK: {STREAMS} concurrent WireGuard+smoltcp+SOCKS5 streams, {} KiB echoed in {:?} ({:.1} MiB/s)",
            total_bytes / 1024,
            elapsed,
            mbps
        );

        socks_task.abort();
        started.task.abort();
        peer_task.abort();
    }
}
