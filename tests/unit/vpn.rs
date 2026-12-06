use super::*;
use crate::models::ConnectionRoute;

#[test]
fn parses_wireguard_conf_and_strips_secrets() {
    let sample = r#"
[Interface]
PrivateKey = AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=
Address = 10.66.66.2/32, fd42:42:42::2/128
DNS = 1.1.1.1, 9.9.9.9
MTU = 1380

[Peer]
PublicKey = BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB=
PresharedKey = CCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCC=
Endpoint = vpn.example.com:51820
PersistentKeepalive = 25
"#;
    let profile = parse_wireguard_conf("Home WG", sample).unwrap();
    assert_eq!(profile.name, "Home WG");
    assert_eq!(profile.kind_label(), "WireGuard");
    assert!(profile.uses_sidecar());
    assert!(profile.has_secrets());

    let stripped = profile.without_credentials();
    match &stripped.kind {
        VpnKind::WireGuard {
            private_key,
            preshared_key,
            endpoint,
            addresses,
            dns,
            mtu,
            keepalive,
            ..
        } => {
            assert!(private_key.is_empty());
            assert!(preshared_key.is_none());
            assert_eq!(endpoint, "vpn.example.com:51820");
            assert_eq!(addresses, &vec!["10.66.66.2/32", "fd42:42:42::2/128"]);
            assert_eq!(dns, &vec!["1.1.1.1", "9.9.9.9"]);
            assert_eq!(*mtu, Some(1380));
            assert_eq!(*keepalive, Some(25));
        }
        _ => panic!("expected WireGuard profile"),
    }
}

#[test]
fn parses_openvpn_conf_and_extracts_preview() {
    let sample = r#"
client
dev tun
proto tcp
remote corp.vpn.example 443
<ca>
-----BEGIN CERTIFICATE-----
MIIB
-----END CERTIFICATE-----
</ca>
"#;
    let profile =
        parse_openvpn_conf("Corp", sample, Some("alice".into()), Some("pw".into())).unwrap();
    assert_eq!(profile.kind_label(), "OpenVPN");
    assert_eq!(profile.summary(), "OpenVPN corp.vpn.example:443 (TCP)");

    let stripped = profile.without_credentials();
    match &stripped.kind {
        VpnKind::OpenVpn {
            raw_config,
            password,
            username,
            ..
        } => {
            assert!(raw_config.is_empty());
            assert!(password.is_none());
            assert_eq!(username.as_deref(), Some("alice"));
        }
        _ => panic!("expected OpenVPN profile"),
    }
}

#[test]
fn vpn_manager_routes_per_session_and_prunes_unused() {
    let ctx = egui::Context::default();
    let p1 = VpnProfile {
        id: "p1".into(),
        name: "Socks One".into(),
        kind: VpnKind::Socks5 {
            host: "127.0.0.1".into(),
            port: 1080,
            username: None,
            password: None,
        },
    };
    let p2 = VpnProfile {
        id: "p2".into(),
        name: "Http Two".into(),
        kind: VpnKind::HttpProxy {
            host: "127.0.0.1".into(),
            port: 8080,
            username: Some("u".into()),
            password: Some("p".into()),
        },
    };
    let profiles = vec![p1, p2];
    let mut manager = VpnManager::default();

    // Direct / unassigned sessions return None (zero overhead)
    assert!(
        manager
            .resolve_route(&ConnectionRoute::UseActive, &profiles, Path::new(""), &ctx)
            .unwrap()
            .is_none()
    );
    assert!(
        manager
            .resolve_route(&ConnectionRoute::Direct, &profiles, Path::new(""), &ctx)
            .unwrap()
            .is_none()
    );
    assert!(!manager.is_any_running());

    // Per-session profile starts on demand
    let first = manager
        .resolve_route(
            &ConnectionRoute::Profile("p1".into()),
            &profiles,
            Path::new(""),
            &ctx,
        )
        .unwrap()
        .unwrap();
    assert_eq!(first.ready_endpoint().unwrap().port, 1080);

    let second = manager
        .resolve_route(
            &ConnectionRoute::Profile("p2".into()),
            &profiles,
            Path::new(""),
            &ctx,
        )
        .unwrap()
        .unwrap();
    assert_eq!(second.ready_endpoint().unwrap().port, 8080);
    assert!(manager.is_any_running());

    // Closing the last tab using p1 prunes p1 while keeping p2 running
    let mut in_use = std::collections::HashSet::new();
    in_use.insert("p2".to_owned());
    manager.retain_in_use(&in_use);
    assert!(manager.status_of("p1").is_none());
    assert!(manager.status_of("p2").is_some());

    manager.stop_all();
    assert!(!manager.is_any_running());
}
