use super::*;
use crate::egui_test::TestContextExt;

#[tokio::test]
async fn ssh_unicode_typing_ime_and_paste_round_trip() {
    use crate::{
        backend::Backend,
        highlight::Highlighter,
        terminal::{Kind, Terminal, TerminalOptions},
    };
    use eframe::egui;
    use russh::{Channel, ChannelId, Pty, server};

    #[derive(Default)]
    struct Echo {
        pty: bool,
        locale: bool,
        stats_channel: Option<ChannelId>,
    }
    impl server::Handler for Echo {
        type Error = russh::Error;
        async fn auth_password(&mut self, _: &str, _: &str) -> Result<server::Auth, Self::Error> {
            Ok(server::Auth::Accept)
        }
        async fn channel_open_session(
            &mut self,
            _: Channel<server::Msg>,
            reply: server::ChannelOpenHandle,
            _: &mut server::Session,
        ) -> Result<(), Self::Error> {
            reply.accept().await;
            Ok(())
        }
        async fn pty_request(
            &mut self,
            id: ChannelId,
            _: &str,
            _: u32,
            _: u32,
            _: u32,
            _: u32,
            modes: &[(Pty, u32)],
            session: &mut server::Session,
        ) -> Result<(), Self::Error> {
            assert!(modes.contains(&(Pty::IUTF8, 1)));
            assert!(modes.contains(&(Pty::ISTRIP, 0)));
            assert!(modes.contains(&(Pty::CS8, 1)));
            self.pty = true;
            session.channel_success(id)
        }
        async fn env_request(
            &mut self,
            _: ChannelId,
            name: &str,
            value: &str,
            _: &mut server::Session,
        ) -> Result<(), Self::Error> {
            assert_eq!((name, value), ("LC_CTYPE", "C.UTF-8"));
            self.locale = true;
            // A server is allowed to ignore an environment request.
            // Do not send a reply; the client must still open its shell.
            Ok(())
        }
        async fn shell_request(
            &mut self,
            id: ChannelId,
            session: &mut server::Session,
        ) -> Result<(), Self::Error> {
            assert!(self.pty && self.locale);
            session.channel_success(id)
        }
        async fn exec_request(
            &mut self,
            id: ChannelId,
            command: &[u8],
            session: &mut server::Session,
        ) -> Result<(), Self::Error> {
            assert_eq!(command, b"sh -s");
            self.stats_channel = Some(id);
            session.channel_success(id)
        }
        async fn channel_eof(
            &mut self,
            id: ChannelId,
            session: &mut server::Session,
        ) -> Result<(), Self::Error> {
            if self.stats_channel == Some(id) {
                session.data(id, Bytes::from_static(b"os=Linux\ncpu=28\n"))?;
                session.exit_status_request(id, 0)?;
                session.eof(id)?;
                session.close(id)?;
            }
            Ok(())
        }
        async fn data(
            &mut self,
            id: ChannelId,
            data: &[u8],
            session: &mut server::Session,
        ) -> Result<(), Self::Error> {
            if self.stats_channel == Some(id) {
                return Ok(());
            }
            // Echo byte by byte, including splits inside UTF-8 sequences.
            for &byte in data {
                session.data(id, Bytes::copy_from_slice(&[byte]))?;
            }
            Ok(())
        }
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let key = ssh_key::PrivateKey::random(&mut rand::rng(), ssh_key::Algorithm::Ed25519).unwrap();
    let trusted = Key {
        algorithm: key.public_key().algorithm().to_string(),
        fingerprint: key
            .public_key()
            .fingerprint(ssh_key::HashAlg::Sha256)
            .to_string(),
    };
    let config = Arc::new(server::Config {
        keys: vec![key],
        ..Default::default()
    });
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let running = server::run_stream(config, stream, Echo::default())
            .await
            .unwrap();
        let _ = running.await;
    });
    let config = SshConfig {
        host: "127.0.0.1".into(),
        port,
        user: "fixture".into(),
        password: Some("fixture".into()),
        key_path: None,
        key_name: None,
        vault_pass: None,
        name: None,
        compression: None,
        key_passphrase: None,
        use_agent: false,
        keepalive: 0,
        route: Default::default(),
    };
    let SshConnection::Connected(session) = connect_ssh(config, Some(trusted), None).await.unwrap()
    else {
        panic!("fixture host must be trusted");
    };
    let ctx = egui::Context::default();
    crate::theme::install_fonts(&ctx);
    let (backend, mut events) = Backend::new(&ctx);
    let options = TerminalOptions {
        font: 13.0,
        cursor: Default::default(),
        scrollback: 100,
        copy_on_select: false,
        line_numbers: false,
        free_type: false,
    };
    let mut terminal = Terminal::new(1, "Unicode fixture".into(), Kind::Ssh, &options);
    let id = 7;
    terminal.endpoint = Some(id);
    let (_transport, writer) = open_shell(
        &session,
        id,
        "xterm-256color".into(),
        terminal.size(),
        backend.events.clone(),
    )
    .await
    .unwrap();
    backend.writers.lock().unwrap().insert(id, writer);
    terminal.ssh_ready(&backend, terminal.size());
    // Sample while the PTY is open. Its event stream must still contain only the typed bytes below.
    let Ok(crate::backend::Reply::HostStats(stats)) =
        crate::backend::host_stats::remote(&session, false).await
    else {
        panic!("expected stats from a separate SSH exec channel");
    };
    assert_eq!(stats.cpu, Some(28));
    let highlighter = Highlighter::new(false, "");
    for (bracketed, events_in, expected) in [
        (
            false,
            vec![
                egui::Event::Text("éПривет".into()),
                egui::Event::Ime(egui::ImeEvent::Commit("日本語".into())),
                egui::Event::Paste("中文한국어".into()),
            ],
            "éПривет日本語中文한국어",
        ),
        (
            true,
            vec![egui::Event::Paste("日本語 café 🐱".into())],
            "\x1b[200~日本語 café 🐱\x1b[201~",
        ),
    ] {
        if bracketed {
            terminal.receive(b"\x1b[?2004h");
        }
        let _ = ctx.run_test_pass(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 600.0),
                )),
                events: events_in,
                ..Default::default()
            },
            |ctx| {
                ctx.root_ui(|root| {
                    egui::CentralPanel::default().show(root, |ui| {
                        ui.memory_mut(|m| {
                            m.request_focus(ui.scope_id().with(("terminal", terminal.tab)))
                        });
                        let (_, _, error) = terminal.show(
                            ui,
                            ui.max_rect(),
                            &backend,
                            &options,
                            &highlighter,
                            true,
                            true,
                            false,
                            None,
                            None,
                        );
                        assert!(error.is_none(), "{error:?}");
                    })
                });
            },
        );
        let received = tokio::time::timeout(Duration::from_secs(5), async {
            let mut received = Vec::new();
            while received.len() < expected.len() {
                match events.recv().await.unwrap() {
                    BackendEvent::Data {
                        id: received_id,
                        data,
                    } => {
                        assert_eq!(received_id, id);
                        received.extend_from_slice(&data);
                        terminal.receive(&data);
                    }
                    _ => panic!("SSH connection closed before Unicode round trip"),
                }
            }
            received
        })
        .await
        .expect("Unicode echo timed out");
        assert_eq!(received, expected.as_bytes());
    }
    server.abort();
}

#[test]
fn normalizes_bracketed_ipv6_and_leaves_other_hosts_intact() {
    assert_eq!(endpoint(" [::1] ", 22), ("::1", 22));
    assert_eq!(endpoint("2001:db8::2", 23), ("2001:db8::2", 23));
    assert_eq!(endpoint(" example.net ", 2222), ("example.net", 2222));
}

#[test]
fn telnet_negotiation_can_split_across_reads() {
    let mut parser = Telnet::default();
    let (data, reply) = parser.decode(&[b'a', IAC, 251]);
    assert_eq!(&data[..], b"a");
    assert!(reply.is_empty());
    let (data, reply) = parser.decode(&[1, b'b', IAC, IAC]);
    assert_eq!(&data[..], &[b'b', IAC]);
    assert_eq!(reply, [IAC, 254, 1]);
}

#[tokio::test]
async fn ssh_connects_through_authenticated_socks5_vpn_manager() {
    use crate::{
        models::ConnectionRoute,
        vpn::{VpnKind, VpnManager, VpnProfile},
    };
    use eframe::egui;
    use russh::server;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[derive(Default)]
    struct AcceptAuth;
    impl server::Handler for AcceptAuth {
        type Error = russh::Error;
        async fn auth_password(
            &mut self,
            user: &str,
            pass: &str,
        ) -> Result<server::Auth, Self::Error> {
            if user == "fixture" && pass == "fixture" {
                Ok(server::Auth::Accept)
            } else {
                Ok(server::Auth::Reject {
                    proceed_with_methods: None,
                    partial_success: false,
                })
            }
        }
    }

    // 1. Start local SSH server
    let ssh_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ssh_port = ssh_listener.local_addr().unwrap().port();
    let key = ssh_key::PrivateKey::random(&mut rand::rng(), ssh_key::Algorithm::Ed25519).unwrap();
    let trusted = Key {
        algorithm: key.public_key().algorithm().to_string(),
        fingerprint: key
            .public_key()
            .fingerprint(ssh_key::HashAlg::Sha256)
            .to_string(),
    };
    let server_cfg = Arc::new(server::Config {
        keys: vec![key],
        ..Default::default()
    });
    let ssh_task = tokio::spawn(async move {
        let (stream, _) = ssh_listener.accept().await.unwrap();
        let running = server::run_stream(server_cfg, stream, AcceptAuth)
            .await
            .unwrap();
        let _ = running.await;
    });

    // 2. Start local authenticated SOCKS5 proxy forwarding to the SSH server
    let proxy_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_port = proxy_listener.local_addr().unwrap().port();
    let proxy_task = tokio::spawn(async move {
        let (mut client, _) = proxy_listener.accept().await.unwrap();
        let mut head = [0u8; 2];
        client.read_exact(&mut head).await.unwrap();
        let mut methods = vec![0u8; head[1] as usize];
        client.read_exact(&mut methods).await.unwrap();
        assert!(methods.contains(&0x02));
        client.write_all(&[0x05, 0x02]).await.unwrap();

        let mut auth = [0u8; 2];
        client.read_exact(&mut auth).await.unwrap();
        let mut u = vec![0u8; auth[1] as usize];
        client.read_exact(&mut u).await.unwrap();
        let mut plen = [0u8; 1];
        client.read_exact(&mut plen).await.unwrap();
        let mut p = vec![0u8; plen[0] as usize];
        client.read_exact(&mut p).await.unwrap();
        assert_eq!(u, b"vpn-user");
        assert_eq!(p, b"vpn-pass");
        client.write_all(&[0x01, 0x00]).await.unwrap();

        let mut req = [0u8; 4];
        client.read_exact(&mut req).await.unwrap();
        assert_eq!(req[3], 0x01); // IPv4
        let mut ip = [0u8; 4];
        client.read_exact(&mut ip).await.unwrap();
        let mut port_b = [0u8; 2];
        client.read_exact(&mut port_b).await.unwrap();
        let dst =
            std::net::SocketAddrV4::new(std::net::Ipv4Addr::from(ip), u16::from_be_bytes(port_b));
        let mut upstream = tokio::net::TcpStream::connect(dst).await.unwrap();
        client
            .write_all(&[0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, 0, 0])
            .await
            .unwrap();
        let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
    });

    // 3. Auto-resolve route through VpnManager and connect full SSH session
    let ctx = egui::Context::default();
    let vpn_profile = VpnProfile {
        id: "socks-test".into(),
        name: "Test SOCKS5".into(),
        kind: VpnKind::Socks5 {
            host: "127.0.0.1".into(),
            port: proxy_port,
            username: Some("vpn-user".into()),
            password: Some("vpn-pass".into()),
        },
    };
    let mut manager = VpnManager::default();
    let running = manager
        .resolve_route(
            &ConnectionRoute::Profile("socks-test".into()),
            &[vpn_profile],
            std::path::Path::new(""),
            &ctx,
        )
        .unwrap()
        .unwrap();

    let config = SshConfig {
        host: "127.0.0.1".into(),
        port: ssh_port,
        user: "fixture".into(),
        password: Some("fixture".into()),
        key_path: None,
        key_name: None,
        vault_pass: None,
        name: None,
        compression: None,
        key_passphrase: None,
        use_agent: false,
        keepalive: 0,
        route: ConnectionRoute::Profile("socks-test".into()),
    };
    let result = connect_ssh(config, Some(trusted), Some(running))
        .await
        .unwrap();
    assert!(matches!(result, SshConnection::Connected(_)));

    proxy_task.abort();
    ssh_task.abort();
}

#[tokio::test]
#[ignore = "manual live WireGuard test; set RTERM_TEST_WG_CONF, RTERM_TEST_SSH_HOST, RTERM_TEST_SSH_PORT"]
async fn live_wireguard_rterm_vpn_reaches_firewalled_ssh_hostkey() {
    use crate::{
        models::ConnectionRoute,
        vpn::{VpnManager, parse_wireguard_conf},
    };
    use eframe::egui;

    let conf_path = std::env::var("RTERM_TEST_WG_CONF")
        .expect("set RTERM_TEST_WG_CONF to a WireGuard .conf file path");
    let target_host = std::env::var("RTERM_TEST_SSH_HOST")
        .expect("set RTERM_TEST_SSH_HOST to a host reachable through the tunnel");
    let target_port: u16 = std::env::var("RTERM_TEST_SSH_PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(22);
    let helper_path = std::env::var("RTERM_TEST_VPN_HELPER").unwrap_or_default();

    let raw = std::fs::read_to_string(&conf_path).expect("read test wg conf");
    let profile = parse_wireguard_conf("Live WG Test", &raw).expect("parse wg conf");
    let profile_id = profile.id.clone();

    let ctx = egui::Context::default();
    let mut manager = VpnManager::default();
    let helper = std::path::Path::new(&helper_path);
    let running = manager
        .resolve_route(
            &ConnectionRoute::Profile(profile_id.clone()),
            &[profile],
            helper,
            &ctx,
        )
        .expect("start rterm-vpn via VpnManager")
        .expect("running vpn");

    let config = SshConfig {
        host: target_host,
        port: target_port,
        user: "root".into(),
        password: Some("unused-before-hostkey".into()),
        key_path: None,
        key_name: None,
        vault_pass: None,
        name: None,
        compression: None,
        key_passphrase: None,
        use_agent: false,
        keepalive: 0,
        route: ConnectionRoute::Profile(profile_id),
    };
    let conn = connect_ssh(config, None, Some(running)).await.expect(
        "connect_ssh through rterm-vpn.exe must complete SSH KEX and return server host key",
    );
    match conn {
        SshConnection::HostKey(key) => {
            eprintln!(
                "VERIFIED SSH HOST KEY THROUGH RTERM-VPN: {} {}",
                key.algorithm, key.fingerprint
            );
        }
        SshConnection::Connected(_) => panic!("expected HostKey prompt when trusted=None"),
    }
    manager.stop_all();
}
