use std::{
    collections::HashMap,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command as StdCommand, Stdio},
    sync::{Arc, Condvar, Mutex},
    thread::JoinHandle,
    time::{Duration, Instant},
};

use eframe::egui;
use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, Zeroizing};

use crate::proxy::{ProxyEndpoint, ProxyKind};

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct VpnProfile {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) kind: VpnKind,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub(crate) enum VpnKind {
    Socks5 {
        host: String,
        port: u16,
        #[serde(default)]
        username: Option<String>,
        #[serde(default)]
        password: Option<String>,
    },
    HttpProxy {
        host: String,
        port: u16,
        #[serde(default)]
        username: Option<String>,
        #[serde(default)]
        password: Option<String>,
    },
    WireGuard {
        private_key: String,
        #[serde(default)]
        addresses: Vec<String>,
        #[serde(default)]
        dns: Vec<String>,
        #[serde(default)]
        mtu: Option<u16>,
        peer_public_key: String,
        #[serde(default)]
        preshared_key: Option<String>,
        endpoint: String,
        #[serde(default)]
        keepalive: Option<u16>,
    },
    OpenVpn {
        raw_config: String,
        #[serde(default)]
        username: Option<String>,
        #[serde(default)]
        password: Option<String>,
        #[serde(default)]
        remote_preview: String,
    },
}

impl Drop for VpnKind {
    fn drop(&mut self) {
        match self {
            Self::Socks5 { password, .. } | Self::HttpProxy { password, .. } => {
                if let Some(p) = password {
                    p.zeroize();
                }
            }
            Self::WireGuard {
                private_key,
                preshared_key,
                ..
            } => {
                private_key.zeroize();
                if let Some(psk) = preshared_key {
                    psk.zeroize();
                }
            }
            Self::OpenVpn {
                raw_config,
                password,
                ..
            } => {
                raw_config.zeroize();
                if let Some(p) = password {
                    p.zeroize();
                }
            }
        }
    }
}

impl VpnProfile {
    pub(crate) fn kind_label(&self) -> &'static str {
        match self.kind {
            VpnKind::Socks5 { .. } => "SOCKS5",
            VpnKind::HttpProxy { .. } => "HTTP Proxy",
            VpnKind::WireGuard { .. } => "WireGuard",
            VpnKind::OpenVpn { .. } => "OpenVPN",
        }
    }

    pub(crate) fn summary(&self) -> String {
        match &self.kind {
            VpnKind::Socks5 { host, port, .. } => format!("SOCKS5 {host}:{port}"),
            VpnKind::HttpProxy { host, port, .. } => format!("HTTP {host}:{port}"),
            VpnKind::WireGuard { endpoint, .. } => format!("WireGuard {endpoint}"),
            VpnKind::OpenVpn { remote_preview, .. } => {
                if remote_preview.is_empty() {
                    "OpenVPN".into()
                } else {
                    format!("OpenVPN {remote_preview}")
                }
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn uses_sidecar(&self) -> bool {
        matches!(
            self.kind,
            VpnKind::WireGuard { .. } | VpnKind::OpenVpn { .. }
        )
    }

    #[cfg(test)]
    pub(crate) fn has_secrets(&self) -> bool {
        match &self.kind {
            VpnKind::Socks5 { password, .. } | VpnKind::HttpProxy { password, .. } => {
                password.as_deref().is_some_and(|p| !p.is_empty())
            }
            VpnKind::WireGuard { .. } | VpnKind::OpenVpn { .. } => true,
        }
    }

    pub(crate) fn without_credentials(&self) -> Self {
        let mut copy = self.clone();
        match &mut copy.kind {
            VpnKind::Socks5 { password, .. } | VpnKind::HttpProxy { password, .. } => {
                *password = None;
            }
            VpnKind::WireGuard {
                private_key,
                preshared_key,
                ..
            } => {
                private_key.clear();
                *preshared_key = None;
            }
            VpnKind::OpenVpn {
                raw_config,
                password,
                ..
            } => {
                raw_config.clear();
                *password = None;
            }
        }
        copy
    }

    pub(crate) fn validate(&self) -> Result<(), String> {
        if self.name.trim().is_empty() {
            return Err("Profile name is required".into());
        }
        match &self.kind {
            VpnKind::Socks5 { host, port, .. } | VpnKind::HttpProxy { host, port, .. } => {
                if host.trim().is_empty() {
                    return Err("Proxy host is required".into());
                }
                if *port == 0 {
                    return Err("Proxy port must be between 1 and 65535".into());
                }
            }
            VpnKind::WireGuard {
                private_key,
                addresses,
                peer_public_key,
                endpoint,
                ..
            } => {
                if private_key.trim().is_empty() {
                    return Err(
                        "WireGuard private key is required (unlock vault if stripped)".into(),
                    );
                }
                if peer_public_key.trim().is_empty() {
                    return Err("WireGuard peer public key is required".into());
                }
                if addresses.is_empty() {
                    return Err("WireGuard interface Address is required".into());
                }
                if endpoint.trim().is_empty() || !endpoint.contains(':') {
                    return Err("WireGuard peer Endpoint must be in host:port format".into());
                }
            }
            VpnKind::OpenVpn { raw_config, .. } => {
                if raw_config.trim().is_empty() {
                    return Err(
                        "OpenVPN .ovpn config is required (unlock vault if stripped)".into(),
                    );
                }
                if !raw_config.to_ascii_lowercase().contains("remote ") {
                    return Err("OpenVPN config is missing a 'remote' directive".into());
                }
                if !raw_config.to_ascii_lowercase().contains("<ca>") {
                    return Err("OpenVPN config must include an inline <ca>...</ca> block".into());
                }
            }
        }
        Ok(())
    }
}

pub(crate) fn parse_wireguard_conf(default_name: &str, raw: &str) -> Result<VpnProfile, String> {
    let mut section = "";
    let mut private_key = String::new();
    let mut addresses = Vec::new();
    let mut dns = Vec::new();
    let mut mtu = None;
    let mut peer_public_key = String::new();
    let mut preshared_key = None;
    let mut endpoint = String::new();
    let mut keepalive = None;

    for raw_line in raw.lines() {
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            section = &line[1..line.len() - 1];
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        let value = value.trim();
        if section.eq_ignore_ascii_case("interface") {
            match key.as_str() {
                "privatekey" => private_key = value.to_owned(),
                "address" => {
                    for item in value.split(',') {
                        let item = item.trim();
                        if !item.is_empty() {
                            addresses.push(item.to_owned());
                        }
                    }
                }
                "dns" => {
                    for item in value.split(',') {
                        let item = item.trim();
                        if !item.is_empty() {
                            dns.push(item.to_owned());
                        }
                    }
                }
                "mtu" => mtu = value.parse::<u16>().ok(),
                _ => {}
            }
        } else if section.eq_ignore_ascii_case("peer") {
            match key.as_str() {
                "publickey" => {
                    if peer_public_key.is_empty() {
                        peer_public_key = value.to_owned();
                    }
                }
                "presharedkey" => {
                    if preshared_key.is_none() && !value.is_empty() {
                        preshared_key = Some(value.to_owned());
                    }
                }
                "endpoint" => {
                    if endpoint.is_empty() {
                        endpoint = value.to_owned();
                    }
                }
                "persistentkeepalive" if keepalive.is_none() => {
                    keepalive = value.parse::<u16>().ok();
                }
                _ => {}
            }
        }
    }

    let name = if default_name.trim().is_empty() {
        format!("WireGuard ({endpoint})")
    } else {
        default_name.trim().to_owned()
    };
    let profile = VpnProfile {
        id: crate::agent::random_id(),
        name,
        kind: VpnKind::WireGuard {
            private_key,
            addresses,
            dns,
            mtu,
            peer_public_key,
            preshared_key,
            endpoint,
            keepalive,
        },
    };
    profile.validate()?;
    Ok(profile)
}

pub(crate) fn parse_openvpn_conf(
    default_name: &str,
    raw: &str,
    username: Option<String>,
    password: Option<String>,
) -> Result<VpnProfile, String> {
    let mut remote_preview = String::new();
    let mut proto = "UDP";
    let mut port_override: Option<String> = None;

    for raw_line in raw.lines() {
        let line = raw_line.trim();
        if line.is_empty()
            || line.starts_with('#')
            || line.starts_with(';')
            || line.starts_with('<')
        {
            continue;
        }
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.is_empty() {
            continue;
        }
        match parts[0].to_ascii_lowercase().as_str() {
            "remote" if remote_preview.is_empty() && parts.len() >= 2 => {
                let host = parts[1];
                let port = parts.get(2).copied().unwrap_or("1194");
                remote_preview = format!("{host}:{port}");
                if let Some(p) = parts.get(3)
                    && p.to_ascii_lowercase().starts_with("tcp")
                {
                    proto = "TCP";
                }
            }
            "port" if parts.len() >= 2 => port_override = Some(parts[1].to_owned()),
            "proto" if parts.len() >= 2 && parts[1].to_ascii_lowercase().starts_with("tcp") => {
                proto = "TCP";
            }
            _ => {}
        }
    }
    if let Some(p) = port_override
        && let Some((h, _)) = remote_preview.split_once(':')
    {
        remote_preview = format!("{h}:{p}");
    }
    if !remote_preview.is_empty() {
        remote_preview = format!("{remote_preview} ({proto})");
    }

    let name = if default_name.trim().is_empty() {
        format!("OpenVPN ({remote_preview})")
    } else {
        default_name.trim().to_owned()
    };
    let profile = VpnProfile {
        id: crate::agent::random_id(),
        name,
        kind: VpnKind::OpenVpn {
            raw_config: raw.to_owned(),
            username: username.filter(|s| !s.trim().is_empty()),
            password: password.filter(|s| !s.is_empty()),
            remote_preview,
        },
    };
    profile.validate()?;
    Ok(profile)
}

// --- Sidecar discovery & lifecycle ---

#[derive(Clone, PartialEq, Eq)]
pub(crate) enum VpnStatus {
    Connecting(String),
    Ready {
        endpoint: ProxyEndpoint,
        tunnel_ip: Option<String>,
        dns: Vec<String>,
    },
    Failed(String),
}

pub(crate) struct RunningVpn {
    pub(crate) profile_name: String,
    state: Arc<(Mutex<VpnStatus>, Condvar)>,
    // Keeping stdin alive signals to rterm-vpn that RTerm is still running.
    // Dropping stdin closes the pipe and triggers immediate clean exit.
    inner: Mutex<Option<SidecarProcess>>,
}

struct SidecarProcess {
    _stdin: ChildStdin,
    child: Child,
    monitor: Option<JoinHandle<()>>,
}

impl Drop for RunningVpn {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.inner.lock()
            && let Some(mut proc) = guard.take()
        {
            drop(proc._stdin);
            let _ = proc.child.kill();
            let _ = proc.child.wait();
            if let Some(monitor) = proc.monitor.take() {
                let _ = monitor.join();
            }
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum SidecarEvent {
    Connecting {
        detail: String,
    },
    Ready {
        listen: String,
        tunnel_ip: String,
        #[serde(default)]
        dns: Vec<String>,
    },
    Error {
        message: String,
    },
}

impl RunningVpn {
    pub(crate) fn start(
        profile: &VpnProfile,
        helper_override: &Path,
        context: &egui::Context,
    ) -> Result<Arc<Self>, String> {
        profile.validate()?;
        match &profile.kind {
            VpnKind::Socks5 {
                host,
                port,
                username,
                password,
            } => {
                let endpoint = ProxyEndpoint {
                    kind: ProxyKind::Socks5,
                    host: host.trim().to_owned(),
                    port: *port,
                    username: username.clone().filter(|s| !s.is_empty()),
                    password: password.clone().filter(|s| !s.is_empty()),
                };
                Ok(Arc::new(Self {
                    profile_name: profile.name.clone(),
                    state: Arc::new((
                        Mutex::new(VpnStatus::Ready {
                            endpoint,
                            tunnel_ip: None,
                            dns: Vec::new(),
                        }),
                        Condvar::new(),
                    )),
                    inner: Mutex::new(None),
                }))
            }
            VpnKind::HttpProxy {
                host,
                port,
                username,
                password,
            } => {
                let endpoint = ProxyEndpoint {
                    kind: ProxyKind::Http,
                    host: host.trim().to_owned(),
                    port: *port,
                    username: username.clone().filter(|s| !s.is_empty()),
                    password: password.clone().filter(|s| !s.is_empty()),
                };
                Ok(Arc::new(Self {
                    profile_name: profile.name.clone(),
                    state: Arc::new((
                        Mutex::new(VpnStatus::Ready {
                            endpoint,
                            tunnel_ip: None,
                            dns: Vec::new(),
                        }),
                        Condvar::new(),
                    )),
                    inner: Mutex::new(None),
                }))
            }
            VpnKind::WireGuard { .. } | VpnKind::OpenVpn { .. } => {
                let binary = find_helper(helper_override)?;
                let socks_user = Zeroizing::new(crate::agent::random_id());
                let socks_pass = Zeroizing::new(crate::agent::random_id());

                let tunnel_json = match &profile.kind {
                    VpnKind::WireGuard {
                        private_key,
                        addresses,
                        dns,
                        mtu,
                        peer_public_key,
                        preshared_key,
                        endpoint,
                        keepalive,
                    } => serde_json::json!({
                        "type": "wireguard",
                        "private_key": private_key,
                        "addresses": addresses,
                        "dns": dns,
                        "mtu": mtu,
                        "peer_public_key": peer_public_key,
                        "preshared_key": preshared_key,
                        "endpoint": endpoint,
                        "keepalive": keepalive,
                    }),
                    VpnKind::OpenVpn {
                        raw_config,
                        username,
                        password,
                        ..
                    } => serde_json::json!({
                        "type": "openvpn",
                        "raw_config": raw_config,
                        "username": username,
                        "password": password,
                    }),
                    _ => unreachable!(),
                };
                let startup = Zeroizing::new(
                    serde_json::json!({
                        "socks_user": socks_user.as_str(),
                        "socks_pass": socks_pass.as_str(),
                        "listen_addr": "127.0.0.1:0",
                        "tunnel": tunnel_json,
                    })
                    .to_string(),
                );

                let mut cmd = build_sidecar_command(&binary);
                let mut child = cmd
                    .spawn()
                    .map_err(|e| format!("Failed to start rterm-vpn helper: {e}"))?;
                let mut stdin = child
                    .stdin
                    .take()
                    .ok_or("Failed to open stdin pipe to rterm-vpn")?;
                let stdout = child
                    .stdout
                    .take()
                    .ok_or("Failed to open stdout pipe from rterm-vpn")?;

                writeln!(stdin, "{}", startup.as_str())
                    .and_then(|()| stdin.flush())
                    .map_err(|e| format!("Failed to send config to rterm-vpn: {e}"))?;

                let state = Arc::new((
                    Mutex::new(VpnStatus::Connecting("Starting VPN service…".into())),
                    Condvar::new(),
                ));
                let monitor_state = state.clone();
                let ctx = context.clone();
                let user_clone = socks_user.clone();
                let pass_clone = socks_pass.clone();

                let monitor = std::thread::Builder::new()
                    .name("rterm-vpn-monitor".into())
                    .spawn(move || {
                        let reader = BufReader::new(stdout);
                        let mut saw_terminal = false;
                        for line in reader.lines().map_while(Result::ok) {
                            let Ok(event) = serde_json::from_str::<SidecarEvent>(line.trim())
                            else {
                                continue;
                            };
                            let next_status = match event {
                                SidecarEvent::Connecting { detail } => {
                                    VpnStatus::Connecting(detail)
                                }
                                SidecarEvent::Ready {
                                    listen,
                                    tunnel_ip,
                                    dns,
                                } => match listen.parse::<std::net::SocketAddr>() {
                                    Ok(addr) if addr.ip().is_loopback() => VpnStatus::Ready {
                                        endpoint: ProxyEndpoint {
                                            kind: ProxyKind::Socks5,
                                            host: addr.ip().to_string(),
                                            port: addr.port(),
                                            username: Some(user_clone.as_str().to_owned()),
                                            password: Some(pass_clone.as_str().to_owned()),
                                        },
                                        tunnel_ip: (!tunnel_ip.is_empty()).then_some(tunnel_ip),
                                        dns,
                                    },
                                    _ => {
                                        saw_terminal = true;
                                        VpnStatus::Failed(
                                            "rterm-vpn reported a non-loopback proxy address"
                                                .into(),
                                        )
                                    }
                                },
                                SidecarEvent::Error { message } => {
                                    saw_terminal = true;
                                    VpnStatus::Failed(message)
                                }
                            };
                            {
                                let (lock, cvar) = &*monitor_state;
                                *lock.lock().unwrap() = next_status;
                                cvar.notify_all();
                            }
                            ctx.request_repaint();
                        }
                        if !saw_terminal {
                            let (lock, cvar) = &*monitor_state;
                            let mut guard = lock.lock().unwrap();
                            if !matches!(*guard, VpnStatus::Failed(_)) {
                                *guard =
                                    VpnStatus::Failed("VPN service stopped unexpectedly".into());
                                cvar.notify_all();
                                ctx.request_repaint();
                            }
                        }
                    })
                    .map_err(|e| format!("Failed to start VPN monitor thread: {e}"))?;

                Ok(Arc::new(Self {
                    profile_name: profile.name.clone(),
                    state,
                    inner: Mutex::new(Some(SidecarProcess {
                        _stdin: stdin,
                        child,
                        monitor: Some(monitor),
                    })),
                }))
            }
        }
    }

    pub(crate) fn status(&self) -> VpnStatus {
        self.state.0.lock().unwrap().clone()
    }

    #[cfg(test)]
    pub(crate) fn ready_endpoint(&self) -> Option<ProxyEndpoint> {
        match &*self.state.0.lock().unwrap() {
            VpnStatus::Ready { endpoint, .. } => Some(endpoint.clone()),
            _ => None,
        }
    }

    pub(crate) fn wait_ready_blocking(&self, timeout: Duration) -> Result<ProxyEndpoint, String> {
        let deadline = Instant::now() + timeout;
        let (lock, cvar) = &*self.state;
        let mut guard = lock.lock().unwrap();
        loop {
            match &*guard {
                VpnStatus::Ready { endpoint, .. } => return Ok(endpoint.clone()),
                VpnStatus::Failed(err) => return Err(err.clone()),
                VpnStatus::Connecting(_) => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Err("Timed out waiting for usermode VPN tunnel to connect".into());
                    }
                    let (next, _) = cvar.wait_timeout(guard, remaining).unwrap();
                    guard = next;
                }
            }
        }
    }

    pub(crate) async fn wait_ready_async(
        self: Arc<Self>,
        timeout: Duration,
    ) -> Result<ProxyEndpoint, String> {
        tokio::task::spawn_blocking(move || self.wait_ready_blocking(timeout))
            .await
            .map_err(|e| format!("VPN readiness wait failed: {e}"))?
    }
}

#[derive(Default)]
pub(crate) struct VpnManager {
    running: HashMap<String, Arc<RunningVpn>>,
}

impl VpnManager {
    pub(crate) fn is_any_running(&self) -> bool {
        !self.running.is_empty()
    }

    pub(crate) fn status_of(&self, profile_id: &str) -> Option<VpnStatus> {
        self.running.get(profile_id).map(|vpn| vpn.status())
    }

    pub(crate) fn summary_status(&self) -> Option<VpnStatus> {
        let mut any_connecting = None;
        let mut any_failed = None;
        for vpn in self.running.values() {
            match vpn.status() {
                status @ VpnStatus::Ready { .. } => return Some(status),
                status @ VpnStatus::Connecting(_) => any_connecting = Some(status),
                status @ VpnStatus::Failed(_) => any_failed = Some(status),
            }
        }
        any_connecting.or(any_failed)
    }

    pub(crate) fn stop_all(&mut self) {
        self.running.clear();
    }

    pub(crate) fn stop_profile(&mut self, profile_id: &str) {
        self.running.remove(profile_id);
    }

    pub(crate) fn retain_in_use(&mut self, active_ids: &std::collections::HashSet<String>) {
        self.running.retain(|id, _| active_ids.contains(id));
    }

    #[cfg(test)]
    pub(crate) fn test_insert_ready(
        &mut self,
        profile_id: &str,
        profile_name: &str,
        tunnel_ip: Option<&str>,
    ) {
        let running = Arc::new(RunningVpn {
            profile_name: profile_name.to_owned(),
            state: Arc::new((
                Mutex::new(VpnStatus::Ready {
                    endpoint: ProxyEndpoint {
                        kind: ProxyKind::Socks5,
                        host: "127.0.0.1".into(),
                        port: 1080,
                        username: None,
                        password: None,
                    },
                    tunnel_ip: tunnel_ip.map(str::to_owned),
                    dns: Vec::new(),
                }),
                Condvar::new(),
            )),
            inner: Mutex::new(None),
        });
        self.running.insert(profile_id.to_owned(), running);
    }

    /// Resolve a session's `ConnectionRoute` into an optional `RunningVpn` handle
    /// that the Tokio backend can await without blocking the UI thread.
    pub(crate) fn resolve_route(
        &mut self,
        route: &crate::models::ConnectionRoute,
        profiles: &[VpnProfile],
        helper_override: &Path,
        context: &egui::Context,
    ) -> Result<Option<Arc<RunningVpn>>, String> {
        use crate::models::ConnectionRoute;
        match route {
            ConnectionRoute::Direct | ConnectionRoute::UseActive => Ok(None),
            ConnectionRoute::Profile(id) => {
                if let Some(existing) = self.running.get(id)
                    && !matches!(existing.status(), VpnStatus::Failed(_))
                {
                    return Ok(Some(existing.clone()));
                }
                let profile = profiles
                    .iter()
                    .find(|p| p.id == *id)
                    .ok_or_else(|| "Selected VPN/Proxy profile no longer exists".to_string())?;
                let running = RunningVpn::start(profile, helper_override, context)?;
                self.running.insert(id.clone(), running.clone());
                Ok(Some(running))
            }
        }
    }
}

fn build_sidecar_command(binary: &Path) -> StdCommand {
    let mut cmd = StdCommand::new(binary);
    cmd.env_clear();
    for name in [
        "SystemRoot",
        "WINDIR",
        "TEMP",
        "TMP",
        "TMPDIR",
        "HOME",
        "USERPROFILE",
        "PATH",
        "LANG",
    ] {
        if let Some(value) = std::env::var_os(name) {
            cmd.env(name, value);
        }
    }
    cmd.arg("--config-stdin")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }
    cmd
}

pub(crate) fn find_helper(configured: &Path) -> Result<PathBuf, String> {
    let name = if cfg!(windows) {
        "rterm-vpn.exe"
    } else {
        "rterm-vpn"
    };
    let app = std::env::current_exe().ok();
    let path = std::env::var_os("PATH");
    resolve_helper(configured, app.as_deref(), path.as_deref(), name)
}

pub(crate) fn resolve_helper(
    configured: &Path,
    app: Option<&Path>,
    path: Option<&std::ffi::OsStr>,
    name: &str,
) -> Result<PathBuf, String> {
    if configured.is_absolute() && crate::tunnel::client_executable(configured) {
        return Ok(configured.to_path_buf());
    }
    let directory = app.and_then(Path::parent);
    #[cfg(target_os = "linux")]
    let bundled = directory
        .and_then(Path::parent)
        .map(|prefix| prefix.join("lib").join("rterm").join(name));
    #[cfg(not(target_os = "linux"))]
    let bundled: Option<PathBuf> = None;

    let sibling = directory.map(|dir| dir.join(name));
    // Also discover dev builds inside `<repo>/rterm-vpn/target/{release,debug}/rterm-vpn`
    let mut dev_candidates = Vec::new();
    if let Some(dir) = directory {
        for ancestor in dir.ancestors().take(4) {
            dev_candidates.push(
                ancestor
                    .join("rterm-vpn")
                    .join("target")
                    .join("release")
                    .join(name),
            );
            dev_candidates.push(
                ancestor
                    .join("rterm-vpn")
                    .join("target")
                    .join("debug")
                    .join(name),
            );
        }
    }

    if let Some(installed) = bundled
        .into_iter()
        .chain(sibling)
        .chain(dev_candidates)
        .find(|candidate| crate::tunnel::client_executable(candidate))
    {
        return Ok(installed);
    }

    if !configured.as_os_str().is_empty() {
        return Err(
            "Select an executable rterm-vpn binary, or clear the path to use Automatic".into(),
        );
    }

    path.into_iter()
        .flat_map(std::env::split_paths)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(name))
        .find(|candidate| crate::tunnel::client_executable(candidate))
        .ok_or_else(|| {
            "VPN service executable (rterm-vpn) was not found. Reinstall RTerm or select it under VPN → Manage VPNs & Proxies… → Advanced.".into()
        })
}

#[cfg(test)]
#[path = "../tests/unit/vpn.rs"]
mod tests;
