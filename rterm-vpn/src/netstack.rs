use std::{
    collections::{HashMap, VecDeque},
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    sync::Arc,
    time::Duration,
};

use smoltcp::{
    iface::{Config as IfaceConfig, Interface, SocketHandle, SocketSet},
    phy::{Device, DeviceCapabilities, Medium, RxToken, TxToken},
    socket::{tcp, udp},
    time::Instant as SmolInstant,
    wire::{HardwareAddress, IpAddress, IpCidr, IpEndpoint, Ipv4Address, Ipv6Address},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, DuplexStream},
    sync::{Notify, mpsc, oneshot},
};

use crate::{crypto_util, protocol::ParsedCidr};

// 64 KiB per direction matches smoltcp's 16-bit TCP window while keeping
// per-connection fixed RAM at ~192 KiB (down from 640 KiB).
const TCP_RX_BUFFER_BYTES: usize = 64 * 1024;
const TCP_TX_BUFFER_BYTES: usize = 64 * 1024;
const DUPLEX_BUFFER_BYTES: usize = 64 * 1024;
const MAX_RX_QUEUE_PACKETS: usize = 512;

#[derive(Clone)]
pub struct NetStackHandle {
    commands: mpsc::Sender<StackCommand>,
    wake: Arc<Notify>,
    dns_servers: Vec<IpAddr>,
    has_ipv4: bool,
    has_ipv6: bool,
}

enum StackCommand {
    ConnectTcp {
        target: IpAddr,
        port: u16,
        reply: oneshot::Sender<Result<DuplexStream, String>>,
    },
    ResolveDns {
        domain: String,
        dns_server: IpAddr,
        want_aaaa: bool,
        reply: oneshot::Sender<Result<IpAddr, String>>,
    },
}

impl NetStackHandle {
    pub async fn connect_tcp(&self, target: IpAddr, port: u16) -> Result<DuplexStream, String> {
        match target {
            IpAddr::V4(_) if !self.has_ipv4 => {
                return Err("Tunnel has no IPv4 address configured".into());
            }
            IpAddr::V6(_) if !self.has_ipv6 => {
                return Err("Tunnel has no IPv6 address configured".into());
            }
            _ => {}
        }
        let (tx, rx) = oneshot::channel();
        self.commands
            .send(StackCommand::ConnectTcp {
                target,
                port,
                reply: tx,
            })
            .await
            .map_err(|_| "Userspace network stack stopped".to_string())?;
        self.wake.notify_one();
        tokio::time::timeout(Duration::from_secs(20), rx)
            .await
            .map_err(|_| format!("Timed out connecting to {target}:{port} via VPN"))?
            .map_err(|_| "Userspace network stack dropped connection request".to_string())?
    }

    pub async fn resolve_host(&self, host: &str) -> Result<IpAddr, String> {
        if let Ok(ip) = host.parse::<IpAddr>() {
            return Ok(ip);
        }
        // Prefer in-tunnel DNS resolution so private/corporate names resolve
        // and DNS queries never leak outside the VPN.
        let matching_dns: Vec<IpAddr> = self
            .dns_servers
            .iter()
            .copied()
            .filter(|dns| match dns {
                IpAddr::V4(_) => self.has_ipv4,
                IpAddr::V6(_) => self.has_ipv6,
            })
            .collect();
        if !matching_dns.is_empty() {
            let mut last_err = String::new();
            for dns_server in matching_dns {
                let queries: &[bool] = match (self.has_ipv4, self.has_ipv6) {
                    (true, true) => &[false, true],
                    (true, false) => &[false],
                    (false, true) => &[true],
                    (false, false) => &[],
                };
                for &want_aaaa in queries {
                    let (tx, rx) = oneshot::channel();
                    if self
                        .commands
                        .send(StackCommand::ResolveDns {
                            domain: host.to_owned(),
                            dns_server,
                            want_aaaa,
                            reply: tx,
                        })
                        .await
                        .is_err()
                    {
                        return Err("Userspace network stack stopped".into());
                    }
                    self.wake.notify_one();
                    match tokio::time::timeout(Duration::from_secs(6), rx).await {
                        Ok(Ok(Ok(ip))) => return Ok(ip),
                        Ok(Ok(Err(err))) => last_err = err,
                        Ok(Err(_)) => last_err = "DNS request cancelled".into(),
                        Err(_) => last_err = format!("DNS query to {dns_server} timed out"),
                    }
                }
            }
            return Err(format!(
                "Could not resolve '{host}' via tunnel DNS: {last_err}"
            ));
        }

        // Fallback when the tunnel profile does not specify any DNS servers.
        let addrs = tokio::net::lookup_host((host, 0))
            .await
            .map_err(|e| format!("DNS resolution failed for '{host}': {e}"))?;
        for addr in addrs {
            let ip = addr.ip();
            if (ip.is_ipv4() && self.has_ipv4) || (ip.is_ipv6() && self.has_ipv6) {
                return Ok(ip);
            }
        }
        Err(format!(
            "No address matching tunnel IP family found for '{host}'"
        ))
    }
}

pub struct NetStackConfig {
    pub cidrs: Vec<ParsedCidr>,
    pub dns_servers: Vec<IpAddr>,
    pub mtu: usize,
}

pub fn spawn_netstack(
    config: NetStackConfig,
    to_tunnel: mpsc::Sender<Vec<u8>>,
    from_tunnel: mpsc::Receiver<Vec<u8>>,
) -> Result<NetStackHandle, String> {
    if config.cidrs.is_empty() {
        return Err("Tunnel requires at least one IP address".into());
    }
    let has_ipv4 = config.cidrs.iter().any(|c| c.addr.is_ipv4());
    let has_ipv6 = config.cidrs.iter().any(|c| c.addr.is_ipv6());
    let (cmd_tx, cmd_rx) = mpsc::channel(256);
    let wake = Arc::new(Notify::new());
    let handle = NetStackHandle {
        commands: cmd_tx,
        wake: wake.clone(),
        dns_servers: config.dns_servers.clone(),
        has_ipv4,
        has_ipv6,
    };

    tokio::spawn(run_netstack(config, to_tunnel, from_tunnel, cmd_rx, wake));
    Ok(handle)
}

struct VirtualDevice {
    mtu: usize,
    rx_queue: VecDeque<Vec<u8>>,
    tx_queue: VecDeque<Vec<u8>>,
}

struct VirtualRxToken(Vec<u8>);
impl RxToken for VirtualRxToken {
    fn consume<R, F>(self, f: F) -> R
    where
        F: FnOnce(&[u8]) -> R,
    {
        f(&self.0)
    }
}

struct VirtualTxToken<'a> {
    tx_queue: &'a mut VecDeque<Vec<u8>>,
}
impl<'a> TxToken for VirtualTxToken<'a> {
    fn consume<R, F>(self, len: usize, f: F) -> R
    where
        F: FnOnce(&mut [u8]) -> R,
    {
        let mut buf = vec![0u8; len];
        let result = f(&mut buf);
        self.tx_queue.push_back(buf);
        result
    }
}

impl Device for VirtualDevice {
    type RxToken<'a> = VirtualRxToken;
    type TxToken<'a> = VirtualTxToken<'a>;

    fn receive(
        &mut self,
        _timestamp: SmolInstant,
    ) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        let packet = self.rx_queue.pop_front()?;
        Some((
            VirtualRxToken(packet),
            VirtualTxToken {
                tx_queue: &mut self.tx_queue,
            },
        ))
    }

    fn transmit(&mut self, _timestamp: SmolInstant) -> Option<Self::TxToken<'_>> {
        Some(VirtualTxToken {
            tx_queue: &mut self.tx_queue,
        })
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ip;
        caps.max_transmission_unit = self.mtu;
        caps
    }
}

struct TcpSession {
    handle: SocketHandle,
    connect_reply: Option<oneshot::Sender<Result<DuplexStream, String>>>,
    from_app: Option<mpsc::Receiver<Vec<u8>>>,
    to_app: Option<mpsc::Sender<Vec<u8>>>,
    pending_tx: VecDeque<u8>,
    app_closed_tx: bool,
    connected_announced: bool,
    created_at: tokio::time::Instant,
}

struct DnsQueryState {
    handle: SocketHandle,
    tx_id: u16,
    want_aaaa: bool,
    packet: Vec<u8>,
    dns_endpoint: IpEndpoint,
    reply: Option<oneshot::Sender<Result<IpAddr, String>>>,
    sent_count: u8,
    next_retry: tokio::time::Instant,
    deadline: tokio::time::Instant,
}

fn to_smol_ip(ip: IpAddr) -> IpAddress {
    match ip {
        IpAddr::V4(v4) => IpAddress::Ipv4(v4),
        IpAddr::V6(v6) => IpAddress::Ipv6(v6),
    }
}

fn now_smol(epoch: tokio::time::Instant) -> SmolInstant {
    let micros = epoch.elapsed().as_micros().min(i64::MAX as u128) as i64;
    SmolInstant::from_micros(micros)
}

async fn run_netstack(
    config: NetStackConfig,
    to_tunnel: mpsc::Sender<Vec<u8>>,
    mut from_tunnel: mpsc::Receiver<Vec<u8>>,
    mut commands: mpsc::Receiver<StackCommand>,
    wake: Arc<Notify>,
) {
    let epoch = tokio::time::Instant::now();
    let mut device = VirtualDevice {
        mtu: config.mtu.clamp(576, 1500),
        rx_queue: VecDeque::new(),
        tx_queue: VecDeque::new(),
    };

    let mut iface_cfg = IfaceConfig::new(HardwareAddress::Ip);
    iface_cfg.random_seed = crypto_util::random_u64();
    let mut iface = Interface::new(iface_cfg, &mut device, now_smol(epoch));

    let mut has_v4 = false;
    let mut has_v6 = false;
    iface.update_ip_addrs(|addrs| {
        for cidr in &config.cidrs {
            let smol_cidr = match cidr.addr {
                IpAddr::V4(v4) => {
                    has_v4 = true;
                    IpCidr::new(IpAddress::Ipv4(v4), cidr.prefix_len)
                }
                IpAddr::V6(v6) => {
                    has_v6 = true;
                    IpCidr::new(IpAddress::Ipv6(v6), cidr.prefix_len)
                }
            };
            let _ = addrs.push(smol_cidr);
        }
    });
    if has_v4 {
        let _ = iface
            .routes_mut()
            .add_default_ipv4_route(Ipv4Address::new(0, 0, 0, 1));
    }
    if has_v6 {
        let _ = iface
            .routes_mut()
            .add_default_ipv6_route(Ipv6Address::new(0, 0, 0, 0, 0, 0, 0, 1));
    }

    let mut sockets = SocketSet::new(Vec::new());
    let mut tcp_sessions: HashMap<SocketHandle, TcpSession> = HashMap::new();
    let mut dns_queries: HashMap<SocketHandle, DnsQueryState> = HashMap::new();
    let mut next_ephemeral_port: u16 = 49152 + (crypto_util::random_u16() % 10000);

    loop {
        // 1. Drain any already-queued inbound tunnel packets (bounded to prevent unbounded growth).
        while device.rx_queue.len() < MAX_RX_QUEUE_PACKETS {
            match from_tunnel.try_recv() {
                Ok(pkt) if !pkt.is_empty() => device.rx_queue.push_back(pkt),
                Ok(_) => {}
                Err(_) => break,
            }
        }

        // 2. Drain any pending commands.
        while let Ok(cmd) = commands.try_recv() {
            handle_single_command(
                cmd,
                &mut iface,
                &mut sockets,
                &mut tcp_sessions,
                &mut dns_queries,
                &mut next_ephemeral_port,
            );
        }

        // 3. Process inbound packets in smoltcp first so newly arrived SYN-ACKs,
        //    TCP payloads, and DNS replies are immediately visible to socket pumping.
        let _ = iface.poll(now_smol(epoch), &mut device, &mut sockets);

        // 4. Pump TCP & UDP sockets in/out of smoltcp.
        let mut to_remove_tcp = Vec::new();
        for (&handle, session) in tcp_sessions.iter_mut() {
            let sock = sockets.get_mut::<tcp::Socket>(handle);
            let state = sock.state();

            if !session.connected_announced {
                if matches!(state, tcp::State::Established | tcp::State::CloseWait) {
                    session.connected_announced = true;
                    let (app_stream, stack_stream) = tokio::io::duplex(DUPLEX_BUFFER_BYTES);
                    let (to_app_tx, to_app_rx) = mpsc::channel::<Vec<u8>>(32);
                    let (from_app_tx, from_app_rx) = mpsc::channel::<Vec<u8>>(32);
                    spawn_duplex_bridge(stack_stream, to_app_rx, from_app_tx, wake.clone());
                    session.to_app = Some(to_app_tx);
                    session.from_app = Some(from_app_rx);
                    if let Some(reply) = session.connect_reply.take() {
                        let _ = reply.send(Ok(app_stream));
                    }
                } else if matches!(state, tcp::State::Closed | tcp::State::TimeWait) {
                    if let Some(reply) = session.connect_reply.take() {
                        let _ =
                            reply.send(Err("refused: remote host refused TCP connection".into()));
                    }
                    sock.abort();
                    to_remove_tcp.push(handle);
                    continue;
                } else if session.created_at.elapsed() > Duration::from_secs(15) {
                    if let Some(reply) = session.connect_reply.take() {
                        let _ = reply.send(Err("timeout: remote host did not respond".into()));
                    }
                    sock.abort();
                    to_remove_tcp.push(handle);
                    continue;
                }
            }

            if session.connected_announced {
                // Pull bytes written by the local SOCKS5 client into smoltcp TX buffer.
                if let Some(from_app) = session.from_app.as_mut() {
                    while session.pending_tx.len() < 64 * 1024 {
                        match from_app.try_recv() {
                            Ok(chunk) if !chunk.is_empty() => session.pending_tx.extend(chunk),
                            Ok(_) => {}
                            Err(mpsc::error::TryRecvError::Empty) => break,
                            Err(mpsc::error::TryRecvError::Disconnected) => {
                                session.app_closed_tx = true;
                                break;
                            }
                        }
                    }
                }
                while sock.can_send() && !session.pending_tx.is_empty() {
                    let (front, _) = session.pending_tx.as_slices();
                    if front.is_empty() {
                        break;
                    }
                    match sock.send_slice(front) {
                        Ok(0) | Err(_) => break,
                        Ok(written) => {
                            session.pending_tx.drain(..written);
                        }
                    }
                }
                if session.app_closed_tx
                    && session.pending_tx.is_empty()
                    && matches!(state, tcp::State::Established | tcp::State::CloseWait)
                {
                    sock.close();
                }

                // Push bytes received from remote VPN peer into the local SOCKS5 client.
                // Size each allocation to the exact queued byte count (capped at 16 KiB)
                // so small interactive SSH keystrokes never allocate 16 KiB buffers.
                if let Some(to_app) = session.to_app.as_ref() {
                    while sock.can_recv() {
                        let avail = sock.recv_queue().min(16384);
                        if avail == 0 {
                            break;
                        }
                        match to_app.try_reserve() {
                            Ok(permit) => {
                                let mut buf = vec![0u8; avail];
                                match sock.recv_slice(&mut buf) {
                                    Ok(n) if n > 0 => {
                                        buf.truncate(n);
                                        permit.send(buf);
                                    }
                                    _ => break,
                                }
                            }
                            Err(mpsc::error::TrySendError::Full(_)) => break,
                            Err(mpsc::error::TrySendError::Closed(_)) => {
                                sock.abort();
                                to_remove_tcp.push(handle);
                                break;
                            }
                        }
                    }
                }

                if matches!(
                    state,
                    tcp::State::CloseWait | tcp::State::Closed | tcp::State::TimeWait
                ) && !sock.can_recv()
                {
                    // Drop to_app sender so the SOCKS5 client observes EOF.
                    session.to_app.take();
                }

                if matches!(state, tcp::State::Closed) {
                    to_remove_tcp.push(handle);
                }
            }
        }
        for handle in to_remove_tcp {
            if let Some(session) = tcp_sessions.remove(&handle) {
                sockets.remove(session.handle);
            }
        }

        // 4. Pump DNS UDP queries.
        let now_tok = tokio::time::Instant::now();
        let mut to_remove_dns = Vec::new();
        for (&handle, query) in dns_queries.iter_mut() {
            let sock = sockets.get_mut::<udp::Socket>(handle);
            let mut resolved = None;
            while sock.can_recv() {
                let mut buf = [0u8; 1500];
                if let Ok((len, _meta)) = sock.recv_slice(&mut buf)
                    && let Some(res) = parse_dns_response(&buf[..len], query.tx_id, query.want_aaaa)
                {
                    resolved = Some(res);
                    break;
                }
            }
            if let Some(res) = resolved {
                if let Some(reply) = query.reply.take() {
                    let _ = reply.send(res);
                }
                to_remove_dns.push(handle);
            } else if now_tok >= query.deadline {
                if let Some(reply) = query.reply.take() {
                    let _ = reply.send(Err("DNS query timed out".into()));
                }
                to_remove_dns.push(handle);
            } else if now_tok >= query.next_retry && query.sent_count < 3 {
                let _ = sock.send_slice(&query.packet, query.dns_endpoint);
                query.sent_count += 1;
                query.next_retry = now_tok + Duration::from_millis(1500);
            }
        }
        for handle in to_remove_dns {
            if let Some(query) = dns_queries.remove(&handle) {
                sockets.remove(query.handle);
            }
        }

        // 5. Poll smoltcp interface until quiescent.
        let ts = now_smol(epoch);
        let _ = iface.poll(ts, &mut device, &mut sockets);

        // 6. Flush outbound L3 packets to the VPN tunnel with lossless local backpressure
        //    (the tunnel transport task never blocks on netstack, so awaiting send is deadlock-free
        //    and avoids spurious TCP retransmission timeouts during high-throughput bursts).
        while let Some(pkt) = device.tx_queue.pop_front() {
            if to_tunnel.send(pkt).await.is_err() {
                return;
            }
        }

        // 7. Compute next wakeup delay.
        let mut delay = iface
            .poll_delay(now_smol(epoch), &sockets)
            .map(|d| Duration::from_micros(d.total_micros()))
            .unwrap_or(Duration::from_millis(50));
        if !dns_queries.is_empty() {
            delay = delay.min(Duration::from_millis(100));
        }
        // If there is pending app data or backpressured RX, poll again promptly.
        if tcp_sessions.values().any(|s| !s.pending_tx.is_empty()) {
            delay = delay.min(Duration::from_millis(5));
        }

        tokio::select! {
            pkt = from_tunnel.recv() => {
                match pkt {
                    Some(pkt) if !pkt.is_empty() => device.rx_queue.push_back(pkt),
                    Some(_) => {}
                    None => return,
                }
            }
            cmd = commands.recv() => {
                match cmd {
                    Some(cmd) => {
                        // Re-enter loop to process immediately by handling inline or queuing.
                        handle_single_command(
                            cmd,
                            &mut iface,
                            &mut sockets,
                            &mut tcp_sessions,
                            &mut dns_queries,
                            &mut next_ephemeral_port,
                        );
                    }
                    None => return,
                }
            }
            _ = wake.notified() => {}
            _ = tokio::time::sleep(delay) => {}
        }
    }
}

fn handle_single_command(
    cmd: StackCommand,
    iface: &mut Interface,
    sockets: &mut SocketSet<'static>,
    tcp_sessions: &mut HashMap<SocketHandle, TcpSession>,
    dns_queries: &mut HashMap<SocketHandle, DnsQueryState>,
    next_ephemeral_port: &mut u16,
) {
    let mut alloc_port = || -> u16 {
        let port = *next_ephemeral_port;
        *next_ephemeral_port = if *next_ephemeral_port >= 65500 {
            49152
        } else {
            *next_ephemeral_port + 1
        };
        port
    };
    match cmd {
        StackCommand::ConnectTcp {
            target,
            port,
            reply,
        } => {
            let rx_buf = tcp::SocketBuffer::new(vec![0u8; TCP_RX_BUFFER_BYTES]);
            let tx_buf = tcp::SocketBuffer::new(vec![0u8; TCP_TX_BUFFER_BYTES]);
            let mut sock = tcp::Socket::new(rx_buf, tx_buf);
            sock.set_nagle_enabled(false);
            sock.set_keep_alive(Some(smoltcp::time::Duration::from_secs(30)));
            let local_port = alloc_port();
            let remote = IpEndpoint::new(to_smol_ip(target), port);
            if let Err(err) = sock.connect(iface.context(), remote, local_port) {
                let _ = reply.send(Err(format!("TCP connect failed: {err}")));
                return;
            }
            let handle = sockets.add(sock);
            tcp_sessions.insert(
                handle,
                TcpSession {
                    handle,
                    connect_reply: Some(reply),
                    from_app: None,
                    to_app: None,
                    pending_tx: VecDeque::new(),
                    app_closed_tx: false,
                    connected_announced: false,
                    created_at: tokio::time::Instant::now(),
                },
            );
        }
        StackCommand::ResolveDns {
            domain,
            dns_server,
            want_aaaa,
            reply,
        } => {
            let tx_id: u16 = crypto_util::random_u16();
            let packet = match build_dns_query(tx_id, &domain, want_aaaa) {
                Ok(pkt) => pkt,
                Err(err) => {
                    let _ = reply.send(Err(err));
                    return;
                }
            };
            let rx_buf =
                udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; 4], vec![0u8; 2048]);
            let tx_buf =
                udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; 4], vec![0u8; 2048]);
            let mut sock = udp::Socket::new(rx_buf, tx_buf);
            let local_port = alloc_port();
            if let Err(err) = sock.bind(local_port) {
                let _ = reply.send(Err(format!("UDP bind failed: {err}")));
                return;
            }
            let dns_endpoint = IpEndpoint::new(to_smol_ip(dns_server), 53);
            let _ = sock.send_slice(&packet, dns_endpoint);
            let handle = sockets.add(sock);
            let now = tokio::time::Instant::now();
            dns_queries.insert(
                handle,
                DnsQueryState {
                    handle,
                    tx_id,
                    want_aaaa,
                    packet,
                    dns_endpoint,
                    reply: Some(reply),
                    sent_count: 1,
                    next_retry: now + Duration::from_millis(1500),
                    deadline: now + Duration::from_secs(5),
                },
            );
        }
    }
}

fn spawn_duplex_bridge(
    stream: DuplexStream,
    mut to_app_rx: mpsc::Receiver<Vec<u8>>,
    from_app_tx: mpsc::Sender<Vec<u8>>,
    wake: Arc<Notify>,
) {
    let (mut reader, mut writer) = tokio::io::split(stream);
    let wake_read = wake.clone();
    tokio::spawn(async move {
        let mut buf = vec![0u8; 16384];
        loop {
            match reader.read(&mut buf).await {
                Ok(0) | Err(_) => {
                    drop(from_app_tx);
                    wake_read.notify_one();
                    break;
                }
                Ok(n) => {
                    if from_app_tx.send(buf[..n].to_vec()).await.is_err() {
                        break;
                    }
                    wake_read.notify_one();
                }
            }
        }
    });
    tokio::spawn(async move {
        while let Some(chunk) = to_app_rx.recv().await {
            if writer.write_all(&chunk).await.is_err() {
                break;
            }
            wake.notify_one();
        }
        let _ = writer.shutdown().await;
    });
}

// --- Minimal RFC 1035 DNS A / AAAA wire codec (zero external crates) ---

pub fn build_dns_query(tx_id: u16, domain: &str, want_aaaa: bool) -> Result<Vec<u8>, String> {
    let domain = domain.trim().trim_end_matches('.');
    if domain.is_empty() || domain.len() > 253 {
        return Err(format!("Invalid domain name '{domain}'"));
    }
    let mut pkt = Vec::with_capacity(64);
    pkt.extend_from_slice(&tx_id.to_be_bytes());
    pkt.extend_from_slice(&0x0100u16.to_be_bytes()); // RD=1 standard query
    pkt.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT=1
    pkt.extend_from_slice(&0u16.to_be_bytes()); // ANCOUNT=0
    pkt.extend_from_slice(&0u16.to_be_bytes()); // NSCOUNT=0
    pkt.extend_from_slice(&0u16.to_be_bytes()); // ARCOUNT=0
    for label in domain.split('.') {
        if label.is_empty() || label.len() > 63 {
            return Err(format!("Invalid DNS label in '{domain}'"));
        }
        pkt.push(label.len() as u8);
        pkt.extend_from_slice(label.as_bytes());
    }
    pkt.push(0);
    let qtype: u16 = if want_aaaa { 28 } else { 1 };
    pkt.extend_from_slice(&qtype.to_be_bytes());
    pkt.extend_from_slice(&1u16.to_be_bytes()); // QCLASS=IN
    Ok(pkt)
}

pub fn parse_dns_response(
    pkt: &[u8],
    expected_tx_id: u16,
    want_aaaa: bool,
) -> Option<Result<IpAddr, String>> {
    if pkt.len() < 12 {
        return None;
    }
    let tx_id = u16::from_be_bytes([pkt[0], pkt[1]]);
    if tx_id != expected_tx_id {
        return None;
    }
    let flags = u16::from_be_bytes([pkt[2], pkt[3]]);
    if flags & 0x8000 == 0 {
        return None; // Not a response
    }
    let rcode = flags & 0x000F;
    if rcode != 0 {
        return Some(Err(format!("DNS server returned rcode {rcode}")));
    }
    let qdcount = u16::from_be_bytes([pkt[4], pkt[5]]) as usize;
    let ancount = u16::from_be_bytes([pkt[6], pkt[7]]) as usize;

    let mut pos = 12;
    for _ in 0..qdcount {
        pos = skip_dns_name(pkt, pos)?;
        pos = pos.checked_add(4)?;
        if pos > pkt.len() {
            return None;
        }
    }

    let expected_rtype: u16 = if want_aaaa { 28 } else { 1 };
    for _ in 0..ancount {
        pos = skip_dns_name(pkt, pos)?;
        if pos + 10 > pkt.len() {
            return None;
        }
        let rtype = u16::from_be_bytes([pkt[pos], pkt[pos + 1]]);
        let rclass = u16::from_be_bytes([pkt[pos + 2], pkt[pos + 3]]);
        let rdlength = u16::from_be_bytes([pkt[pos + 8], pkt[pos + 9]]) as usize;
        pos += 10;
        if pos + rdlength > pkt.len() {
            return None;
        }
        if rclass == 1 && rtype == expected_rtype {
            if !want_aaaa && rdlength == 4 {
                return Some(Ok(IpAddr::V4(Ipv4Addr::new(
                    pkt[pos],
                    pkt[pos + 1],
                    pkt[pos + 2],
                    pkt[pos + 3],
                ))));
            }
            if want_aaaa && rdlength == 16 {
                let mut octets = [0u8; 16];
                octets.copy_from_slice(&pkt[pos..pos + 16]);
                return Some(Ok(IpAddr::V6(Ipv6Addr::from(octets))));
            }
        }
        pos += rdlength;
    }
    Some(Err("No matching DNS record in response".into()))
}

fn skip_dns_name(pkt: &[u8], mut pos: usize) -> Option<usize> {
    let mut jumps = 0;
    while pos < pkt.len() && jumps < 64 {
        let len = pkt[pos];
        if len == 0 {
            return Some(pos + 1);
        }
        if len & 0xC0 == 0xC0 {
            return (pos + 2 <= pkt.len()).then_some(pos + 2);
        }
        pos = pos.checked_add(1 + len as usize)?;
        jumps += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_and_parses_dns_a_packet() {
        let query = build_dns_query(0x1234, "example.internal", false).unwrap();
        assert_eq!(&query[0..2], &[0x12, 0x34]);

        // Construct matching A response for 10.20.30.40 using pointer compression (0xC0 0x0C)
        let mut resp = query.clone();
        resp[2] = 0x81; // QR=1, RD=1
        resp[3] = 0x80; // RA=1, RCODE=0
        resp[6] = 0x00;
        resp[7] = 0x01; // ANCOUNT=1
        resp.extend_from_slice(&[
            0xC0, 0x0C, // name pointer
            0x00, 0x01, // TYPE A
            0x00, 0x01, // CLASS IN
            0x00, 0x00, 0x00, 0x3C, // TTL 60
            0x00, 0x04, // RDLENGTH 4
            10, 20, 30, 40,
        ]);

        let parsed = parse_dns_response(&resp, 0x1234, false).unwrap().unwrap();
        assert_eq!(parsed, IpAddr::V4(Ipv4Addr::new(10, 20, 30, 40)));
    }
}
