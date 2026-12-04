//! Queue table: selection, context menu, row drag-to-reorder, inline gate/password buttons.

use std::path::PathBuf;

use eframe::egui;
use egui::{Color32, RichText};
use egui_extras::{Column, TableBuilder};

use super::{App, PasswordPrompt, status_color};
use crate::engine::{JobStatus, JobView, MoveTo, Priority};
use crate::util::{human_bytes, human_secs};

/// Drag payload for reordering rows.
#[derive(Clone)]
struct RowDrag(Vec<u64>);

enum Action {
    Click(u64, egui::Modifiers),
    Move(Vec<u64>, MoveTo),
    Priority(Vec<u64>, Priority),
    Preset(Vec<u64>, Option<String>),
    Probe(u64),
    Password(u64, String),
    Pause(Vec<u64>, bool),
    Gate(u64, bool),
    Retry(Vec<u64>),
    Cancel(Vec<u64>),
    Remove(Vec<u64>),
    Reveal(PathBuf),
    Copy(String),
}

fn files_text(j: &JobView) -> String {
    let done = j.files_done();
    match j.files_total {
        Some(t) => format!("{done}/{t}"),
        // Archives with encrypted headers can't be listed up front; once finished the count is final.
        None if j.status.is_finished() => format!("{done}"),
        None if j.scanning => format!("{done}/…"),
        None => format!("{done}/?"),
    }
}

pub(crate) fn queue_table(app: &mut App, ui: &mut egui::Ui) {
    let jobs = app.snap.jobs.clone();
    if jobs.is_empty() {
        ui.centered_and_justified(|ui| {
            ui.label(RichText::new("Drop images, folders or archives (zip · cbz · 7z · cb7 · rar · cbr · tar) here\nor use “Add files…” / “Add folder…”").size(18.0).weak());
        });
        app.row_spans.clear();
        return;
    }
    let dark = ui.visuals().dark_mode;
    let engine_paused = app.snap.paused;
    let mut actions: Vec<Action> = Vec::new();
    let mut spans = Vec::new();
    let mut drop_line: Option<f32> = None;
    let selected = app.selected.clone();
    let preset_names: Vec<String> = app.settings.presets.keys().cloned().collect();
    let (ctrl_a, delete) = ui.input(|i| (i.modifiers.command && i.key_pressed(egui::Key::A), i.key_pressed(egui::Key::Delete)));
    let text_h = egui::TextStyle::Body.resolve(ui.style()).size + 8.0;

    // Name takes whatever width is left; when the panel is narrower than the fixed columns the
    // table scrolls sideways instead of pushing Status out of view.
    egui::ScrollArea::horizontal().id_salt("queue_h").auto_shrink([false, false]).show(ui, |ui| {
    // Selectable labels would swallow row clicks, double-clicks and drags.
    ui.style_mut().interaction.selectable_labels = false;
    let table = TableBuilder::new(ui)
        .striped(true)
        .resizable(true)
        .sense(egui::Sense::click_and_drag())
        .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
        .column(Column::exact(40.0))
        .column(Column::remainder().at_least(120.0).clip(true))
        .column(Column::initial(46.0).clip(true))
        .column(Column::initial(72.0).clip(true))
        .column(Column::initial(64.0))
        .column(Column::initial(64.0))
        .column(Column::initial(52.0))
        .column(Column::initial(96.0).clip(true))
        .column(Column::initial(184.0).at_least(110.0).clip(true));
    table
        .header(22.0, |mut h| {
            for t in ["Prio", "Name", "Type", "Files", "In", "Out", "Ratio", "Time", "Status"] {
                h.col(|ui| {
                    ui.strong(t);
                });
            }
        })
        .body(|body| {
            body.rows(text_h, jobs.len(), |mut row| {
                let i = row.index();
                let j = &jobs[i];
                let is_sel = selected.contains(&j.id);
                row.set_selected(is_sel);
                row.col(|ui| {
                    // Only non-default priorities are shown, to keep the column narrow and quiet.
                    match j.priority {
                        Priority::High => {
                            ui.label(RichText::new("High").color(Color32::from_rgb(230, 120, 60)));
                        }
                        Priority::Low => {
                            ui.label(RichText::new("Low").color(Color32::GRAY));
                        }
                        Priority::Normal => {}
                    }
                });
                row.col(|ui| {
                    let mut name = j.name.clone();
                    if let Some(p) = &j.preset {
                        name = format!("{name}  [{p}]");
                    }
                    if j.has_passwords {
                        name.push_str("  🔑");
                    }
                    ui.label(name).on_hover_text(j.path.display().to_string());
                });
                row.col(|ui| {
                    ui.label(&j.kind);
                });
                row.col(|ui| {
                    let done = j.files_done();
                    match j.files_total {
                        Some(t) if t > 0 && j.status.is_active() => {
                            ui.add(egui::ProgressBar::new(done as f32 / t as f32).text(files_text(j)).desired_height(text_h - 6.0));
                        }
                        _ => {
                            ui.label(files_text(j));
                        }
                    }
                });
                let image_bytes = j.totals.as_ref().map(|t| t.image_bytes() + t.work.unlisted_bytes);
                row.col(|ui| {
                    if j.stats.in_bytes > 0 {
                        ui.label(human_bytes(j.stats.in_bytes));
                    } else if let Some(b) = image_bytes {
                        ui.weak(human_bytes(b)).on_hover_text("total image data");
                    } else if j.size > 0 {
                        ui.weak(human_bytes(j.size));
                    }
                });
                let projected = j.probe.as_ref().and_then(|p| p.first()).map(|r| (r.projected_out, r.saving_pct));
                row.col(|ui| {
                    if j.stats.in_bytes > 0 {
                        ui.label(human_bytes(j.stats.out_bytes));
                    } else if let Some((out, _)) = projected {
                        ui.weak(format!("~{}", human_bytes(out))).on_hover_text("projected by probe");
                    }
                });
                row.col(|ui| {
                    if j.stats.in_bytes > 0 {
                        ui.label(format!("{:.1}%", 100.0 * j.stats.out_bytes as f64 / j.stats.in_bytes as f64));
                    } else if let Some((_, saving)) = projected {
                        ui.weak(format!("~{:.0}%", 100.0 - saving));
                    }
                });
                row.col(|ui| {
                    // Finished: elapsed. Running: elapsed + time left. Queued: estimated duration.
                    let fin = j.finish_at.map(|t| chrono::DateTime::<chrono::Local>::from(t).format("%H:%M").to_string());
                    let r = match (j.eta_secs, j.status.is_finished()) {
                        (_, true) if j.elapsed > 0.0 => Some(ui.label(human_secs(j.elapsed))),
                        (Some(e), false) if j.elapsed > 0.0 => Some(ui.label(format!("{} · {} left", human_secs(j.elapsed), human_secs(e)))),
                        (Some(e), false) => Some(ui.weak(format!("~{}", human_secs(e)))),
                        (None, false) if j.scanning => Some(ui.weak("scanning…")),
                        _ => None,
                    };
                    if let (Some(r), Some(fin), false) = (r, fin, j.status.is_finished()) {
                        r.on_hover_text(format!("estimated finish ≈ {fin}"));
                    }
                });
                row.col(|ui| {
                    let mut label = j.status.label().to_string();
                    let waiting = j.in_memory();
                    let to_write = j.to_write();
                    if waiting {
                        label = "In memory".into();
                    } else if to_write {
                        label = "To write".into();
                    }
                    if (j.paused || (engine_paused && j.status.is_active())) && !j.status.is_finished() {
                        label = format!("{label} (paused)");
                    }
                    let r = ui.label(RichText::new(label).color(status_color(j.status, dark)));
                    if !j.note.is_empty() {
                        r.on_hover_text(&j.note);
                    } else if waiting {
                        r.on_hover_text("Read into memory, waiting for a free encoder");
                    } else if to_write {
                        r.on_hover_text("Encoded; waiting in the write queue for the next write batch");
                    }
                    if j.probing {
                        ui.spinner();
                    }
                    match j.status {
                        JobStatus::Held => {
                            if ui.small_button("Convert").clicked() {
                                actions.push(Action::Gate(j.id, true));
                            }
                            if ui.small_button("Skip").clicked() {
                                actions.push(Action::Gate(j.id, false));
                            }
                        }
                        JobStatus::NeedsPassword => {
                            if ui.small_button("Password…").clicked() {
                                actions.push(Action::Password(j.id, j.name.clone()));
                            }
                        }
                        JobStatus::Skipped if j.note.starts_with("low gain") || j.note.starts_with("early abort") => {
                            if ui.small_button("Convert anyway").clicked() {
                                actions.push(Action::Gate(j.id, true));
                            }
                        }
                        _ => {}
                    }
                    if !j.note.is_empty() && !matches!(j.status, JobStatus::Held) {
                        ui.weak(&j.note);
                    } else if j.status.is_finished() && (j.stats.failed > 0 || j.stats.archive_errors > 0) {
                        // What went wrong, by count; the log has the names.
                        let mut what = Vec::new();
                        if j.stats.failed > 0 {
                            what.push(format!("{} failed", j.stats.failed));
                        }
                        if j.stats.archive_errors > 0 {
                            what.push(crate::engine::archive_errors_text(j.stats.archive_errors));
                        }
                        let what = what.join(" · ");
                        ui.weak(format!("{what} (see log)")).on_hover_text(format!("{what}: the log lists each file and archive"));
                    }
                });

                let resp = row.response();
                // Screen readers (and UI Automation) see each row as a selectable item named after its job.
                resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::ListItem, true, is_sel, format!("{}, {}", j.name, j.status.label())));
                spans.push((i, resp.rect.top(), resp.rect.bottom()));
                let targets: Vec<u64> = if is_sel { selected.iter().copied().collect() } else { vec![j.id] };
                if resp.clicked() {
                    actions.push(Action::Click(j.id, resp.ctx.input(|i| i.modifiers)));
                }
                if resp.double_clicked() {
                    actions.push(Action::Probe(j.id));
                }
                if resp.secondary_clicked() && !is_sel {
                    actions.push(Action::Click(j.id, egui::Modifiers::NONE));
                }
                if resp.drag_started() {
                    resp.dnd_set_drag_payload(RowDrag(targets.clone()));
                }
                if resp.dnd_hover_payload::<RowDrag>().is_some() {
                    let below = resp.ctx.pointer_hover_pos().is_some_and(|p| p.y > resp.rect.center().y);
                    drop_line = Some(if below { resp.rect.bottom() } else { resp.rect.top() });
                }
                if let Some(p) = resp.dnd_release_payload::<RowDrag>() {
                    let below = resp.ctx.pointer_hover_pos().is_some_and(|p| p.y > resp.rect.center().y);
                    actions.push(Action::Move(p.0.clone(), MoveTo::Index(if below { i + 1 } else { i })));
                }
                resp.context_menu(|ui| context_menu(ui, j, &targets, &mut actions, &preset_names));
            });
        });
    });
    app.row_spans = spans;

    if let Some(y) = drop_line {
        let r = ui.max_rect();
        ui.painter().hline(r.x_range(), y, egui::Stroke::new(2.0, ui.visuals().selection.stroke.color));
    }
    if egui::DragAndDrop::has_payload_of_type::<RowDrag>(ui.ctx()) {
        if let (Some(p), Some(payload)) = (ui.ctx().pointer_hover_pos(), egui::DragAndDrop::payload::<RowDrag>(ui.ctx())) {
            let painter = ui.ctx().layer_painter(egui::LayerId::new(egui::Order::Tooltip, egui::Id::unique("row_drag")));
            painter.text(p + egui::vec2(14.0, 4.0), egui::Align2::LEFT_TOP, format!("move {} job(s)", payload.0.len()), egui::FontId::proportional(14.0), ui.visuals().strong_text_color());
        }
    }

    if ctrl_a && !ui.ctx().egui_wants_keyboard_input() {
        app.selected = jobs.iter().map(|j| j.id).collect();
    }
    if delete && !ui.ctx().egui_wants_keyboard_input() && !app.selected.is_empty() {
        let ids: Vec<u64> = app.selected.iter().copied().collect();
        actions.push(Action::Remove(ids));
    }
    let presets = app.settings.presets.clone();
    for a in actions {
        match a {
            Action::Click(id, m) => {
                if m.command {
                    if !app.selected.remove(&id) {
                        app.selected.insert(id);
                    }
                    app.anchor = Some(id);
                } else if m.shift {
                    let ids: Vec<u64> = jobs.iter().map(|j| j.id).collect();
                    let a = app.anchor.and_then(|a| ids.iter().position(|&x| x == a)).unwrap_or(0);
                    let b = ids.iter().position(|&x| x == id).unwrap_or(0);
                    let (lo, hi) = (a.min(b), a.max(b));
                    app.selected = ids[lo..=hi].iter().copied().collect();
                } else {
                    app.selected.clear();
                    app.selected.insert(id);
                    app.anchor = Some(id);
                }
            }
            Action::Move(ids, to) => app.engine.move_jobs(&ids, to),
            Action::Priority(ids, p) => app.engine.set_priority(&ids, p),
            Action::Preset(ids, name) => {
                let prof = name.and_then(|n| presets.get(&n).map(|p| (n.clone(), p.clone())));
                app.engine.set_job_profiles(&ids, prof);
            }
            Action::Probe(id) => app.probe_job = Some(id),
            Action::Password(id, name) => app.pw_prompt = Some(PasswordPrompt { job: id, name, value: String::new(), remember: true, reveal: false }),
            Action::Pause(ids, p) => {
                for id in ids {
                    app.engine.pause_job(id, p);
                }
            }
            Action::Gate(id, convert) => app.engine.gate_decision(id, convert),
            Action::Retry(ids) => {
                for id in ids {
                    app.engine.retry_job(id);
                }
                if app.settings.gui.auto_start {
                    app.engine.auto_start();
                }
            }
            Action::Cancel(ids) => {
                for id in ids {
                    app.engine.cancel_job(id);
                }
            }
            Action::Remove(ids) => {
                app.engine.remove_jobs(&ids);
                for id in ids {
                    app.selected.remove(&id);
                }
            }
            Action::Reveal(p) => reveal(&p),
            Action::Copy(s) => ui.ctx().copy_text(s),
        }
    }
}

fn context_menu(ui: &mut egui::Ui, j: &JobView, targets: &[u64], actions: &mut Vec<Action>, presets: &[String]) {
    let n = targets.len();
    if n > 1 {
        ui.weak(format!("{n} jobs"));
        ui.separator();
    }
    ui.menu_button("Priority", |ui| {
        for p in Priority::ALL {
            if ui.button(p.label()).clicked() {
                actions.push(Action::Priority(targets.to_vec(), p));
                ui.close();
            }
        }
    });
    ui.menu_button("Move", |ui| {
        for (label, to) in [("To top", MoveTo::Top), ("Up", MoveTo::Up), ("Down", MoveTo::Down), ("To bottom", MoveTo::Bottom)] {
            if ui.button(label).clicked() {
                actions.push(Action::Move(targets.to_vec(), to));
                ui.close();
            }
        }
    });
    ui.menu_button("Preset", |ui| {
        if ui.button("Current settings").clicked() {
            actions.push(Action::Preset(targets.to_vec(), None));
            ui.close();
        }
        for name in presets {
            if ui.button(name).clicked() {
                actions.push(Action::Preset(targets.to_vec(), Some(name.clone())));
                ui.close();
            }
        }
    });
    ui.separator();
    if ui.button("Probe / compare settings…").clicked() {
        actions.push(Action::Probe(j.id));
        ui.close();
    }
    if ui.button("Set password…").clicked() {
        actions.push(Action::Password(j.id, j.name.clone()));
        ui.close();
    }
    if j.paused {
        if ui.button("Resume").clicked() {
            actions.push(Action::Pause(targets.to_vec(), false));
            ui.close();
        }
    } else if !j.status.is_finished() && ui.button("Pause").clicked() {
        actions.push(Action::Pause(targets.to_vec(), true));
        ui.close();
    }
    if matches!(j.status, JobStatus::Held | JobStatus::Skipped) {
        if ui.button("Convert anyway").clicked() {
            actions.push(Action::Gate(j.id, true));
            ui.close();
        }
    }
    if j.status.is_finished() && ui.button("Retry").clicked() {
        actions.push(Action::Retry(targets.to_vec()));
        ui.close();
    }
    if !j.status.is_finished() && ui.button("Cancel").clicked() {
        actions.push(Action::Cancel(targets.to_vec()));
        ui.close();
    }
    if ui.button("Remove from queue").clicked() {
        actions.push(Action::Remove(targets.to_vec()));
        ui.close();
    }
    ui.separator();
    if ui.button("Show in folder").clicked() {
        actions.push(Action::Reveal(j.path.clone()));
        ui.close();
    }
    if ui.button("Copy path").clicked() {
        actions.push(Action::Copy(j.path.display().to_string()));
        ui.close();
    }
}

/// Open the file manager at a path.
pub(crate) fn reveal(p: &std::path::Path) {
    #[cfg(windows)]
    {
        let _ = crate::process::spawn_detached(std::process::Command::new("explorer").arg(format!("/select,{}", p.display())));
    }
    #[cfg(not(windows))]
    {
        let dir = if p.is_dir() { p.to_path_buf() } else { p.parent().map(|x| x.to_path_buf()).unwrap_or_default() };
        let _ = std::process::Command::new("xdg-open").arg(dir).spawn();
    }
}
