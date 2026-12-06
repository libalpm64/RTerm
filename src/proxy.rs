use std::net::IpAddr;

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};
use zeroize::Zeroize;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum ProxyKind {
    Socks5,
    Http,
}

#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct ProxyEndpoint {
    pub(crate) kind: ProxyKind,
    pub(crate) host: String,
    pub(crate) port: u16,
    #[serde(default)]
    pub(crate) username: Option<String>,
    #[serde(default)]
    pub(crate) password: Option<String>,
}

impl Drop for ProxyEndpoint {
    fn drop(&mut self) {
        if let Some(password) = &mut self.password {
            password.zeroize();
        }
    }
}

pub(crate) async fn connect_stream(
    proxy: &ProxyEndpoint,
    target_host: &str,
    target_port: u16,
) -> Result<TcpStream, String> {
    let proxy_host = strip_brackets(&proxy.host);
    let mut stream = TcpStream::connect((proxy_host, proxy.port))
        .await
        .map_err(|error| {
            format!(
                "Proxy connection to {}:{} failed: {error}",
                proxy_host, proxy.port
            )
        })?;
    let _ = stream.set_nodelay(true);

    let target_host = strip_brackets(target_host);
    match proxy.kind {
        ProxyKind::Socks5 => {
            socks5_handshake(
                &mut stream,
                proxy.username.as_deref(),
                proxy.password.as_deref(),
                target_host,
                target_port,
            )
            .await?;
        }
        ProxyKind::Http => {
            http_connect_handshake(
                &mut stream,
                proxy.username.as_deref(),
                proxy.password.as_deref(),
                target_host,
                target_port,
            )
            .await?;
        }
    }
    Ok(stream)
}

fn strip_brackets(host: &str) -> &str {
    let host = host.trim();
    host.strip_prefix('[')
        .and_then(|value| value.strip_suffix(']'))
        .unwrap_or(host)
}

async fn socks5_handshake(
    stream: &mut TcpStream,
    username: Option<&str>,
    password: Option<&str>,
    target_host: &str,
    target_port: u16,
) -> Result<(), String> {
    let has_auth =
        username.is_some_and(|u| !u.is_empty()) || password.is_some_and(|p| !p.is_empty());

    // 1. Method negotiation
    if has_auth {
        stream
            .write_all(&[0x05, 0x02, 0x00, 0x02])
            .await
            .map_err(|e| format!("SOCKS5 greeting failed: {e}"))?;
    } else {
        stream
            .write_all(&[0x05, 0x01, 0x00])
            .await
            .map_err(|e| format!("SOCKS5 greeting failed: {e}"))?;
    }

    let mut method_reply = [0u8; 2];
    stream
        .read_exact(&mut method_reply)
        .await
        .map_err(|e| format!("SOCKS5 method reply failed: {e}"))?;
    if method_reply[0] != 0x05 {
        return Err(format!(
            "Unexpected SOCKS version {} from proxy",
            method_reply[0]
        ));
    }

    match method_reply[1] {
        0x00 => {}
        0x02 => {
            let user = username.unwrap_or_default().as_bytes();
            let pass = password.unwrap_or_default().as_bytes();
            if user.len() > 255 || pass.len() > 255 {
                return Err("SOCKS5 username or password exceeds 255 bytes".into());
            }
            let mut auth_msg = Vec::with_capacity(3 + user.len() + pass.len());
            auth_msg.push(0x01); // RFC 1929 version
            auth_msg.push(user.len() as u8);
            auth_msg.extend_from_slice(user);
            auth_msg.push(pass.len() as u8);
            auth_msg.extend_from_slice(pass);
            stream
                .write_all(&auth_msg)
                .await
                .map_err(|e| format!("SOCKS5 auth send failed: {e}"))?;
            auth_msg.zeroize();

            let mut auth_reply = [0u8; 2];
            stream
                .read_exact(&mut auth_reply)
                .await
                .map_err(|e| format!("SOCKS5 auth reply failed: {e}"))?;
            if auth_reply[1] != 0x00 {
                return Err("SOCKS5 proxy rejected username/password".into());
            }
        }
        0xFF => {
            return Err("SOCKS5 proxy rejected all offered authentication methods".into());
        }
        other => {
            return Err(format!(
                "SOCKS5 proxy selected unsupported auth method 0x{other:02x}"
            ));
        }
    }

    // 2. CONNECT request (ATYP=0x03 for hostnames so DNS resolves on proxy/VPN side)
    let mut req = Vec::with_capacity(6 + target_host.len());
    req.extend_from_slice(&[0x05, 0x01, 0x00]);
    match target_host.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) => {
            req.push(0x01);
            req.extend_from_slice(&v4.octets());
        }
        Ok(IpAddr::V6(v6)) => {
            req.push(0x04);
            req.extend_from_slice(&v6.octets());
        }
        Err(_) => {
            let host_bytes = target_host.as_bytes();
            if host_bytes.is_empty() || host_bytes.len() > 255 {
                return Err("Target hostname is empty or exceeds 255 bytes".into());
            }
            req.push(0x03);
            req.push(host_bytes.len() as u8);
            req.extend_from_slice(host_bytes);
        }
    }
    req.extend_from_slice(&target_port.to_be_bytes());
    stream
        .write_all(&req)
        .await
        .map_err(|e| format!("SOCKS5 CONNECT send failed: {e}"))?;

    // 3. Read CONNECT response
    let mut header = [0u8; 4];
    stream
        .read_exact(&mut header)
        .await
        .map_err(|e| format!("SOCKS5 CONNECT reply failed: {e}"))?;
    if header[0] != 0x05 {
        return Err("Invalid SOCKS5 CONNECT reply version".into());
    }
    if header[1] != 0x00 {
        return Err(format!(
            "SOCKS5 proxy error: {}",
            socks5_reply_reason(header[1])
        ));
    }
    match header[3] {
        0x01 => {
            let mut skip = [0u8; 6]; // 4 IPv4 + 2 port
            stream
                .read_exact(&mut skip)
                .await
                .map_err(|e| format!("SOCKS5 reply truncated: {e}"))?;
        }
        0x04 => {
            let mut skip = [0u8; 18]; // 16 IPv6 + 2 port
            stream
                .read_exact(&mut skip)
                .await
                .map_err(|e| format!("SOCKS5 reply truncated: {e}"))?;
        }
        0x03 => {
            let mut len = [0u8; 1];
            stream
                .read_exact(&mut len)
                .await
                .map_err(|e| format!("SOCKS5 reply truncated: {e}"))?;
            let mut skip = vec![0u8; len[0] as usize + 2];
            stream
                .read_exact(&mut skip)
                .await
                .map_err(|e| format!("SOCKS5 reply truncated: {e}"))?;
        }
        other => {
            return Err(format!(
                "SOCKS5 reply has unknown address type 0x{other:02x}"
            ));
        }
    }
    Ok(())
}

fn socks5_reply_reason(code: u8) -> &'static str {
    match code {
        0x01 => "general server failure",
        0x02 => "connection not allowed by ruleset",
        0x03 => "network unreachable",
        0x04 => "host unreachable",
        0x05 => "connection refused by destination",
        0x06 => "TTL expired",
        0x07 => "command not supported",
        0x08 => "address type not supported",
        _ => "unknown error",
    }
}

async fn http_connect_handshake(
    stream: &mut TcpStream,
    username: Option<&str>,
    password: Option<&str>,
    target_host: &str,
    target_port: u16,
) -> Result<(), String> {
    if target_host.contains('\r') || target_host.contains('\n') {
        return Err("Invalid target hostname".into());
    }
    let authority = if target_host.contains(':') {
        format!("[{target_host}]:{target_port}")
    } else {
        format!("{target_host}:{target_port}")
    };
    let mut request = format!(
        "CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\nProxy-Connection: Keep-Alive\r\n"
    );
    if username.is_some_and(|u| !u.is_empty()) || password.is_some_and(|p| !p.is_empty()) {
        let mut creds = format!(
            "{}:{}",
            username.unwrap_or_default(),
            password.unwrap_or_default()
        );
        let encoded = encode_base64(creds.as_bytes());
        creds.zeroize();
        request.push_str("Proxy-Authorization: Basic ");
        request.push_str(&encoded);
        request.push_str("\r\n");
    }
    request.push_str("\r\n");
    stream
        .write_all(request.as_bytes())
        .await
        .map_err(|e| format!("HTTP proxy CONNECT send failed: {e}"))?;
    request.zeroize();

    // Read response header byte-by-byte up to \r\n\r\n so we never over-read
    // bytes belonging to the tunneled SSH/Telnet stream.
    let mut response = Vec::with_capacity(256);
    let mut byte = [0u8; 1];
    while response.len() < 8192 {
        stream
            .read_exact(&mut byte)
            .await
            .map_err(|e| format!("HTTP proxy CONNECT reply failed: {e}"))?;
        response.push(byte[0]);
        if response.ends_with(b"\r\n\r\n") {
            break;
        }
    }
    if !response.ends_with(b"\r\n\r\n") {
        return Err("HTTP proxy response header exceeded 8 KiB".into());
    }
    let status_line = String::from_utf8_lossy(&response)
        .lines()
        .next()
        .unwrap_or_default()
        .to_owned();
    let code = status_line
        .split_ascii_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok());
    match code {
        Some(200..=299) => Ok(()),
        Some(407) => Err("HTTP proxy requires authentication (407)".into()),
        Some(other) => Err(format!("HTTP proxy rejected CONNECT ({other})")),
        None => Err(format!("Malformed HTTP proxy response: {status_line}")),
    }
}

fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[cfg(test)]
#[path = "../tests/unit/proxy.rs"]
mod tests;
