use std::{
    collections::{BTreeMap, VecDeque},
    io::{Read, Write},
    net::{IpAddr, Ipv4Addr},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use ring::{
    aead::{self, Aad, LessSafeKey, Nonce, UnboundKey},
    hmac,
};
use rustls::{
    ClientConfig, ClientConnection, RootCertStore,
    pki_types::{
        CertificateDer, PrivateKeyDer, PrivatePkcs1KeyDer, PrivatePkcs8KeyDer, PrivateSec1KeyDer,
        ServerName,
    },
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpStream, UdpSocket},
    sync::mpsc,
};
use zeroize::{Zeroize, Zeroizing};

use crate::{
    crypto_util,
    netstack::{NetStackConfig, spawn_netstack},
    protocol::{OpenVpnConfig, ParsedCidr, StatusEvent, emit_status, parse_cidr},
    wireguard::StartedTunnel,
};

const P_CONTROL_V1: u8 = 4;
const P_ACK_V1: u8 = 5;
const P_DATA_V1: u8 = 6;
const P_CONTROL_HARD_RESET_CLIENT_V2: u8 = 7;
const P_CONTROL_HARD_RESET_SERVER_V2: u8 = 8;
const P_DATA_V2: u8 = 9;

/// OpenVPN standard 16-byte keepalive ping payload.
const OPENVPN_PING: [u8; 16] = [
    0x2a, 0x18, 0x7b, 0xf3, 0x64, 0x1e, 0xb4, 0xcb, 0x07, 0xed, 0x2d, 0x0a, 0x98, 0x1f, 0xc7, 0x48,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Proto {
    Udp,
    Tcp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthDigest {
    Sha1,
    Sha256,
    Sha512,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataCipher {
    Aes256Gcm,
    Aes128Gcm,
    ChaCha20Poly1305,
}

impl DataCipher {
    fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_uppercase().as_str() {
            "AES-256-GCM" => Some(Self::Aes256Gcm),
            "AES-128-GCM" => Some(Self::Aes128Gcm),
            "CHACHA20-POLY1305" => Some(Self::ChaCha20Poly1305),
            _ => None,
        }
    }

    fn algorithm(self) -> &'static aead::Algorithm {
        match self {
            Self::Aes256Gcm => &aead::AES_256_GCM,
            Self::Aes128Gcm => &aead::AES_128_GCM,
            Self::ChaCha20Poly1305 => &aead::CHACHA20_POLY1305,
        }
    }
}

#[derive(Clone)]
pub struct ParsedOvpn {
    pub remote_host: String,
    pub remote_port: u16,
    pub proto: Proto,
    pub ca_pem: String,
    pub cert_pem: Option<String>,
    pub key_pem: Option<Zeroizing<String>>,
    pub tls_auth_key: Option<Zeroizing<[u8; 256]>>,
    pub tls_crypt_key: Option<Zeroizing<[u8; 256]>>,
    pub key_direction: Option<u8>,
    pub auth_digest: AuthDigest,
    pub cipher: DataCipher,
    pub mtu: usize,
}

pub fn parse_ovpn(raw: &str) -> Result<ParsedOvpn, String> {
    let mut remote_host = String::new();
    let mut remote_port: u16 = 1194;
    let mut proto = Proto::Udp;
    let mut auth_digest = AuthDigest::Sha256;
    let mut cipher = DataCipher::Aes256Gcm;
    let mut key_direction: Option<u8> = None;
    let mut mtu: usize = 1200;

    let mut ca_pem = String::new();
    let mut cert_pem: Option<String> = None;
    let mut key_pem: Option<Zeroizing<String>> = None;
    let mut tls_auth_pem: Option<Zeroizing<String>> = None;
    let mut tls_crypt_pem: Option<Zeroizing<String>> = None;

    let mut active_block: Option<(&'static str, String)> = None;

    for raw_line in raw.lines() {
        let line = raw_line.trim();
        if let Some((tag, ref mut buf)) = active_block {
            if line.eq_ignore_ascii_case(&format!("</{tag}>")) {
                let content = std::mem::take(buf);
                match tag {
                    "ca" => ca_pem = content,
                    "cert" => cert_pem = Some(content),
                    "key" => key_pem = Some(Zeroizing::new(content)),
                    "tls-auth" => tls_auth_pem = Some(Zeroizing::new(content)),
                    "tls-crypt" => tls_crypt_pem = Some(Zeroizing::new(content)),
                    _ => {}
                }
                active_block = None;
            } else {
                buf.push_str(raw_line);
                buf.push('\n');
            }
            continue;
        }

        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.eq_ignore_ascii_case("<ca>") {
            active_block = Some(("ca", String::new()));
            continue;
        }
        if line.eq_ignore_ascii_case("<cert>") {
            active_block = Some(("cert", String::new()));
            continue;
        }
        if line.eq_ignore_ascii_case("<key>") {
            active_block = Some(("key", String::new()));
            continue;
        }
        if line.eq_ignore_ascii_case("<tls-auth>") {
            active_block = Some(("tls-auth", String::new()));
            continue;
        }
        if line.eq_ignore_ascii_case("<tls-crypt>") {
            active_block = Some(("tls-crypt", String::new()));
            continue;
        }

        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.is_empty() {
            continue;
        }
        match parts[0].to_ascii_lowercase().as_str() {
            "remote" => {
                if remote_host.is_empty() && parts.len() >= 2 {
                    remote_host = parts[1].to_owned();
                    if let Some(p) = parts.get(2).and_then(|s| s.parse::<u16>().ok()) {
                        remote_port = p;
                    }
                    if let Some(pr) = parts.get(3) {
                        if pr.to_ascii_lowercase().starts_with("tcp") {
                            proto = Proto::Tcp;
                        } else if pr.to_ascii_lowercase().starts_with("udp") {
                            proto = Proto::Udp;
                        }
                    }
                }
            }
            "port" => {
                if let Some(p) = parts.get(1).and_then(|s| s.parse::<u16>().ok()) {
                    remote_port = p;
                }
            }
            "proto" => {
                if let Some(pr) = parts.get(1) {
                    if pr.to_ascii_lowercase().starts_with("tcp") {
                        proto = Proto::Tcp;
                    } else {
                        proto = Proto::Udp;
                    }
                }
            }
            "auth" => {
                if let Some(a) = parts.get(1) {
                    match a.to_ascii_uppercase().as_str() {
                        "SHA1" => auth_digest = AuthDigest::Sha1,
                        "SHA256" => auth_digest = AuthDigest::Sha256,
                        "SHA512" => auth_digest = AuthDigest::Sha512,
                        _ => {}
                    }
                }
            }
            "cipher" => {
                if let Some(c) = parts.get(1).and_then(|s| DataCipher::parse(s)) {
                    cipher = c;
                }
            }
            "data-ciphers" => {
                if let Some(list) = parts.get(1) {
                    for item in list.split(':') {
                        if let Some(c) = DataCipher::parse(item) {
                            cipher = c;
                            break;
                        }
                    }
                }
            }
            "key-direction" => {
                if let Some(d) = parts.get(1).and_then(|s| s.parse::<u8>().ok())
                    && d <= 1
                {
                    key_direction = Some(d);
                }
            }
            "tun-mtu" => {
                if let Some(m) = parts.get(1).and_then(|s| s.parse::<usize>().ok()) {
                    mtu = m.clamp(576, 1500);
                }
            }
            _ => {}
        }
    }

    if remote_host.is_empty() {
        return Err("OpenVPN config is missing a 'remote <host> [port]' directive".into());
    }
    if ca_pem.trim().is_empty() {
        return Err("OpenVPN config must include an inline <ca>...</ca> certificate block".into());
    }

    let tls_auth_key = match tls_auth_pem {
        Some(pem) => Some(Zeroizing::new(parse_static_key_v1(&pem)?)),
        None => None,
    };
    let tls_crypt_key = match tls_crypt_pem {
        Some(pem) => Some(Zeroizing::new(parse_static_key_v1(&pem)?)),
        None => None,
    };

    Ok(ParsedOvpn {
        remote_host,
        remote_port,
        proto,
        ca_pem,
        cert_pem,
        key_pem,
        tls_auth_key,
        tls_crypt_key,
        key_direction,
        auth_digest,
        cipher,
        mtu,
    })
}

fn parse_static_key_v1(pem: &str) -> Result<[u8; 256], String> {
    let mut hex_str = String::new();
    for line in pem.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with("-----") {
            continue;
        }
        hex_str.push_str(trimmed);
    }
    if hex_str.len() != 512 {
        return Err(format!(
            "OpenVPN static key must be 256 bytes (512 hex chars), got {} chars",
            hex_str.len()
        ));
    }
    let mut out = [0u8; 256];
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = u8::from_str_radix(&hex_str[i * 2..i * 2 + 2], 16)
            .map_err(|_| "Invalid hex byte in OpenVPN static key".to_string())?;
    }
    Ok(out)
}

enum ControlProtection {
    None,
    TlsAuth {
        tx_hmac: [u8; 64],
        rx_hmac: [u8; 64],
        digest: AuthDigest,
        next_pid: u32,
        session_time: u32,
    },
    TlsCrypt {
        tx_cipher: [u8; 32],
        tx_hmac: [u8; 32],
        rx_cipher: [u8; 32],
        rx_hmac: [u8; 32],
        next_pid: u32,
        session_time: u32,
    },
}

impl ControlProtection {
    fn from_ovpn(cfg: &ParsedOvpn) -> Self {
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as u32;
        if let Some(key) = &cfg.tls_crypt_key {
            let mut tx_cipher = [0u8; 32];
            let mut tx_hmac = [0u8; 32];
            let mut rx_cipher = [0u8; 32];
            let mut rx_hmac = [0u8; 32];
            // OpenVPN tls-crypt: client TX = key[1], client RX = key[0]
            tx_cipher.copy_from_slice(&key[128..160]);
            tx_hmac.copy_from_slice(&key[192..224]);
            rx_cipher.copy_from_slice(&key[0..32]);
            rx_hmac.copy_from_slice(&key[64..96]);
            return Self::TlsCrypt {
                tx_cipher,
                tx_hmac,
                rx_cipher,
                rx_hmac,
                next_pid: 1,
                session_time: now_secs,
            };
        }
        if let Some(key) = &cfg.tls_auth_key {
            let mut tx_hmac = [0u8; 64];
            let mut rx_hmac = [0u8; 64];
            match cfg.key_direction {
                Some(1) => {
                    tx_hmac.copy_from_slice(&key[192..256]);
                    rx_hmac.copy_from_slice(&key[64..128]);
                }
                Some(0) => {
                    tx_hmac.copy_from_slice(&key[64..128]);
                    rx_hmac.copy_from_slice(&key[192..256]);
                }
                _ => {
                    tx_hmac.copy_from_slice(&key[64..128]);
                    rx_hmac.copy_from_slice(&key[64..128]);
                }
            }
            return Self::TlsAuth {
                tx_hmac,
                rx_hmac,
                digest: cfg.auth_digest,
                next_pid: 1,
                session_time: now_secs,
            };
        }
        Self::None
    }

    fn wrap(&mut self, opcode_keyid: u8, session_id: &[u8; 8], body: &[u8]) -> Vec<u8> {
        match self {
            Self::None => {
                let mut pkt = Vec::with_capacity(9 + body.len());
                pkt.push(opcode_keyid);
                pkt.extend_from_slice(session_id);
                pkt.extend_from_slice(body);
                pkt
            }
            Self::TlsAuth {
                tx_hmac,
                digest,
                next_pid,
                session_time,
                ..
            } => {
                let pid = *next_pid;
                *next_pid = next_pid.wrapping_add(1);
                let mut pid_time = [0u8; 8];
                pid_time[..4].copy_from_slice(&pid.to_be_bytes());
                pid_time[4..8].copy_from_slice(&session_time.to_be_bytes());

                let tag = compute_hmac(
                    *digest,
                    tx_hmac,
                    &[&pid_time, &[opcode_keyid], session_id, body],
                );
                let mut pkt = Vec::with_capacity(9 + tag.len() + 8 + body.len());
                pkt.push(opcode_keyid);
                pkt.extend_from_slice(session_id);
                pkt.extend_from_slice(&tag);
                pkt.extend_from_slice(&pid_time);
                pkt.extend_from_slice(body);
                pkt
            }
            Self::TlsCrypt {
                tx_cipher,
                tx_hmac,
                next_pid,
                session_time,
                ..
            } => {
                let pid = *next_pid;
                *next_pid = next_pid.wrapping_add(1);
                let mut pid_time = [0u8; 8];
                pid_time[..4].copy_from_slice(&pid.to_be_bytes());
                pid_time[4..8].copy_from_slice(&session_time.to_be_bytes());

                let key = hmac::Key::new(hmac::HMAC_SHA256, tx_hmac);
                let mut ctx = hmac::Context::with_key(&key);
                ctx.update(&[opcode_keyid]);
                ctx.update(session_id);
                ctx.update(&pid_time);
                ctx.update(body);
                let tag = ctx.sign();
                let iv: [u8; 16] = tag.as_ref()[..16].try_into().unwrap();

                let mut ciphertext = body.to_vec();
                crypto_util::aes256_ctr_apply(tx_cipher, &iv, &mut ciphertext);

                let mut pkt = Vec::with_capacity(9 + 8 + 32 + ciphertext.len());
                pkt.push(opcode_keyid);
                pkt.extend_from_slice(session_id);
                pkt.extend_from_slice(&pid_time);
                pkt.extend_from_slice(tag.as_ref());
                pkt.extend_from_slice(&ciphertext);
                pkt
            }
        }
    }

    fn unwrap(&self, pkt: &[u8]) -> Result<(u8, [u8; 8], Vec<u8>), String> {
        if pkt.len() < 9 {
            return Err("OpenVPN control packet too short".into());
        }
        let opcode_keyid = pkt[0];
        let mut sid = [0u8; 8];
        sid.copy_from_slice(&pkt[1..9]);
        let rest = &pkt[9..];
        match self {
            Self::None => Ok((opcode_keyid, sid, rest.to_vec())),
            Self::TlsAuth {
                rx_hmac, digest, ..
            } => {
                let hlen = digest_len(*digest);
                if rest.len() < hlen + 8 {
                    return Err("tls-auth packet too short".into());
                }
                let tag = &rest[..hlen];
                let pid_time = &rest[hlen..hlen + 8];
                let body = &rest[hlen + 8..];
                let expected =
                    compute_hmac(*digest, rx_hmac, &[pid_time, &[opcode_keyid], &sid, body]);
                if !ct_eq(tag, &expected) {
                    return Err("tls-auth HMAC verification failed".into());
                }
                Ok((opcode_keyid, sid, body.to_vec()))
            }
            Self::TlsCrypt {
                rx_cipher, rx_hmac, ..
            } => {
                if rest.len() < 8 + 32 {
                    return Err("tls-crypt packet too short".into());
                }
                let pid_time = &rest[..8];
                let tag = &rest[8..40];
                let iv: [u8; 16] = tag[..16].try_into().unwrap();
                let mut body = rest[40..].to_vec();
                crypto_util::aes256_ctr_apply(rx_cipher, &iv, &mut body);

                let key = hmac::Key::new(hmac::HMAC_SHA256, rx_hmac);
                let mut ctx = hmac::Context::with_key(&key);
                ctx.update(&[opcode_keyid]);
                ctx.update(&sid);
                ctx.update(pid_time);
                ctx.update(&body);
                let expected = ctx.sign();
                if !ct_eq(tag, expected.as_ref()) {
                    return Err("tls-crypt HMAC verification failed".into());
                }
                Ok((opcode_keyid, sid, body))
            }
        }
    }
}

fn digest_len(digest: AuthDigest) -> usize {
    match digest {
        AuthDigest::Sha1 => 20,
        AuthDigest::Sha256 => 32,
        AuthDigest::Sha512 => 64,
    }
}

fn compute_hmac(digest: AuthDigest, key: &[u8; 64], chunks: &[&[u8]]) -> Vec<u8> {
    let (alg, key_slice) = match digest {
        AuthDigest::Sha1 => (hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, &key[..20]),
        AuthDigest::Sha256 => (hmac::HMAC_SHA256, &key[..32]),
        AuthDigest::Sha512 => (hmac::HMAC_SHA512, &key[..64]),
    };
    let hmac_key = hmac::Key::new(alg, key_slice);
    let mut ctx = hmac::Context::with_key(&hmac_key);
    for c in chunks {
        ctx.update(c);
    }
    ctx.sign().as_ref().to_vec()
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

enum Transport {
    Udp(UdpSocket),
    Tcp(TcpStream),
}

impl Transport {
    async fn send_packet(&mut self, pkt: &[u8]) -> Result<(), String> {
        match self {
            Self::Udp(sock) => {
                sock.send(pkt)
                    .await
                    .map_err(|e| format!("OpenVPN UDP send failed: {e}"))?;
                Ok(())
            }
            Self::Tcp(stream) => {
                let len = u16::try_from(pkt.len())
                    .map_err(|_| "OpenVPN TCP packet exceeds 65535 bytes".to_string())?;
                stream
                    .write_all(&len.to_be_bytes())
                    .await
                    .map_err(|e| format!("OpenVPN TCP write failed: {e}"))?;
                stream
                    .write_all(pkt)
                    .await
                    .map_err(|e| format!("OpenVPN TCP write failed: {e}"))?;
                Ok(())
            }
        }
    }

    async fn recv_packet(&mut self, buf: &mut Vec<u8>) -> Result<usize, String> {
        match self {
            Self::Udp(sock) => {
                buf.resize(65536, 0);
                sock.recv(buf)
                    .await
                    .map_err(|e| format!("OpenVPN UDP recv failed: {e}"))
            }
            Self::Tcp(stream) => {
                let mut len_bytes = [0u8; 2];
                stream
                    .read_exact(&mut len_bytes)
                    .await
                    .map_err(|e| format!("OpenVPN TCP read failed: {e}"))?;
                let len = u16::from_be_bytes(len_bytes) as usize;
                buf.resize(len, 0);
                stream
                    .read_exact(buf)
                    .await
                    .map_err(|e| format!("OpenVPN TCP read failed: {e}"))?;
                Ok(len)
            }
        }
    }
}

/// AEAD Data Channel Codec powered by `ring::aead` (AES-256-GCM, AES-128-GCM, ChaCha20-Poly1305)
struct DataChannel {
    peer_id: Option<u32>,
    tx_key: LessSafeKey,
    tx_iv: Zeroizing<[u8; 8]>,
    rx_key: LessSafeKey,
    rx_iv: Zeroizing<[u8; 8]>,
    tx_pid: u32,
}

impl DataChannel {
    fn new(cipher: DataCipher, peer_id: Option<u32>, key2: &[u8; 256]) -> Self {
        let alg = cipher.algorithm();
        let kl = alg.key_len();
        let tx_key = LessSafeKey::new(UnboundKey::new(alg, &key2[..kl]).unwrap());
        let rx_key = LessSafeKey::new(UnboundKey::new(alg, &key2[128..128 + kl]).unwrap());
        let mut tx_iv = Zeroizing::new([0u8; 8]);
        let mut rx_iv = Zeroizing::new([0u8; 8]);
        tx_iv.copy_from_slice(&key2[64..72]);
        rx_iv.copy_from_slice(&key2[192..200]);
        Self {
            peer_id,
            tx_key,
            tx_iv,
            rx_key,
            rx_iv,
            tx_pid: 1,
        }
    }

    fn encrypt(&mut self, plaintext: &[u8]) -> Result<Vec<u8>, String> {
        let pid = self.tx_pid;
        self.tx_pid = self.tx_pid.wrapping_add(1);
        let pid_be = pid.to_be_bytes();
        let mut nonce_bytes = [0u8; 12];
        nonce_bytes[..4].copy_from_slice(&pid_be);
        nonce_bytes[4..12].copy_from_slice(&self.tx_iv[..]);

        let (header, aad_slice_start): (Vec<u8>, usize) = if let Some(peer_id) = self.peer_id {
            let mut h = Vec::with_capacity(8);
            h.push(P_DATA_V2 << 3);
            h.push(((peer_id >> 16) & 0xFF) as u8);
            h.push(((peer_id >> 8) & 0xFF) as u8);
            h.push((peer_id & 0xFF) as u8);
            h.extend_from_slice(&pid_be);
            (h, 0)
        } else {
            let mut h = Vec::with_capacity(5);
            h.push(P_DATA_V1 << 3);
            h.extend_from_slice(&pid_be);
            (h, 1)
        };
        let aad = Aad::from(&header[aad_slice_start..]);
        let mut buf = plaintext.to_vec();
        let tag = self
            .tx_key
            .seal_in_place_separate_tag(Nonce::assume_unique_for_key(nonce_bytes), aad, &mut buf)
            .map_err(|_| "AEAD encryption failed".to_string())?;

        // OpenVPN wire layout places the 16-byte AEAD tag BEFORE the ciphertext.
        let mut out = Vec::with_capacity(header.len() + tag.as_ref().len() + buf.len());
        out.extend_from_slice(&header);
        out.extend_from_slice(tag.as_ref());
        out.extend_from_slice(&buf);
        Ok(out)
    }

    fn decrypt(&self, pkt: &[u8]) -> Result<Vec<u8>, String> {
        if pkt.is_empty() {
            return Err("Empty data packet".into());
        }
        let opcode = pkt[0] >> 3;
        let (aad_bytes, pid_be, tag_slice, ct_slice) = match opcode {
            P_DATA_V2 => {
                if pkt.len() < 8 + 16 {
                    return Err("P_DATA_V2 packet too short".into());
                }
                (&pkt[..8], &pkt[4..8], &pkt[8..24], &pkt[24..])
            }
            P_DATA_V1 => {
                if pkt.len() < 5 + 16 {
                    return Err("P_DATA_V1 packet too short".into());
                }
                (&pkt[1..5], &pkt[1..5], &pkt[5..21], &pkt[21..])
            }
            _ => return Err("Not a data packet".into()),
        };

        let mut nonce_bytes = [0u8; 12];
        nonce_bytes[..4].copy_from_slice(pid_be);
        nonce_bytes[4..12].copy_from_slice(&self.rx_iv[..]);

        // ring::aead::open_in_place expects ciphertext || tag
        let mut buf = Vec::with_capacity(ct_slice.len() + 16);
        buf.extend_from_slice(ct_slice);
        buf.extend_from_slice(tag_slice);
        let plain_len = self
            .rx_key
            .open_in_place(
                Nonce::assume_unique_for_key(nonce_bytes),
                Aad::from(aad_bytes),
                &mut buf,
            )
            .map_err(|_| "AEAD authentication failed".to_string())?
            .len();
        buf.truncate(plain_len);
        Ok(buf)
    }
}

/// OpenVPN TLS 1.0 PRF (`P_MD5 XOR P_SHA1`).
fn openvpn_prf(
    secret: &[u8],
    label: &[u8],
    seed1: &[u8],
    seed2: &[u8],
    sid1: Option<&[u8]>,
    sid2: Option<&[u8]>,
    out_len: usize,
) -> Vec<u8> {
    let half = secret.len().div_ceil(2);
    let s1 = &secret[..half];
    let s2 = &secret[secret.len() - half..];

    let mut seed = Vec::with_capacity(label.len() + seed1.len() + seed2.len() + 16);
    seed.extend_from_slice(label);
    seed.extend_from_slice(seed1);
    seed.extend_from_slice(seed2);
    if let Some(id) = sid1 {
        seed.extend_from_slice(id);
    }
    if let Some(id) = sid2 {
        seed.extend_from_slice(id);
    }

    let mut p_md5 = Vec::with_capacity(out_len + 16);
    let mut a_md5 = crypto_util::hmac_md5(s1, &seed);
    while p_md5.len() < out_len {
        let mut input = Vec::with_capacity(a_md5.len() + seed.len());
        input.extend_from_slice(&a_md5);
        input.extend_from_slice(&seed);
        p_md5.extend_from_slice(&crypto_util::hmac_md5(s1, &input));
        a_md5 = crypto_util::hmac_md5(s1, &a_md5);
    }

    let mut p_sha1 = Vec::with_capacity(out_len + 20);
    let mut a_sha1 = hmac_sha1(s2, &seed);
    while p_sha1.len() < out_len {
        let mut input = Vec::with_capacity(a_sha1.len() + seed.len());
        input.extend_from_slice(&a_sha1);
        input.extend_from_slice(&seed);
        p_sha1.extend_from_slice(&hmac_sha1(s2, &input));
        a_sha1 = hmac_sha1(s2, &a_sha1);
    }

    let mut out = vec![0u8; out_len];
    for i in 0..out_len {
        out[i] = p_md5[i] ^ p_sha1[i];
    }
    out
}

fn hmac_sha1(key: &[u8], data: &[u8]) -> [u8; 20] {
    let k = hmac::Key::new(hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, key);
    hmac::sign(&k, data).as_ref().try_into().unwrap()
}

fn build_rustls_client(cfg: &ParsedOvpn) -> Result<ClientConnection, String> {
    let mut roots = RootCertStore::empty();
    let ca_blocks =
        crypto_util::decode_pem_blocks(&cfg.ca_pem, &["CERTIFICATE", "X509 CERTIFICATE"])
            .map_err(|e| format!("Failed to parse OpenVPN <ca> PEM: {e}"))?;
    if ca_blocks.is_empty() {
        return Err("No valid X.509 certificates found in OpenVPN <ca>".into());
    }
    for (_, der) in ca_blocks {
        roots
            .add(CertificateDer::from(der))
            .map_err(|e| format!("Failed to add OpenVPN CA cert: {e}"))?;
    }

    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("TLS protocol config error: {e}"))?
        .with_root_certificates(roots);

    let tls_config = if let (Some(cert_pem), Some(key_pem)) = (&cfg.cert_pem, &cfg.key_pem) {
        let client_certs: Vec<CertificateDer<'static>> =
            crypto_util::decode_pem_blocks(cert_pem, &["CERTIFICATE", "X509 CERTIFICATE"])
                .map_err(|e| format!("Failed to parse OpenVPN <cert> PEM: {e}"))?
                .into_iter()
                .map(|(_, der)| CertificateDer::from(der))
                .collect();
        let key_blocks = crypto_util::decode_pem_blocks(
            key_pem,
            &["PRIVATE KEY", "RSA PRIVATE KEY", "EC PRIVATE KEY"],
        )
        .map_err(|e| format!("Failed to parse OpenVPN <key> PEM: {e}"))?;
        let (label, der) = key_blocks
            .into_iter()
            .next()
            .ok_or_else(|| "No unencrypted private key found in OpenVPN <key>".to_string())?;
        let client_key = match label.as_str() {
            "RSA PRIVATE KEY" => PrivateKeyDer::Pkcs1(PrivatePkcs1KeyDer::from(der)),
            "EC PRIVATE KEY" => PrivateKeyDer::Sec1(PrivateSec1KeyDer::from(der)),
            _ => PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(der)),
        };
        builder
            .with_client_auth_cert(client_certs, client_key)
            .map_err(|e| format!("Invalid OpenVPN client cert/key: {e}"))?
    } else {
        builder.with_no_client_auth()
    };

    let server_name = ServerName::try_from(cfg.remote_host.clone())
        .unwrap_or_else(|_| ServerName::try_from("server".to_string()).unwrap());
    ClientConnection::new(Arc::new(tls_config), server_name)
        .map_err(|e| format!("Failed to initialize OpenVPN TLS state: {e}"))
}

struct ReliableControl {
    local_sid: [u8; 8],
    remote_sid: Option<[u8; 8]>,
    next_send_id: u32,
    next_recv_id: u32,
    pending_acks: VecDeque<u32>,
    unacked: BTreeMap<u32, (u8, Vec<u8>)>,
    reorder_rx: BTreeMap<u32, Vec<u8>>,
    protection: ControlProtection,
}

impl ReliableControl {
    fn new(protection: ControlProtection) -> Self {
        let mut local_sid = [0u8; 8];
        crypto_util::fill_random(&mut local_sid);
        Self {
            local_sid,
            remote_sid: None,
            next_send_id: 0,
            next_recv_id: 0,
            pending_acks: VecDeque::new(),
            unacked: BTreeMap::new(),
            reorder_rx: BTreeMap::new(),
            protection,
        }
    }

    fn build_control(&mut self, opcode: u8, payload: &[u8]) -> Vec<u8> {
        let msg_id = self.next_send_id;
        self.next_send_id = self.next_send_id.wrapping_add(1);
        self.unacked.insert(msg_id, (opcode, payload.to_vec()));
        self.encode_control_with_id(opcode, msg_id, payload)
    }

    fn encode_control_with_id(&mut self, opcode: u8, msg_id: u32, payload: &[u8]) -> Vec<u8> {
        let mut body = Vec::with_capacity(64 + payload.len());
        let ack_count = self.pending_acks.len().min(4);
        body.push(ack_count as u8);
        for _ in 0..ack_count {
            if let Some(id) = self.pending_acks.pop_front() {
                body.extend_from_slice(&id.to_be_bytes());
            }
        }
        if ack_count > 0
            && let Some(rsid) = self.remote_sid
        {
            body.extend_from_slice(&rsid);
        }
        body.extend_from_slice(&msg_id.to_be_bytes());
        body.extend_from_slice(payload);
        self.protection.wrap(opcode << 3, &self.local_sid, &body)
    }

    fn build_ack_only(&mut self) -> Option<Vec<u8>> {
        if self.pending_acks.is_empty() {
            return None;
        }
        let rsid = self.remote_sid?;
        let mut body = Vec::with_capacity(32);
        let ack_count = self.pending_acks.len().min(4);
        body.push(ack_count as u8);
        for _ in 0..ack_count {
            if let Some(id) = self.pending_acks.pop_front() {
                body.extend_from_slice(&id.to_be_bytes());
            }
        }
        body.extend_from_slice(&rsid);
        Some(self.protection.wrap(P_ACK_V1 << 3, &self.local_sid, &body))
    }

    fn receive_control(&mut self, raw: &[u8]) -> Result<(u8, Vec<Vec<u8>>), String> {
        let (opcode_keyid, rsid, body) = self.protection.unwrap(raw)?;
        let opcode = opcode_keyid >> 3;
        if self.remote_sid.is_none() {
            self.remote_sid = Some(rsid);
        }
        if body.is_empty() {
            return Err("Truncated OpenVPN control body".into());
        }
        let ack_len = body[0] as usize;
        let mut pos = 1;
        if pos + ack_len * 4 > body.len() {
            return Err("Invalid ACK array in OpenVPN control packet".into());
        }
        for _ in 0..ack_len {
            let ack_id =
                u32::from_be_bytes([body[pos], body[pos + 1], body[pos + 2], body[pos + 3]]);
            self.unacked.remove(&ack_id);
            pos += 4;
        }
        if ack_len > 0 {
            if pos + 8 > body.len() {
                return Err("Missing remote session ID in OpenVPN ACK".into());
            }
            pos += 8;
        }

        if opcode == P_ACK_V1 {
            return Ok((opcode, Vec::new()));
        }

        if pos + 4 > body.len() {
            return Err("Missing message packet ID in OpenVPN control packet".into());
        }
        let msg_id = u32::from_be_bytes([body[pos], body[pos + 1], body[pos + 2], body[pos + 3]]);
        pos += 4;
        let payload = body[pos..].to_vec();

        self.pending_acks.push_back(msg_id);
        if msg_id >= self.next_recv_id {
            self.reorder_rx.entry(msg_id).or_insert(payload);
        }

        let mut ready = Vec::new();
        while let Some(chunk) = self.reorder_rx.remove(&self.next_recv_id) {
            ready.push(chunk);
            self.next_recv_id = self.next_recv_id.wrapping_add(1);
        }
        Ok((opcode, ready))
    }
}

fn encode_ovpn_str(buf: &mut Vec<u8>, s: &str) {
    if s.is_empty() {
        buf.extend_from_slice(&0u16.to_be_bytes());
    } else {
        let len = (s.len() + 1) as u16;
        buf.extend_from_slice(&len.to_be_bytes());
        buf.extend_from_slice(s.as_bytes());
        buf.push(0);
    }
}

fn decode_ovpn_str(data: &[u8], pos: &mut usize) -> Result<String, String> {
    if *pos + 2 > data.len() {
        return Err("Truncated OpenVPN string length".into());
    }
    let len = u16::from_be_bytes([data[*pos], data[*pos + 1]]) as usize;
    *pos += 2;
    if len == 0 {
        return Ok(String::new());
    }
    if *pos + len > data.len() {
        return Err("Truncated OpenVPN string payload".into());
    }
    let slice = &data[*pos..*pos + len];
    *pos += len;
    let trimmed = slice.strip_suffix(&[0]).unwrap_or(slice);
    Ok(String::from_utf8_lossy(trimmed).into_owned())
}

#[derive(Debug, Default)]
struct PushReply {
    cidrs: Vec<ParsedCidr>,
    dns: Vec<IpAddr>,
    cipher: Option<DataCipher>,
    peer_id: Option<u32>,
    mtu: Option<usize>,
    use_ekm: bool,
}

fn netmask_to_prefix(mask: Ipv4Addr) -> u8 {
    u32::from(mask).leading_ones() as u8
}

fn parse_push_reply(reply: &str) -> PushReply {
    let mut out = PushReply::default();
    let trimmed = reply.trim_end_matches('\0').trim();
    let rest = trimmed.strip_prefix("PUSH_REPLY").unwrap_or(trimmed);
    for token in rest.split(',') {
        let parts: Vec<&str> = token.split_whitespace().collect();
        if parts.is_empty() {
            continue;
        }
        match parts[0] {
            "ifconfig" if parts.len() >= 3 => {
                if let Ok(ip) = parts[1].parse::<Ipv4Addr>() {
                    let prefix = parts[2]
                        .parse::<Ipv4Addr>()
                        .map(|second| {
                            let bits = u32::from(second);
                            if bits != 0
                                && (!bits).wrapping_add(1).is_power_of_two()
                                && bits >= 0x8000_0000
                            {
                                netmask_to_prefix(second)
                            } else {
                                32
                            }
                        })
                        .unwrap_or(32);
                    out.cidrs.push(ParsedCidr {
                        addr: IpAddr::V4(ip),
                        prefix_len: prefix,
                    });
                }
            }
            "ifconfig-ipv6" if parts.len() >= 2 => {
                if let Ok(cidr) = parse_cidr(parts[1]) {
                    out.cidrs.push(cidr);
                }
            }
            "cipher" if parts.len() >= 2 => {
                if let Some(c) = DataCipher::parse(parts[1]) {
                    out.cipher = Some(c);
                }
            }
            "peer-id" if parts.len() >= 2 => {
                if let Ok(id) = parts[1].parse::<u32>() {
                    out.peer_id = Some(id);
                }
            }
            "dhcp-option" if parts.len() >= 3 && parts[1].eq_ignore_ascii_case("DNS") => {
                if let Ok(ip) = parts[2].parse::<IpAddr>() {
                    out.dns.push(ip);
                }
            }
            "tun-mtu" if parts.len() >= 2 => {
                if let Ok(m) = parts[1].parse::<usize>() {
                    out.mtu = Some(m.clamp(576, 1500));
                }
            }
            "key-derivation" if parts.len() >= 2 && parts[1].eq_ignore_ascii_case("tls-ekm") => {
                out.use_ekm = true;
            }
            _ => {}
        }
    }
    out
}

pub async fn start_openvpn(cfg: OpenVpnConfig) -> Result<StartedTunnel, String> {
    let ovpn = parse_ovpn(&cfg.raw_config)?;
    let target = format!("{}:{}", ovpn.remote_host, ovpn.remote_port);

    emit_status(&StatusEvent::Connecting {
        detail: format!(
            "Connecting to OpenVPN server {target} ({})",
            if ovpn.proto == Proto::Tcp {
                "TCP"
            } else {
                "UDP"
            }
        ),
    });

    let remote_addr = tokio::net::lookup_host(&target)
        .await
        .map_err(|e| format!("Failed to resolve OpenVPN remote '{target}': {e}"))?
        .next()
        .ok_or_else(|| format!("OpenVPN remote '{target}' resolved to no addresses"))?;

    let mut transport = match ovpn.proto {
        Proto::Udp => {
            let bind = if remote_addr.is_ipv6() {
                "[::]:0"
            } else {
                "0.0.0.0:0"
            };
            let sock = UdpSocket::bind(bind)
                .await
                .map_err(|e| format!("Failed to bind UDP socket: {e}"))?;
            let sock_ref = socket2::SockRef::from(&sock);
            let _ = sock_ref.set_recv_buffer_size(1024 * 1024);
            let _ = sock_ref.set_send_buffer_size(1024 * 1024);
            sock.connect(remote_addr)
                .await
                .map_err(|e| format!("Failed to connect UDP socket: {e}"))?;
            Transport::Udp(sock)
        }
        Proto::Tcp => {
            let stream =
                tokio::time::timeout(Duration::from_secs(12), TcpStream::connect(remote_addr))
                    .await
                    .map_err(|_| {
                        format!("Timed out connecting to OpenVPN TCP server {remote_addr}")
                    })?
                    .map_err(|e| format!("Failed to connect to OpenVPN TCP server: {e}"))?;
            let _ = stream.set_nodelay(true);
            Transport::Tcp(stream)
        }
    };

    let protection = ControlProtection::from_ovpn(&ovpn);
    let mut ctrl = ReliableControl::new(protection);
    let mut tls = build_rustls_client(&ovpn)?;

    let reset_pkt = ctrl.build_control(P_CONTROL_HARD_RESET_CLIENT_V2, &[]);
    transport.send_packet(&reset_pkt).await?;

    let mut pre_master = Zeroizing::new([0u8; 48]);
    let mut client_random1 = [0u8; 32];
    let mut client_random2 = [0u8; 32];
    crypto_util::fill_random(&mut pre_master[..]);
    crypto_util::fill_random(&mut client_random1);
    crypto_util::fill_random(&mut client_random2);

    let mut server_random1 = [0u8; 32];
    let mut server_random2 = [0u8; 32];
    let mut server_reset_received = false;
    let mut tls_key_msg_sent = false;
    let mut push_req_sent = false;
    let mut server_key_received = false;
    let mut push_reply: Option<PushReply> = None;
    let mut tls_app_buf = Vec::new();
    let mut recv_buf = Vec::with_capacity(4096);

    let handshake_deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    let mut retransmit = tokio::time::interval(Duration::from_millis(1200));

    emit_status(&StatusEvent::Connecting {
        detail: "Negotiating OpenVPN TLS control channel".into(),
    });

    while push_reply.is_none() {
        if tokio::time::Instant::now() >= handshake_deadline {
            return Err(format!(
                "OpenVPN handshake timed out with {target} (check credentials, certs, and tls-auth/tls-crypt)"
            ));
        }

        if server_reset_received {
            let mut tls_out = Vec::new();
            while tls.wants_write() {
                let _ = tls.write_tls(&mut tls_out);
            }
            for chunk in tls_out.chunks(1000) {
                let pkt = ctrl.build_control(P_CONTROL_V1, chunk);
                transport.send_packet(&pkt).await?;
            }
        }
        if let Some(ack_pkt) = ctrl.build_ack_only() {
            transport.send_packet(&ack_pkt).await?;
        }

        tokio::select! {
            res = transport.recv_packet(&mut recv_buf) => {
                let n = res?;
                if n == 0 {
                    continue;
                }
                let opcode = recv_buf[0] >> 3;
                if opcode == P_DATA_V1 || opcode == P_DATA_V2 {
                    continue;
                }
                let (rx_op, payloads) = match ctrl.receive_control(&recv_buf[..n]) {
                    Ok(v) => v,
                    Err(_) => continue,
                };
                if rx_op == P_CONTROL_HARD_RESET_SERVER_V2 {
                    server_reset_received = true;
                }
                for chunk in payloads {
                    if !chunk.is_empty() {
                        let mut slice: &[u8] = &chunk;
                        while !slice.is_empty() {
                            if let Ok(read) = tls.read_tls(&mut slice) {
                                if read == 0 {
                                    break;
                                }
                            } else {
                                break;
                            }
                            tls.process_new_packets()
                                .map_err(|e| format!("OpenVPN TLS error: {e}"))?;
                        }
                    }
                }

                if !tls.is_handshaking() && !tls_key_msg_sent {
                    tls_key_msg_sent = true;
                    let mut km = Vec::with_capacity(512);
                    km.extend_from_slice(&0u32.to_be_bytes());
                    km.push(2u8);
                    km.extend_from_slice(&pre_master[..]);
                    km.extend_from_slice(&client_random1);
                    km.extend_from_slice(&client_random2);
                    let options = "V4,dev-type tun,link-mtu 1550,tun-mtu 1500,proto UDPv4,keydir 1,cipher AES-256-GCM,auth [null-digest],keysize 256,tls-auth,key-method 2,tls-client";
                    encode_ovpn_str(&mut km, options);
                    encode_ovpn_str(&mut km, cfg.username.as_deref().unwrap_or(""));
                    encode_ovpn_str(&mut km, cfg.password.as_deref().unwrap_or(""));
                    let peer_info = "IV_VER=2.6.0\nIV_PLAT=rterm\nIV_NCP=2\nIV_CIPHERS=AES-256-GCM:AES-128-GCM:CHACHA20-POLY1305\nIV_PROTO=6\n";
                    encode_ovpn_str(&mut km, peer_info);
                    tls.writer()
                        .write_all(&km)
                        .map_err(|e| format!("Failed writing OpenVPN key exchange: {e}"))?;
                }

                let mut app_tmp = [0u8; 4096];
                loop {
                    match tls.reader().read(&mut app_tmp) {
                        Ok(0) => break,
                        Ok(k) => tls_app_buf.extend_from_slice(&app_tmp[..k]),
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                        Err(e) => return Err(format!("OpenVPN TLS read failed: {e}")),
                    }
                }

                if !server_key_received && tls_app_buf.len() >= 69 && tls_app_buf[4] == 2 {
                    let mut pos = 5;
                    server_random1.copy_from_slice(&tls_app_buf[pos..pos + 32]);
                    pos += 32;
                    server_random2.copy_from_slice(&tls_app_buf[pos..pos + 32]);
                    pos += 32;
                    if decode_ovpn_str(&tls_app_buf, &mut pos).is_ok() {
                        server_key_received = true;
                        tls_app_buf.drain(..pos);
                    }
                }

                if server_key_received && !push_req_sent {
                    push_req_sent = true;
                    tls.writer()
                        .write_all(b"PUSH_REQUEST\0")
                        .map_err(|e| format!("Failed sending PUSH_REQUEST: {e}"))?;
                }

                if server_key_received && !tls_app_buf.is_empty() {
                    let text = String::from_utf8_lossy(&tls_app_buf).into_owned();
                    if text.contains("AUTH_FAILED") {
                        return Err("OpenVPN authentication failed (AUTH_FAILED)".into());
                    }
                    if let Some(idx) = text.find("PUSH_REPLY") {
                        let reply_text = &text[idx..];
                        if reply_text.contains('\0') || reply_text.contains("ifconfig") {
                            push_reply = Some(parse_push_reply(reply_text));
                        }
                    }
                }
            }
            _ = retransmit.tick() => {
                let ids: Vec<(u32, u8, Vec<u8>)> = ctrl
                    .unacked
                    .iter()
                    .map(|(&id, (op, pl))| (id, *op, pl.clone()))
                    .collect();
                for (id, op, pl) in ids {
                    let pkt = ctrl.encode_control_with_id(op, id, &pl);
                    let _ = transport.send_packet(&pkt).await;
                }
                if server_key_received && push_req_sent && push_reply.is_none() {
                    let _ = tls.writer().write_all(b"PUSH_REQUEST\0");
                }
            }
        }
    }

    if let Some(ack_pkt) = ctrl.build_ack_only() {
        let _ = transport.send_packet(&ack_pkt).await;
    }

    let push = push_reply.unwrap();
    if push.cidrs.is_empty() {
        return Err("OpenVPN server PUSH_REPLY did not assign a tunnel IP address".into());
    }
    let negotiated_cipher = push.cipher.unwrap_or(ovpn.cipher);
    let remote_sid = ctrl.remote_sid.ok_or("Missing OpenVPN server session ID")?;

    let mut key2 = Zeroizing::new([0u8; 256]);
    if push.use_ekm {
        tls.export_keying_material(&mut *key2, b"EXPORTER-OpenVPN-datakeys", None)
            .map_err(|e| format!("OpenVPN TLS EKM key export failed: {e}"))?;
    } else {
        let mut master = openvpn_prf(
            &pre_master[..],
            b"OpenVPN master secret",
            &client_random1,
            &server_random1,
            None,
            None,
            48,
        );
        let derived = openvpn_prf(
            &master,
            b"OpenVPN key expansion",
            &client_random2,
            &server_random2,
            Some(&ctrl.local_sid),
            Some(&remote_sid),
            256,
        );
        key2.copy_from_slice(&derived);
        master.zeroize();
    }

    let mut data_channel = DataChannel::new(negotiated_cipher, push.peer_id, &key2);

    let (to_tunnel_tx, mut to_tunnel_rx) = mpsc::channel::<Vec<u8>>(256);
    let (from_tunnel_tx, from_tunnel_rx) = mpsc::channel::<Vec<u8>>(256);

    let tunnel_ip = push
        .cidrs
        .iter()
        .map(|c| c.addr.to_string())
        .collect::<Vec<_>>()
        .join(", ");
    let dns_strings: Vec<String> = push.dns.iter().map(ToString::to_string).collect();
    let mtu = push.mtu.unwrap_or(ovpn.mtu);

    let stack = spawn_netstack(
        NetStackConfig {
            cidrs: push.cidrs,
            dns_servers: push.dns,
            mtu,
        },
        to_tunnel_tx,
        from_tunnel_rx,
    )?;

    let task = tokio::spawn(async move {
        let mut recv_buf = Vec::with_capacity(4096);
        let mut ping_tick = tokio::time::interval(Duration::from_secs(10));
        loop {
            tokio::select! {
                res = transport.recv_packet(&mut recv_buf) => {
                    let Ok(n) = res else { break };
                    if n == 0 {
                        continue;
                    }
                    let opcode = recv_buf[0] >> 3;
                    if opcode == P_DATA_V1 || opcode == P_DATA_V2 {
                        if let Ok(plain) = data_channel.decrypt(&recv_buf[..n]) {
                            if plain == OPENVPN_PING || plain.is_empty() {
                                continue;
                            }
                            if from_tunnel_tx.try_send(plain).is_err() && from_tunnel_tx.is_closed() {
                                break;
                            }
                        }
                    } else if ctrl.receive_control(&recv_buf[..n]).is_ok()
                        && let Some(ack) = ctrl.build_ack_only()
                    {
                        let _ = transport.send_packet(&ack).await;
                    }
                }
                outbound = to_tunnel_rx.recv() => {
                    let Some(ip_pkt) = outbound else { break };
                    if let Ok(enc) = data_channel.encrypt(&ip_pkt)
                        && transport.send_packet(&enc).await.is_err()
                    {
                        break;
                    }
                }
                _ = ping_tick.tick() => {
                    if let Ok(enc) = data_channel.encrypt(&OPENVPN_PING) {
                        let _ = transport.send_packet(&enc).await;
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

    #[test]
    fn parses_inline_ovpn_and_push_reply() {
        let sample = r#"
client
dev tun
proto tcp
remote vpn.example.com 443
cipher AES-256-GCM
auth SHA256
key-direction 1
tun-mtu 1400
<ca>
-----BEGIN CERTIFICATE-----
MIIB
-----END CERTIFICATE-----
</ca>
"#;
        let parsed = parse_ovpn(sample).unwrap();
        assert_eq!(parsed.remote_host, "vpn.example.com");
        assert_eq!(parsed.remote_port, 443);
        assert_eq!(parsed.proto, Proto::Tcp);
        assert_eq!(parsed.key_direction, Some(1));
        assert_eq!(parsed.mtu, 1400);

        let reply = parse_push_reply(
            "PUSH_REPLY,route-gateway 10.8.0.1,topology subnet,dhcp-option DNS 10.8.0.1,ifconfig 10.8.0.6 255.255.255.0,peer-id 42,cipher AES-128-GCM,key-derivation tls-ekm\0",
        );
        assert_eq!(reply.cidrs.len(), 1);
        assert_eq!(reply.cidrs[0].addr, IpAddr::V4(Ipv4Addr::new(10, 8, 0, 6)));
        assert_eq!(reply.cidrs[0].prefix_len, 24);
        assert_eq!(reply.peer_id, Some(42));
        assert_eq!(reply.cipher, Some(DataCipher::Aes128Gcm));
        assert_eq!(reply.dns, vec![IpAddr::V4(Ipv4Addr::new(10, 8, 0, 1))]);
        assert!(reply.use_ekm);
    }

    #[test]
    fn data_channel_aead_roundtrip_v1_and_v2() {
        let mut key2 = [0u8; 256];
        for (i, b) in key2.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(37).wrapping_add(11);
        }
        let mut peer_key2 = [0u8; 256];
        peer_key2[..128].copy_from_slice(&key2[128..256]);
        peer_key2[128..256].copy_from_slice(&key2[..128]);

        for cipher in [
            DataCipher::Aes256Gcm,
            DataCipher::Aes128Gcm,
            DataCipher::ChaCha20Poly1305,
        ] {
            for peer_id in [None, Some(0x010203)] {
                let mut tx = DataChannel::new(cipher, peer_id, &key2);
                let rx = DataChannel::new(cipher, peer_id, &peer_key2);
                let payload = b"hello-openvpn-ip-packet";
                let enc = tx.encrypt(payload).unwrap();
                let dec = rx.decrypt(&enc).unwrap();
                assert_eq!(dec, payload);
            }
        }
    }

    #[test]
    fn tls_crypt_and_tls_auth_wrap_unwrap_roundtrip() {
        let mut key = [0u8; 256];
        for (i, b) in key.iter_mut().enumerate() {
            *b = i as u8;
        }
        let sid = [1, 2, 3, 4, 5, 6, 7, 8];
        let body = b"\x00\x00\x00\x00\x01hello";

        let mut client_tc = ControlProtection::TlsCrypt {
            tx_cipher: key[128..160].try_into().unwrap(),
            tx_hmac: key[192..224].try_into().unwrap(),
            rx_cipher: key[0..32].try_into().unwrap(),
            rx_hmac: key[64..96].try_into().unwrap(),
            next_pid: 1,
            session_time: 123456,
        };
        let server_tc = ControlProtection::TlsCrypt {
            tx_cipher: key[0..32].try_into().unwrap(),
            tx_hmac: key[64..96].try_into().unwrap(),
            rx_cipher: key[128..160].try_into().unwrap(),
            rx_hmac: key[192..224].try_into().unwrap(),
            next_pid: 1,
            session_time: 123456,
        };
        let wrapped = client_tc.wrap(P_CONTROL_V1 << 3, &sid, body);
        let (op, out_sid, out_body) = server_tc.unwrap(&wrapped).unwrap();
        assert_eq!(op, P_CONTROL_V1 << 3);
        assert_eq!(out_sid, sid);
        assert_eq!(out_body, body);
    }
}
