use super::*;
use crate::backend::host_stats::HostStats;

#[derive(Default)]
pub(super) struct Status {
    endpoint: Option<u32>,
    pending: Option<mpsc::Receiver<BackendResult>>,
    sample: Option<HostStats>,
    refresh_at: Option<Instant>,
}

impl Status {
    pub(super) fn update(&mut self, id: u32, backend: &Backend) -> Option<&HostStats> {
        let now = Instant::now();
        if self.endpoint != Some(id) {
            // A reconnect gives this tab a new endpoint. Drop the old receiver with its readings.
            *self = Self {
                endpoint: Some(id),
                ..Self::default()
            };
        }
        if let Some(rx) = &self.pending {
            match rx.try_recv() {
                Err(mpsc::TryRecvError::Empty) => return self.sample.as_ref(),
                result => {
                    self.sample = match result {
                        Ok(Ok(BackendReply::HostStats(stats))) => Some(stats),
                        _ => None,
                    };
                    let delay = if self.sample.is_some() { 10 } else { 60 };
                    self.refresh_at = Some(now + Duration::from_secs(delay));
                    self.pending = None;
                }
            }
        }
        if let Some(at) = self.refresh_at.filter(|at| *at > now) {
            backend.context().request_repaint_after(at - now);
        } else {
            let windows = self
                .sample
                .as_ref()
                .is_some_and(|stats| stats.os == "Windows");
            self.pending = Some(backend.request(Command::HostStats { id, windows }));
            // Also consume immediate submission errors, which have no worker to wake the UI.
            backend.context().request_repaint();
        }
        self.sample.as_ref()
    }
}

fn uptime(seconds: u64) -> String {
    let minutes = seconds / 60;
    let hours = minutes / 60;
    if hours >= 24 {
        format!("{}d {}h", hours / 24, hours % 24)
    } else if hours > 0 {
        format!("{hours}h {}m", minutes % 60)
    } else {
        format!("{minutes}m")
    }
}

/// Return the right edge occupied by the stats so the existing status fields can fit beside them.
pub(super) fn paint(ui: &mut egui::Ui, rect: Rect, t: Theme, stats: &HostStats) -> f32 {
    let mut left = rect.left();
    if rect.width() < 22.0 {
        return left;
    }
    let (icon, os) = match stats.os.as_str() {
        "Windows" => (Icon::Windows, "Windows"),
        "Linux" => (Icon::Linux, "Linux"),
        "Darwin" => (Icon::Mac, "macOS"),
        os => (Icon::Server, os),
    };
    ui.painter().vline(
        left,
        rect.center().y - 5.0..=rect.center().y + 5.0,
        Stroke::new(1.0, t.border),
    );
    let glyph = Rect::from_center_size(pos2(left + 12.0, rect.center().y), vec2(16.0, 16.0));
    theme::icon(ui, glyph, icon, t.accent);
    left += 22.0;

    let cpu = stats.cpu.map(|cpu| format!("CPU {cpu}%"));
    let ram = stats.ram.map(|(used, total)| {
        let (unit, divisor) = if total < 1024 * 1024 {
            ("MiB", 1024.0)
        } else {
            ("GiB", 1048576.0)
        };
        format!(
            "RAM {:.1}/{:.1} {unit}",
            used as f64 / divisor,
            total as f64 / divisor
        )
    });
    let up = stats
        .uptime
        .map(|secs| format!("{} {}", crate::i18n::tr(ui, "Uptime"), uptime(secs)));
    let fields = [Some(os), cpu.as_deref(), ram.as_deref(), up.as_deref()];
    for field in fields.into_iter().flatten() {
        let galley = ui
            .painter()
            .layout_no_wrap(field.into(), t.chrome_font(10.0), t.text);
        let size = galley.size();
        if left + size.x > rect.right() {
            break;
        }
        ui.painter()
            .galley(pos2(left, rect.center().y - size.y / 2.0), galley, t.text);
        left += size.x + 10.0;
    }
    let end = left.min(rect.right());
    ui.interact(
        rect.with_max_x(end),
        ui.scope_id().with("host-stats"),
        Sense::hover(),
    )
    .on_hover_ui(|ui| {
        ui.strong(os);
        for field in [cpu, ram, up].into_iter().flatten() {
            ui.label(field);
        }
    });
    end
}

#[cfg(test)]
#[path = "../../tests/unit/app/host_stats.rs"]
mod tests;
