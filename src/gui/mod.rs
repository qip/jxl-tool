//! egui front end: queue table, drag and drop, settings, probe window and log.

mod log;
mod probe;
mod queue;
mod settings;

use std::collections::{BTreeSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossbeam_channel::Receiver;
use eframe::egui;
use egui::{Color32, RichText};
use parking_lot::Mutex;

use crate::config::{CpuPriority, Profiles, Settings};
use crate::engine::{AddOptions, Engine, EngineOptions, Event, JobStatus, LogLevel, Priority, Snapshot};
use crate::ipc;
use crate::util::{human_bytes, human_secs};

/// Command-line arguments of the GUI binary.
#[derive(Default, Clone)]
pub struct GuiArgs {
    pub paths: Vec<PathBuf>,
    pub priority: Option<String>,
    pub preset: Option<String>,
}

pub fn run(args: GuiArgs) -> eframe::Result {
    // Single instance: hand paths to a running GUI if there is one.
    let req = ipc::Request { paths: abs(&args.paths), priority: args.priority.clone(), preset: args.preset.clone(), start: true };
    if ipc::send(&req).is_ok() {
        return Ok(());
    }
    let incoming: Arc<Mutex<Vec<ipc::Request>>> = Arc::new(Mutex::new(Vec::new()));
    let ctx_slot: Arc<Mutex<Option<egui::Context>>> = Arc::new(Mutex::new(None));
    {
        let incoming = incoming.clone();
        let ctx_slot = ctx_slot.clone();
        let _ = ipc::serve(move |r| {
            incoming.lock().push(r);
            if let Some(c) = ctx_slot.lock().as_ref() {
                c.request_repaint();
            }
        });
    }
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("jxl-tool")
            .with_inner_size([1280.0, 800.0])
            .with_min_inner_size([760.0, 420.0])
            .with_drag_and_drop(true),
        ..Default::default()
    };
    eframe::run_native(
        "jxl-tool",
        options,
        Box::new(move |cc| {
            *ctx_slot.lock() = Some(cc.egui_ctx.clone());
            let app = App::new(cc.egui_ctx.clone(), incoming);
            if !args.paths.is_empty() {
                app.incoming.lock().push(req);
            }
            Ok(Box::new(app))
        }),
    )
}

fn abs(paths: &[PathBuf]) -> Vec<PathBuf> {
    paths.iter().map(|p| std::path::absolute(p).unwrap_or_else(|_| p.clone())).collect()
}

pub(crate) struct LogLine {
    pub time: chrono::DateTime<chrono::Local>,
    pub level: LogLevel,
    pub job: Option<u64>,
    pub text: String,
    pub file: bool,
}

/// Paths waiting for the Shift-drop options dialog.
pub(crate) struct PendingAdd {
    pub paths: Vec<PathBuf>,
    pub position: Option<usize>,
    pub priority: Priority,
    pub preset: Option<String>,
    pub passwords: String,
    pub bypass_gate: bool,
}

pub(crate) struct PasswordPrompt {
    pub job: u64,
    pub name: String,
    pub value: String,
    pub remember: bool,
    pub reveal: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SettingsTab {
    Encoding,
    Output,
    Gate,
    Originals,
    Passwords,
    Performance,
    Tools,
}

pub struct App {
    pub(crate) engine: Engine,
    rx: Receiver<Event>,
    pub(crate) settings: Settings,
    pub(crate) settings_changed: Option<Instant>,
    pub(crate) snap: Snapshot,
    snap_at: Instant,
    pub(crate) selected: BTreeSet<u64>,
    pub(crate) anchor: Option<u64>,
    pub(crate) log: VecDeque<LogLine>,
    pub(crate) log_show: [bool; 3],
    pub(crate) log_search: String,
    pub(crate) tab: SettingsTab,
    pub(crate) group_tab: crate::formats::Group,
    pub(crate) show_advanced: bool,
    pub(crate) show_expert: bool,
    pub(crate) new_preset_name: String,
    /// Preset being renamed: (current name, name being typed).
    pub(crate) renaming_preset: Option<(String, String)>,
    pub(crate) probe_job: Option<u64>,
    pub(crate) compare_spec: String,
    pub(crate) compare_presets: BTreeSet<String>,
    /// "Current settings" checked in the compare list (shown only when no preset equals them).
    pub(crate) compare_current: bool,
    /// Job the compare selection was set up for; a newly opened probe window resets it.
    pub(crate) compare_job: Option<u64>,
    /// Preset equal to the current settings when the compare list was last drawn.
    pub(crate) compare_same_as: Option<String>,
    pub(crate) compare_variants: Vec<(String, Profiles)>,
    pub(crate) pending_add: Option<PendingAdd>,
    pub(crate) pw_prompt: Option<PasswordPrompt>,
    pub(crate) saved_passwords: Vec<String>,
    pub(crate) new_password: String,
    pub(crate) reveal_passwords: bool,
    pub(crate) incoming: Arc<Mutex<Vec<ipc::Request>>>,
    pub(crate) status: Option<(String, Instant)>,
    /// Row rectangles of the last frame (for drop positions): (queue index, top, bottom).
    pub(crate) row_spans: Vec<(usize, f32, f32)>,
    pub(crate) adding: Arc<std::sync::atomic::AtomicUsize>,
    pub(crate) confirm_delete_originals: bool,
}

impl App {
    fn new(ctx: egui::Context, incoming: Arc<Mutex<Vec<ipc::Request>>>) -> App {
        let settings = Settings::load();
        let (engine, rx) = Engine::new(settings.clone(), EngineOptions { interactive: true, persist_queue: true, restore_queue: true });
        {
            let c = ctx.clone();
            engine.set_notifier(Arc::new(move || c.request_repaint()));
        }
        let saved_passwords = engine.saved_passwords();
        let mut style = (*ctx.global_style()).clone();
        style.spacing.item_spacing = egui::vec2(6.0, 4.0);
        ctx.set_global_style(style);
        let snap = engine.snapshot();
        App {
            engine,
            rx,
            settings,
            settings_changed: None,
            snap,
            snap_at: Instant::now(),
            selected: BTreeSet::new(),
            anchor: None,
            log: VecDeque::new(),
            log_show: [true, true, true],
            log_search: String::new(),
            tab: SettingsTab::Encoding,
            group_tab: crate::formats::Group::Jpeg,
            show_advanced: false,
            show_expert: false,
            new_preset_name: String::new(),
            renaming_preset: None,
            probe_job: None,
            compare_spec: "effort=5,7,9".into(),
            compare_presets: BTreeSet::new(),
            compare_current: true,
            compare_job: None,
            compare_same_as: None,
            compare_variants: Vec::new(),
            pending_add: None,
            pw_prompt: None,
            saved_passwords,
            new_password: String::new(),
            reveal_passwords: false,
            incoming,
            status: None,
            row_spans: Vec::new(),
            adding: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            confirm_delete_originals: false,
        }
    }

    pub(crate) fn flash(&mut self, msg: impl Into<String>) {
        self.status = Some((msg.into(), Instant::now()));
    }

    /// Add paths in the background (classifying many dropped files can take a moment).
    pub(crate) fn add_paths(&mut self, paths: Vec<PathBuf>, o: AddOptions) {
        if paths.is_empty() {
            return;
        }
        let engine = self.engine.clone();
        let auto = self.settings.gui.auto_start;
        let adding = self.adding.clone();
        adding.fetch_add(paths.len(), std::sync::atomic::Ordering::Relaxed);
        std::thread::spawn(move || {
            // All of them are scanned before any job starts reading.
            let hold = engine.hold_reads();
            let mut pos = o.position;
            for p in paths {
                let mut oo = o.clone();
                oo.position = pos;
                match engine.add_path(&p, oo) {
                    Ok(_) => {
                        if let Some(x) = pos.as_mut() {
                            *x += 1;
                        }
                    }
                    Err(e) => engine.log(LogLevel::Warn, e),
                }
                adding.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
            }
            drop(hold);
            if auto {
                engine.auto_start();
            }
        });
    }

    pub(crate) fn add_with_defaults(&mut self, paths: Vec<PathBuf>, position: Option<usize>) {
        self.add_paths(paths, AddOptions { position, ..Default::default() });
    }

    fn drain_events(&mut self) {
        let mut changed = false;
        while let Ok(ev) = self.rx.try_recv() {
            match ev {
                Event::Log { level, job, msg } => self.push_log(level, job, msg, false),
                Event::Item(r) => {
                    if self.settings.gui.log_files {
                        let ratio = if r.in_bytes > 0 && r.out_bytes > 0 { format!(" {:.1}%", 100.0 * r.out_bytes as f64 / r.in_bytes as f64) } else { String::new() };
                        let note = if r.note.is_empty() { String::new() } else { format!(" ({})", r.note) };
                        self.push_log(LogLevel::Info, Some(r.job), format!("{}: {}{ratio}{note}", r.name, r.outcome.label()), true);
                    }
                }
                Event::Probe { job, results } => {
                    if let Err(e) = &results {
                        self.push_log(LogLevel::Warn, Some(job), format!("probe: {e}"), false);
                    }
                    changed = true;
                }
                Event::JobChanged(_) => changed = true,
                Event::QueueIdle => {
                    self.push_log(LogLevel::Info, None, "Queue finished".into(), false);
                    changed = true;
                }
            }
        }
        if changed || self.snap_at.elapsed() > Duration::from_millis(250) {
            self.snap = self.engine.snapshot();
            self.snap_at = Instant::now();
        }
    }

    pub(crate) fn push_log(&mut self, level: LogLevel, job: Option<u64>, text: String, file: bool) {
        self.log.push_back(LogLine { time: chrono::Local::now(), level, job, text, file });
        while self.log.len() > 20_000 {
            self.log.pop_front();
        }
    }

    fn handle_incoming(&mut self) {
        let reqs: Vec<ipc::Request> = std::mem::take(&mut *self.incoming.lock());
        for r in reqs {
            let mut o = AddOptions { priority: r.priority.as_deref().and_then(Priority::parse).unwrap_or_default(), ..Default::default() };
            if let Some(p) = &r.preset {
                if let Some(pr) = self.settings.presets.get(p) {
                    o.profiles = Some((p.clone(), pr.clone()));
                }
            }
            let n = r.paths.len();
            self.add_paths(r.paths, o);
            if n > 0 {
                self.flash(format!("Received {n} path(s)"));
            }
        }
    }

    /// Apply edited settings to the engine and save them (debounced).
    fn commit_settings(&mut self) {
        if let Some(t) = self.settings_changed {
            if t.elapsed() > Duration::from_millis(400) {
                self.settings_changed = None;
                self.engine.set_settings(self.settings.clone());
                if let Err(e) = self.settings.save() {
                    self.push_log(LogLevel::Warn, None, format!("could not save settings: {e}"), false);
                }
            }
        }
    }

    pub(crate) fn mark_settings(&mut self) {
        self.settings_changed = Some(Instant::now());
    }

    fn top_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal_wrapped(|ui| {
            if ui.button("➕ Add files…").clicked() {
                if let Some(files) = rfd::FileDialog::new().set_title("Add images or archives").pick_files() {
                    self.add_with_defaults(files, None);
                }
            }
            if ui.button("📁 Add folder…").clicked() {
                if let Some(dirs) = rfd::FileDialog::new().set_title("Add folders").pick_folders() {
                    self.add_with_defaults(dirs, None);
                }
            }
            ui.separator();
            let running = self.snap.running && !self.snap.paused;
            if running {
                if ui.button("⏸ Pause").on_hover_text("Running encodes finish; nothing new starts, also not for items added while paused").clicked() {
                    self.engine.pause();
                }
            } else if ui.button(RichText::new("▶ Start").strong()).on_hover_text("Convert the queue").clicked() {
                self.engine.start();
            }
            if ui.button("⏹ Stop").on_hover_text("Stop all work; running jobs go back to the queue").clicked() {
                self.engine.stop();
            }
            if ui
                .checkbox(&mut self.settings.gui.auto_start, "Auto-start")
                .on_hover_text("On: adding files starts converting right away (unless paused).\nOff: added items wait until you press Start.")
                .changed()
            {
                self.mark_settings();
            }
            ui.separator();
            let probe_target = self.selected.iter().next().copied();
            if ui.add_enabled(probe_target.is_some(), egui::Button::new("🔍 Probe")).on_hover_text("Open the probe window for the selected job: encode random samples in memory and project size and time").clicked() {
                self.probe_job = probe_target;
            }
            if ui.button("✔ Clear finished").on_hover_text("Remove finished jobs from the list").clicked() {
                self.engine.clear_finished();
            }
            ui.separator();
            ui.label("Workers");
            let mut w = self.settings.perf.workers;
            let eff = self.settings.perf.effective_workers();
            let r = ui.add(egui::DragValue::new(&mut w).range(0..=256).custom_formatter(move |v, _| if v == 0.0 { format!("auto ({eff})") } else { format!("{v}") }));
            if r.changed() {
                self.settings.perf.workers = w;
                self.mark_settings();
            }
            ui.label("CPU");
            let mut p = self.settings.perf.priority;
            egui::ComboBox::from_id_salt("cpu_prio").selected_text(p.label()).show_ui(ui, |ui| {
                for c in [CpuPriority::Idle, CpuPriority::Below, CpuPriority::Normal] {
                    ui.selectable_value(&mut p, c, c.label());
                }
            });
            if p != self.settings.perf.priority {
                self.settings.perf.priority = p;
                self.mark_settings();
            }
            ui.separator();
            let label = if self.settings.gui.show_settings { "⚙ Hide settings" } else { "⚙ Settings" };
            if ui.button(label).clicked() {
                self.settings.gui.show_settings = !self.settings.gui.show_settings;
                self.mark_settings();
            }
        });
        // Overall progress line.
        let s = &self.snap;
        if s.jobs.is_empty() {
            let adding = self.adding.load(std::sync::atomic::Ordering::Relaxed);
            let text = if adding > 0 { format!("Adding {adding} item(s)…") } else { "Queue is empty".to_string() };
            ui.add_sized([ui.available_width(), 18.0], egui::Label::new(RichText::new(text).weak()));
            return;
        }
        let total: u64 = s.jobs.iter().map(|j| j.progress_total()).sum();
        let done: u64 = s.jobs.iter().map(|j| j.files_done()).sum();
        let frac = if total > 0 { done as f32 / total as f32 } else { 0.0 };
        let saved = s.in_done.saturating_sub(s.out_done);
        let mut text = format!("{done}/{total} files · {} → {} · saved {}", human_bytes(s.in_done), human_bytes(s.out_done), human_bytes(saved));
        // Scanning and compression are measured and estimated separately: scans go first (per
        // disk); compression speed counts only time spent encoding, and its time left covers the
        // jobs scanned so far.
        if s.scans_pending > 0 {
            text += &format!(" · scanning {} job(s)", s.scans_pending);
            if s.scan_files_per_sec > 0.0 {
                text += &format!(", avg {:.0} files/s", s.scan_files_per_sec);
            }
            text += &match s.scan_eta_secs {
                Some(e) => format!(", ≈{} left", human_secs(e)),
                None => "…".to_string(),
            };
        }
        if s.bytes_per_sec > 0.0 {
            text += &format!(" · compression avg {}/s", human_bytes(s.bytes_per_sec as u64));
        }
        let scanned = if s.eta_partial { " for scanned jobs" } else { "" };
        // Stopped (never started, or Stop pressed) with work left: say so instead of an ETA.
        let waiting = !s.running && s.jobs.iter().any(|j| !j.status.is_finished());
        match s.eta_secs {
            Some(eta) if s.paused => text += &format!(" · paused, {} of compression left{scanned}", human_secs(eta)),
            Some(eta) if waiting => text += &format!(" · not started, about {} of compression{scanned}", human_secs(eta)),
            Some(eta) if s.eta_partial => text += &format!(" · compression ≈{}{scanned}", human_secs(eta)),
            Some(eta) => {
                let finish = chrono::Local::now() + chrono::Duration::milliseconds((eta * 1000.0) as i64);
                text += &format!(" · ETA {} (≈{})", human_secs(eta), finish.format("%H:%M"));
            }
            None if s.paused => text += " · paused",
            None if waiting => text += " · not started",
            None => {}
        }
        if s.active_procs > 0 {
            text += &format!(" · {} cjxl running", s.active_procs);
        }
        let adding = self.adding.load(std::sync::atomic::Ordering::Relaxed);
        if adding > 0 {
            text += &format!(" · adding {adding}…");
        }
        ui.add(egui::ProgressBar::new(frac).text(text));
    }

    /// Files dragged from Explorer / a file manager.
    fn handle_file_drop(&mut self, ctx: &egui::Context) {
        let (hovered, dropped, shift_egui, pointer) = ctx.input(|i| {
            (i.raw.hovered_files.len(), i.raw.dropped_files.clone(), i.modifiers.shift, i.pointer.latest_pos())
        });
        if hovered > 0 {
            let rect = ctx.content_rect();
            let painter = ctx.layer_painter(egui::LayerId::new(egui::Order::Foreground, egui::Id::unique("drop_overlay")));
            painter.rect_filled(rect, 0.0, Color32::from_black_alpha(150));
            painter.text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                format!("Drop {hovered} item(s) to add them to the queue\n(hold Shift for preset / priority / password)"),
                egui::FontId::proportional(22.0),
                Color32::WHITE,
            );
        }
        if dropped.is_empty() {
            return;
        }
        let paths: Vec<PathBuf> = dropped.iter().map(|f| f.path().to_path_buf()).collect();
        let position = pointer.and_then(|p| self.row_spans.iter().find(|(_, top, bottom)| p.y >= *top && p.y < *bottom).map(|(i, _, _)| *i));
        if shift_egui || shift_down() {
            self.pending_add = Some(PendingAdd { paths, position, priority: Priority::Normal, preset: None, passwords: String::new(), bypass_gate: false });
        } else {
            self.add_with_defaults(paths, position);
        }
    }

    fn pending_add_dialog(&mut self, ctx: &egui::Context) {
        let Some(p) = self.pending_add.as_mut() else { return };
        let mut close = false;
        let mut confirm = false;
        egui::Modal::new(egui::Id::unique("pending_add")).show(ctx, |ui| {
            ui.heading(format!("Add {} item(s)", p.paths.len()));
            for path in p.paths.iter().take(6) {
                ui.small(path.display().to_string());
            }
            if p.paths.len() > 6 {
                ui.small(format!("… and {} more", p.paths.len() - 6));
            }
            ui.separator();
            egui::Grid::new("pending_grid").num_columns(2).show(ui, |ui| {
                ui.label("Preset");
                egui::ComboBox::from_id_salt("pa_preset").selected_text(p.preset.clone().unwrap_or_else(|| "Current settings".into())).show_ui(ui, |ui| {
                    ui.selectable_value(&mut p.preset, None, "Current settings");
                    for name in self.settings.presets.keys() {
                        ui.selectable_value(&mut p.preset, Some(name.clone()), name);
                    }
                });
                ui.end_row();
                ui.label("Priority");
                ui.horizontal(|ui| {
                    for pr in Priority::ALL {
                        ui.radio_value(&mut p.priority, pr, pr.label());
                    }
                });
                ui.end_row();
                ui.label("Passwords");
                ui.add(egui::TextEdit::multiline(&mut p.passwords).hint_text("one per line (tried first)").desired_rows(2).password(true));
                ui.end_row();
                ui.label("");
                ui.checkbox(&mut p.bypass_gate, "Skip the probe gate for these");
                ui.end_row();
            });
            ui.separator();
            ui.horizontal(|ui| {
                if ui.button(RichText::new("Add").strong()).clicked() {
                    confirm = true;
                }
                if ui.button("Cancel").clicked() {
                    close = true;
                }
            });
        });
        if confirm {
            let p = self.pending_add.take().unwrap();
            let profiles = p.preset.as_ref().and_then(|n| self.settings.presets.get(n).map(|pr| (n.clone(), pr.clone())));
            let passwords = p.passwords.lines().map(|l| l.to_string()).filter(|l| !l.is_empty()).collect();
            self.add_paths(p.paths, AddOptions { priority: p.priority, profiles, passwords, position: p.position, bypass_gate: p.bypass_gate });
        } else if close {
            self.pending_add = None;
        }
    }

    fn password_dialog(&mut self, ctx: &egui::Context) {
        let Some(p) = self.pw_prompt.as_mut() else { return };
        let mut done = None;
        egui::Modal::new(egui::Id::unique("pw_prompt")).show(ctx, |ui| {
            ui.heading("Archive password");
            ui.label(&p.name);
            ui.horizontal(|ui| {
                let r = ui.add(egui::TextEdit::singleline(&mut p.value).password(!p.reveal).desired_width(260.0));
                r.request_focus();
                if r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    done = Some(true);
                }
                ui.toggle_value(&mut p.reveal, "👁");
            });
            ui.checkbox(&mut p.remember, "Add to the saved password list");
            ui.horizontal(|ui| {
                if ui.button(RichText::new("Retry with this password").strong()).clicked() {
                    done = Some(true);
                }
                if ui.button("Cancel").clicked() {
                    done = Some(false);
                }
            });
        });
        match done {
            Some(true) => {
                let p = self.pw_prompt.take().unwrap();
                if !p.value.is_empty() {
                    self.engine.set_job_passwords(p.job, vec![p.value], p.remember);
                    self.saved_passwords = self.engine.saved_passwords();
                }
            }
            Some(false) => self.pw_prompt = None,
            None => {}
        }
    }

    fn update_title(&self, ctx: &egui::Context) {
        let active = self.snap.jobs.iter().filter(|j| j.status.is_active()).count();
        let waiting = self.snap.jobs.iter().filter(|j| j.in_memory()).count();
        let to_write = self.snap.jobs.iter().filter(|j| j.to_write()).count();
        // Jobs read ahead into memory, and those only waiting to be written, are counted apart.
        let mut running = format!("{} running", active - waiting - to_write);
        if waiting > 0 {
            running += &format!(", {waiting} in memory");
        }
        if to_write > 0 {
            running += &format!(", {to_write} to write");
        }
        let title = match (active, self.snap.eta_secs) {
            (0, _) => "jxl-tool".to_string(),
            (n, _) if self.snap.paused => format!("jxl-tool — paused ({n} unfinished)"),
            (_, _) if self.snap.scans_pending > 0 => format!("jxl-tool — {running}, scanning {}", self.snap.scans_pending),
            (_, Some(eta)) => format!("jxl-tool — {running}, ETA {}", human_secs(eta)),
            (_, None) => format!("jxl-tool — {running}"),
        };
        ctx.send_viewport_cmd(egui::ViewportCommand::Title(title));
    }
}

/// Shift state straight from the OS (egui's modifiers aren't updated during an OLE drag).
fn shift_down() -> bool {
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_SHIFT};
        (GetKeyState(VK_SHIFT as i32) as u16 & 0x8000) != 0
    }
    #[cfg(not(windows))]
    {
        false
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.handle_incoming();
        self.drain_events();
        self.commit_settings();

        egui::Panel::top("top").show(ui, |ui| {
            ui.add_space(4.0);
            self.top_bar(ui);
            ui.add_space(2.0);
        });
        egui::Panel::bottom("log").resizable(true).default_size(180.0).min_size(60.0).show(ui, |ui| {
            log::log_panel(self, ui);
        });
        if self.settings.gui.show_settings {
            egui::Panel::right("settings").resizable(true).default_size(400.0).min_size(300.0).max_size(640.0).show(ui, |ui| {
                settings::settings_panel(self, ui);
            });
        }
        egui::CentralPanel::default().show(ui, |ui| {
            queue::queue_table(self, ui);
        });

        probe::probe_window(self, &ctx);
        self.pending_add_dialog(&ctx);
        self.password_dialog(&ctx);
        self.handle_file_drop(&ctx);
        if let Some((msg, t)) = &self.status {
            if t.elapsed() > Duration::from_secs(4) {
                self.status = None;
            } else {
                let msg = msg.clone();
                egui::Area::new(egui::Id::unique("flash")).anchor(egui::Align2::CENTER_BOTTOM, [0.0, -200.0]).show(&ctx, |ui| {
                    egui::Frame::popup(ui.style()).show(ui, |ui| {
                        ui.label(msg);
                    });
                });
            }
        }
        self.update_title(&ctx);
        if self.snap.jobs.iter().any(|j| j.status.is_active() || j.scanning || j.probing) || self.adding.load(std::sync::atomic::Ordering::Relaxed) > 0 {
            ctx.request_repaint_after(Duration::from_millis(500));
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        if self.settings_changed.is_some() {
            self.engine.set_settings(self.settings.clone());
            let _ = self.settings.save();
        }
        self.engine.shutdown();
    }
}

/// Color for a status label.
pub(crate) fn status_color(s: JobStatus, dark: bool) -> Color32 {
    match s {
        JobStatus::Done => {
            if dark {
                Color32::from_rgb(120, 200, 120)
            } else {
                Color32::from_rgb(20, 120, 20)
            }
        }
        JobStatus::DoneWithErrors | JobStatus::Held | JobStatus::NeedsPassword => Color32::from_rgb(230, 160, 30),
        JobStatus::Failed => Color32::from_rgb(230, 80, 70),
        JobStatus::Running | JobStatus::Probing => {
            if dark {
                Color32::from_rgb(110, 170, 255)
            } else {
                Color32::from_rgb(20, 90, 200)
            }
        }
        _ => Color32::GRAY,
    }
}
