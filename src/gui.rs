//! The ClearView app window (egui): export a video to an enhanced MP4, and (macOS) run
//! the live enhancer on a player window.

use crate::update::{self, Update};
use crate::video::{self, ExportJob, Progress};
use eframe::egui;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::time::Instant;

const VIDEO_EXT: &[&str] = &["mp4", "mkv", "mov", "avi", "webm", "m4v", "ts", "wmv", "flv", "3gp"];

/// Is this a video file the app can open (used for "Open with" / command-line paths)?
pub fn is_video_file(p: &str) -> bool {
    let path = std::path::Path::new(p);
    path.is_file()
        && path.extension().is_some_and(|e| VIDEO_EXT.contains(&e.to_string_lossy().to_lowercase().as_str()))
}

pub fn run(open: Option<String>) -> anyhow::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("ClearView")
            .with_inner_size([960.0, 760.0])
            .with_min_inner_size([640.0, 520.0])
            .with_drag_and_drop(true)
            .with_icon(eframe::icon_data::from_png_bytes(include_bytes!("../assets/icon.png")).unwrap_or_default()),
        ..Default::default()
    };
    eframe::run_native("ClearView", options, Box::new(move |cc| {
        let mut app = App::new(cc);
        if let Some(p) = open {
            app.set_input(&cc.egui_ctx, p);
        }
        Ok(Box::new(app))
    }))
        .map_err(|e| anyhow::anyhow!("could not open the window: {e}"))
}

#[derive(PartialEq, Clone, Copy)]
enum Tab {
    Export,
    Live,
}

struct Preview {
    original: egui::TextureHandle,
    enhanced: egui::TextureHandle,
    aspect: f32,
}

enum Job {
    Idle,
    Running { progress: Arc<Progress>, started: Instant, result: Arc<Mutex<Option<Result<(), String>>>>, output: String },
    Done { output: String, bytes: u64, secs: f32 },
    Failed(String),
}

/// Where the "new version available" banner is.
enum UpdateState {
    Checking(Receiver<Option<Update>>),
    Hidden,
    Available(Update),
    Installing(Update, Receiver<Result<std::path::PathBuf, String>>),
    /// Installed; restart once no export is running.
    Ready(std::path::PathBuf),
    Failed(Update, String),
}

struct App {
    update: UpdateState,
    tab: Tab,
    input: Option<String>,
    info: Option<Result<video::Info, String>>,
    output: String,
    preset: u32,
    best_quality: bool,
    preview_t: f32,
    preview: Option<Preview>,
    preview_rx: Option<Receiver<Result<(u32, u32, Vec<u8>, Vec<u8>), String>>>,
    preview_err: Option<String>,
    split: f32,
    job: Job,
    #[cfg(any(target_os = "macos", windows))]
    live: live::Live,
}

impl App {
    fn new(cc: &eframe::CreationContext) -> Self {
        cc.egui_ctx.all_styles_mut(|style| {
            style.spacing.item_spacing = egui::vec2(10.0, 8.0);
            style.spacing.button_padding = egui::vec2(12.0, 6.0);
        });
        std::thread::spawn(update::cleanup);
        Self {
            update: UpdateState::Checking(update::check()),
            tab: Tab::Export,
            input: None,
            info: None,
            output: String::new(),
            preset: 1,
            best_quality: false,
            preview_t: 0.0,
            preview: None,
            preview_rx: None,
            preview_err: None,
            split: 0.5,
            job: Job::Idle,
            #[cfg(any(target_os = "macos", windows))]
            live: Default::default(),
        }
    }

    fn set_input(&mut self, ctx: &egui::Context, path: String) {
        self.output = video::default_output(&path);
        self.info = Some(video::info(&path).map_err(|e| e.to_string()));
        self.preview = None;
        self.preview_err = None;
        if let Some(Ok(i)) = &self.info {
            // Land the preview somewhere inside the film, not on a black opening frame.
            self.preview_t = (i.duration * 0.1).min(300.0);
        }
        self.input = Some(path);
        if !matches!(self.job, Job::Running { .. }) {
            self.job = Job::Idle;
        }
        self.request_preview(ctx);
    }

    fn request_preview(&mut self, ctx: &egui::Context) {
        let Some(input) = self.input.clone() else { return };
        let (tx, rx) = channel();
        let t = self.preview_t;
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(video::preview(&input, t).map_err(|e| e.to_string()));
            ctx.request_repaint();
        });
        self.preview_rx = Some(rx);
    }

    fn start_export(&mut self, sample: bool) {
        let Some(input) = self.input.clone() else { return };
        let output = if sample {
            self.output.replace(".clearview.mp4", ".clearview-sample.mp4")
        } else {
            self.output.clone()
        };
        let job = ExportJob {
            input,
            output: output.clone(),
            start: if sample { self.preview_t } else { 0.0 },
            dur: sample.then_some(30.0),
            preset: self.preset,
            crf: self.best_quality.then_some(20),
        };
        let progress = Arc::new(Progress::default());
        let result = Arc::new(Mutex::new(None));
        let (p2, r2) = (progress.clone(), result.clone());
        std::thread::spawn(move || {
            let r = video::run_export(&job, &p2).map_err(|e| e.to_string());
            *r2.lock().unwrap() = Some(r);
        });
        self.job = Job::Running { progress, started: Instant::now(), result, output };
    }

    fn poll(&mut self, ctx: &egui::Context) {
        if let Some(rx) = &self.preview_rx {
            if let Ok(r) = rx.try_recv() {
                self.preview_rx = None;
                match r {
                    Ok((w, h, orig, enh)) => {
                        let img = |d: &[u8]| egui::ColorImage::from_rgba_unmultiplied([w as usize, h as usize], d);
                        self.preview = Some(Preview {
                            original: ctx.load_texture("original", img(&orig), Default::default()),
                            enhanced: ctx.load_texture("enhanced", img(&enh), Default::default()),
                            aspect: w as f32 / h as f32,
                        });
                        self.preview_err = None;
                    }
                    Err(e) => self.preview_err = Some(e),
                }
            }
        }
        let finished = match &self.job {
            Job::Running { result, .. } => result.lock().unwrap().take(),
            _ => None,
        };
        if let (Some(r), Job::Running { progress, started, output, .. }) = (finished, &self.job) {
            {
                self.job = match r {
                    Ok(()) => Job::Done {
                        output: output.clone(),
                        bytes: progress.finished_bytes.load(Ordering::Relaxed),
                        secs: started.elapsed().as_secs_f32(),
                    },
                    Err(e) if e.contains("cancelled") => Job::Idle,
                    Err(e) => Job::Failed(e),
                };
            }
        }
        match &self.update {
            UpdateState::Checking(rx) => match rx.try_recv() {
                Ok(Some(u)) => self.update = UpdateState::Available(u),
                Ok(None) | Err(std::sync::mpsc::TryRecvError::Disconnected) => self.update = UpdateState::Hidden,
                Err(_) => {}
            },
            UpdateState::Installing(..) => {
                let UpdateState::Installing(u, rx) = std::mem::replace(&mut self.update, UpdateState::Hidden) else { unreachable!() };
                self.update = match rx.try_recv() {
                    Ok(Ok(target)) => UpdateState::Ready(target),
                    Ok(Err(e)) => UpdateState::Failed(u, e),
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => UpdateState::Failed(u, "the update stopped unexpectedly".into()),
                    Err(_) => UpdateState::Installing(u, rx),
                };
            }
            _ => {}
        }
        if let UpdateState::Ready(target) = &self.update {
            if !matches!(self.job, Job::Running { .. }) {
                update::relaunch(target);
                self.update = UpdateState::Hidden;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
        if matches!(self.update, UpdateState::Checking(_) | UpdateState::Installing(..)) {
            ctx.request_repaint_after(std::time::Duration::from_millis(250));
        }
        if self.preview_rx.is_some() || matches!(self.job, Job::Running { .. }) {
            ctx.request_repaint_after(std::time::Duration::from_millis(250));
        }
    }

    fn export_tab(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let running = matches!(self.job, Job::Running { .. });

        ui.horizontal(|ui| {
            if ui.add_enabled(!running, egui::Button::new("Choose video…")).clicked() {
                if let Some(p) = rfd::FileDialog::new().add_filter("Video", VIDEO_EXT).pick_file() {
                    self.set_input(&ctx, p.to_string_lossy().into_owned());
                }
            }
            match &self.input {
                Some(p) => ui.add(egui::Label::new(egui::RichText::new(file_name(p)).strong()).truncate()),
                None => ui.weak("…or drop a video file onto this window"),
            };
        });
        match &self.info {
            Some(Ok(i)) => {
                ui.weak(format!(
                    "{}×{} · {:.0} fps · {} · {}",
                    i.width,
                    i.height,
                    i.fps,
                    hms(i.duration),
                    if i.audio { "with audio" } else { "no audio track" }
                ));
            }
            Some(Err(e)) => {
                ui.colored_label(egui::Color32::LIGHT_RED, format!("Can't read this file: {e}"));
                return;
            }
            None => {
                ui.add_space(40.0);
                ui.vertical_centered(|ui| {
                    ui.heading("Make dull, camcorded videos clear");
                    ui.label("Fixes colour and light, removes grain and flicker, cleans crowd noise and lifts quiet dialogue.");
                    ui.label("The result is a normal MP4 that plays on any phone, TV, browser or player.");
                });
                return;
            }
        }
        ui.separator();

        // ---- preview
        let duration = self.info.as_ref().and_then(|i| i.as_ref().ok()).map(|i| i.duration).unwrap_or(0.0);
        ui.horizontal(|ui| {
            ui.label("Preview at");
            let r = ui.add(egui::Slider::new(&mut self.preview_t, 0.0..=duration.max(1.0)).custom_formatter(|v, _| hms(v as f32)));
            if r.drag_stopped() || (r.changed() && !r.dragged()) {
                self.request_preview(&ctx);
            }
            if self.preview_rx.is_some() {
                ui.spinner();
            }
        });
        if let Some(p) = &self.preview {
            let avail = ui.available_width();
            let h = (avail / p.aspect).min(ui.available_height() - 190.0).max(120.0);
            let w = h * p.aspect;
            let (rect, resp) = ui.allocate_exact_size(egui::vec2(w, h), egui::Sense::click_and_drag());
            if let Some(pos) = resp.interact_pointer_pos() {
                self.split = ((pos.x - rect.left()) / rect.width()).clamp(0.0, 1.0);
            }
            let painter = ui.painter_at(rect);
            let full = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
            painter.image(p.enhanced.id(), rect, full, egui::Color32::WHITE);
            let x = rect.left() + rect.width() * self.split;
            painter.image(
                p.original.id(),
                egui::Rect::from_min_max(rect.min, egui::pos2(x, rect.bottom())),
                egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(self.split, 1.0)),
                egui::Color32::WHITE,
            );
            painter.line_segment([egui::pos2(x, rect.top()), egui::pos2(x, rect.bottom())], egui::Stroke::new(2.0, egui::Color32::WHITE));
            let tag = |pos: egui::Pos2, text: &str, align: egui::Align2| {
                painter.text(pos, align, text, egui::FontId::proportional(14.0), egui::Color32::WHITE);
            };
            tag(rect.left_top() + egui::vec2(8.0, 6.0), "Original", egui::Align2::LEFT_TOP);
            tag(rect.right_top() + egui::vec2(-8.0, 6.0), "ClearView", egui::Align2::RIGHT_TOP);
            ui.weak("Drag across the picture to compare.");
        } else if let Some(e) = &self.preview_err {
            ui.colored_label(egui::Color32::LIGHT_RED, format!("Preview failed: {e}"));
        }
        ui.separator();

        // ---- settings
        ui.add_enabled_ui(!running, |ui| {
            egui::Grid::new("settings").num_columns(2).spacing([16.0, 8.0]).show(ui, |ui| {
                ui.label("Crowd noise removal");
                ui.horizontal(|ui| {
                    ui.radio_value(&mut self.preset, 0, "Light");
                    ui.radio_value(&mut self.preset, 1, "Balanced");
                    ui.radio_value(&mut self.preset, 2, "Maximum");
                });
                ui.end_row();
                ui.label("File size");
                ui.horizontal(|ui| {
                    ui.radio_value(&mut self.best_quality, false, "Same as original");
                    ui.radio_value(&mut self.best_quality, true, "Best quality (about 2× bigger)");
                });
                ui.end_row();
                ui.label("Save as");
                ui.horizontal(|ui| {
                    if ui.small_button("Change…").clicked() {
                        let p = std::path::Path::new(&self.output);
                        let mut d = rfd::FileDialog::new().add_filter("MP4 video", &["mp4"]);
                        if let Some(dir) = p.parent() {
                            d = d.set_directory(dir);
                        }
                        if let Some(name) = p.file_name() {
                            d = d.set_file_name(name.to_string_lossy());
                        }
                        if let Some(p) = d.save_file() {
                            self.output = p.to_string_lossy().into_owned();
                        }
                    }
                    ui.add(egui::Label::new(file_name(&self.output)).truncate()).on_hover_text(&self.output);
                });
                ui.end_row();
            });
        });
        ui.add_space(6.0);

        // ---- export / progress
        let mut cancel = false;
        let mut start: Option<bool> = None;
        match &self.job {
            Job::Running { progress, started, output, .. } => {
                let (d, t) = (progress.video_done.load(Ordering::Relaxed), progress.video_total.load(Ordering::Relaxed).max(1));
                let f = d as f32 / t as f32;
                let el = started.elapsed().as_secs_f32();
                let text = if d < 30 {
                    "Starting…".to_string()
                } else {
                    format!("{:.0}%  ·  about {} left", f * 100.0, hms(el / f - el))
                };
                ui.label(format!("Exporting {}", file_name(output)));
                ui.add(egui::ProgressBar::new(f).text(text));
                if ui.button("Cancel").clicked() {
                    cancel = true;
                    progress.cancel.store(true, Ordering::Relaxed);
                }
            }
            other => {
                ui.horizontal(|ui| {
                    if ui.add(egui::Button::new(egui::RichText::new("Export video").strong()).min_size(egui::vec2(140.0, 32.0))).clicked() {
                        start = Some(false);
                    }
                    if ui.button("Export 30 s sample from preview point").clicked() {
                        start = Some(true);
                    }
                });
                match other {
                    Job::Done { output, bytes, secs } => {
                        ui.horizontal(|ui| {
                            ui.colored_label(
                                egui::Color32::LIGHT_GREEN,
                                format!("Saved {} ({:.0} MB) in {}", file_name(output), *bytes as f64 / 1e6, hms(*secs)),
                            );
                            if ui.small_button(if cfg!(target_os = "macos") { "Show in Finder" } else { "Show in folder" }).clicked() {
                                reveal(output);
                            }
                        });
                    }
                    Job::Failed(e) => {
                        ui.colored_label(egui::Color32::LIGHT_RED, format!("Export failed: {e}"));
                    }
                    _ => {}
                }
            }
        }
        if cancel {
            ui.ctx().request_repaint();
        }
        if let Some(sample) = start {
            self.start_export(sample);
        }
    }
}

impl App {
    fn update_banner(&mut self, ui: &mut egui::Ui) {
        if matches!(self.update, UpdateState::Checking(_) | UpdateState::Hidden) {
            return;
        }
        let exporting = matches!(self.job, Job::Running { .. });
        let mut next = None;
        egui::Panel::top("update").show(ui, |ui| {
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| match &self.update {
                UpdateState::Available(u) => {
                    ui.label(format!("ClearView {} is available (you have {}).", u.version, env!("CARGO_PKG_VERSION")));
                    if ui.button("Update and restart").clicked() {
                        let (tx, rx) = channel();
                        let job = Update { version: u.version.clone() };
                        std::thread::spawn(move || {
                            let _ = tx.send(update::install(&job));
                        });
                        next = Some(UpdateState::Installing(Update { version: u.version.clone() }, rx));
                    }
                    if ui.link("What's new").clicked() {
                        update::open_url(&u.notes_url());
                    }
                    if ui.small_button("Later").clicked() {
                        next = Some(UpdateState::Hidden);
                    }
                }
                UpdateState::Installing(u, _) => {
                    ui.spinner();
                    ui.label(format!("Downloading ClearView {}…", u.version));
                }
                UpdateState::Ready(_) => {
                    ui.label(if exporting {
                        "Update installed. ClearView will restart when the export finishes."
                    } else {
                        "Restarting…"
                    });
                }
                UpdateState::Failed(u, e) => {
                    ui.colored_label(egui::Color32::from_rgb(220, 80, 80), format!("Update failed: {e}"));
                    if ui.button("Download manually").clicked() {
                        update::open_url(&u.download_url());
                    }
                    if ui.small_button("Close").clicked() {
                        next = Some(UpdateState::Hidden);
                    }
                }
                UpdateState::Checking(_) | UpdateState::Hidden => {}
            });
            ui.add_space(4.0);
        });
        if let Some(n) = next {
            self.update = n;
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = &ui.ctx().clone();
        self.poll(ctx);
        let dropped: Vec<String> = ctx.input(|i| {
            i.raw.dropped_files.iter().map(|f| f.path().to_string_lossy().into_owned()).filter(|p| !p.is_empty()).collect()
        });
        if let Some(p) = dropped.into_iter().next() {
            if !matches!(self.job, Job::Running { .. }) {
                self.tab = Tab::Export;
                self.set_input(ctx, p);
            }
        }
        egui::Panel::top("tabs").show(ui, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.heading("ClearView");
                ui.add_space(16.0);
                ui.selectable_value(&mut self.tab, Tab::Export, "Export video");
                ui.selectable_value(&mut self.tab, Tab::Live, "Live enhance");
            });
            ui.add_space(2.0);
        });
        self.update_banner(ui);
        egui::CentralPanel::default().show(ui, |ui| match self.tab {
            Tab::Export => self.export_tab(ui),
            Tab::Live => {
                #[cfg(any(target_os = "macos", windows))]
                self.live.ui(ui);
                #[cfg(not(any(target_os = "macos", windows)))]
                {
                    ui.add_space(30.0);
                    ui.heading("Live enhance needs macOS or Windows");
                    ui.label("Use Export video: it makes an enhanced copy that plays anywhere.");
                }
            }
        });
    }
}

#[cfg(any(target_os = "macos", windows))]
mod live {
    //! Live mode runs the existing overlay as a child process (it needs its own event
    //! loop) and drives it with the same one-letter commands as the terminal.
    use eframe::egui;
    use std::io::Write;
    use std::process::{Child, ChildStdin, Command, Stdio};

    pub struct Live {
        windows: Option<Result<Vec<crate::capture::TargetInfo>, String>>,
        selected: Option<u32>,
        child: Option<(Child, ChildStdin, String)>,
        enhance: bool,
        compare: bool,
        denoise: bool,
        deflicker: bool,
        sharpen: bool,
        clean_audio: bool,
        preset: u32,
        screams: bool,
        error: Option<String>,
    }

    impl Default for Live {
        fn default() -> Self {
            Self {
                windows: None,
                selected: None,
                child: None,
                enhance: true,
                compare: false,
                denoise: true,
                deflicker: true,
                sharpen: true,
                clean_audio: true,
                preset: 1,
                screams: true,
                error: None,
            }
        }
    }

    impl Live {
        fn send(&mut self, cmd: &str) {
            if let Some((_, stdin, _)) = &mut self.child {
                let _ = writeln!(stdin, "{cmd}");
            }
        }

        fn stop(&mut self) {
            if let Some((mut child, mut stdin, _)) = self.child.take() {
                let _ = writeln!(stdin, "q");
                drop(stdin);
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_secs(2));
                    let _ = child.kill();
                    let _ = child.wait();
                });
            }
        }

        fn start(&mut self, id: u32, name: String) {
            self.stop();
            let exe = std::env::current_exe().unwrap_or_else(|_| "clearview".into());
            let mut cmd = Command::new(exe);
            cmd.arg(id.to_string()).env("CLEARVIEW_CHILD", "1").stdin(Stdio::piped());
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
            }
            match cmd.spawn() {
                Ok(mut c) => {
                    let stdin = c.stdin.take().unwrap();
                    let (windows, error) = (self.windows.take(), None);
                    let fresh = Self::default();
                    self.enhance = fresh.enhance;
                    self.compare = fresh.compare;
                    self.denoise = fresh.denoise;
                    self.deflicker = fresh.deflicker;
                    self.sharpen = fresh.sharpen;
                    self.clean_audio = fresh.clean_audio;
                    self.preset = fresh.preset;
                    self.screams = fresh.screams;
                    self.windows = windows;
                    self.error = error;
                    self.selected = Some(id);
                    self.child = Some((c, stdin, name));
                }
                Err(e) => self.error = Some(e.to_string()),
            }
        }

        pub fn ui(&mut self, ui: &mut egui::Ui) {
            // Child exited by itself (window closed, permission missing…)?
            if let Some((c, _, _)) = &mut self.child {
                if let Ok(Some(st)) = c.try_wait() {
                    self.error = (!st.success()).then(|| {
                        if cfg!(target_os = "macos") {
                            "Live mode stopped (check Screen Recording permission).".into()
                        } else {
                            "Live mode stopped.".into()
                        }
                    });
                    self.child = None;
                }
            }
            ui.label(if cfg!(target_os = "macos") {
                "Enhances a video while it plays in another app (VLC, a browser, …): picture and sound."
            } else {
                "Enhances the picture of a video while it plays in another app (VLC, a browser, …)."
            });
            ui.add_space(6.0);
            if self.windows.is_none() {
                self.windows = Some(crate::capture::list().map_err(|e| e.to_string()));
            }
            ui.horizontal(|ui| {
                ui.strong("Player window");
                if ui.small_button("Refresh").clicked() {
                    self.windows = None;
                }
            });
            let mut start = None;
            match &self.windows {
                Some(Ok(list)) if list.is_empty() => {
                    ui.weak("No windows found. Open your video player first.");
                }
                Some(Ok(list)) => {
                    egui::ScrollArea::vertical().max_height(180.0).show(ui, |ui| {
                        for t in list {
                            let label = format!("{} — {}", t.app, if t.title.is_empty() { "(untitled)" } else { &t.title });
                            if ui.selectable_label(self.selected == Some(t.id), label).clicked() {
                                self.selected = Some(t.id);
                            }
                        }
                    });
                    if let Some(id) = self.selected {
                        let name = list.iter().find(|t| t.id == id).map(|t| t.app.clone()).unwrap_or_default();
                        if self.child.is_none() && ui.button(egui::RichText::new(format!("Start on {name}")).strong()).clicked() {
                            start = Some((id, name));
                        }
                    }
                }
                Some(Err(e)) => {
                    ui.colored_label(egui::Color32::LIGHT_RED, e);
                }
                None => {}
            }
            if let Some((id, name)) = start {
                self.start(id, name);
            }
            if let Some(e) = &self.error {
                ui.colored_label(egui::Color32::LIGHT_RED, e);
            }
            let Some((_, _, name)) = &self.child else { return };
            let name = name.clone();
            ui.separator();
            ui.horizontal(|ui| {
                ui.colored_label(egui::Color32::LIGHT_GREEN, format!("Live on {name}"));
                if ui.button("Stop").clicked() {
                    self.stop();
                }
            });
            if self.child.is_none() {
                return;
            }
            let mut cmds: Vec<&str> = vec![];
            let sound = cfg!(target_os = "macos");
            ui.columns(2, |c| {
                c[0].strong("Picture");
                if c[0].checkbox(&mut self.enhance, "Enhance").changed() {
                    cmds.push("o");
                }
                if c[0].checkbox(&mut self.compare, "Split compare (left original)").changed() {
                    cmds.push("c");
                }
                if c[0].checkbox(&mut self.denoise, "Grain removal").changed() {
                    cmds.push("d");
                }
                if c[0].checkbox(&mut self.deflicker, "Flicker fix").changed() {
                    cmds.push("f");
                }
                if c[0].checkbox(&mut self.sharpen, "Sharpen").changed() {
                    cmds.push("s");
                }
                if !sound {
                    return;
                }
                c[1].strong("Sound");
                if c[1].checkbox(&mut self.clean_audio, "Clean audio").changed() {
                    cmds.push("a");
                }
                c[1].label("Crowd noise removal");
                c[1].horizontal(|ui| {
                    for (p, label, cmd) in [(0, "Light", "p0"), (1, "Balanced", "p1"), (2, "Maximum", "p2")] {
                        if ui.radio_value(&mut self.preset, p, label).changed() {
                            cmds.push(cmd);
                        }
                    }
                });
                if c[1].checkbox(&mut self.screams, "Cut crowd screams").changed() {
                    cmds.push("k");
                }
            });
            for c in cmds {
                self.send(c);
            }
        }
    }

    impl Drop for Live {
        fn drop(&mut self) {
            self.stop();
        }
    }
}

fn file_name(p: &str) -> String {
    std::path::Path::new(p).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| p.to_string())
}

fn hms(s: f32) -> String {
    let s = s.max(0.0) as u32;
    if s >= 3600 { format!("{}h {:02}m", s / 3600, s / 60 % 60) } else { format!("{}m {:02}s", s / 60, s % 60) }
}

fn reveal(path: &str) {
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").args(["-R", path]).spawn();
    #[cfg(windows)]
    let _ = std::process::Command::new("explorer").arg(format!("/select,{path}")).spawn();
    #[cfg(not(any(target_os = "macos", windows)))]
    let _ = std::process::Command::new("xdg-open")
        .arg(std::path::Path::new(path).parent().unwrap_or(std::path::Path::new(".")))
        .spawn();
}
