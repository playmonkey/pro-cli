//! Application shell: tab strip, theme picker and session restore prompt.

use std::path::PathBuf;
use std::time::Duration;

use eframe::egui::{self, Align2, Color32};

use crate::session::{self, SavedSession, SavedTab, SshProfile};
use crate::terminal::{self, LaunchCommand, ShellKind, Terminal};
use crate::themes;

const MAX_TABS: usize = 32;
const DEFAULT_ROWS: u16 = 24;
const DEFAULT_COLS: u16 = 80;

fn estimate_grid(width: f32, height: f32, font_size: f32) -> (u16, u16) {
    let cell_w = (font_size * 0.62).max(1.0);
    let cell_h = (font_size * 1.25).max(1.0);
    let chrome_h = 120.0;
    let pad = 12.0;
    let cols = ((width - pad) / cell_w).floor().clamp(20.0, 1000.0) as u16;
    let rows = ((height - chrome_h - pad) / cell_h).floor().clamp(5.0, 1000.0) as u16;
    (rows, cols)
}

pub struct App {
    tabs: Vec<Terminal>,
    active: usize,
    font_size: f32,
    new_shell: ShellKind,
    focus_next_terminal: bool,
    saved_session: Option<SavedSession>,
    show_restore: bool,
    dirty: bool,
    session_path: Option<PathBuf>,
    status: Option<String>,
    first_frame: bool,
    ssh_profiles: Vec<SshProfile>,
    show_ssh_manager: bool,
    ssh_name: String,
    ssh_host: String,
    ssh_user: String,
    ssh_port: String,
    ssh_args: String,
    next_session_id: usize,
    last_rows: u16,
    last_cols: u16,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        cc.egui_ctx.set_visuals(egui::Visuals::dark());

        let session_path = session::session_path();
        let saved_session = session_path.as_deref().and_then(session::load);
        let font_size = saved_session
            .as_ref()
            .map(|s| s.font_size)
            .unwrap_or(session::DEFAULT_FONT_SIZE)
            .clamp(session::MIN_FONT_SIZE, session::MAX_FONT_SIZE);

        let has_saved_tabs = saved_session.as_ref().is_some_and(|s| !s.tabs.is_empty());

        let ssh_profiles = saved_session
            .as_ref()
            .map(|s| s.ssh_profiles.clone())
            .unwrap_or_default();

        let (init_cols, init_rows) = estimate_grid(1100.0, 720.0, font_size);
        let mut app = App {
            tabs: Vec::new(),
            active: 0,
            font_size,
            new_shell: ShellKind::Cmd,
            focus_next_terminal: true,
            saved_session,
            show_restore: has_saved_tabs,
            dirty: false,
            session_path,
            status: None,
            first_frame: true,
            ssh_profiles,
            show_ssh_manager: false,
            ssh_name: String::new(),
            ssh_host: String::new(),
            ssh_user: String::new(),
            ssh_port: "22".to_string(),
            ssh_args: String::new(),
            next_session_id: 1,
            last_rows: init_rows,
            last_cols: init_cols,
        };

        if !app.show_restore {
            app.add_tab();
        }
        app
    }

    fn add_tab(&mut self) {
        if self.tabs.len() >= MAX_TABS {
            self.status = Some(format!("Maximum of {MAX_TABS} tabs reached."));
            return;
        }
        let theme = self
            .tabs
            .get(self.active)
            .map(|t| t.theme)
            .unwrap_or(themes::DEFAULT_THEME);
        let shell = self.new_shell;
        let title = terminal::default_title(shell, self.tabs.len());
        let cwd = session::home_dir();
        self.spawn_tab(title, theme, cwd, shell);
    }

    fn spawn_tab(&mut self, title: String, theme: usize, cwd: PathBuf, shell: ShellKind) -> bool {
        let session_id = self.next_session_id;
        self.next_session_id += 1;
        let command = shell.launch_command();
        match Terminal::new_with_command_sized(
            title,
            session_id,
            theme,
            cwd.clone(),
            shell,
            command,
            self.last_rows,
            self.last_cols,
        ) {
            Ok(tab) => {
                self.tabs.push(tab);
                self.active = self.tabs.len() - 1;
                self.focus_next_terminal = true;
                self.dirty = true;
                self.status = None;
                true
            }
            Err(err) => {
                self.status = Some(format!("Could not start {}: {err}", shell.label()));
                false
            }
        }
    }

    fn spawn_ssh_tab(&mut self, profile: SshProfile) {
        if self.tabs.len() >= MAX_TABS {
            self.status = Some(format!("Maximum of {MAX_TABS} tabs reached."));
            return;
        }
        let theme = self
            .tabs
            .get(self.active)
            .map(|t| t.theme)
            .unwrap_or(themes::DEFAULT_THEME);
        let shell = self.new_shell;
        let cwd = session::home_dir();
        let title = if profile.name.trim().is_empty() { profile.host.clone() } else { profile.name.clone() };
        let mut args = Vec::new();
        if profile.port != 0 && profile.port != 22 {
            args.push("-p".to_string());
            args.push(profile.port.to_string());
        }
        if !profile.extra_args.trim().is_empty() {
            args.extend(profile.extra_args.split_whitespace().map(|s| s.to_string()));
        }
        let target = if profile.user.trim().is_empty() {
            profile.host.clone()
        } else {
            format!("{}@{}", profile.user.trim(), profile.host.trim())
        };
        args.push(target);
        let launch = LaunchCommand {
            program: terminal::ssh_program(),
            args,
            label: "SSH".to_string(),
        };
        let session_id = self.next_session_id;
        self.next_session_id += 1;
        match Terminal::new_with_command_sized(title, session_id, theme, cwd, shell, launch, self.last_rows, self.last_cols) {
            Ok(mut tab) => {
                tab.ssh = Some(profile);
                self.tabs.push(tab);
                self.active = self.tabs.len() - 1;
                self.focus_next_terminal = true;
                self.dirty = true;
                self.status = None;
            }
            Err(err) => {
                self.status = Some(format!("Could not start SSH: {err}"));
            }
        }
    }

    fn close_tab(&mut self, index: usize) {
        if index >= self.tabs.len() {
            return;
        }
        self.tabs.remove(index);
        if self.tabs.is_empty() {
            self.active = 0;
        } else if self.active >= self.tabs.len() {
            self.active = self.tabs.len() - 1;
        }
        self.focus_next_terminal = true;
        self.dirty = true;
    }

    fn restore_saved(&mut self) {
        self.show_restore = false;
        let Some(saved) = self.saved_session.take() else {
            return;
        };

        self.ssh_profiles = saved.ssh_profiles.clone();
        self.tabs.clear();
        let mut restored = false;
        for tab in saved.tabs {
            let theme = themes::index_of(&tab.theme);
            let shell = ShellKind::from_id(&tab.shell).unwrap_or(ShellKind::Cmd);
            let cwd = session::validate_dir(&tab.cwd).unwrap_or_else(session::home_dir);
            if !tab.ssh_host.trim().is_empty() {
                let profile = SshProfile {
                    name: tab.title.clone(),
                    host: tab.ssh_host.clone(),
                    user: tab.ssh_user.clone(),
                    port: if tab.ssh_port == 0 { 22 } else { tab.ssh_port },
                    extra_args: tab.ssh_args.clone(),
                };
                let before = self.tabs.len();
                self.spawn_ssh_tab(profile);
                if self.tabs.len() > before {
                    if let Some(t) = self.tabs.last_mut() {
                        t.theme = theme;
                        t.cwd = cwd;
                        t.shell = shell;
                        t.history = tab.history.clone();
                    }
                    restored = true;
                }
            } else if self.spawn_tab(tab.title.clone(), theme, cwd.clone(), shell) {
                if let Some(t) = self.tabs.last_mut() {
                    t.history = tab.history.clone();
                }
                restored = true;
            }
        }

        if restored {
            self.active = 0;
        } else {
            self.add_tab();
        }
        self.focus_next_terminal = true;
    }

    fn save_now(&mut self) {
        let Some(path) = self.session_path.clone() else {
            return;
        };
        let tabs: Vec<SavedTab> = self
            .tabs
            .iter()
            .take(MAX_TABS)
            .map(|tab| {
                let ssh = tab.ssh.clone().unwrap_or_default();
                SavedTab {
                    title: tab.title.clone(),
                    theme: themes::THEMES[themes::clamp_index(tab.theme)]
                        .name
                        .to_string(),
                    shell: tab.shell.id().to_string(),
                    cwd: tab.cwd.to_string_lossy().into_owned(),
                    ssh_host: ssh.host,
                    ssh_user: ssh.user,
                    ssh_port: ssh.port,
                    ssh_args: ssh.extra_args,
                    history: tab.history.clone(),
                }
            })
            .collect();

        let saved = SavedSession {
            version: 1,
            font_size: self.font_size,
            tabs,
            ssh_profiles: self.ssh_profiles.clone(),
        };

        match session::save(&path, &saved) {
            Ok(()) => {
                if self
                    .status
                    .as_deref()
                    .is_some_and(|s| s.starts_with("Could not save"))
                {
                    self.status = None;
                }
            }
            Err(err) => self.status = Some(format!("Could not save session: {err}")),
        }
    }

    fn shortcuts(&mut self, ctx: &egui::Context) {
        let mut new_tab = false;
        let mut close_tab = false;
        let mut next_tab = false;
        ctx.input_mut(|i| {
            if i.consume_shortcut(&egui::KeyboardShortcut::new(
                egui::Modifiers::CTRL | egui::Modifiers::SHIFT,
                egui::Key::T,
            )) {
                new_tab = true;
            }
            if i.consume_shortcut(&egui::KeyboardShortcut::new(
                egui::Modifiers::CTRL | egui::Modifiers::SHIFT,
                egui::Key::W,
            )) {
                close_tab = true;
            }
            if i.consume_shortcut(&egui::KeyboardShortcut::new(
                egui::Modifiers::CTRL,
                egui::Key::Tab,
            )) {
                next_tab = true;
            }
        });

        if new_tab {
            self.add_tab();
        }
        if close_tab && !self.tabs.is_empty() {
            self.close_tab(self.active);
        }
        if next_tab && self.tabs.len() > 1 {
            self.active = (self.active + 1) % self.tabs.len();
            self.focus_next_terminal = true;
        }
    }

    fn restore_prompt(&mut self, ctx: &egui::Context) {
        if !self.show_restore {
            return;
        }
        let count = self.saved_session.as_ref().map_or(0, |s| s.tabs.len());

        let mut restore = false;
        let mut fresh = false;

        egui::Window::new("Restore previous session?")
            .collapsible(false)
            .resizable(false)
            .movable(false)
            .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.label(format!(
                    "Your last session had {count} console tab(s).\nWhat would you like to do?"
                ));
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if ui.button(format!("Restore {count} tab(s)")).clicked() {
                        restore = true;
                    }
                    if ui.button("Start fresh").clicked() {
                        fresh = true;
                    }
                });
            });

        if restore {
            self.restore_saved();
        } else if fresh {
            self.show_restore = false;
            self.saved_session = None;
            self.add_tab();
        }
    }

    fn ssh_manager(&mut self, ctx: &egui::Context) {
        if !self.show_ssh_manager {
            return;
        }
        let mut open = self.show_ssh_manager;
        egui::Window::new("SSH Sessions")
            .open(&mut open)
            .resizable(true)
            .default_width(420.0)
            .show(ctx, |ui| {
                ui.label("Saved SSH sessions (stored locally). Launch opens in a new tab.");
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.label("Name");
                    ui.text_edit_singleline(&mut self.ssh_name);
                });
                ui.horizontal(|ui| {
                    ui.label("User");
                    ui.text_edit_singleline(&mut self.ssh_user);
                    ui.label("Host");
                    ui.text_edit_singleline(&mut self.ssh_host);
                });
                ui.horizontal(|ui| {
                    ui.label("Port");
                    ui.add(egui::TextEdit::singleline(&mut self.ssh_port).desired_width(60.0));
                    ui.label("Extra args");
                    ui.text_edit_singleline(&mut self.ssh_args);
                });
                ui.horizontal(|ui| {
                    if ui.button("Add / Save").clicked() {
                        let host = self.ssh_host.trim().to_string();
                        if host.is_empty() {
                            self.status = Some("SSH host is required.".to_string());
                        } else {
                            let port = self.ssh_port.trim().parse::<u16>().unwrap_or(22);
                            let mut name = self.ssh_name.trim().to_string();
                            let user = self.ssh_user.trim().to_string();
                            if name.is_empty() {
                                name = if user.is_empty() { host.clone() } else { format!("{user}@{host}") };
                            }
                            let profile = SshProfile {
                                name,
                                host,
                                user,
                                port,
                                extra_args: self.ssh_args.trim().to_string(),
                            };
                            if let Some(existing) = self.ssh_profiles.iter_mut().find(|p| p.name == profile.name) {
                                *existing = profile;
                            } else {
                                self.ssh_profiles.push(profile);
                            }
                            self.dirty = true;
                            self.status = None;
                        }
                    }
                    if ui.button("Clear").clicked() {
                        self.ssh_name.clear();
                        self.ssh_host.clear();
                        self.ssh_user.clear();
                        self.ssh_port = "22".to_string();
                        self.ssh_args.clear();
                    }
                });

                ui.separator();
                if self.ssh_profiles.is_empty() {
                    ui.label("No saved SSH sessions.");
                } else {
                    let mut launch: Option<SshProfile> = None;
                    let mut remove: Option<usize> = None;
                    let mut load: Option<SshProfile> = None;
                    for (i, p) in self.ssh_profiles.iter().enumerate() {
                        ui.horizontal(|ui| {
                            let label = if p.user.is_empty() { p.host.clone() } else { format!("{}@{}", p.user, p.host) };
                            ui.label(&p.name);
                            ui.colored_label(Color32::from_rgb(0xAA, 0xAA, 0xAA), label);
                            if ui.button("Launch").clicked() {
                                launch = Some(p.clone());
                            }
                            if ui.button("Edit").clicked() {
                                load = Some(p.clone());
                            }
                            if ui.button("Delete").clicked() {
                                remove = Some(i);
                            }
                        });
                    }
                    if let Some(p) = load {
                        self.ssh_name = p.name;
                        self.ssh_host = p.host;
                        self.ssh_user = p.user;
                        self.ssh_port = p.port.to_string();
                        self.ssh_args = p.extra_args;
                    }
                    if let Some(i) = remove {
                        self.ssh_profiles.remove(i);
                        self.dirty = true;
                    }
                    if let Some(p) = launch {
                        self.spawn_ssh_tab(p);
                    }
                }
            });
        self.show_ssh_manager = open;
    }

    fn tab_display_title(tab: &Terminal) -> String {
        let mut parts: Vec<String> = Vec::new();
        parts.push(format!("#{}", tab.session_id));
        if let Some(ssh) = &tab.ssh {
            parts.push("ssh".to_string());
            let host = if ssh.user.trim().is_empty() { ssh.host.clone() } else { format!("{}@{}", ssh.user.trim(), ssh.host.trim()) };
            parts.push(host);
        } else {
            parts.push(tab.shell.label().to_string());
        }
        parts.push(shorten_path(&tab.cwd));
        parts.join(" | ")
    }

    fn top_panel(&mut self, ui: &mut egui::Ui) {
        egui::Panel::top("toolbar").show(ui, |ui| {
            ui.add_space(4.0);

            ui.horizontal(|ui| {
                ui.heading("MultiTab Console");
                ui.separator();
                if ui.button("+ New tab").clicked() {
                    self.add_tab();
                }
                if ui.button("Close tab").clicked() && !self.tabs.is_empty() {
                    self.close_tab(self.active);
                }
                ui.separator();
                if ui.button("SSH Manager").clicked() {
                    self.show_ssh_manager = !self.show_ssh_manager;
                }
                for (i, profile) in self.ssh_profiles.clone().iter().enumerate() {
                    let label = if profile.name.trim().is_empty() { profile.host.clone() } else { profile.name.clone() };
                    if ui.button(format!("SSH: {}", label)).clicked() {
                        self.spawn_ssh_tab(profile.clone());
                    }
                    if ui.small_button("x").on_hover_text("Remove SSH profile").clicked() {
                        self.ssh_profiles.remove(i);
                        self.dirty = true;
                        break;
                    }
                }
            });

            ui.horizontal(|ui| {
                if let Some(tab) = self.tabs.get_mut(self.active) {
                    ui.label("Theme:");
                    let mut selected = tab.theme;
                    let current_name = themes::THEMES[themes::clamp_index(selected)].name;
                    egui::ComboBox::from_id_salt("theme_combo")
                        .selected_text(current_name)
                        .show_ui(ui, |ui| {
                            for (index, theme) in themes::THEMES.iter().enumerate() {
                                ui.selectable_value(&mut selected, index, theme.name);
                            }
                        });
                    if selected != tab.theme {
                        tab.theme = selected;
                        self.dirty = true;
                        self.focus_next_terminal = true;
                    }
                    ui.separator();
                    ui.label(format!("Shell: {}", tab.shell.label()));
                } else {
                    ui.label("No tab selected");
                }

                ui.separator();
                ui.label("New tabs use:");
                let previous_shell = self.new_shell;
                egui::ComboBox::from_id_salt("shell_combo")
                    .selected_text(self.new_shell.label())
                    .show_ui(ui, |ui| {
                        for shell in ShellKind::ALL {
                            ui.selectable_value(&mut self.new_shell, shell, shell.label());
                        }
                    });
                if previous_shell != self.new_shell {
                    self.focus_next_terminal = true;
                }

                ui.separator();
                ui.label("Font:");
                if ui.small_button("-").clicked() {
                    self.font_size = (self.font_size - 1.0)
                        .clamp(session::MIN_FONT_SIZE, session::MAX_FONT_SIZE);
                    self.dirty = true;
                    self.focus_next_terminal = true;
                }
                if ui.small_button("+").clicked() {
                    self.font_size = (self.font_size + 1.0)
                        .clamp(session::MIN_FONT_SIZE, session::MAX_FONT_SIZE);
                    self.dirty = true;
                    self.focus_next_terminal = true;
                }

                let has_saved = self
                    .saved_session
                    .as_ref()
                    .is_some_and(|s| !s.tabs.is_empty());
                if has_saved && ui.button("Restore last session").clicked() {
                    self.show_restore = true;
                }
            });

            if let Some(status) = &self.status {
                ui.colored_label(Color32::from_rgb(0xE0, 0x6C, 0x75), status);
            }

            ui.add_space(2.0);
            egui::ScrollArea::horizontal()
                .id_salt("tab_strip")
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        let mut select: Option<usize> = None;
                        let mut close: Option<usize> = None;

                        for index in 0..self.tabs.len() {
                            let (title, exited, theme_idx) = {
                                let tab = &self.tabs[index];
                                (Self::tab_display_title(tab), tab.is_exited(), tab.theme)
                            };
                            let label = if exited {
                                format!("{title} (closed)")
                            } else {
                                title
                            };

                            let is_active = self.active == index;
                            let accent = themes::THEMES[themes::clamp_index(theme_idx)].ansi[4];

                            // Always readable: inactive tabs use a neutral dark
                            // chip with light text; the active tab is a solid
                            // accent chip with contrasting text and a border.
                            let (fill, text_color, stroke) = if is_active {
                                (
                                    accent,
                                    readable_text_on(accent),
                                    egui::Stroke::new(1.5, Color32::WHITE.gamma_multiply(0.75)),
                                )
                            } else {
                                (
                                    Color32::from_rgb(0x36, 0x36, 0x3C),
                                    Color32::from_rgb(0xE8, 0xE8, 0xEC),
                                    egui::Stroke::new(1.0, Color32::from_rgb(0x22, 0x22, 0x26)),
                                )
                            };

                            let mut text = egui::RichText::new(label).color(text_color).size(14.0);
                            if is_active {
                                text = text.strong();
                            }
                            if exited {
                                text = text.italics();
                            }

                            let tab_button = egui::Button::new(text)
                                .fill(fill)
                                .stroke(stroke)
                                .corner_radius(4.0)
                                .min_size(egui::Vec2::new(96.0, 24.0));
                            if ui.add(tab_button).clicked() {
                                select = Some(index);
                            }

                            let close_color = if is_active {
                                text_color
                            } else {
                                Color32::from_rgb(0xC8, 0xC8, 0xD0)
                            };
                            let close_button = egui::Button::new(
                                egui::RichText::new("×").color(close_color).size(16.0),
                            )
                            .frame(false)
                            .min_size(egui::Vec2::splat(18.0));
                            if ui
                                .add(close_button)
                                .on_hover_text("Close this tab")
                                .clicked()
                            {
                                close = Some(index);
                            }

                            ui.add_space(4.0);
                        }

                        if let Some(index) = select {
                            self.active = index;
                            self.focus_next_terminal = true;
                        }
                        if let Some(index) = close {
                            self.close_tab(index);
                        }
                    });
                });

            ui.add_space(2.0);
        });
    }

    fn bottom_panel(&mut self, ui: &mut egui::Ui) {
        egui::Panel::bottom("status_bar").show(ui, |ui| {
            ui.horizontal(|ui| {
                if let Some(tab) = self.tabs.get(self.active) {
                    ui.label(format!("{} | {}", tab.title, tab.cwd.display()));
                    if tab.is_exited() {
                        ui.separator();
                        ui.colored_label(Color32::from_rgb(0xE0, 0x6C, 0x75), "process exited");
                    }
                } else {
                    ui.label("Ready");
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label("Ctrl+Shift+T new | Ctrl+Shift+W close | Ctrl+Tab switch");
                });
            });
        });
    }

    fn central(&mut self, ui: &mut egui::Ui) {
        let active = self.active;
        let font_size = self.font_size;
        let auto_focus = self.focus_next_terminal;
        let mut term_id = None;

        egui::CentralPanel::default().show(ui, |ui| {
            if self.tabs.is_empty() {
                ui.centered_and_justified(|ui| {
                    ui.label("No open tabs. Use \"+ New tab\" to start a console.");
                });
            } else if let Some(tab) = self.tabs.get_mut(active) {
                let id = ui.make_persistent_id(("terminal", active));
                terminal::show(ui, tab, font_size, auto_focus, id);
                let (rows, cols) = tab.size();
                self.last_rows = rows;
                self.last_cols = cols;
                term_id = Some(id);
            }
        });

        if auto_focus {
            if let Some(id) = term_id {
                let focused = ui.ctx().memory(|mem| mem.has_focus(id));
                if focused {
                    self.focus_next_terminal = false;
                }
            } else {
                self.focus_next_terminal = false;
            }
        }
    }
}

fn readable_text_on(background: Color32) -> Color32 {
    let luminance = 0.299 * f32::from(background.r())
        + 0.587 * f32::from(background.g())
        + 0.114 * f32::from(background.b());
    if luminance > 150.0 {
        Color32::BLACK
    } else {
        Color32::WHITE
    }
}

fn shorten_path(path: &std::path::Path) -> String {
    let s = path.to_string_lossy().to_string();
    let parts: Vec<&str> = s
        .split(['\\', '/'])
        .filter(|p| !p.is_empty())
        .collect();
    if parts.len() <= 3 {
        return s;
    }
    let tail = parts[parts.len()-2..].join("\\");
    if let Some(first) = parts.first() {
        if first.ends_with(':') {
            return format!("{}\\...\\{}", first, tail);
        }
    }
    format!("...\\{}", tail)
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();

        if self.first_frame {
            self.first_frame = false;
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }

        let mut activity = false;
        for tab in &mut self.tabs {
            activity |= tab.poll();
            if tab.take_cwd_changed() {
                self.dirty = true;
            }
            if tab.take_history_changed() {
                self.dirty = true;
            }
        }
        ctx.request_repaint_after(Duration::from_millis(if activity { 8 } else { 33 }));

        let close_requested = ctx.input(|i| i.viewport().close_requested());
        if close_requested {
            self.save_now();
            self.dirty = false;
        }

        self.restore_prompt(&ctx);

        if !self.show_restore {
            self.shortcuts(&ctx);
            self.top_panel(ui);
            self.bottom_panel(ui);
            self.central(ui);
            self.ssh_manager(&ctx);
        }

        if self.dirty {
            self.save_now();
            self.dirty = false;
        }
    }

    fn on_exit(&mut self) {
        self.save_now();
    }
}
