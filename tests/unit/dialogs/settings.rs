use super::*;
use crate::egui_test::TestContextExt;

#[test]
fn legacy_background_preference_does_not_enable_interactive_execution() {
    let upgraded = Settings::from_store(|key| match key {
        "ai_background" => Some("0".into()),
        "ai_access" => Some("ask".into()),
        _ => None,
    });
    assert!(!upgraded.on("ai_interactive"));
    assert_eq!(upgraded.get("ai_access"), "ask");
    let opted_in = Settings::from_store(|key| (key == "ai_interactive").then(|| "1".into()));
    assert!(opted_in.on("ai_interactive"));
}

#[test]
fn settings_rows_fit_wrapped_descriptions() {
    check_wrapped_rows(
        "en",
        (
            "Wrapped setting",
            "A deliberately long setting description that wraps across several lines in a narrow settings panel.",
        ),
        ("Next setting", "Short description"),
    );
    for locale in ["de", "ru"] {
        check_wrapped_rows(
            locale,
            (
                "Reconnect SSH",
                "Check idle connections and retry disconnected tabs",
            ),
            ("Default Port", "Port for new SSH connections"),
        );
    }
}

fn check_wrapped_rows(locale: &'static str, first: (&str, &str), second: (&str, &str)) {
    let ctx = egui::Context::default();
    crate::i18n::set(&ctx, locale);
    theme::install_fonts(&ctx);
    let t = Theme::dark();
    t.apply(&ctx);
    let description = crate::i18n::text(&ctx, first.1);
    let next_title = crate::i18n::text(&ctx, second.0);
    for width in [260.0, 430.0, 650.0] {
        let output = ctx.run_test_pass(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    vec2(width, 400.0),
                )),
                ..Default::default()
            },
            |ctx| {
                ctx.root_ui(|root| {
                    egui::CentralPanel::default().show(root, |ui| {
                        setting_row(ui, t, first, |ui| ui.button("Toggle"));
                        setting_row(ui, t, second, |ui| ui.button("Toggle"));
                    })
                });
            },
        );
        let mut bottom = None;
        let mut next_top = None;
        for clipped in &output.shapes {
            if let egui::Shape::Text(text) = &clipped.shape {
                if text.galley.text() == description {
                    let end = text.pos.y + text.galley.size().y;
                    assert!(
                        end <= clipped.clip_rect.bottom() + 0.5,
                        "wrapped caption clipped at width {width}"
                    );
                    bottom = Some(end);
                } else if text.galley.text() == next_title {
                    next_top = Some(text.pos.y);
                }
            }
        }
        assert!(
            bottom.unwrap() < next_top.unwrap(),
            "settings overlap at width {width}"
        );
    }
}

#[test]
fn settings_scrollbar_reserves_space_and_clips_rows() {
    let ctx = egui::Context::default();
    theme::install_fonts(&ctx);
    let t = Theme::dark();
    t.apply(&ctx);
    let mut settings = Settings::benchmark_defaults();
    let mut render = |time: f64, events: Vec<egui::Event>| {
        let mut bounds = egui::Rect::NOTHING;
        let mut inner = egui::Rect::NOTHING;
        let mut offset = 0.0;
        let output = ctx.run_test_pass(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    vec2(430.0, 260.0),
                )),
                time: Some(time),
                events,
                ..Default::default()
            },
            |ctx| {
                ctx.root_ui(|root| {
                    egui::CentralPanel::default().show(root, |ui| {
                        bounds = ui.available_rect_before_wrap();
                        let result =
                            settings_scroll(ui, t, 1, 180.0, |ui| settings.appearance_page(ui, t));
                        inner = result.inner_rect;
                        offset = result.state.clamped_offset().y;
                        assert!(result.content_size.y > inner.height());
                    })
                });
            },
        );
        (bounds, inner, offset, output)
    };
    render(0.0, vec![]);
    render(0.2, vec![]);
    let (bounds, inner, _, _) = render(0.4, vec![]);
    assert!(
        bounds.right() - inner.right() >= 17.0,
        "scrollbar needs its own gutter"
    );
    let (_, inner, offset, output) = render(
        0.6,
        vec![
            egui::Event::PointerMoved(inner.center()),
            egui::Event::MouseWheel {
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Wheel,
                unit: egui::MouseWheelUnit::Point,
                delta: vec2(0.0, -220.0),
                modifiers: egui::Modifiers::NONE,
            },
        ],
    );
    assert!(offset > 0.0);
    for shape in output.shapes {
        if let egui::Shape::Text(text) = &shape.shape
            && (text.galley.text() == "Background Image"
                || text.galley.text() == "Line Numbers"
                || text.galley.text() == "Custom Keywords")
        {
            assert!(shape.clip_rect.bottom() <= inner.bottom() + 3.0);
            assert!(shape.clip_rect.right() <= inner.right() + 1.0);
        }
    }
}

impl Settings {
    pub(crate) fn test_set_page(&mut self, page: usize) {
        self.page = page;
    }
}

#[test]
fn software_update_is_a_dedicated_settings_page() {
    let context = egui::Context::default();
    let mut settings = Settings::benchmark_defaults();
    let mut password = String::new();
    let mut seen = false;
    let render = |settings: &mut Settings, password: &mut String, seen: &mut bool, events| {
        context.run_test_pass(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    vec2(710.0, 600.0),
                )),
                events,
                ..Default::default()
            },
            |ctx| {
                ctx.root_ui(|root| {
                    egui::CentralPanel::default().show(root, |ui| {
                        settings.show(ui, Theme::dark(), password, false, |_, section| {
                            *seen |= matches!(section, SettingsSection::Update);
                        });
                    })
                });
            },
        )
    };
    let output = render(&mut settings, &mut password, &mut seen, vec![]);
    let pos = output
        .shapes
        .iter()
        .find_map(|shape| match &shape.shape {
            egui::Shape::Text(text) if text.galley.text() == "Update" => {
                Some(text.visual_bounding_rect().center())
            }
            _ => None,
        })
        .expect("settings should display the Update category");
    for pressed in [true, false] {
        render(
            &mut settings,
            &mut password,
            &mut seen,
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
    }
    assert_eq!(settings.page, 7);
    assert!(seen);
}

#[test]
fn settings_sidebar_reaches_header_edge_and_aligns_labels() {
    let context = egui::Context::default();
    theme::install_fonts(&context);
    let t = Theme::dark();
    t.apply(&context);
    let mut settings = Settings::benchmark_defaults();
    let mut password = String::new();
    settings.page = 7;
    for width in [520.0, 710.0] {
        let render = |settings: &mut Settings, password: &mut String, events| {
            context.run_test_pass(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        vec2(1000.0, 720.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    super::super::modal("settings-sidebar-fixture", t).show(ctx, |ui| {
                        super::super::modal_header(ui, "Settings", t, width);
                        settings.show(ui, t, password, false, |_, _| {});
                    });
                },
            )
        };
        // Allow the modal to settle its measured size before inspecting geometry.
        for _ in 0..30 {
            render(&mut settings, &mut password, vec![]);
        }
        let output = render(&mut settings, &mut password, vec![]);
        let header = output
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::Shape::Rect(rect)
                    if rect.fill == t.bar && (rect.rect.height() - 34.0).abs() < 0.5 =>
                {
                    Some(rect.rect)
                }
                _ => None,
            })
            .expect("settings header");
        let highlight = output
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::Shape::Rect(rect)
                    if rect.fill == t.hover && (rect.rect.height() - 30.0).abs() < 0.5 =>
                {
                    Some((rect.rect, shape.clip_rect))
                }
                _ => None,
            })
            .expect("selected navigation row");
        assert!(
            (highlight.0.left() - header.left()).abs() < 0.5,
            "sidebar highlight must be flush with the header"
        );
        assert!(
            highlight.1.left() <= highlight.0.left() + 0.5,
            "sidebar must not be clipped by the modal inset"
        );
        let label = |name: &str| {
            output
                .shapes
                .iter()
                .find_map(|shape| match &shape.shape {
                    egui::Shape::Text(text) if text.galley.text() == name => Some(text.pos),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("missing label {name}"))
        };
        let title = label("Settings");
        let first = label("Terminal");
        assert!(
            (first.x - title.x).abs() < 0.5,
            "navigation and title text must align"
        );
        for (index, name) in [
            "Terminal",
            "Appearance",
            "Connection",
            "Security",
            "Import",
            "SFTP",
            "AI",
            "Update",
        ]
        .iter()
        .enumerate()
        {
            let pos = label(name);
            assert!(
                (pos.x - first.x).abs() < 0.5,
                "uneven horizontal padding: {name}"
            );
            assert!(
                (pos.y - first.y - index as f32 * 30.0).abs() < 0.5,
                "uneven row spacing: {name}"
            );
        }
        let pos = egui::pos2(header.left() + 5.0, highlight.0.center().y - 30.0);
        for pressed in [true, false] {
            render(
                &mut settings,
                &mut password,
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            );
        }
        assert_eq!(
            settings.page, 6,
            "the entire sidebar row should be clickable"
        );
        settings.page = 7;
    }
}

#[test]
fn vpn_manager_and_connect_dialog_have_no_text_overlap() {
    use crate::models::{Connection, ConnectionRoute, Profile, SshConfig};
    use crate::vpn::{VpnKind, VpnManager, VpnProfile};
    use std::collections::BTreeSet;

    let ctx = egui::Context::default();
    theme::install_fonts(&ctx);
    let t = Theme::dark();
    t.apply(&ctx);

    let wg_profile = |id: &str, name: &str, endpoint: &str| VpnProfile {
        id: id.into(),
        name: name.into(),
        kind: VpnKind::WireGuard {
            private_key: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=".into(),
            addresses: vec!["10.66.66.8/32".into()],
            dns: vec!["1.1.1.1".into()],
            mtu: Some(1200),
            peer_public_key: "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB=".into(),
            preshared_key: None,
            endpoint: endpoint.into(),
            keepalive: Some(25),
        },
    };
    let vpn_profiles = vec![
        wg_profile("miami", "miami-xera-rterm", "40.160.250.173:64829"),
        wg_profile("nate", "Nates House", "104.157.33.173:7444"),
        wg_profile(
            "corp",
            "Corporate Production US-East Primary Gateway",
            "198.51.100.42:51820",
        ),
        VpnProfile {
            id: "socks".into(),
            name: "Local Tor SOCKS5".into(),
            kind: VpnKind::Socks5 {
                host: "127.0.0.1".into(),
                port: 9050,
                username: None,
                password: None,
            },
        },
    ];
    let make_ssh = |name: &str,
                    host: &str,
                    port: u16,
                    user: &str,
                    folder: Option<&str>,
                    route: ConnectionRoute| Profile {
        name: name.into(),
        folder: folder.map(str::to_owned),
        connection: Connection::Ssh {
            config: SshConfig {
                host: host.into(),
                port,
                user: user.into(),
                password: None,
                key_path: None,
                key_name: None,
                vault_pass: None,
                name: Some(name.into()),
                compression: None,
                key_passphrase: None,
                use_agent: false,
                keepalive: 15,
                route,
            },
            terminal: "xterm-256color".into(),
        },
    };
    let sessions = vec![
        make_ssh(
            "root@195.206.234.134",
            "195.206.234.134",
            22,
            "root",
            None,
            ConnectionRoute::UseActive,
        ),
        make_ssh(
            "192.168.4.201",
            "192.168.4.201",
            22,
            "root",
            Some("Home Lab"),
            ConnectionRoute::UseActive,
        ),
        make_ssh(
            "Alexa",
            "51.81.135.242",
            22,
            "root",
            Some("Production"),
            ConnectionRoute::Profile("miami".into()),
        ),
        make_ssh(
            "Miami Xera",
            "miami-1.xera.ca",
            22,
            "debian",
            Some("Production"),
            ConnectionRoute::Profile("miami".into()),
        ),
        make_ssh(
            "armoredvm",
            "23.27.230.10",
            22,
            "root",
            None,
            ConnectionRoute::UseActive,
        ),
        make_ssh(
            "Chicago Xera",
            "170.39.178.186",
            22,
            "root",
            Some("Production"),
            ConnectionRoute::UseActive,
        ),
        make_ssh(
            "Freak Hosting Dallas",
            "151.244.233.100",
            22,
            "root",
            None,
            ConnectionRoute::UseActive,
        ),
        make_ssh(
            "Nate #2",
            "192.168.2.17",
            8038,
            "root",
            Some("Home Lab"),
            ConnectionRoute::Profile("nate".into()),
        ),
        make_ssh(
            "OVH France",
            "51.91.10.22",
            22,
            "debian",
            Some("Production"),
            ConnectionRoute::UseActive,
        ),
    ];
    let folders: BTreeSet<String> = ["Home Lab".into(), "Production".into()]
        .into_iter()
        .collect();

    let mut manager = VpnManager::default();
    manager.test_insert_ready("nate", "Nates House", Some("10.66.66.8, fd42:42:42::8"));
    manager.test_insert_ready(
        "corp",
        "Corporate Production US-East Primary Gateway",
        Some("10.99.0.14"),
    );

    let preview_dir = std::env::var_os("RTERM_UI_PREVIEW_DIR").map(std::path::PathBuf::from);
    let mut renderer = crate::egui_test::PreviewRenderer::new();

    let assert_no_text_overlap = |label: &str, output: &egui::FullOutput| {
        let mut texts: Vec<(String, egui::Rect)> = Vec::new();
        for clipped in &output.shapes {
            if let egui::Shape::Text(text) = &clipped.shape {
                if text.galley.text().trim().is_empty() {
                    continue;
                }
                let rect = text.visual_bounding_rect().intersect(clipped.clip_rect);
                if rect.width() > 1.0 && rect.height() > 1.0 {
                    texts.push((text.galley.text().to_owned(), rect));
                }
            }
        }
        for i in 0..texts.len() {
            for j in (i + 1)..texts.len() {
                let inter = texts[i].1.intersect(texts[j].1);
                assert!(
                    inter.width() <= 1.0 || inter.height() <= 1.0,
                    "[{label}] text overlap between {:?} ({:?}) and {:?} ({:?})",
                    texts[i].0,
                    texts[i].1,
                    texts[j].0,
                    texts[j].1
                );
            }
        }
    };

    let render_view = |renderer: &mut crate::egui_test::PreviewRenderer,
                       name: &str,
                       size: egui::Vec2,
                       modal: &mut super::super::VpnManagerModal| {
        let draw = |ctx: &egui::Context| {
            modal.show(ctx, t, &vpn_profiles, &sessions, &folders, &manager, true);
        };
        let out = if let Some(dir) = &preview_dir {
            renderer.render_to_png(&ctx, size, 1.5, &dir.join(format!("{name}.png")), draw)
        } else {
            ctx.run_test_pass(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
                    ..Default::default()
                },
                draw,
            )
        };
        assert_no_text_overlap(name, &out);
    };

    // 1. Main VPN & Proxy Manager table view (with 1 profile selected)
    let mut modal = super::super::VpnManagerModal::new(String::new());
    modal.test_select_profile("nate");
    render_view(
        &mut renderer,
        "vpn_manager_profiles",
        vec2(860.0, 580.0),
        &mut modal,
    );

    // 2. Assign Servers table view
    modal.test_open_assign_servers("nate");
    render_view(
        &mut renderer,
        "vpn_manager_assign_servers",
        vec2(860.0, 580.0),
        &mut modal,
    );

    // 3. Add VPN / Proxy profile view
    modal.open_add();
    render_view(
        &mut renderer,
        "vpn_manager_add",
        vec2(860.0, 580.0),
        &mut modal,
    );

    // 4. Confirm Remove view
    modal.test_select_profile("nate");
    modal.test_select_profile("corp");
    modal.test_open_confirm_remove();
    render_view(
        &mut renderer,
        "vpn_manager_remove",
        vec2(860.0, 580.0),
        &mut modal,
    );

    // 5. Connect / Edit Session dialog with Use VPN enabled
    let settings = Settings::benchmark_defaults();
    let mut connect_form = super::super::ConnectForm::editing(&sessions[7], 7, &settings);
    let render_connect = |ctx: &egui::Context, form: &mut super::super::ConnectForm| {
        super::super::modal("connect-vpn-preview", t).show(ctx, |ui| {
            super::super::modal_header(ui, form.title(), t, 478.0);
            form.show(ui, t, &[], &vpn_profiles, true);
            super::super::footer(ui, t, Some("Cancel"), "Save", false);
        });
    };
    let out5 = if let Some(dir) = &preview_dir {
        renderer.render_to_png(
            &ctx,
            vec2(560.0, 800.0),
            1.5,
            &dir.join("connect_vpn.png"),
            |ctx| {
                render_connect(ctx, &mut connect_form);
            },
        )
    } else {
        ctx.run_test_pass(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    vec2(560.0, 800.0),
                )),
                ..Default::default()
            },
            |ctx| render_connect(ctx, &mut connect_form),
        )
    };
    assert_no_text_overlap("connect_vpn", &out5);

    // 6. Screen Locked password vertical alignment preview & check
    let mut lock_password = String::new();
    let render_lock = |ctx: &egui::Context, pw: &mut String| {
        ctx.root_ui(|root| {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE.fill(t.bg))
                .show(root, |ui| {
                    let bounds = ui.max_rect();
                    let area = egui::Rect::from_center_size(bounds.center(), vec2(320.0, 155.0));
                    let title = area.with_max_y(area.top() + 24.0);
                    theme::label(
                        ui,
                        title,
                        "Screen Locked",
                        theme::strong(20.0),
                        t.accent,
                        egui::Align2::CENTER_CENTER,
                    );
                    let input_rect = egui::Rect::from_min_size(
                        egui::pos2(area.left(), area.top() + 56.0),
                        vec2(320.0, 40.0),
                    );
                    ui.put(
                        input_rect,
                        egui::TextEdit::singleline(pw)
                            .password(true)
                            .hint_text("Password")
                            .font(t.chrome_font(14.0))
                            .min_size(input_rect.size())
                            .align(egui::Align2::LEFT_CENTER)
                            .margin(egui::Margin {
                                left: 12,
                                right: 40,
                                top: 6,
                                bottom: 6,
                            }),
                    );
                    let eye = egui::Rect::from_center_size(
                        egui::pos2(input_rect.right() - 22.0, input_rect.center().y),
                        vec2(26.0, 26.0),
                    );
                    theme::icon_button(ui, eye, "Show password", theme::Icon::Eye, t);
                });
        });
    };
    let out6 = if let Some(dir) = &preview_dir {
        renderer.render_to_png(
            &ctx,
            vec2(480.0, 280.0),
            1.5,
            &dir.join("lock_screen.png"),
            |ctx| {
                render_lock(ctx, &mut lock_password);
            },
        )
    } else {
        ctx.run_test_pass(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    vec2(480.0, 280.0),
                )),
                ..Default::default()
            },
            |ctx| render_lock(ctx, &mut lock_password),
        )
    };
    let pw_rect = out6
        .shapes
        .iter()
        .find_map(|s| match &s.shape {
            egui::Shape::Text(text) if text.galley.text() == "Password" => {
                Some(text.visual_bounding_rect())
            }
            _ => None,
        })
        .expect("Password hint text");
    // Input box center Y is (280/2 - 155/2) + 56 + 20 = 138.5
    let expected_center_y = (280.0 - 155.0) * 0.5 + 56.0 + 20.0;
    assert!(
        (pw_rect.center().y - expected_center_y).abs() <= 2.5,
        "Password hint should be vertically centered: got {}, expected {}",
        pw_rect.center().y,
        expected_center_y
    );
}

#[test]
fn vpn_manager_scales_to_hundreds_of_servers_and_profiles() {
    use crate::models::{Connection, ConnectionRoute, Profile, SshConfig};
    use crate::vpn::{VpnKind, VpnManager, VpnProfile};
    use std::collections::BTreeSet;

    let ctx = egui::Context::default();
    theme::install_fonts(&ctx);
    let t = Theme::dark();
    t.apply(&ctx);

    let vpn_profiles: Vec<VpnProfile> = (0..100)
        .map(|i| VpnProfile {
            id: format!("vpn-{i}"),
            name: format!("Gateway Region #{i:03}"),
            kind: VpnKind::WireGuard {
                private_key: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=".into(),
                addresses: vec![format!("10.66.{}.{}/32", i / 250, (i % 250) + 1)],
                dns: vec!["1.1.1.1".into()],
                mtu: Some(1200),
                peer_public_key: "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB=".into(),
                preshared_key: None,
                endpoint: format!("198.51.100.{}:51820", (i % 250) + 1),
                keepalive: Some(25),
            },
        })
        .collect();
    let folders: BTreeSet<String> = (0..20).map(|f| format!("Cluster-{f:02}")).collect();
    let sessions: Vec<Profile> = (0..1000)
        .map(|i| Profile {
            name: format!("node-{i:04}"),
            folder: Some(format!("Cluster-{:02}", i % 20)),
            connection: Connection::Ssh {
                config: SshConfig {
                    host: format!("10.0.{}.{}", i / 250, (i % 250) + 1),
                    port: 22,
                    user: "root".into(),
                    password: None,
                    key_path: None,
                    key_name: None,
                    vault_pass: None,
                    name: Some(format!("node-{i:04}")),
                    compression: None,
                    key_passphrase: None,
                    use_agent: false,
                    keepalive: 15,
                    route: if i % 3 == 0 {
                        ConnectionRoute::Profile(format!("vpn-{}", i % 100))
                    } else {
                        ConnectionRoute::UseActive
                    },
                },
                terminal: "xterm-256color".into(),
            },
        })
        .collect();
    let manager = VpnManager::default();
    let mut modal = super::super::VpnManagerModal::new(String::new());

    // Warm up font atlas and layout state before timing steady-state frames.
    for _ in 0..2 {
        ctx.run_test_pass(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    vec2(900.0, 620.0),
                )),
                ..Default::default()
            },
            |ctx| {
                modal.show(ctx, t, &vpn_profiles, &sessions, &folders, &manager, true);
            },
        );
    }
    let t0 = std::time::Instant::now();
    for _ in 0..10 {
        ctx.run_test_pass(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    vec2(900.0, 620.0),
                )),
                ..Default::default()
            },
            |ctx| {
                modal.show(ctx, t, &vpn_profiles, &sessions, &folders, &manager, true);
            },
        );
    }
    let profiles_ms = t0.elapsed().as_secs_f64() * 1000.0 / 10.0;

    modal.test_open_assign_servers("vpn-0");
    let t1 = std::time::Instant::now();
    for _ in 0..10 {
        ctx.run_test_pass(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    vec2(900.0, 620.0),
                )),
                ..Default::default()
            },
            |ctx| {
                modal.show(ctx, t, &vpn_profiles, &sessions, &folders, &manager, true);
            },
        );
    }
    let servers_ms = t1.elapsed().as_secs_f64() * 1000.0 / 10.0;
    eprintln!(
        "UI STRESS OK (100 VPNs x 1000 servers x 20 folders): profiles={profiles_ms:.2}ms/frame, assign_servers={servers_ms:.2}ms/frame"
    );
    // Even unoptimized debug builds should stay responsive with virtualized show_rows.
    assert!(
        profiles_ms < 250.0,
        "profiles view too slow: {profiles_ms:.2}ms"
    );
    assert!(
        servers_ms < 250.0,
        "assign servers view too slow: {servers_ms:.2}ms"
    );
}
