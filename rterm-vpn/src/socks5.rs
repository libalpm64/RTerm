use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::Arc,
};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};
use zeroize::Zeroizing;

use crate::netstack::NetStackHandle;

pub struct SocksAuth {
    pub user: Zeroizing<String>,
    pub pass: Zeroizing<String>,
}

pub async fn start_socks5(
    listen_addr: &str,
    auth: Arc<SocksAuth>,
    stack: NetStackHandle,
) -> Result<(SocketAddr, tokio::task::JoinHandle<()>), String> {
    let listener = TcpListener::bind(listen_addr)
        .await
        .map_err(|e| format!("Failed to bind local SOCKS5 listener on {listen_addr}: {e}"))?;
    let local_addr = listener
        .local_addr()
        .map_err(|e| format!("Failed to inspect local SOCKS5 address: {e}"))?;
    if !local_addr.ip().is_loopback() {
        return Err("Refusing to bind local SOCKS5 proxy to a non-loopback address".into());
    }

    let handle = tokio::spawn(async move {
        loop {
            let Ok((stream, _peer)) = listener.accept().await else {
                break;
            };
            let _ = stream.set_nodelay(true);
            let auth = auth.clone();
            let stack = stack.clone();
            tokio::spawn(async move {
                let _ = handle_client(stream, auth, stack).await;
            });
        }
    });

    Ok((local_addr, handle))
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let len_diff = (a.len() ^ b.len()) as u8;
    let max_len = a.len().max(b.len());
    let mut diff = len_diff;
    for i in 0..max_len {
        let ba = a.get(i).copied().unwrap_or(0);
        let bb = b.get(i).copied().unwrap_or(0);
        diff |= ba ^ bb;
    }
    diff == 0 && a.len() == b.len()
}

async fn handle_client(
    mut stream: TcpStream,
    auth: Arc<SocksAuth>,
    stack: NetStackHandle,
) -> Result<(), String> {
    // 1. Greeting: VER (0x05), NMETHODS, METHODS...
    let mut header = [0u8; 2];
    stream
        .read_exact(&mut header)
        .await
        .map_err(|e| e.to_string())?;
    if header[0] != 0x05 {
        return Err("Unsupported SOCKS version".into());
    }
    let nmethods = header[1] as usize;
    let mut methods = vec![0u8; nmethods];
    stream
        .read_exact(&mut methods)
        .await
        .map_err(|e| e.to_string())?;

    // Require RFC 1929 Username/Password authentication (0x02) so no other local
    // process can piggyback on RTerm's usermode VPN tunnel.
    if !methods.contains(&0x02) {
        let _ = stream.write_all(&[0x05, 0xFF]).await;
        return Err("SOCKS5 client did not offer username/password auth".into());
    }
    stream
        .write_all(&[0x05, 0x02])
        .await
        .map_err(|e| e.to_string())?;

    // 2. RFC 1929 Username/Password subnegotiation
    let mut ver = [0u8; 1];
    stream
        .read_exact(&mut ver)
        .await
        .map_err(|e| e.to_string())?;
    if ver[0] != 0x01 {
        let _ = stream.write_all(&[0x01, 0x01]).await;
        return Err("Invalid SOCKS5 auth version".into());
    }
    let mut ulen = [0u8; 1];
    stream
        .read_exact(&mut ulen)
        .await
        .map_err(|e| e.to_string())?;
    let mut uname = vec![0u8; ulen[0] as usize];
    stream
        .read_exact(&mut uname)
        .await
        .map_err(|e| e.to_string())?;

    let mut plen = [0u8; 1];
    stream
        .read_exact(&mut plen)
        .await
        .map_err(|e| e.to_string())?;
    let mut passwd = vec![0u8; plen[0] as usize];
    stream
        .read_exact(&mut passwd)
        .await
        .map_err(|e| e.to_string())?;

    let user_ok = constant_time_eq(&uname, auth.user.as_bytes());
    let pass_ok = constant_time_eq(&passwd, auth.pass.as_bytes());
    if !(user_ok && pass_ok) {
        let _ = stream.write_all(&[0x01, 0x01]).await;
        return Err("SOCKS5 authentication rejected".into());
    }
    stream
        .write_all(&[0x01, 0x00])
        .await
        .map_err(|e| e.to_string())?;

    // 3. Request: VER, CMD, RSV, ATYP, DST.ADDR, DST.PORT
    let mut req = [0u8; 4];
    stream
        .read_exact(&mut req)
        .await
        .map_err(|e| e.to_string())?;
    if req[0] != 0x05 {
        return Err("Invalid SOCKS5 request version".into());
    }
    if req[1] != 0x01 {
        let _ = send_reply(&mut stream, 0x07).await; // Command not supported
        return Err("Only SOCKS5 CONNECT is supported".into());
    }

    let target_ip = match req[3] {
        0x01 => {
            let mut octets = [0u8; 4];
            stream
                .read_exact(&mut octets)
                .await
                .map_err(|e| e.to_string())?;
            IpAddr::V4(Ipv4Addr::from(octets))
        }
        0x03 => {
            let mut len = [0u8; 1];
            stream
                .read_exact(&mut len)
                .await
                .map_err(|e| e.to_string())?;
            let mut domain = vec![0u8; len[0] as usize];
            stream
                .read_exact(&mut domain)
                .await
                .map_err(|e| e.to_string())?;
            let host =
                String::from_utf8(domain).map_err(|_| "Invalid UTF-8 hostname".to_string())?;
            match stack.resolve_host(&host).await {
                Ok(ip) => ip,
                Err(err) => {
                    let _ = send_reply(&mut stream, 0x04).await; // Host unreachable
                    return Err(err);
                }
            }
        }
        0x04 => {
            let mut octets = [0u8; 16];
            stream
                .read_exact(&mut octets)
                .await
                .map_err(|e| e.to_string())?;
            IpAddr::V6(Ipv6Addr::from(octets))
        }
        _ => {
            let _ = send_reply(&mut stream, 0x08).await; // Address type not supported
            return Err("Unsupported SOCKS5 address type".into());
        }
    };

    let mut port_bytes = [0u8; 2];
    stream
        .read_exact(&mut port_bytes)
        .await
        .map_err(|e| e.to_string())?;
    let port = u16::from_be_bytes(port_bytes);

    let mut vpn_stream = match stack.connect_tcp(target_ip, port).await {
        Ok(s) => s,
        Err(err) => {
            let code = if err.starts_with("refused:") {
                0x05 // Connection refused (TCP RST)
            } else {
                0x04 // Host unreachable / timed out
            };
            let _ = send_reply(&mut stream, code).await;
            return Err(err);
        }
    };

    send_reply(&mut stream, 0x00).await?;

    let _ = tokio::io::copy_bidirectional(&mut stream, &mut vpn_stream).await;
    Ok(())
}

async fn send_reply(stream: &mut TcpStream, rep: u8) -> Result<(), String> {
    // VER=5, REP, RSV=0, ATYP=IPv4, BND.ADDR=0.0.0.0, BND.PORT=0
    let reply = [0x05, rep, 0x00, 0x01, 0, 0, 0, 0, 0, 0];
    stream.write_all(&reply).await.map_err(|e| e.to_string())
}
