mod crypto_util;
mod netstack;
mod openvpn;
mod protocol;
mod socks5;
mod wireguard;

use std::{
    io::{BufRead, Read},
    sync::Arc,
};

use tokio::sync::oneshot;
use zeroize::Zeroizing;

use protocol::{StartupConfig, StatusEvent, TunnelConfig, emit_status};
use socks5::SocksAuth;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("rterm-vpn {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    if !args.iter().any(|a| a == "--config-stdin") {
        eprintln!("Usage: rterm-vpn --config-stdin");
        eprintln!("Built-in WireGuard and OpenVPN client for RTerm.");
        std::process::exit(2);
    }

    // Read a single JSON startup config line from stdin, then keep reading in a
    // background thread so parent EOF triggers an immediate clean shutdown.
    let mut stdin = std::io::stdin();
    let mut line = Zeroizing::new(String::new());
    {
        let mut reader = std::io::BufReader::new(&mut stdin);
        if let Err(err) = reader.read_line(&mut line) {
            emit_status(&StatusEvent::Error {
                message: format!("Failed to read startup config from stdin: {err}"),
            });
            std::process::exit(1);
        }
    }

    let config: StartupConfig = match serde_json::from_str(line.trim()) {
        Ok(cfg) => cfg,
        Err(err) => {
            emit_status(&StatusEvent::Error {
                message: format!("Invalid startup config JSON: {err}"),
            });
            std::process::exit(1);
        }
    };
    drop(line);

    let (parent_gone_tx, parent_gone_rx) = oneshot::channel::<()>();
    std::thread::Builder::new()
        .name("rterm-vpn-stdin-watch".into())
        .spawn(move || {
            let mut buf = [0u8; 64];
            let mut handle = std::io::stdin().lock();
            loop {
                match handle.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
            let _ = parent_gone_tx.send(());
        })
        .ok();

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            emit_status(&StatusEvent::Error {
                message: format!("Failed to initialize async runtime: {err}"),
            });
            std::process::exit(1);
        }
    };

    let exit_code = runtime.block_on(async move {
        if let Err(message) = run_service(config, parent_gone_rx).await {
            emit_status(&StatusEvent::Error { message });
            1
        } else {
            0
        }
    });

    if exit_code != 0 {
        std::process::exit(exit_code);
    }
}

async fn run_service(
    config: StartupConfig,
    parent_gone: oneshot::Receiver<()>,
) -> Result<(), String> {
    if config.socks_user.is_empty() || config.socks_pass.is_empty() {
        return Err("SOCKS5 authentication credentials are required".into());
    }
    let listen_addr = config
        .listen_addr
        .clone()
        .unwrap_or_else(|| "127.0.0.1:0".into());
    let auth = Arc::new(SocksAuth {
        user: Zeroizing::new(config.socks_user.clone()),
        pass: Zeroizing::new(config.socks_pass.clone()),
    });

    let started = match &config.tunnel {
        TunnelConfig::WireGuard(wg) => wireguard::start_wireguard(wg.clone()).await?,
        TunnelConfig::OpenVpn(ovpn) => openvpn::start_openvpn(ovpn.clone()).await?,
    };
    drop(config);

    let (bound_addr, socks_task) = socks5::start_socks5(&listen_addr, auth, started.stack).await?;

    emit_status(&StatusEvent::Ready {
        listen: bound_addr.to_string(),
        tunnel_ip: started.tunnel_ip,
        dns: started.dns,
    });

    tokio::select! {
        _ = parent_gone => {}
        _ = tokio::signal::ctrl_c() => {}
        _ = started.task => {
            return Err("VPN tunnel transport closed unexpectedly".into());
        }
        _ = socks_task => {
            return Err("Local SOCKS5 proxy listener stopped unexpectedly".into());
        }
    }
    Ok(())
}
