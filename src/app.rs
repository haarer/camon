use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use eframe::egui;

use crate::config::{Camera, Config};
use crate::onvif;
use crate::video::{Frame, VideoReader};

#[derive(PartialEq)]
enum Status {
    Idle,
    Connecting,
    Playing,
    Error(String),
}

struct EditState {
    idx: usize,
    draft: Camera,
    show_password: bool,
}

enum SessionEvent {
    Started(Result<VideoReader, String>),
    Profiles { idx: usize, result: Result<Vec<onvif::Profile>, String> },
    Discovery(Result<Vec<onvif::DiscoveredDevice>, String>),
}

fn pick_profile(profiles: Vec<onvif::Profile>) -> Option<onvif::Profile> {
    profiles
        .iter()
        .find(|p| {
            p.name.to_lowercase().contains("main") || p.token.eq_ignore_ascii_case("1")
        })
        .cloned()
        .or_else(|| profiles.into_iter().next())
}

/// Old plain-RTSP cameras have no ONVIF; point the user at the RTSP-URL override.
fn onvif_hint(e: String) -> String {
    if e.contains("Connection refused") || e.contains("timed out") || e.contains("error sending") {
        format!("{e} — no ONVIF answer; right-click the camera and set an RTSP URL")
    } else {
        e
    }
}

fn resolve_and_start(cam: &Camera) -> Result<VideoReader, String> {
    let url = match &cam.rtsp_url {
        Some(u) => u.clone(),
        None => {
            let token = match &cam.profile_token {
                Some(t) => t.clone(),
                None => {
                    let profiles =
                        onvif::get_profiles(&cam.ip, cam.port, &cam.username, &cam.password)
                            .map_err(onvif_hint)?;
                    pick_profile(profiles)
                        .ok_or("camera reports no media profiles")?
                        .token
                }
            };
            onvif::get_stream_uri(&cam.ip, cam.port, &cam.username, &cam.password, &token)
                .map_err(onvif_hint)?
        }
    };
    VideoReader::start(&url, &cam.username, &cam.password)
}

pub struct CamonApp {
    config: Config,
    config_error: Option<String>,
    selected: usize,

    status: Status,
    session: Option<VideoReader>,
    session_tx: Sender<SessionEvent>,
    session_rx: Receiver<SessionEvent>,
    retry_at: Option<Instant>,
    backoff: Duration,
    texture: Option<egui::TextureHandle>,

    editing: Option<EditState>,
    profiles: Vec<onvif::Profile>,
    profiles_loading: bool,

    discovering: bool,
    discovered: Vec<(onvif::DiscoveredDevice, bool)>,
    discovery_error: Option<String>,
    /// Single source of truth for the dialog: set when a probe result arrives,
    /// cleared by Close/✕/Esc. Visibility is never derived from results.
    discovery_open: bool,
    /// One-line feedback after adding cameras ("2 camera(s) added").
    discovery_note: Option<String>,
    /// Where `save_config` writes; real runs use `Config::path()`, tests override.
    config_path: PathBuf,
}

impl CamonApp {
    pub fn new(_cc: &eframe::CreationContext<'_>) -> Self {
        Self::with_config(Config::load())
    }

    /// Construct from a loaded config; used by `new` and by tests.
    pub(crate) fn with_config((config, config_error): (Config, Option<String>)) -> Self {
        let (session_tx, session_rx) = mpsc::channel();
        let mut app = CamonApp {
            config,
            config_error,
            selected: 0,
            status: Status::Idle,
            session: None,
            session_tx,
            session_rx,
            retry_at: None,
            backoff: Duration::from_secs(1),
            texture: None,
            editing: None,
            profiles: Vec::new(),
            profiles_loading: false,
            discovering: false,
            discovered: Vec::new(),
            discovery_error: None,
            discovery_open: false,
            discovery_note: None,
            config_path: Config::path(),
        };
        if let Some(sel) = app.config.selected
            && sel < app.config.cameras.len()
        {
            app.selected = sel;
            app.start_session();
        }
        app
    }

    fn save_config(&mut self) {
        self.config.selected = Some(self.selected);
        if let Err(e) = self.config.save_at(&self.config_path) {
            self.config_error = Some(format!("save failed: {e}"));
        }
    }

    /// Stop the current stream and open the selected camera again.
    fn start_session(&mut self) {
        self.session = None; // Drop signals the decode thread to stop (detached).
        self.texture = None;
        self.status = Status::Connecting;
        self.retry_at = None;
        let cam = self.config.cameras[self.selected].clone();
        let tx = self.session_tx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(SessionEvent::Started(resolve_and_start(&cam)));
        });
    }

    fn schedule_retry(&mut self, msg: String) {
        let delay = self.backoff;
        self.backoff = (self.backoff * 2).min(Duration::from_secs(30));
        self.retry_at = Some(Instant::now() + delay);
        self.status = Status::Error(msg);
    }

    fn drain_session(&mut self, ctx: &egui::Context) {
        while let Ok(ev) = self.session_rx.try_recv() {
            match ev {
                SessionEvent::Started(Ok(reader)) => self.session = Some(reader),
                SessionEvent::Started(Err(e)) => self.schedule_retry(e),
                SessionEvent::Profiles { idx, result } => {
                    if self.editing.as_ref().map(|e| e.idx) == Some(idx) {
                        self.profiles_loading = false;
                        match result {
                            Ok(ps) => self.profiles = ps,
                            Err(e) => {
                                self.profiles.clear();
                                self.config_error = Some(format!("GetProfiles: {e}"));
                            }
                        }
                    }
                }
                SessionEvent::Discovery(result) => {
                    self.discovering = false;
                    self.discovery_open = true;
                    match result {
                        Ok(devs) => {
                            self.discovered = devs.into_iter().map(|d| (d, true)).collect();
                            self.discovery_error = None;
                        }
                        Err(e) => {
                            self.discovered.clear();
                            self.discovery_error = Some(e);
                        }
                    }
                }
            }
        }

        // Newest frame wins; older ones are discarded (live video, no buffering).
        let mut latest: Option<Frame> = None;
        let mut stream_error: Option<String> = None;
        if let Some(reader) = self.session.as_ref() {
            loop {
                match reader.stream.try_recv() {
                    Ok(Ok(f)) => latest = Some(f),
                    Ok(Err(e)) => {
                        stream_error = Some(e);
                        break;
                    }
                    Err(_) => break,
                }
            }
        }
        if let Some(e) = stream_error {
            self.session = None;
            self.texture = None; // never show a stale frame behind the error
            self.schedule_retry(e);
            latest = None; // frames from the dead session must not repaint
        }
        if let Some(f) = latest {
            let img = egui::ColorImage::from_rgba_unmultiplied(
                [f.width as usize, f.height as usize],
                &f.data,
            );
            self.texture = Some(ctx.load_texture("camon-frame", img, egui::TextureOptions::LINEAR));
            if matches!(self.status, Status::Connecting | Status::Error(_)) {
                self.status = Status::Playing;
                self.backoff = Duration::from_secs(1);
                self.retry_at = None;
            }
        }

        // Reconnect loop.
        if matches!(self.status, Status::Error(_))
            && self.retry_at.is_some_and(|t| Instant::now() >= t)
        {
            if self.config.cameras.is_empty() {
                self.status = Status::Idle;
            } else {
                self.start_session();
            }
        }
    }

    fn start_discovery(&mut self) {
        self.discovering = true;
        self.discovered.clear();
        self.discovery_error = None;
        self.discovery_note = None;
        // Close any leftover dialog; the result event reopens it.
        self.discovery_open = false;
        let tx = self.session_tx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(SessionEvent::Discovery(onvif::discover(4)));
        });
    }

    fn show_main(&mut self, ui: &mut egui::Ui) {
        let rect = ui.available_rect_before_wrap();
        ui.painter().rect_filled(rect, 0.0, egui::Color32::BLACK);

        if let Some(tex) = &self.texture {
            let [tw, th] = tex.size();
            let (tw, th) = (tw as f32, th as f32);
            let scale = (rect.width() / tw).min(rect.height() / th);
            let img_rect = egui::Rect::from_center_size(rect.center(), egui::vec2(tw * scale, th * scale));
            let uv = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
            ui.painter().image(tex.id(), img_rect, uv, egui::Color32::WHITE);
        }

        let text = match &self.status {
            Status::Idle if self.config.cameras.is_empty() => {
                Some("No camera — use Discover or + Add")
            }
            Status::Idle => None,
            Status::Connecting => Some("Connecting…"),
            Status::Playing => None,
            Status::Error(e) => Some(e.as_str()),
        };
        if let Some(msg) = text {
            let text_color = egui::Color32::from_white_alpha(220);
            let rect = ui.painter().text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                msg,
                egui::FontId::proportional(16.0),
                text_color,
            );
            ui.painter()
                .rect_filled(rect.expand(6.0), 4.0, egui::Color32::from_black_alpha(170));
            // Repaint above the backdrop.
            ui.painter().text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                msg,
                egui::FontId::proportional(16.0),
                text_color,
            );
        }

        if let Some(cam) = self.config.cameras.get(self.selected) {
            ui.painter().text(
                rect.left_top() + egui::vec2(8.0, 14.0),
                egui::Align2::LEFT_TOP,
                &cam.name,
                egui::FontId::proportional(14.0),
                egui::Color32::from_white_alpha(200),
            );
        }
        ui.allocate_rect(rect, egui::Sense::hover());
    }

    fn show_sidebar(&mut self, ui: &mut egui::Ui) {
        let mut selected_changed: Option<usize> = None;
        let mut open_editor: Option<usize> = None;
        let mut add_new = false;

        for (i, cam) in self.config.cameras.iter().enumerate() {
            let selected = i == self.selected;
            let resp = ui.selectable_label(selected, &cam.name);
            if resp.clicked() {
                if i == self.selected {
                    open_editor = Some(i); // clicking the already-selected button reconfigures
                } else {
                    selected_changed = Some(i);
                }
            }
            if resp.secondary_clicked() {
                open_editor = Some(i);
            }
            resp.clone().on_hover_text(format!("{}:{}  —  RMB: configure", cam.ip, cam.port));
            // Status dot for the selected camera.
            if selected {
                let color = match self.status {
                    Status::Playing => egui::Color32::from_rgb(60, 200, 60),
                    Status::Connecting => egui::Color32::from_rgb(230, 200, 60),
                    Status::Error(_) => egui::Color32::from_rgb(220, 70, 70),
                    Status::Idle => egui::Color32::GRAY,
                };
                let r = resp.rect;
                ui.painter().circle_filled(
                    r.right_center() - egui::vec2(10.0, 0.0),
                    3.5,
                    color,
                );
            }
        }

        ui.add_space(8.0);
        ui.separator();
        ui.add_space(4.0);
        if ui.button("⟳ Discover cameras").clicked() && !self.discovering {
            self.start_discovery();
        }
        if self.discovering {
            ui.spinner();
            ui.label("Probing (WS-Discovery, 4s)…");
        }
        ui.add_space(4.0);
        if ui.button("+ Add camera").clicked() {
            add_new = true;
        }

        if let Some(i) = selected_changed {
            self.selected = i;
            self.start_session();
            self.save_config();
        }
        if let Some(i) = open_editor {
            self.open_editor(i);
        }
        if add_new {
            self.config.cameras.push(Camera {
                name: "New camera".into(),
                ip: "192.168.1.10".into(),
                port: 80,
                username: "admin".into(),
                password: String::new(),
                profile_token: None,
                rtsp_url: None,
            });
            let idx = self.config.cameras.len() - 1;
            self.save_config();
            self.open_editor(idx);
        }
    }

    fn open_editor(&mut self, idx: usize) {
        self.profiles.clear();
        self.profiles_loading = false;
        self.editing = Some(EditState {
            idx,
            draft: self.config.cameras[idx].clone(),
            show_password: false,
        });
    }

    fn show_editor(&mut self, ctx: &egui::Context) {
        // Take the draft out of self so the window closure can mutate self freely.
        let Some(mut edit) = self.editing.take() else {
            return;
        };
        let idx = edit.idx;
        let cam_name = self.config.cameras[idx].name.clone();
        let mut open = true;
        let mut close = false;
        egui::Window::new(format!("Configure: {cam_name}"))
            .id(egui::Id::unique(("editor", idx)))
            .open(&mut open)
            .resizable(false)
            .show(ctx, |ui| {
                egui::Grid::new("editor_grid").num_columns(2).show(ui, |ui| {
                    ui.label("Name");
                    ui.add(egui::TextEdit::singleline(&mut edit.draft.name).desired_width(220.0));
                    ui.end_row();

                    ui.label("IP / host");
                    ui.add(egui::TextEdit::singleline(&mut edit.draft.ip).desired_width(220.0));
                    ui.end_row();

                    ui.label("ONVIF port");
                    ui.add(egui::DragValue::new(&mut edit.draft.port).range(1..=65535));
                    ui.end_row();

                    ui.label("Username");
                    ui.add(egui::TextEdit::singleline(&mut edit.draft.username).desired_width(220.0));
                    ui.end_row();

                    ui.label("Password");
                    let mut pw =
                        egui::TextEdit::singleline(&mut edit.draft.password).desired_width(180.0);
                    if !edit.show_password {
                        pw = pw.password(true);
                    }
                    ui.add(pw);
                    if ui.button(if edit.show_password { "hide" } else { "show" }).clicked() {
                        edit.show_password = !edit.show_password;
                    }
                    ui.end_row();
                });

                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    let busy = self.profiles_loading;
                    if ui
                        .add_enabled(!busy, egui::Button::new("Fetch profiles (test login)"))
                        .clicked()
                    {
                        self.profiles_loading = true;
                        self.config_error = None;
                        let cam = edit.draft.clone();
                        let tx = self.session_tx.clone();
                        std::thread::spawn(move || {
                            let r =
                                onvif::get_profiles(&cam.ip, cam.port, &cam.username, &cam.password);
                            let _ = tx.send(SessionEvent::Profiles { idx, result: r });
                        });
                    }
                    if self.profiles_loading {
                        ui.spinner();
                    }
                });
                if !self.profiles.is_empty() {
                    ui.label("Stream (ONVIF media profile):");
                    for p in &self.profiles {
                        let cur = edit.draft.profile_token.as_deref() == Some(p.token.as_str());
                        if ui.radio(cur, format!("{} — {}", p.token, p.name)).clicked() {
                            edit.draft.profile_token = Some(p.token.clone());
                        }
                    }
                } else if edit.draft.rtsp_url.is_none() && edit.draft.profile_token.is_none() {
                    ui.label("(no profile picked — uses main stream at connect)");
                }

                ui.add_space(6.0);
                let mut has_override = edit.draft.rtsp_url.is_some();
                ui.checkbox(&mut has_override, "Manual RTSP URL (skip ONVIF)");
                if has_override && edit.draft.rtsp_url.is_none() {
                    edit.draft.rtsp_url = Some("rtsp://".into());
                } else if !has_override {
                    edit.draft.rtsp_url = None;
                }
                if let Some(u) = edit.draft.rtsp_url.as_mut() {
                    ui.add(egui::TextEdit::singleline(u).desired_width(340.0));
                }

                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if ui.button("Save").clicked() {
                        let changed = self.config.cameras[idx] != edit.draft;
                        self.config.cameras[idx] = edit.draft.clone();
                        self.save_config();
                        close = true;
                        if changed && idx == self.selected {
                            self.start_session();
                        }
                    }
                    if ui.button("Cancel").clicked() {
                        close = true;
                    }
                    if ui
                        .add(egui::Button::new("Delete").fill(egui::Color32::from_rgb(150, 40, 40)))
                        .clicked()
                    {
                        self.config.cameras.remove(idx);
                        close = true;
                        self.texture = None;
                        if self.config.cameras.is_empty() {
                            self.session = None;
                            self.selected = 0;
                            self.status = Status::Idle;
                        } else if idx <= self.selected {
                            self.selected = self.selected.min(self.config.cameras.len() - 1);
                            self.start_session();
                        }
                        self.save_config();
                    }
                });
            });
        if open && !close {
            self.editing = Some(edit);
        }
    }

    fn show_discovery(&mut self, ctx: &egui::Context) {
        if !self.discovery_open {
            return;
        }

        // Clicking anywhere outside the dialog dismisses it too — there is
        // never a way to end up stuck with it on screen.
        let win_id = egui::Id::unique("discovery");
        let outside_click = {
            let rect = ctx.memory(|m| m.area_rect(win_id));
            ctx.input(|i| match (rect, i.pointer.any_click(), i.pointer.interact_pos()) {
                (Some(rect), true, Some(pos)) => !rect.expand(4.0).contains(pos),
                _ => false,
            })
        };
        let mut close = self.close_requested(ctx) || outside_click;

        let mut open = true;
        let _resp = egui::Window::new("Discovered ONVIF cameras")
            .id(egui::Id::unique("discovery"))
            .default_width(460.0)
            // Centered and pinned: a free-floating window opened at the
            // window's top-left corner, which on macOS sits under the native
            // title bar and traffic lights — its ✕ was unclickable in practice.
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .open(&mut open)
            .show(ctx, |ui| {
                if let Some(err) = &self.discovery_error {
                    ui.colored_label(egui::Color32::from_rgb(220, 70, 70), err);
                }
                if let Some(note) = &self.discovery_note {
                    ui.colored_label(egui::Color32::from_rgb(90, 200, 90), note);
                }

                let existing = self
                    .discovered
                    .iter()
                    .filter(|(d, _)| Self::camera_exists(&self.config.cameras, d))
                    .count();
                if self.discovered.is_empty()
                    && self.discovery_error.is_none()
                    && self.discovery_note.is_none()
                {
                    ui.label("No ONVIF devices answered the probe.");
                    ui.label(
                        "Check the camera is on the same subnet, or add it with + Add camera\n\
                         and set a Manual RTSP URL if it has no ONVIF.",
                    );
                } else if !self.discovered.is_empty() {
                    ui.label(Self::discovery_header(self.discovered.len(), existing));
                }

                let mut add_now = false;
                let already_flags: Vec<bool> = self
                    .discovered
                    .iter()
                    .map(|(d, _)| Self::camera_exists(&self.config.cameras, d))
                    .collect();

                if !self.discovered.is_empty() {
                    egui::ScrollArea::vertical()
                        .max_height(240.0)
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            egui::Grid::new("discovered_grid")
                                .num_columns(3)
                                .spacing([10.0, 6.0])
                                .striped(true)
                                .show(ui, |ui| {
                                    for ((dev, checked), already) in
                                        self.discovered.iter_mut().zip(&already_flags)
                                    {
                                        let name =
                                            if dev.name.is_empty() { &dev.ip } else { &dev.name };
                                        if *already {
                                            *checked = false;
                                        }
                                        ui.add_enabled(!already, egui::Checkbox::new(checked, name));
                                        ui.label(format!("{}:{}", dev.ip, dev.port));
                                        if *already {
                                            ui.colored_label(
                                                egui::Color32::GRAY,
                                                "already added",
                                            );
                                        } else {
                                            let model = if dev.model.is_empty() {
                                                &dev.manufacturer
                                            } else {
                                                &dev.model
                                            };
                                            ui.colored_label(egui::Color32::GRAY, model);
                                        }
                                        ui.end_row();
                                    }
                                });
                        });
                }

                ui.add_space(6.0);
                ui.separator();
                ui.horizontal(|ui| {
                    if !self.discovered.is_empty() {
                        let can_add = self
                            .discovered
                            .iter()
                            .zip(&already_flags)
                            .any(|((_, checked), already)| *checked && !already);
                        if ui.add_enabled(can_add, egui::Button::new("Add selected")).clicked() {
                            add_now = true;
                        }
                        if already_flags.iter().any(|a| !a) {
                            ui.colored_label(egui::Color32::GRAY, "New cameras have no credentials — set them with right-click → Configure.");
                        }
                    }
                    if ui.button("Close").clicked() {
                        close = true;
                    }
                });

                if add_now && !self.add_devices().is_empty() {
                    self.save_config();
                    self.start_session();
                }
            });
        if close || !open {
            self.reset_discovery();
            // We decided to close after painting this frame; force the next
            // frame so the dialog can never linger on screen until some other
            // input event happens to wake the app up.
            ctx.request_repaint();
        }
    }

    /// Esc closes the discovery dialog.
    fn close_requested(&self, ctx: &egui::Context) -> bool {
        ctx.input(|i| i.key_pressed(egui::Key::Escape))
    }

    /// True if a discovered device matches an existing camera entry (ip+port).
    pub(crate) fn camera_exists(cameras: &[Camera], dev: &onvif::DiscoveredDevice) -> bool {
        cameras.iter().any(|c| c.ip == dev.ip && c.port == dev.port)
    }

    /// Forget everything from a discovery round; called when its dialog closes
    /// so it never comes back until the next probe.
    fn reset_discovery(&mut self) {
        self.discovered.clear();
        self.discovery_note = None;
        self.discovery_error = None;
        self.discovery_open = false;
    }

    fn camera_from_discovery(dev: &onvif::DiscoveredDevice) -> Camera {
        Camera {
            name: if dev.name.is_empty() {
                format!("{}:{}", dev.ip, dev.port)
            } else {
                dev.name.clone()
            },
            ip: dev.ip.clone(),
            port: dev.port,
            username: String::new(),
            password: String::new(),
            profile_token: None,
            rtsp_url: None,
        }
    }

    /// Dialog headline. Distinguishes "all already configured" so discovery still
    /// reads as working when it finds nothing new to add.
    pub(crate) fn discovery_header(found: usize, already: usize) -> String {
        match (found, already) {
            (0, _) => "No ONVIF devices answered the probe.".to_string(),
            (f, a) if a == f => format!(
                "{f} ONVIF device(s) answered — all already in your list (nothing new to add)"
            ),
            (f, 0) => format!("{f} ONVIF device(s) answered — tick the ones to add:"),
            (f, a) => format!(
                "{f} ONVIF device(s) answered — {a} already in your list — tick the ones to add:"
            ),
        }
    }

    /// Add the ticked, not-yet-configured devices. Returns the added camera names.
    pub(crate) fn add_devices(&mut self) -> Vec<String> {
        let mut added = Vec::new();
        for (dev, checked) in &self.discovered {
            if *checked && !Self::camera_exists(&self.config.cameras, dev) {
                added.push(Self::camera_from_discovery(dev));
            }
        }
        let names: Vec<String> = added.iter().map(|c| c.name.clone()).collect();
        let count = added.len();
        if count > 0 {
            self.config.cameras.append(&mut added);
            self.discovery_note = Some(format!(
                "✓ {count} camera(s) added — set credentials per camera (right-click → Configure)."
            ));
            self.selected = self.config.cameras.len() - count;
        } else {
            self.discovery_note = Some(
                "Nothing new selected — already-added cameras can't be added twice.".to_string(),
            );
        }
        self.discovered.clear();
        names
    }

    /// Build the whole UI (sidebar, video area, editor, discovery dialog).
    /// Split out from `eframe::App::ui` so headless tests can drive it.
    fn build_ui(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();

        if self.config_error.is_some() {
            egui::Panel::top("menu").show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.colored_label(egui::Color32::from_rgb(230, 120, 60), "⚠");
                    if let Some(err) = self.config_error.clone() {
                        ui.label(err);
                    }
                    if ui.button("✕").clicked() {
                        self.config_error = None;
                    }
                });
            });
        }

        egui::Panel::left("cameras")
            .default_size(180.0)
            .show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        self.show_sidebar(ui);
                    });
            });

        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(egui::Color32::BLACK))
            .show(ui, |ui| {
                self.show_main(ui);
            });

        self.show_editor(&ctx);
        self.show_discovery(&ctx);
    }
}

impl eframe::App for CamonApp {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.drain_session(ctx);

        // Keep the UI live for video, reconnect timers and busy indicators.
        if !matches!(self.status, Status::Idle) || self.discovering || self.profiles_loading {
            let delay = match self.status {
                Status::Playing => Duration::from_millis(16),
                Status::Error(_) => self
                    .retry_at
                    .map(|t| t.saturating_duration_since(Instant::now()))
                    .unwrap_or(Duration::from_millis(200)),
                _ => Duration::from_millis(100),
            };
            ctx.request_repaint_after(delay);
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.build_ui(ui);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::{
        self, Context, Event, Modifiers, PointerButton, Pos2, RawInput, Shape, pos2, vec2,
    };

    fn dev(ip: &str, port: u16, name: &str) -> onvif::DiscoveredDevice {
        onvif::DiscoveredDevice {
            name: name.to_string(),
            manufacturer: "Mfg".to_string(),
            model: "M42".to_string(),
            ip: ip.to_string(),
            port,
        }
    }

    fn cam(ip: &str, port: u16, name: &str) -> Camera {
        Camera {
            name: name.to_string(),
            ip: ip.to_string(),
            port,
            username: String::new(),
            password: String::new(),
            profile_token: None,
            rtsp_url: None,
        }
    }

    /// Every piece of text egui painted this frame, as one blob.
    fn painted(out: &egui::FullOutput) -> String {
        out.shapes
            .iter()
            .filter_map(|cs| match &cs.shape {
                Shape::Text(t) => Some(t.galley.text()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Screen center of the first painted text containing `needle`.
    fn text_center(out: &egui::FullOutput, needle: &str) -> Option<Pos2> {
        out.shapes.iter().find_map(|cs| {
            let Shape::Text(t) = &cs.shape else {
                return None;
            };
            t.galley.rows.iter().find(|pr| pr.row.text().contains(needle)).map(|pr| {
                t.pos + pr.pos.to_vec2() + vec2(pr.row.size.x * 0.5, pr.row.size.y * 0.5)
            })
        })
    }

    struct Harness {
        ctx: Context,
        app: CamonApp,
        path: PathBuf,
        frame: i64,
    }

    impl Harness {
        fn new(dir: &std::path::Path) -> Self {
            let mut app = CamonApp::with_config((Config::default(), None));
            app.config_path = dir.join("cfg.json");
            let path = app.config_path.clone();
            let mut h = Harness {
                ctx: Context::default(),
                app,
                path,
                frame: 0,
            };
            h.run_frame(&[]); // seed memory so areas/ids exist
            h
        }

        fn run_frame(&mut self, events: &[Event]) -> egui::FullOutput {
            self.frame += 1;
            let input = RawInput {
                screen_rect: Some(egui::Rect::from_min_size(Pos2::ZERO, vec2(1600.0, 900.0))),
                time: Some(self.frame as f64 / 60.0),
                events: events.to_vec(),
                ..Default::default()
            };
            let ctx = self.ctx.clone();
            let app = &mut self.app;
            let mut out = ctx.run_ui(input, |ui| app.build_ui(ui));
            out.textures_delta.clear(); // font texture delta — never rendered headless
            out
        }

        /// Full click (press frame + release frame), then one repaint frame —
        /// state the click mutates only paints from then on. Returns that output.
        fn click(&mut self, at: Pos2) -> egui::FullOutput {
            let btn = |pressed| Event::PointerButton {
                pos: at,
                button: PointerButton::Primary,
                pressed,
                modifiers: Modifiers::NONE,
            };
            self.run_frame(&[Event::PointerMoved(at), btn(true)]);
            self.run_frame(&[btn(false)]);
            self.run_frame(&[])
        }

        /// Run empty frames until `needle` appears in painted text (a
        /// first-seen window paints its contents one frame after its area is
        /// registered). Panics after 10 frames.
        fn run_until_painted(&mut self, needle: &str) -> egui::FullOutput {
            for _ in 0..10 {
                let out = self.run_frame(&[]);
                if painted(&out).contains(needle) {
                    return out;
                }
            }
            panic!("{needle:?} was never painted");
        }

        fn win_rect(&self) -> Option<egui::Rect> {
            self.ctx.memory(|m| m.area_rect(egui::Id::unique("discovery")))
        }

        /// Center of the window's close button, located by the two crossing
        /// diagonal strokes egui paints for the ✕ in the title bar.
        fn close_x(&self, out: &egui::FullOutput) -> Pos2 {
            let rect = self.win_rect().expect("discovery window not open");
            let mut segs = out
                .shapes
                .iter()
                .filter_map(|cs| match &cs.shape {
                    Shape::LineSegment { points, .. } => Some(*points),
                    _ => None,
                })
                .filter(|[a, b]| {
                    let in_title =
                        |p: &Pos2| p.x > rect.max.x - 40.0 && p.y < rect.min.y + 40.0;
                    in_title(a) && in_title(b) && a.x != b.x && a.y != b.y
                })
                .map(|[a, b]| pos2((a.x + b.x) * 0.5, (a.y + b.y) * 0.5));
            let c0 = segs.next().expect("close ✕: first stroke not painted");
            let c1 = segs.next().expect("close ✕: second stroke not painted");
            assert!(c0.distance(c1) < 4.0, "close ✕ strokes do not cross: {c0} {c1}");
            pos2((c0.x + c1.x) * 0.5, (c0.y + c1.y) * 0.5)
        }

        fn saved(&self) -> Config {
            let s = std::fs::read_to_string(&self.path).expect("config not saved");
            serde_json::from_str(&s).expect("bad config json")
        }
    }

    #[test]
    fn discovery_header_distinguishes_all_already_configured() {
        assert_eq!(CamonApp::discovery_header(0, 0), "No ONVIF devices answered the probe.");
        assert_eq!(
            CamonApp::discovery_header(2, 0),
            "2 ONVIF device(s) answered — tick the ones to add:"
        );
        assert_eq!(
            CamonApp::discovery_header(3, 1),
            "3 ONVIF device(s) answered — 1 already in your list — tick the ones to add:"
        );
        assert!(CamonApp::discovery_header(1, 1).contains("all already in your list"));
    }

    #[test]
    fn adding_ticked_devices_skips_already_configured_cameras() {
        let mut app = CamonApp::with_config((
            Config { cameras: vec![cam("10.0.0.9", 8080, "Old")], selected: None },
            None,
        ));
        app.discovered = vec![
            (dev("10.0.0.9", 8080, "Old"), true), // already configured → skipped
            (dev("10.0.0.7", 80, "Front"), true), // new → added
            (dev("10.0.0.8", 80, "Rear"), false), // unchecked → skipped
        ];
        let names = app.add_devices();
        assert_eq!(names, vec!["Front".to_string()]);
        assert_eq!(app.config.cameras.len(), 2);
        assert_eq!(app.config.cameras[1].ip, "10.0.0.7");
        assert_eq!(app.selected, 1);
        assert!(app.discovered.is_empty());
        assert!(app.discovery_note.as_deref().unwrap().contains("1 camera(s) added"));
    }

    /// End-to-end through the REAL dialog: results are shown in a grid, the
    /// already-configured one is marked and un-addable, "Add selected" persists
    /// only the new camera, a re-probe of known cameras adds nothing, and the
    /// dialog is dismissible by Esc, the Close button, and the ✕ — and then
    /// stays gone (this is the bug: it used to pop back up every frame).
    #[test]
    fn discovery_dialog_marks_known_adds_new_and_stays_dismissed() {
        let dir = std::env::temp_dir().join(format!("camon-gui-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut h = Harness::new(&dir);
        h.app.config.cameras.push(cam("127.0.0.1", 8080, "Already Cam"));

        let open_dialog = |h: &mut Harness, note: Option<String>| {
            h.app.discovery_open = true;
            h.app.discovery_note = note;
            h.app.discovered = vec![
                (dev("127.0.0.1", 8080, "Already Cam"), true),
                (dev("127.0.0.1", 39999, "New Cam"), true),
            ];
        };

        open_dialog(&mut h, None);
        let out = h.run_until_painted("Discovered ONVIF cameras");
        let text = painted(&out);
        // New grid layout: name cell, "ip:port" cell, status cell.
        assert!(text.contains("Already Cam"), "{text}");
        assert!(text.contains("127.0.0.1:8080"), "{text}");
        assert!(text.contains("already added"), "{text}");
        assert!(text.contains("New Cam"), "{text}");
        assert!(text.contains("127.0.0.1:39999"), "{text}");
        assert!(text.contains("1 already in your list"), "{text}");
        assert!(text.contains("Add selected"), "{text}");
        assert!(text.contains("Close"), "{text}");

        let add = text_center(&out, "Add selected").expect("Add selected not painted");
        let out = h.click(add);
        let text = painted(&out);
        assert!(text.contains("1 camera(s) added"), "{text}");
        assert!(!text.contains("No ONVIF devices answered"), "{text}");
        let saved = h.saved();
        assert_eq!(saved.cameras.len(), 2);
        assert_eq!(
            (
                saved.cameras[1].ip.as_str(),
                saved.cameras[1].port,
                saved.cameras[1].name.as_str()
            ),
            ("127.0.0.1", 39999, "New Cam")
        );

        // Re-probe: everything already configured → header says so, and
        // "Add selected" is disabled (nothing new selectable).
        open_dialog(&mut h, None);
        h.app.discovered = vec![
            (dev("127.0.0.1", 8080, "Already Cam"), false),
            (dev("127.0.0.1", 39999, "New Cam"), false),
        ];
        let out = h.run_until_painted("all already in your list");
        let text = painted(&out);
        assert!(text.contains("all already in your list"), "{text}");

        // Dismiss via the Close button.
        let close = text_center(&out, "Close").expect("Close button not painted");
        let _ = h.click(close);
        assert!(!h.app.discovery_open, "Close button did not close the dialog");
        assert_stays_closed(&mut h);

        // Dismiss via Esc.
        open_dialog(&mut h, None);
        h.run_until_painted("Discovered ONVIF cameras");
        let esc = Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        };
        h.run_frame(&[esc]);
        h.run_frame(&[]);
        assert!(!h.app.discovery_open, "Esc did not close the dialog");
        assert_stays_closed(&mut h);

        // Dismiss via the ✕ in the title bar.
        open_dialog(&mut h, None);
        let out = h.run_until_painted("Discovered ONVIF cameras");
        let x = h.close_x(&out);
        h.click(x);
        assert!(!h.app.discovery_open, "title-bar ✕ did not close the dialog");
        assert_stays_closed(&mut h);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Clicking anywhere outside the dialog dismisses it (last-resort escape
    /// hatch: there is no state where the dialog can trap the user).
    #[test]
    fn clicking_outside_dismisses_the_dialog() {
        let dir = std::env::temp_dir().join(format!("camon-outside-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut h = Harness::new(&dir);
        h.app.discovery_open = true;
        h.app.discovered = vec![(dev("127.0.0.1", 80, "Front"), true)];
        h.run_until_painted("Discovered ONVIF cameras");
        let rect = h.win_rect().expect("dialog open");
        let far = egui::pos2(rect.max.x + 150.0, rect.max.y + 120.0);
        // Press + release far away WITHOUT moving first: a PointerMoved across
        // the dialog would register a press there and egui would count the
        // release as an inside click.
        let btn = |pressed| Event::PointerButton {
            pos: far,
            button: PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        };
        h.run_frame(&[btn(true)]);
        h.run_frame(&[btn(false)]);
        h.run_frame(&[]);
        assert!(!h.app.discovery_open, "outside click did not dismiss");
        assert_stays_closed(&mut h);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Regression: ✕ on the EMPTY "no devices found" dialog must dismiss it.
    /// (Reported symptom: discovery finds nothing, then ✕ won't close it.)
    #[test]
    fn empty_dialog_dismisses_via_x_close_and_esc() {
        let dir = std::env::temp_dir().join(format!("camon-empty-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut h = Harness::new(&dir);
        for dismiss in ["x", "close", "esc"] {
            h.app.discovery_open = true;
            h.app.discovered.clear();
            h.app.discovery_error = None;
            h.app.discovery_note = None;
            let out = h.run_until_painted("No ONVIF devices answered the probe.");
            assert!(painted(&out).contains("Close"), "Close button missing in empty dialog");
            match dismiss {
                "x" => {
                    let x = h.close_x(&out);
                    h.click(x);
                }
                "close" => {
                    let c = text_center(&out, "Close").expect("Close not painted");
                    h.click(c);
                }
                _ => {
                    h.run_frame(&[Event::Key {
                        key: egui::Key::Escape,
                        physical_key: None,
                        pressed: true,
                        repeat: false,
                        modifiers: Modifiers::NONE,
                    }]);
                    h.run_frame(&[]);
                }
            }
            assert!(!h.app.discovery_open, "empty dialog survived {dismiss} dismissal");
            assert_stays_closed(&mut h);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// After dismissal the dialog must not reappear on any later frame.
    fn assert_stays_closed(h: &mut Harness) {
        for _ in 0..4 {
            let text = painted(&h.run_frame(&[]));
            assert!(
                !text.contains("Discovered ONVIF cameras"),
                "dialog popped back up after dismissal"
            );
        }
    }
}
