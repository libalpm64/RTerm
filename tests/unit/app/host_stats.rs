use super::*;
use crate::egui_test::TestContextExt;

#[test]
fn status_fits_the_footer_and_follows_focus() {
    let ctx = egui::Context::default();
    let mut app = App::test_fixture(&ctx);
    let options = app.settings.terminal();
    let mut main = Terminal::new(1, "Remote".into(), Kind::Ssh, &options);
    main.endpoint = Some(1);
    main.ssh_ready(&app.backend, main.size());
    app.terminals.push(main);
    app.activate(1);
    let profile = serde_json::from_value(serde_json::json!({
        "name": "Remote", "connection": {"type": "ssh", "terminal": "xterm",
        "config": {"host": "fixture", "port": 22, "user": "test"}}
    }))
    .unwrap();
    let mut tab = ssh_reconnect::SshTab::new(profile);
    tab.host_stats = Status {
        endpoint: Some(1),
        sample: Some(HostStats {
            os: "Linux".into(),
            cpu: Some(37),
            ram: Some((3145728, 8388608)),
            uptime: Some(90000),
        }),
        refresh_at: Some(Instant::now() + Duration::from_secs(60)),
        pending: None,
    };
    app.ssh_tabs.insert(1, tab);
    let mut frame = eframe::Frame::_new_kittest();
    let preview_dir = std::env::var_os("RTERM_UI_PREVIEW_DIR").map(std::path::PathBuf::from);
    let mut renderer = crate::egui_test::PreviewRenderer::new();
    let mut render = |app: &mut App, width, name: &str| {
        let size = vec2(width, 600.);
        let draw = |ctx: &egui::Context| ctx.root_ui(|ui| eframe::App::ui(app, ui, &mut frame));
        let out = if let Some(dir) = &preview_dir {
            renderer.render_to_png(
                &ctx,
                size,
                1.,
                &dir.join(format!("host-stats-{name}.png")),
                draw,
            )
        } else {
            ctx.run_test_pass(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(pos2(0., 0.), size)),
                    ..Default::default()
                },
                draw,
            )
        };
        let mut labels = Vec::new();
        for shape in out.shapes {
            if let egui::Shape::Text(text) = shape.shape
                && text.pos.y >= 577.0
            {
                labels.push((
                    text.pos.x,
                    text.pos.x + text.galley.size().x,
                    text.galley.text().to_owned(),
                ));
            }
        }
        labels.sort_by(|a, b| a.0.total_cmp(&b.0));
        assert!(labels.iter().all(|r| r.0 >= 0.0 && r.1 <= width));
        assert!(labels.windows(2).all(|r| r[0].1 <= r[1].0), "{labels:?}");
        labels
            .into_iter()
            .map(|(_, _, text)| text)
            .collect::<Vec<_>>()
    };
    let full = render(&mut app, 800.0, "full");
    for label in [
        "Ready",
        "Linux",
        "CPU 37%",
        "RAM 3.0/8.0 GiB",
        "Uptime 1d 1h",
        "Remote",
        "Rterm",
    ] {
        assert!(full.iter().any(|text| text == label), "{full:?}");
    }
    let narrow = render(&mut app, 260.0, "narrow");
    assert!(narrow.iter().any(|text| text == "Linux"));
    assert!(!narrow.iter().any(|text| text == "Uptime 1d 1h"));
    for (os, label) in [("Windows", "Windows"), ("Darwin", "macOS")] {
        app.ssh_tabs
            .get_mut(&1)
            .unwrap()
            .host_stats
            .sample
            .as_mut()
            .unwrap()
            .os = os.into();
        assert!(
            render(&mut app, 800.0, label)
                .iter()
                .any(|text| text == label)
        );
    }
    let mut shell = Terminal::new(2, "Shell".into(), Kind::Local, &options);
    shell.endpoint = Some(2);
    app.bottom_shell = Some(shell);
    app.toggle_bottom_shell();
    let bottom = render(&mut app, 800.0, "bottom-shell");
    app.toggle_bottom_shell();
    let mut local = Terminal::new(3, "Local".into(), Kind::Local, &options);
    local.endpoint = Some(3);
    app.terminals.push(local);
    app.activate(3);
    let local = render(&mut app, 800.0, "local");
    for (labels, name) in [(&bottom, "Shell"), (&local, "Local")] {
        assert!(labels.iter().any(|text| text == name));
        assert!(labels.iter().all(
            |text| !matches!(text.as_str(), "Linux" | "Windows" | "macOS")
                && !text.starts_with("CPU ")
                && !text.starts_with("RAM ")
                && !text.starts_with("Uptime ")
        ));
    }
}
