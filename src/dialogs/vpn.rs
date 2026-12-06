//! Dedicated resizable VPN & Proxy Manager modal, modeled on the Known SSH Hosts manager.
//! Supports searching, sorting, bulk server/folder assignment, adding profiles, and clean removal.
use std::collections::{BTreeSet, HashMap};

use eframe::egui::{self, Align, Align2, RichText, Sense, Stroke, pos2, vec2};
use zeroize::Zeroizing;

use super::widgets::{form_field, input, number_value};
use crate::{
    models::{ConnectionRoute, Profile},
    theme::{self, Theme},
    vpn::{self, VpnKind, VpnManager, VpnProfile, VpnStatus},
};

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum AddMode {
    #[default]
    WireGuard,
    OpenVpn,
    Socks5,
    HttpProxy,
}

impl AddMode {
    const ALL: [Self; 4] = [
        Self::WireGuard,
        Self::OpenVpn,
        Self::Socks5,
        Self::HttpProxy,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::WireGuard => "WireGuard",
            Self::OpenVpn => "OpenVPN",
            Self::Socks5 => "SOCKS5",
            Self::HttpProxy => "HTTP",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ProfileSort {
    Name,
    Protocol,
    Endpoint,
    Servers,
    Status,
}

impl ProfileSort {
    const COLUMNS: [(Self, &'static str); 5] = [
        (Self::Name, "Name"),
        (Self::Protocol, "Protocol"),
        (Self::Endpoint, "Endpoint"),
        (Self::Servers, "Servers"),
        (Self::Status, "Status"),
    ];
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ServerSort {
    Name,
    Address,
    Folder,
    Route,
}

impl ServerSort {
    const COLUMNS: [(Self, &'static str); 4] = [
        (Self::Name, "Server"),
        (Self::Address, "Address"),
        (Self::Folder, "Folder"),
        (Self::Route, "VPN Route"),
    ];
}

#[derive(Clone, PartialEq, Eq)]
enum View {
    Profiles,
    Add,
    AssignServers(String),
    ConfirmRemove,
    Advanced,
}

pub(crate) enum VpnUiAction {
    None,
    StopProfiles(Vec<String>),
    AddProfile(VpnProfile),
    DeleteProfiles(Vec<String>),
    AssignServers {
        indices: Vec<usize>,
        vpn_id: Option<String>,
    },
    SaveHelperPath(String),
}

struct AddDraft {
    mode: AddMode,
    name: String,
    host: String,
    port: String,
    username: String,
    password: Zeroizing<String>,
    raw_config: Zeroizing<String>,
    loaded_file: Option<String>,
    error: Option<String>,
}

impl Default for AddDraft {
    fn default() -> Self {
        Self {
            mode: AddMode::WireGuard,
            name: String::new(),
            host: "127.0.0.1".into(),
            port: "1080".into(),
            username: String::new(),
            password: Zeroizing::new(String::new()),
            raw_config: Zeroizing::new(String::new()),
            loaded_file: None,
            error: None,
        }
    }
}

impl AddDraft {
    fn clear(&mut self) {
        self.name.clear();
        self.username.clear();
        self.password = Zeroizing::new(String::new());
        self.raw_config = Zeroizing::new(String::new());
        self.loaded_file = None;
        self.error = None;
    }

    fn build_profile(&self) -> Result<VpnProfile, String> {
        match self.mode {
            AddMode::Socks5 | AddMode::HttpProxy => {
                let host = self.host.trim();
                if host.is_empty() {
                    return Err("Proxy host is required".into());
                }
                let port = number_value("Port", &self.port, 1..=65535)? as u16;
                let name = if self.name.trim().is_empty() {
                    format!("{host}:{port}")
                } else {
                    self.name.trim().to_owned()
                };
                let username =
                    (!self.username.trim().is_empty()).then(|| self.username.trim().to_owned());
                let password =
                    (!self.password.is_empty()).then(|| self.password.as_str().to_owned());
                let kind = if self.mode == AddMode::Socks5 {
                    VpnKind::Socks5 {
                        host: host.to_owned(),
                        port,
                        username,
                        password,
                    }
                } else {
                    VpnKind::HttpProxy {
                        host: host.to_owned(),
                        port,
                        username,
                        password,
                    }
                };
                let profile = VpnProfile {
                    id: crate::agent::random_id(),
                    name,
                    kind,
                };
                profile.validate()?;
                Ok(profile)
            }
            AddMode::WireGuard => vpn::parse_wireguard_conf(&self.name, &self.raw_config),
            AddMode::OpenVpn => vpn::parse_openvpn_conf(
                &self.name,
                &self.raw_config,
                (!self.username.trim().is_empty()).then(|| self.username.trim().to_owned()),
                (!self.password.is_empty()).then(|| self.password.as_str().to_owned()),
            ),
        }
    }
}

pub(crate) struct VpnManagerModal {
    view: View,
    query: String,
    sort: ProfileSort,
    descending: bool,
    reset_scroll: bool,
    selected: BTreeSet<String>,
    server_query: String,
    server_sort: ServerSort,
    server_descending: bool,
    reset_server_scroll: bool,
    add: AddDraft,
    helper_path: String,
    error: Option<String>,
}

impl VpnManagerModal {
    pub(crate) fn new(helper_path: String) -> Self {
        Self {
            view: View::Profiles,
            query: String::new(),
            sort: ProfileSort::Name,
            descending: false,
            reset_scroll: true,
            selected: BTreeSet::new(),
            server_query: String::new(),
            server_sort: ServerSort::Name,
            server_descending: false,
            reset_server_scroll: true,
            add: AddDraft::default(),
            helper_path,
            error: None,
        }
    }

    pub(crate) fn new_add(helper_path: String) -> Self {
        let mut modal = Self::new(helper_path);
        modal.view = View::Add;
        modal
    }

    pub(crate) fn open_add(&mut self) {
        self.add.error = None;
        self.view = View::Add;
    }

    #[cfg(test)]
    pub(crate) fn test_open_assign_servers(&mut self, vpn_id: &str) {
        self.view = View::AssignServers(vpn_id.to_owned());
    }

    #[cfg(test)]
    pub(crate) fn test_select_profile(&mut self, vpn_id: &str) {
        self.selected.insert(vpn_id.to_owned());
    }

    #[cfg(test)]
    pub(crate) fn test_open_confirm_remove(&mut self) {
        self.view = View::ConfirmRemove;
    }

    /// Renders the resizable modal. Returns `(should_close, action)`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn show(
        &mut self,
        context: &egui::Context,
        t: Theme,
        vpn_profiles: &[VpnProfile],
        sessions: &[Profile],
        session_folders: &BTreeSet<String>,
        manager: &VpnManager,
        vault_unlocked: bool,
    ) -> (bool, VpnUiAction) {
        // Keep selection and sub-views consistent with the current profile list.
        self.selected
            .retain(|id| vpn_profiles.iter().any(|p| p.id == *id));
        if let View::AssignServers(id) = &self.view
            && !vpn_profiles.iter().any(|p| p.id == *id)
        {
            self.view = View::Profiles;
        }
        if self.view == View::ConfirmRemove && self.selected.is_empty() {
            self.view = View::Profiles;
        }

        let max = (context.content_rect().size() - vec2(48.0, 48.0)).max(vec2(1.0, 1.0));
        let mut close_requested = false;
        let mut action = VpnUiAction::None;

        let response =
            egui::Modal::new(egui::Id::unique("vpn-proxy-manager")).show(context, |ui| {
                egui::Resize::default()
                    .id_salt("vpn-manager-size")
                    .default_size(vec2(820.0, 500.0).min(max))
                    .min_size(vec2(540.0, 340.0).min(max))
                    .max_size(max)
                    .with_stroke(false)
                    .show(ui, |ui| {
                        egui::Frame::new().inner_margin(10.0).show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.set_height(ui.available_height());
                            match self.view.clone() {
                                View::Profiles => {
                                    let (close, act) = self.show_profiles(
                                        ui,
                                        t,
                                        vpn_profiles,
                                        sessions,
                                        manager,
                                        vault_unlocked,
                                    );
                                    close_requested = close;
                                    action = act;
                                }
                                View::Add => {
                                    action = self.show_add(ui, t);
                                }
                                View::AssignServers(target_id) => {
                                    if let Some(profile) =
                                        vpn_profiles.iter().find(|p| p.id == target_id)
                                    {
                                        action = self.show_assign_servers(
                                            ui,
                                            t,
                                            profile,
                                            vpn_profiles,
                                            sessions,
                                            session_folders,
                                        );
                                    } else {
                                        self.view = View::Profiles;
                                    }
                                }
                                View::ConfirmRemove => {
                                    action =
                                        self.show_confirm_remove(ui, t, vpn_profiles, sessions);
                                }
                                View::Advanced => {
                                    action = self.show_advanced(ui, t);
                                }
                            }
                        });
                    })
            });

        if close_requested {
            return (true, action);
        }
        if response.should_close() {
            if self.view != View::Profiles {
                self.view = View::Profiles;
            } else {
                return (true, action);
            }
        }
        (false, action)
    }

    fn show_profiles(
        &mut self,
        ui: &mut egui::Ui,
        t: Theme,
        vpn_profiles: &[VpnProfile],
        sessions: &[Profile],
        manager: &VpnManager,
        vault_unlocked: bool,
    ) -> (bool, VpnUiAction) {
        use crate::i18n::{format as tr_fmt, tr};

        let mut close = false;
        let mut action = VpnUiAction::None;

        // Header row
        ui.horizontal(|ui| {
            ui.heading(tr(ui, "VPN & Proxy Manager"));
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                if ui.button(tr(ui, "Close")).clicked() {
                    close = true;
                }
                if ui.button(tr(ui, "Advanced…")).clicked() {
                    self.view = View::Advanced;
                }
            });
        });
        ui.add_space(8.0);

        // Search row using RTerm's standard input style (Clear only appears when non-empty)
        ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                if !self.query.is_empty() && ui.button(tr(ui, "Clear")).clicked() {
                    self.query.clear();
                    self.selected.clear();
                    self.reset_scroll = true;
                }
                if input(
                    ui,
                    t,
                    &mut self.query,
                    "Filter profiles by name, protocol, or endpoint…",
                    false,
                )
                .changed()
                {
                    self.selected.clear();
                    self.reset_scroll = true;
                }
            });
        });
        ui.add_space(8.0);

        // Compute visible sorted rows
        let rows = self.build_profile_rows(vpn_profiles, sessions, manager);
        let visible_ids: Vec<String> = rows.iter().map(|r| r.id.clone()).collect();
        let any_selected_running = self
            .selected
            .iter()
            .any(|id| manager.status_of(id).is_some());
        let single_selected = (self.selected.len() == 1)
            .then(|| self.selected.iter().next().cloned())
            .flatten();

        // Compact action bar + right-aligned count (master checkbox in table header handles Select All / Clear)
        ui.horizontal(|ui| {
            let add_btn = egui::Button::new(
                RichText::new(tr(ui, "Add Profile…")).color(egui::Color32::WHITE),
            )
            .fill(t.accent);
            if ui.add(add_btn).clicked() {
                self.add.error = None;
                self.view = View::Add;
            }
            if ui
                .add_enabled(
                    single_selected.is_some(),
                    egui::Button::new(tr(ui, "Assign Servers…")),
                )
                .clicked()
                && let Some(id) = single_selected
            {
                self.server_query.clear();
                self.reset_server_scroll = true;
                self.view = View::AssignServers(id);
            }
            if ui
                .add_enabled(
                    any_selected_running,
                    egui::Button::new(tr(ui, "Disconnect")),
                )
                .clicked()
            {
                let ids: Vec<String> = self
                    .selected
                    .iter()
                    .filter(|id| manager.status_of(id).is_some())
                    .cloned()
                    .collect();
                if !ids.is_empty() {
                    action = VpnUiAction::StopProfiles(ids);
                }
            }
            let remove_label = if self.selected.len() > 1 {
                format!("Remove ({})", self.selected.len())
            } else {
                tr(ui, "Remove").to_owned()
            };
            if ui
                .add_enabled(!self.selected.is_empty(), egui::Button::new(remove_label))
                .clicked()
            {
                self.view = View::ConfirmRemove;
            }

            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                let summary = if !self.selected.is_empty() {
                    tr_fmt(
                        ui,
                        "{shown} of {total} · {selected} selected",
                        &[
                            ("shown", &rows.len().to_string()),
                            ("total", &vpn_profiles.len().to_string()),
                            ("selected", &self.selected.len().to_string()),
                        ],
                    )
                } else if rows.len() != vpn_profiles.len() {
                    format!("{} of {} profiles", rows.len(), vpn_profiles.len())
                } else {
                    format!(
                        "{} profile{}",
                        vpn_profiles.len(),
                        if vpn_profiles.len() == 1 { "" } else { "s" }
                    )
                };
                ui.label(RichText::new(summary).size(11.5).color(t.muted));
            });
        });

        if !vault_unlocked {
            ui.add_space(4.0);
            ui.label(
                RichText::new(tr(
                    ui,
                    "Enable Vault in Settings → Security to keep VPN keys and passwords saved after closing RTerm.",
                ))
                .size(11.0)
                .color(t.yellow),
            );
        }
        if let Some(err) = &self.error {
            ui.add_space(4.0);
            ui.colored_label(t.red, err);
        }
        ui.add_space(8.0);

        if rows.is_empty() {
            ui.separator();
            ui.add_space(8.0);
            ui.label(
                RichText::new(tr(
                    ui,
                    if vpn_profiles.is_empty() {
                        "No VPN or proxy profiles saved yet. Click \"Add Profile…\" to import a WireGuard, OpenVPN, SOCKS5, or HTTP profile."
                    } else {
                        "No VPN or proxy profiles match this search."
                    },
                ))
                .color(t.muted),
            );
            return (close, action);
        }

        // Unified full-width sortable table header with master select-all checkbox in the left cell
        ui.spacing_mut().scroll = egui::style::ScrollStyle::solid();
        let header_h = 28.0;
        let row_h = 28.0;
        let check_w = 32.0;
        let scroll_w = ui.spacing().scroll.allocated_width();
        let table_w = (ui.available_width() - scroll_w - 2.0).max(120.0);
        let cols_w = (table_w - check_w).max(40.0);
        let widths = [
            cols_w * 0.245, // Name
            cols_w * 0.135, // Protocol
            cols_w * 0.240, // Endpoint
            cols_w * 0.125, // Servers
            cols_w * 0.255, // Status
        ];

        let all_visible_selected =
            !visible_ids.is_empty() && visible_ids.iter().all(|id| self.selected.contains(id));
        let mut master_checked = all_visible_selected;

        let (header_rect, _) = ui.allocate_exact_size(vec2(table_w, header_h), Sense::hover());
        theme::band(ui, header_rect, t.bar, Some(t.border));

        // Master checkbox in the top-left header cell
        let check_cell = egui::Rect::from_min_size(header_rect.min, vec2(check_w, header_h));
        let mut check_ui = ui.new_child(
            egui::UiBuilder::new()
                .id_salt("vpn-profiles-master-check")
                .max_rect(check_cell)
                .layout(egui::Layout::centered_and_justified(
                    egui::Direction::LeftToRight,
                )),
        );
        if check_ui
            .add(egui::Checkbox::without_text(&mut master_checked))
            .on_hover_text(if all_visible_selected {
                "Clear selection"
            } else {
                "Select all matching"
            })
            .changed()
        {
            if master_checked {
                self.selected = visible_ids.iter().cloned().collect();
            } else {
                self.selected.clear();
            }
        }

        // Sortable column header segments
        let mut col_x = header_rect.left() + check_w;
        for ((column, label), col_w) in ProfileSort::COLUMNS.into_iter().zip(widths) {
            let cell =
                egui::Rect::from_min_size(pos2(col_x, header_rect.top()), vec2(col_w, header_h));
            ui.painter()
                .vline(cell.left(), cell.y_range(), Stroke::new(1.0_f32, t.border));
            let resp = ui.interact(
                cell,
                ui.scope_id().with(("vpn-prof-col", label)),
                Sense::click(),
            );
            let active = self.sort == column;
            if resp.hovered() {
                theme::band(ui, cell.shrink(1.0), t.hover, None);
            }
            if active {
                ui.painter().hline(
                    cell.x_range(),
                    cell.bottom() - 1.0,
                    Stroke::new(2.0_f32, t.accent),
                );
            }
            let title_text = tr(ui, label);
            let display = if active {
                format!("{title_text} {}", if self.descending { "↓" } else { "↑" })
            } else {
                title_text.to_owned()
            };
            theme::label(
                ui,
                cell.shrink2(vec2(8.0, 0.0)),
                &display,
                t.chrome_font(11.5),
                if active { t.text } else { t.muted },
                Align2::LEFT_CENTER,
            );
            if resp.clicked() {
                if self.sort == column {
                    self.descending = !self.descending;
                } else {
                    self.sort = column;
                    self.descending = false;
                }
                self.reset_scroll = true;
            }
            col_x += col_w;
        }

        let mut scroll = egui::ScrollArea::vertical()
            .id_salt("vpn-manager-rows")
            .max_height(ui.available_height().max(0.0))
            .min_scrolled_height(0.0)
            .auto_shrink([false, false])
            .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysVisible);
        if std::mem::take(&mut self.reset_scroll) {
            scroll = scroll.vertical_scroll_offset(0.0);
        }
        let mut open_assign: Option<String> = None;
        scroll.show_rows(ui, row_h, rows.len(), |ui, range| {
            ui.spacing_mut().item_spacing.y = 0.0;
            for row in &rows[range] {
                let mut checked = self.selected.contains(&row.id);
                let (row_rect, row_resp) =
                    ui.allocate_exact_size(vec2(table_w, row_h), Sense::click());
                if checked {
                    ui.painter().rect_filled(row_rect, 0.0, t.panel);
                } else if row_resp.hovered() {
                    ui.painter().rect_filled(row_rect, 0.0, t.bar);
                }
                ui.painter().hline(
                    row_rect.x_range(),
                    row_rect.bottom() - 0.5,
                    Stroke::new(1.0_f32, t.border.gamma_multiply(0.45)),
                );

                // Row checkbox aligned vertically with master header checkbox
                let r_check = egui::Rect::from_min_size(row_rect.min, vec2(check_w, row_h));
                let mut cb_ui = ui.new_child(
                    egui::UiBuilder::new()
                        .id_salt(("vpn-row-cb", &row.id))
                        .max_rect(r_check)
                        .layout(egui::Layout::centered_and_justified(
                            egui::Direction::LeftToRight,
                        )),
                );
                let cb_changed = cb_ui
                    .add(egui::Checkbox::without_text(&mut checked))
                    .changed();

                let mut x = row_rect.left() + check_w;
                let cell_rect = |x: &mut f32, w: f32| {
                    let r = egui::Rect::from_min_size(pos2(*x, row_rect.top()), vec2(w, row_h));
                    *x += w;
                    r
                };

                let name_cell = cell_rect(&mut x, widths[0]);
                let proto_cell = cell_rect(&mut x, widths[1]);
                let endpoint_cell = cell_rect(&mut x, widths[2]);
                let servers_cell = cell_rect(&mut x, widths[3]);
                let status_cell = cell_rect(&mut x, widths[4]);

                let name_color = match row.status_rank {
                    2 => t.green,
                    1 => t.yellow,
                    3 => t.red,
                    _ => t.text,
                };
                table_cell_label(
                    ui,
                    name_cell,
                    &row.name,
                    t.chrome_font(12.0),
                    name_color,
                    &row.name,
                );
                table_cell_label(
                    ui,
                    proto_cell,
                    row.protocol,
                    t.chrome_font(12.0),
                    t.muted,
                    row.protocol,
                );
                table_cell_label(
                    ui,
                    endpoint_cell,
                    &row.endpoint,
                    egui::FontId::monospace(11.5),
                    t.text,
                    &row.endpoint,
                );

                let servers_text = match row.assigned_count {
                    0 => "—".to_owned(),
                    1 => "1 server".to_owned(),
                    n => format!("{n} servers"),
                };
                let servers_resp = ui
                    .interact(
                        servers_cell,
                        ui.scope_id().with(("vpn-row-srv", &row.id)),
                        Sense::click(),
                    )
                    .on_hover_text("Click to assign servers");
                theme::label(
                    ui,
                    servers_cell.shrink2(vec2(8.0, 0.0)),
                    &servers_text,
                    t.chrome_font(12.0),
                    if row.assigned_count > 0 {
                        t.text
                    } else {
                        t.muted
                    },
                    Align2::LEFT_CENTER,
                );

                let status_color = match row.status_rank {
                    2 => t.green,
                    1 => t.yellow,
                    3 => t.red,
                    _ => t.muted,
                };
                table_cell_label(
                    ui,
                    status_cell,
                    &row.status_text,
                    t.chrome_font(12.0),
                    status_color,
                    &row.status_tooltip,
                );

                if servers_resp.clicked() || row_resp.double_clicked() {
                    open_assign = Some(row.id.clone());
                } else if !cb_changed && row_resp.clicked() {
                    checked = !checked;
                }

                if checked {
                    self.selected.insert(row.id.clone());
                } else {
                    self.selected.remove(&row.id);
                }
            }
        });

        if let Some(id) = open_assign {
            self.selected.clear();
            self.selected.insert(id.clone());
            self.server_query.clear();
            self.reset_server_scroll = true;
            self.view = View::AssignServers(id);
        }

        (close, action)
    }

    fn build_profile_rows(
        &self,
        vpn_profiles: &[VpnProfile],
        sessions: &[Profile],
        manager: &VpnManager,
    ) -> Vec<ProfileRow> {
        let mut assigned_counts: HashMap<&str, usize> = HashMap::new();
        for session in sessions {
            if let Some(ConnectionRoute::Profile(id)) = session.network_route() {
                *assigned_counts.entry(id.as_str()).or_insert(0) += 1;
            }
        }
        let query = self.query.to_lowercase();
        let mut rows: Vec<ProfileRow> = vpn_profiles
            .iter()
            .filter_map(|profile| {
                let protocol = profile.kind_label();
                let summary = profile.summary();
                let endpoint = summary
                    .strip_prefix("WireGuard ")
                    .or_else(|| summary.strip_prefix("OpenVPN "))
                    .or_else(|| summary.strip_prefix("SOCKS5 "))
                    .or_else(|| summary.strip_prefix("HTTP "))
                    .unwrap_or(&summary)
                    .to_owned();
                let assigned_count = assigned_counts
                    .get(profile.id.as_str())
                    .copied()
                    .unwrap_or(0);
                let (status_rank, status_text, status_tooltip) =
                    match manager.status_of(&profile.id) {
                        Some(VpnStatus::Ready {
                            tunnel_ip: Some(ip),
                            ..
                        }) => {
                            let primary_ip = ip.split(',').next().unwrap_or(&ip).trim();
                            (
                                2u8,
                                format!("Connected · {primary_ip}"),
                                format!("Connected — Tunnel IP: {ip}"),
                            )
                        }
                        Some(VpnStatus::Ready { .. }) => {
                            (2u8, "Connected".into(), "Connected (in use)".into())
                        }
                        Some(VpnStatus::Connecting(detail)) => (
                            1u8,
                            "Connecting…".to_owned(),
                            format!("Connecting: {detail}"),
                        ),
                        Some(VpnStatus::Failed(err)) => (3u8, format!("Error: {err}"), err),
                        None => (
                            0u8,
                            "Idle".into(),
                            "Connects automatically when a session opens".into(),
                        ),
                    };
                let search = format!("{} {} {} {}", profile.name, protocol, endpoint, status_text)
                    .to_lowercase();
                if !query.split_whitespace().all(|word| search.contains(word)) {
                    return None;
                }
                Some(ProfileRow {
                    id: profile.id.clone(),
                    name: profile.name.clone(),
                    protocol,
                    endpoint,
                    assigned_count,
                    status_rank,
                    status_text,
                    status_tooltip,
                })
            })
            .collect();

        rows.sort_unstable_by(|a, b| {
            let order = match self.sort {
                ProfileSort::Name => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
                ProfileSort::Protocol => a.protocol.cmp(b.protocol),
                ProfileSort::Endpoint => a.endpoint.cmp(&b.endpoint),
                ProfileSort::Servers => a.assigned_count.cmp(&b.assigned_count),
                ProfileSort::Status => a
                    .status_rank
                    .cmp(&b.status_rank)
                    .then(a.status_text.cmp(&b.status_text)),
            }
            .then(a.name.cmp(&b.name));
            if self.descending {
                order.reverse()
            } else {
                order
            }
        });
        rows
    }

    fn show_assign_servers(
        &mut self,
        ui: &mut egui::Ui,
        t: Theme,
        target: &VpnProfile,
        vpn_profiles: &[VpnProfile],
        sessions: &[Profile],
        session_folders: &BTreeSet<String>,
    ) -> VpnUiAction {
        use crate::i18n::{format as tr_fmt, tr};

        let mut action = VpnUiAction::None;

        // Header
        ui.horizontal(|ui| {
            let header_w = (ui.available_width() - 72.0).max(120.0);
            ui.allocate_ui_with_layout(
                vec2(header_w, 26.0),
                egui::Layout::left_to_right(Align::Center),
                |ui| {
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!(
                                "Assign Servers — {} [{}]",
                                target.name,
                                target.kind_label()
                            ))
                            .heading()
                            .color(t.text),
                        )
                        .truncate(),
                    );
                },
            );
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                if ui.button(tr(ui, "Back")).clicked() {
                    self.view = View::Profiles;
                }
            });
        });
        ui.add_space(8.0);

        // Search row using RTerm's standard input style
        ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                if !self.server_query.is_empty() && ui.button(tr(ui, "Clear")).clicked() {
                    self.server_query.clear();
                    self.reset_server_scroll = true;
                }
                if input(
                    ui,
                    t,
                    &mut self.server_query,
                    "Filter servers by name, host, folder, or VPN…",
                    false,
                )
                .changed()
                {
                    self.reset_server_scroll = true;
                }
            });
        });
        ui.add_space(8.0);

        // Build filtered + sorted server rows and single-pass folder stats (O(S) instead of O(F*S))
        let mut total_routable = 0usize;
        let mut total_assigned = 0usize;
        let mut folder_stats: HashMap<&str, (usize, Vec<usize>)> = HashMap::new();
        for (idx, s) in sessions.iter().enumerate() {
            let Some(route) = s.network_route() else {
                continue;
            };
            total_routable += 1;
            let assigned_here = matches!(route, ConnectionRoute::Profile(id) if id == &target.id);
            if assigned_here {
                total_assigned += 1;
            }
            if let Some(folder) = s.folder.as_deref() {
                let entry = folder_stats
                    .entry(folder)
                    .or_insert_with(|| (0, Vec::new()));
                if assigned_here {
                    entry.0 += 1;
                }
                entry.1.push(idx);
            }
        }
        let rows = self.build_server_rows(&target.id, vpn_profiles, sessions);
        let matching_indices: Vec<usize> = rows.iter().map(|r| r.index).collect();
        let assigned_matching: Vec<usize> = rows
            .iter()
            .filter(|r| r.assigned_here)
            .map(|r| r.index)
            .collect();

        // One-click folder bulk assign chips + right-aligned assignment summary
        ui.horizontal(|ui| {
            if !session_folders.is_empty() {
                ui.label(RichText::new("Folders:").size(11.5).color(t.muted));
                for folder in session_folders {
                    let Some((assigned_in_folder, folder_indices)) =
                        folder_stats.get(folder.as_str())
                    else {
                        continue;
                    };
                    let total_in_folder = folder_indices.len();
                    let all_assigned = *assigned_in_folder == total_in_folder;
                    let label = if all_assigned {
                        format!("✓ {folder} ({assigned_in_folder}/{total_in_folder})")
                    } else {
                        format!("+ {folder} ({assigned_in_folder}/{total_in_folder})")
                    };
                    if ui.small_button(label).clicked() {
                        action = VpnUiAction::AssignServers {
                            indices: folder_indices.clone(),
                            vpn_id: (!all_assigned).then(|| target.id.clone()),
                        };
                    }
                }
            }
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                ui.label(
                    RichText::new(tr_fmt(
                        ui,
                        "{shown} of {total} · {assigned} assigned",
                        &[
                            ("shown", &rows.len().to_string()),
                            ("total", &total_routable.to_string()),
                            ("assigned", &total_assigned.to_string()),
                        ],
                    ))
                    .size(11.5)
                    .color(t.muted),
                );
            });
        });
        ui.add_space(8.0);

        if rows.is_empty() {
            ui.separator();
            ui.add_space(8.0);
            ui.label(
                RichText::new(tr(
                    ui,
                    if total_routable == 0 {
                        "No saved SSH, SFTP, or Telnet servers yet."
                    } else {
                        "No servers match this search."
                    },
                ))
                .color(t.muted),
            );
            return action;
        }

        // Unified full-width sortable table header with master Assign-All/Clear-All checkbox
        ui.spacing_mut().scroll = egui::style::ScrollStyle::solid();
        let header_h = 28.0;
        let row_h = 28.0;
        let check_w = 32.0;
        let scroll_w = ui.spacing().scroll.allocated_width();
        let table_w = (ui.available_width() - scroll_w - 2.0).max(120.0);
        let cols_w = (table_w - check_w).max(40.0);
        let widths = [
            cols_w * 0.28, // Server
            cols_w * 0.32, // Address
            cols_w * 0.17, // Folder
            cols_w * 0.23, // VPN Route
        ];

        let all_matching_assigned =
            !matching_indices.is_empty() && assigned_matching.len() == matching_indices.len();
        let mut master_assigned = all_matching_assigned;

        let (header_rect, _) = ui.allocate_exact_size(vec2(table_w, header_h), Sense::hover());
        theme::band(ui, header_rect, t.bar, Some(t.border));

        let check_cell = egui::Rect::from_min_size(header_rect.min, vec2(check_w, header_h));
        let mut check_ui = ui.new_child(
            egui::UiBuilder::new()
                .id_salt(("vpn-servers-master-check", &target.id))
                .max_rect(check_cell)
                .layout(egui::Layout::centered_and_justified(
                    egui::Direction::LeftToRight,
                )),
        );
        if check_ui
            .add(egui::Checkbox::without_text(&mut master_assigned))
            .on_hover_text(if all_matching_assigned {
                "Unassign all matching servers"
            } else {
                "Assign all matching servers"
            })
            .changed()
        {
            if master_assigned {
                action = VpnUiAction::AssignServers {
                    indices: matching_indices.clone(),
                    vpn_id: Some(target.id.clone()),
                };
            } else if !assigned_matching.is_empty() {
                action = VpnUiAction::AssignServers {
                    indices: assigned_matching,
                    vpn_id: None,
                };
            }
        }

        let mut col_x = header_rect.left() + check_w;
        for ((column, label), col_w) in ServerSort::COLUMNS.into_iter().zip(widths) {
            let cell =
                egui::Rect::from_min_size(pos2(col_x, header_rect.top()), vec2(col_w, header_h));
            ui.painter()
                .vline(cell.left(), cell.y_range(), Stroke::new(1.0_f32, t.border));
            let resp = ui.interact(
                cell,
                ui.scope_id().with(("vpn-srv-col", label)),
                Sense::click(),
            );
            let active = self.server_sort == column;
            if resp.hovered() {
                theme::band(ui, cell.shrink(1.0), t.hover, None);
            }
            if active {
                ui.painter().hline(
                    cell.x_range(),
                    cell.bottom() - 1.0,
                    Stroke::new(2.0_f32, t.accent),
                );
            }
            let title_text = tr(ui, label);
            let display = if active {
                format!(
                    "{title_text} {}",
                    if self.server_descending { "↓" } else { "↑" }
                )
            } else {
                title_text.to_owned()
            };
            theme::label(
                ui,
                cell.shrink2(vec2(8.0, 0.0)),
                &display,
                t.chrome_font(11.5),
                if active { t.text } else { t.muted },
                Align2::LEFT_CENTER,
            );
            if resp.clicked() {
                if self.server_sort == column {
                    self.server_descending = !self.server_descending;
                } else {
                    self.server_sort = column;
                    self.server_descending = false;
                }
                self.reset_server_scroll = true;
            }
            col_x += col_w;
        }

        let mut scroll = egui::ScrollArea::vertical()
            .id_salt(("vpn-assign-server-rows", &target.id))
            .max_height(ui.available_height().max(0.0))
            .min_scrolled_height(0.0)
            .auto_shrink([false, false])
            .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysVisible);
        if std::mem::take(&mut self.reset_server_scroll) {
            scroll = scroll.vertical_scroll_offset(0.0);
        }
        scroll.show_rows(ui, row_h, rows.len(), |ui, range| {
            ui.spacing_mut().item_spacing.y = 0.0;
            for row in &rows[range] {
                let mut checked = row.assigned_here;
                let (row_rect, row_resp) =
                    ui.allocate_exact_size(vec2(table_w, row_h), Sense::click());
                if checked {
                    ui.painter().rect_filled(row_rect, 0.0, t.panel);
                } else if row_resp.hovered() {
                    ui.painter().rect_filled(row_rect, 0.0, t.bar);
                }
                ui.painter().hline(
                    row_rect.x_range(),
                    row_rect.bottom() - 0.5,
                    Stroke::new(1.0_f32, t.border.gamma_multiply(0.45)),
                );

                let r_check = egui::Rect::from_min_size(row_rect.min, vec2(check_w, row_h));
                let mut cb_ui = ui.new_child(
                    egui::UiBuilder::new()
                        .id_salt(("vpn-srv-cb", row.index))
                        .max_rect(r_check)
                        .layout(egui::Layout::centered_and_justified(
                            egui::Direction::LeftToRight,
                        )),
                );
                let cb_changed = cb_ui
                    .add(egui::Checkbox::without_text(&mut checked))
                    .changed();

                let mut x = row_rect.left() + check_w;
                let cell_rect = |x: &mut f32, w: f32| {
                    let r = egui::Rect::from_min_size(pos2(*x, row_rect.top()), vec2(w, row_h));
                    *x += w;
                    r
                };
                let name_cell = cell_rect(&mut x, widths[0]);
                let addr_cell = cell_rect(&mut x, widths[1]);
                let folder_cell = cell_rect(&mut x, widths[2]);
                let route_cell = cell_rect(&mut x, widths[3]);

                table_cell_label(
                    ui,
                    name_cell,
                    &row.name,
                    t.chrome_font(12.0),
                    t.text,
                    &row.name,
                );
                table_cell_label(
                    ui,
                    addr_cell,
                    &row.address,
                    egui::FontId::monospace(11.5),
                    t.muted,
                    &row.address,
                );
                table_cell_label(
                    ui,
                    folder_cell,
                    &row.folder,
                    t.chrome_font(12.0),
                    t.muted,
                    &row.folder,
                );
                let route_color = if row.assigned_here {
                    t.green
                } else if row.other_vpn.is_some() {
                    t.yellow
                } else {
                    t.muted
                };
                table_cell_label(
                    ui,
                    route_cell,
                    &row.route_label,
                    t.chrome_font(12.0),
                    route_color,
                    &row.route_label,
                );

                if cb_changed {
                    action = VpnUiAction::AssignServers {
                        indices: vec![row.index],
                        vpn_id: checked.then(|| target.id.clone()),
                    };
                } else if row_resp.clicked() {
                    let next = !row.assigned_here;
                    action = VpnUiAction::AssignServers {
                        indices: vec![row.index],
                        vpn_id: next.then(|| target.id.clone()),
                    };
                }
            }
        });

        action
    }

    fn build_server_rows(
        &self,
        target_vpn_id: &str,
        vpn_profiles: &[VpnProfile],
        sessions: &[Profile],
    ) -> Vec<ServerRow> {
        let mut vpn_names: HashMap<&str, &str> = HashMap::with_capacity(vpn_profiles.len());
        for p in vpn_profiles {
            vpn_names.insert(p.id.as_str(), p.name.as_str());
        }
        let query = self.server_query.to_lowercase();
        let mut rows: Vec<ServerRow> = sessions
            .iter()
            .enumerate()
            .filter_map(|(index, session)| {
                let route = session.network_route()?;
                let address = session.subtitle();
                let folder = session.folder.clone().unwrap_or_else(|| "—".into());
                let assigned_here =
                    matches!(route, ConnectionRoute::Profile(id) if id == target_vpn_id);
                let other_vpn = match route {
                    ConnectionRoute::Profile(other_id) if other_id != target_vpn_id => {
                        vpn_names.get(other_id.as_str()).map(|&n| n.to_owned())
                    }
                    _ => None,
                };
                let route_label = if assigned_here {
                    "Assigned".to_owned()
                } else if let Some(other) = &other_vpn {
                    other.clone()
                } else {
                    "Direct".to_owned()
                };
                let search = format!("{} {} {} {}", session.name, address, folder, route_label)
                    .to_lowercase();
                if !query.split_whitespace().all(|word| search.contains(word)) {
                    return None;
                }
                Some(ServerRow {
                    index,
                    name: session.name.clone(),
                    address,
                    folder,
                    assigned_here,
                    other_vpn,
                    route_label,
                })
            })
            .collect();

        rows.sort_unstable_by(|a, b| {
            let order = match self.server_sort {
                ServerSort::Name => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
                ServerSort::Address => a.address.cmp(&b.address),
                ServerSort::Folder => a.folder.to_lowercase().cmp(&b.folder.to_lowercase()),
                ServerSort::Route => a.assigned_here.cmp(&b.assigned_here).reverse().then(
                    a.route_label
                        .to_lowercase()
                        .cmp(&b.route_label.to_lowercase()),
                ),
            }
            .then(a.name.cmp(&b.name));
            if self.server_descending {
                order.reverse()
            } else {
                order
            }
        });
        rows
    }

    fn show_add(&mut self, ui: &mut egui::Ui, t: Theme) -> VpnUiAction {
        use crate::i18n::tr;

        let mut action = VpnUiAction::None;

        ui.horizontal(|ui| {
            ui.heading(tr(ui, "Add VPN / Proxy Profile"));
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                if ui.button(tr(ui, "Back")).clicked() {
                    self.view = View::Profiles;
                }
            });
        });
        ui.separator();
        ui.add_space(6.0);

        let prev_mode = self.add.mode;
        self.add.mode = mode_tabs(ui, t, self.add.mode);
        if self.add.mode != prev_mode {
            self.add.error = None;
            self.add.raw_config = Zeroizing::new(String::new());
            self.add.loaded_file = None;
            if self.add.mode == AddMode::Socks5 && self.add.port == "8080" {
                self.add.port = "1080".into();
            } else if self.add.mode == AddMode::HttpProxy && self.add.port == "1080" {
                self.add.port = "8080".into();
            }
        }

        ui.add_space(12.0);
        egui::ScrollArea::vertical()
            .id_salt("vpn-add-body")
            .max_height((ui.available_height() - 40.0).max(120.0))
            .auto_shrink([false, false])
            .show(ui, |ui| {
                form_field(ui, t, "Profile Name", &mut self.add.name, "e.g. Work VPN", false);
                ui.add_space(12.0);

                match self.add.mode {
                    AddMode::WireGuard => {
                        ui.horizontal(|ui| {
                            if ui.button(tr(ui, "Import .conf File…")).clicked()
                                && let Some(path) = rfd::FileDialog::new()
                                    .set_title("Import WireGuard configuration")
                                    .add_filter("WireGuard Config", &["conf"])
                                    .pick_file()
                            {
                                match std::fs::read_to_string(&path) {
                                    Ok(contents) => {
                                        let file_name = path
                                            .file_name()
                                            .and_then(|s| s.to_str())
                                            .unwrap_or("config.conf")
                                            .to_owned();
                                        if self.add.name.trim().is_empty()
                                            && let Some(stem) =
                                                path.file_stem().and_then(|s| s.to_str())
                                        {
                                            self.add.name = stem.to_owned();
                                        }
                                        self.add.raw_config = Zeroizing::new(contents);
                                        self.add.loaded_file = Some(file_name);
                                        self.add.error = None;
                                    }
                                    Err(err) => {
                                        self.add.error = Some(format!("Could not read file: {err}"))
                                    }
                                }
                            }
                            if let Some(file) = &self.add.loaded_file {
                                ui.colored_label(t.green, file);
                            } else if !self.add.raw_config.trim().is_empty() {
                                ui.colored_label(t.green, "Configuration ready");
                            }
                        });
                        ui.add_space(8.0);
                        ui.collapsing(tr(ui, "Paste configuration manually"), |ui| {
                            egui::ScrollArea::vertical()
                                .id_salt("wg-conf-scroll")
                                .max_height(130.0)
                                .show(ui, |ui| {
                                    ui.add(
                                        egui::TextEdit::multiline(&mut *self.add.raw_config)
                                            .desired_width(f32::INFINITY)
                                            .desired_rows(6)
                                            .code_editor()
                                            .hint_text("[Interface]\nPrivateKey = ...\nAddress = 10.0.0.2/32\n\n[Peer]\nPublicKey = ...\nEndpoint = vpn.example.com:51820"),
                                    );
                                });
                        });
                    }
                    AddMode::OpenVpn => {
                        ui.horizontal(|ui| {
                            if ui.button(tr(ui, "Import .ovpn File…")).clicked()
                                && let Some(path) = rfd::FileDialog::new()
                                    .set_title("Import OpenVPN configuration")
                                    .add_filter("OpenVPN Config", &["ovpn", "conf"])
                                    .pick_file()
                            {
                                match std::fs::read_to_string(&path) {
                                    Ok(contents) => {
                                        let file_name = path
                                            .file_name()
                                            .and_then(|s| s.to_str())
                                            .unwrap_or("config.ovpn")
                                            .to_owned();
                                        if self.add.name.trim().is_empty()
                                            && let Some(stem) =
                                                path.file_stem().and_then(|s| s.to_str())
                                        {
                                            self.add.name = stem.to_owned();
                                        }
                                        self.add.raw_config = Zeroizing::new(contents);
                                        self.add.loaded_file = Some(file_name);
                                        self.add.error = None;
                                    }
                                    Err(err) => {
                                        self.add.error = Some(format!("Could not read file: {err}"))
                                    }
                                }
                            }
                            if let Some(file) = &self.add.loaded_file {
                                ui.colored_label(t.green, file);
                            } else if !self.add.raw_config.trim().is_empty() {
                                ui.colored_label(t.green, "Configuration ready");
                            }
                        });
                        ui.add_space(12.0);
                        equal_pair(
                            ui,
                            |ui| {
                                form_field(
                                    ui,
                                    t,
                                    "Username (optional)",
                                    &mut self.add.username,
                                    "Optional",
                                    false,
                                )
                            },
                            |ui| {
                                form_field(
                                    ui,
                                    t,
                                    "Password (optional)",
                                    &mut self.add.password,
                                    "Optional",
                                    true,
                                )
                            },
                        );
                        ui.add_space(8.0);
                        ui.collapsing(tr(ui, "Paste configuration manually"), |ui| {
                            egui::ScrollArea::vertical()
                                .id_salt("ovpn-conf-scroll")
                                .max_height(120.0)
                                .show(ui, |ui| {
                                    ui.add(
                                        egui::TextEdit::multiline(&mut *self.add.raw_config)
                                            .desired_width(f32::INFINITY)
                                            .desired_rows(5)
                                            .code_editor()
                                            .hint_text("remote vpn.example.com 1194\nproto udp\n<ca>...</ca>"),
                                    );
                                });
                        });
                    }
                    AddMode::Socks5 | AddMode::HttpProxy => {
                        field_pair(
                            ui,
                            110.0,
                            |ui| form_field(ui, t, "Host", &mut self.add.host, "127.0.0.1", false),
                            |ui| form_field(ui, t, "Port", &mut self.add.port, "1080", false),
                        );
                        ui.add_space(12.0);
                        equal_pair(
                            ui,
                            |ui| {
                                form_field(
                                    ui,
                                    t,
                                    "Username (optional)",
                                    &mut self.add.username,
                                    "Optional",
                                    false,
                                )
                            },
                            |ui| {
                                form_field(
                                    ui,
                                    t,
                                    "Password (optional)",
                                    &mut self.add.password,
                                    "Optional",
                                    true,
                                )
                            },
                        );
                    }
                }

                if let Some(error) = &self.add.error {
                    ui.add_space(8.0);
                    ui.colored_label(t.red, error);
                }
            });

        ui.separator();
        ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                let primary = egui::Button::new(
                    RichText::new(tr(ui, "Add Profile")).color(egui::Color32::WHITE),
                )
                .fill(t.accent);
                if ui.add(primary).clicked() {
                    match self.add.build_profile() {
                        Ok(profile) => {
                            let new_id = profile.id.clone();
                            self.add.clear();
                            self.selected.clear();
                            self.selected.insert(new_id);
                            self.view = View::Profiles;
                            action = VpnUiAction::AddProfile(profile);
                        }
                        Err(err) => self.add.error = Some(err),
                    }
                }
                if ui.button(tr(ui, "Cancel")).clicked() {
                    self.add.error = None;
                    self.view = View::Profiles;
                }
            });
        });

        action
    }

    fn show_confirm_remove(
        &mut self,
        ui: &mut egui::Ui,
        t: Theme,
        vpn_profiles: &[VpnProfile],
        sessions: &[Profile],
    ) -> VpnUiAction {
        use crate::i18n::{format as tr_fmt, tr};

        let targets: Vec<&VpnProfile> = vpn_profiles
            .iter()
            .filter(|p| self.selected.contains(&p.id))
            .collect();
        let affected_servers = sessions
            .iter()
            .filter(|s| {
                matches!(
                    s.network_route(),
                    Some(ConnectionRoute::Profile(id)) if self.selected.contains(id)
                )
            })
            .count();

        ui.heading(tr_fmt(
            ui,
            "Remove {count} VPN profile(s)?",
            &[("count", &targets.len().to_string())],
        ));
        ui.colored_label(
            t.yellow,
            if affected_servers > 0 {
                format!(
                    "{affected_servers} assigned server{} will switch back to direct connections.",
                    if affected_servers == 1 { "" } else { "s" }
                )
            } else {
                tr(
                    ui,
                    "Active tunnels for removed profiles will be disconnected.",
                )
                .to_owned()
            },
        );
        ui.separator();

        egui::ScrollArea::vertical()
            .id_salt("vpn-remove-preview")
            .max_height((ui.available_height() - 40.0).max(0.0))
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for profile in targets.iter().take(5) {
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!("{} [{}]", profile.name, profile.kind_label()))
                                .strong(),
                        )
                        .truncate(),
                    );
                    ui.add(
                        egui::Label::new(
                            RichText::new(profile.summary()).monospace().color(t.muted),
                        )
                        .truncate(),
                    );
                }
                if targets.len() > 5 {
                    ui.label(tr_fmt(
                        ui,
                        "And {count} more",
                        &[("count", &(targets.len() - 5).to_string())],
                    ));
                }
            });

        ui.separator();
        let mut action = VpnUiAction::None;
        ui.horizontal_wrapped(|ui| {
            if ui.button(tr(ui, "Cancel")).clicked() {
                self.view = View::Profiles;
            }
            if ui
                .button(RichText::new(tr(ui, "Remove selected")).color(t.red))
                .clicked()
            {
                let ids: Vec<String> = self.selected.iter().cloned().collect();
                self.selected.clear();
                self.view = View::Profiles;
                action = VpnUiAction::DeleteProfiles(ids);
            }
        });
        action
    }

    fn show_advanced(&mut self, ui: &mut egui::Ui, t: Theme) -> VpnUiAction {
        use crate::i18n::tr;

        let mut action = VpnUiAction::None;
        ui.horizontal(|ui| {
            ui.heading(tr(ui, "VPN Service Settings"));
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                if ui.button(tr(ui, "Back")).clicked() {
                    self.view = View::Profiles;
                }
            });
        });
        ui.separator();
        ui.add_space(8.0);

        ui.horizontal(|ui| {
            ui.label(
                RichText::new(tr(ui, "VPN Service Executable"))
                    .size(11.5)
                    .color(t.muted),
            );
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                if ui.small_button(tr(ui, "Browse…")).clicked()
                    && let Some(path) = rfd::FileDialog::new()
                        .set_title("Select VPN service executable")
                        .pick_file()
                {
                    self.helper_path = path.to_string_lossy().into_owned();
                }
                if !self.helper_path.is_empty() && ui.small_button("Use Automatic").clicked() {
                    self.helper_path.clear();
                }
            });
        });
        ui.add_space(4.0);
        input(ui, t, &mut self.helper_path, "Automatic", false);
        ui.add_space(6.0);
        ui.label(
            RichText::new(tr(
                ui,
                "Leave blank to use the built-in VPN service bundled with RTerm.",
            ))
            .size(11.0)
            .color(t.muted),
        );

        ui.add_space(16.0);
        ui.separator();
        ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                if ui.button(tr(ui, "Save")).clicked() {
                    action = VpnUiAction::SaveHelperPath(self.helper_path.trim().to_owned());
                    self.view = View::Profiles;
                }
                if ui.button(tr(ui, "Cancel")).clicked() {
                    self.view = View::Profiles;
                }
            });
        });
        action
    }
}

struct ProfileRow {
    id: String,
    name: String,
    protocol: &'static str,
    endpoint: String,
    assigned_count: usize,
    status_rank: u8,
    status_text: String,
    status_tooltip: String,
}

struct ServerRow {
    index: usize,
    name: String,
    address: String,
    folder: String,
    assigned_here: bool,
    other_vpn: Option<String>,
    route_label: String,
}

fn table_cell_label(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    text: &str,
    font: egui::FontId,
    color: egui::Color32,
    tooltip: &str,
) {
    let inner = rect.shrink2(vec2(8.0, 0.0));
    theme::label(ui, inner, text, font, color, Align2::LEFT_CENTER);
    if tooltip != text && ui.rect_contains_pointer(rect) {
        ui.interact(
            rect,
            ui.scope_id()
                .with(("cell-tip", rect.min.x.to_bits(), rect.min.y.to_bits())),
            Sense::hover(),
        )
        .on_hover_text(tooltip);
    }
}

fn mode_tabs(ui: &mut egui::Ui, t: Theme, current: AddMode) -> AddMode {
    let width = ui.available_width();
    let height = 28.0;
    let (rect, _) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
    theme::band(ui, rect, t.bar, Some(t.border));

    let seg_w = width / AddMode::ALL.len() as f32;
    let mut selected = current;
    for (idx, mode) in AddMode::ALL.iter().copied().enumerate() {
        let tab = egui::Rect::from_min_size(
            pos2(rect.left() + idx as f32 * seg_w, rect.top()),
            vec2(seg_w, height),
        );
        let response = ui.interact(
            tab,
            ui.scope_id().with(("vpn-mode-tab", idx)),
            Sense::click(),
        );
        if response.clicked() {
            selected = mode;
        }
        let active = selected == mode;
        if active || response.hovered() {
            theme::band(ui, tab, if active { t.hover } else { t.panel }, None);
        }
        if active {
            ui.painter().hline(
                tab.x_range(),
                tab.bottom() - 1.0,
                Stroke::new(2.0_f32, t.accent),
            );
        }
        if idx > 0 {
            ui.painter()
                .vline(tab.left(), tab.y_range(), Stroke::new(1.0_f32, t.border));
        }
        theme::label(
            ui,
            tab,
            mode.label(),
            t.chrome_font(12.0),
            if active { t.text } else { t.muted },
            Align2::CENTER_CENTER,
        );
    }
    selected
}

fn field_pair(
    ui: &mut egui::Ui,
    right_width: f32,
    left: impl FnOnce(&mut egui::Ui),
    right: impl FnOnce(&mut egui::Ui),
) {
    ui.horizontal_top(|ui| {
        let gap = 12.0;
        ui.spacing_mut().item_spacing.x = gap;
        let left_width = (ui.available_width() - right_width - gap).max(120.0);
        let column = egui::Layout::top_down(Align::Min);
        ui.allocate_ui_with_layout(vec2(left_width, 0.0), column, left);
        ui.allocate_ui_with_layout(vec2(right_width, 0.0), column, right);
    });
}

fn equal_pair(
    ui: &mut egui::Ui,
    left: impl FnOnce(&mut egui::Ui),
    right: impl FnOnce(&mut egui::Ui),
) {
    let gap = 12.0;
    let half = ((ui.available_width() - gap) * 0.5).max(120.0);
    field_pair(ui, half, left, right);
}
