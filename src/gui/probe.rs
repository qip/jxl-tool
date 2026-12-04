//! Probe window: samples, projections, compare settings, gate decision.

use eframe::egui;
use egui::{Color32, RichText};
use egui_extras::{Column, TableBuilder};

use super::App;
use crate::engine::JobStatus;
use crate::probe;
use crate::util::{human_bytes, human_secs};

pub(crate) fn probe_window(app: &mut App, ctx: &egui::Context) {
    let Some(id) = app.probe_job else {
        app.compare_job = None;
        return;
    };
    let Some(job) = app.snap.jobs.iter().find(|j| j.id == id).cloned() else {
        app.probe_job = None;
        return;
    };
    // What this job would encode with now, and the preset that has exactly those options.
    let current = app.engine.job_profiles(id).map(|(_, p)| p).unwrap_or_else(|| app.settings.profiles.clone());
    let same_as: Option<String> = app.settings.presets.iter().find(|(_, p)| **p == current).map(|(n, _)| n.clone());
    if app.compare_job != Some(id) {
        // Newly opened: precheck the current settings, under their preset's name if they have one.
        app.compare_job = Some(id);
        app.compare_current = same_as.is_none();
        app.compare_presets = same_as.iter().cloned().collect();
        app.compare_same_as = same_as.clone();
    } else if app.compare_same_as != same_as {
        // The current settings changed while the window is open: a check on them moves along.
        let was_checked = match app.compare_same_as.take() {
            Some(old) => app.compare_presets.remove(&old),
            None => std::mem::take(&mut app.compare_current),
        };
        if was_checked {
            match &same_as {
                Some(n) => {
                    app.compare_presets.insert(n.clone());
                }
                None => app.compare_current = true,
            }
        }
        app.compare_same_as = same_as.clone();
    }
    let mut open = true;
    let mut run_compare: Option<Vec<(String, crate::config::Profiles)>> = None;
    let mut apply: Option<(String, crate::config::Profiles)> = None;
    let mut gate: Option<bool> = None;
    let mut reprobe = false;
    let mut samples_changed = false;
    egui::Window::new(format!("Probe — {}", job.name)).id(egui::Id::unique("probe_win")).open(&mut open).default_size([760.0, 520.0]).resizable(true).show(ctx, |ui| {
        ui.label(job.path.display().to_string());
        let gate_pct = app.settings.gate.min_saving_pct;
        if let Some(results) = job.probe.as_ref() {
            if let Some(r) = results.first() {
                ui.separator();
                ui.horizontal(|ui| {
                    ui.label(RichText::new(format!("Projected: {} → {}", human_bytes(r.image_bytes), human_bytes(r.projected_out))).strong());
                    let c = if r.saving_pct >= gate_pct { Color32::from_rgb(90, 180, 90) } else { Color32::from_rgb(230, 140, 40) };
                    ui.label(RichText::new(format!("saving {:.1}% ± {:.1}%", r.saving_pct, r.saving_err_pct)).color(c).strong());
                    ui.label(format!("≈ {} with {} workers", human_secs(r.projected_secs), r.workers));
                    let reused = r.samples.iter().filter(|s| s.cached).count();
                    if reused > 0 {
                        ui.weak(format!("({} of {} images sampled, {reused} from earlier probes)", r.samples.len(), r.candidates));
                    } else {
                        ui.weak(format!("({} of {} images sampled)", r.samples.len(), r.candidates));
                    }
                });
                for g in &r.groups {
                    ui.label(format!(
                        "  {}: {} files, {} → ~{} ({:.1}%, {} samples)",
                        g.group.label(),
                        g.total_files,
                        human_bytes(g.total_bytes),
                        human_bytes(g.projected_out),
                        100.0 * g.ratio,
                        g.samples
                    ));
                }
                if matches!(job.status, JobStatus::Held | JobStatus::Skipped) || r.saving_pct < gate_pct {
                    ui.horizontal(|ui| {
                        ui.colored_label(Color32::from_rgb(230, 140, 40), format!("Below the {gate_pct}% gate."));
                        if ui.button("Convert anyway").clicked() {
                            gate = Some(true);
                        }
                        if matches!(job.status, JobStatus::Held) && ui.button("Skip job").clicked() {
                            gate = Some(false);
                        }
                    });
                }
                ui.separator();
                ui.label(RichText::new(format!("Samples — {}", r.label)).strong());
                TableBuilder::new(ui)
                    .id_salt("samples")
                    .striped(true)
                    .max_scroll_height(220.0)
                    .column(Column::initial(80.0))
                    .column(Column::initial(80.0))
                    .column(Column::initial(60.0))
                    .column(Column::initial(60.0))
                    .column(Column::initial(76.0))
                    .column(Column::remainder().clip(true))
                    .header(20.0, |mut h| {
                        for t in ["In", "Out", "Ratio", "Time", "Speed", "File"] {
                            h.col(|ui| {
                                ui.strong(t);
                            });
                        }
                    })
                    .body(|body| {
                        body.rows(20.0, r.samples.len(), |mut row| {
                            let s = &r.samples[row.index()];
                            row.col(|ui| {
                                ui.label(human_bytes(s.in_bytes));
                            });
                            row.col(|ui| {
                                ui.label(human_bytes(s.out_bytes));
                            });
                            row.col(|ui| {
                                if s.failed {
                                    ui.colored_label(Color32::from_rgb(230, 80, 70), "failed");
                                    return;
                                }
                                let ratio = if s.in_bytes > 0 { 100.0 * s.out_bytes as f64 / s.in_bytes as f64 } else { 0.0 };
                                let c = if ratio >= 100.0 { Color32::from_rgb(230, 140, 40) } else { ui.visuals().text_color() };
                                ui.colored_label(c, format!("{ratio:.1}%"));
                            });
                            row.col(|ui| {
                                if s.cached {
                                    ui.weak(format!("{:.2}s", s.secs)).on_hover_text("From an earlier probe of this file with the same settings");
                                } else {
                                    ui.label(format!("{:.2}s", s.secs));
                                }
                            });
                            row.col(|ui| {
                                if s.secs > 0.0 {
                                    ui.label(format!("{:.2} MB/s", s.in_bytes as f64 / 1_048_576.0 / s.secs));
                                }
                            });
                            row.col(|ui| {
                                let r = ui.label(&s.name);
                                if !s.note.is_empty() {
                                    r.on_hover_text(&s.note);
                                }
                            });
                        });
                    });
            }
            if results.len() > 1 || results.first().is_some_and(|r| r.label != probe::CURRENT) {
                ui.separator();
                ui.label(RichText::new("Comparison (same samples)").strong());
                egui::Grid::new("cmp").num_columns(5).striped(true).show(ui, |ui| {
                    for t in ["Settings", "Saving", "Projected size", "Time", ""] {
                        ui.strong(t);
                    }
                    ui.end_row();
                    let best = results.iter().map(|r| r.saving_pct).fold(f64::MIN, f64::max);
                    for r in results.iter() {
                        ui.label(&r.label);
                        let txt = RichText::new(format!("{:.1}%", r.saving_pct));
                        ui.label(if (r.saving_pct - best).abs() < 1e-9 { txt.strong() } else { txt });
                        ui.label(human_bytes(r.projected_out));
                        ui.label(human_secs(r.projected_secs));
                        if let Some((_, p)) = app.compare_variants.iter().find(|(l, _)| *l == r.label) {
                            if ui.small_button("Use for this job").clicked() {
                                apply = Some((r.label.clone(), p.clone()));
                            }
                        } else {
                            ui.label("");
                        }
                        ui.end_row();
                    }
                });
            }
        } else if !job.probing {
            ui.weak("No probe results yet: set the number of random samples below and press a Probe button.");
        }
        ui.separator();
        ui.label(RichText::new("Compare settings").strong());
        ui.horizontal_wrapped(|ui| {
            ui.label("Settings");
            if same_as.is_none() {
                ui.checkbox(&mut app.compare_current, probe::CURRENT).on_hover_text("The options this job would use now (no preset has exactly these)");
            }
            for name in app.settings.presets.keys() {
                let mut on = app.compare_presets.contains(name);
                let text = if same_as.as_deref() == Some(name.as_str()) { format!("{name} (current)") } else { name.clone() };
                if ui.checkbox(&mut on, text).changed() {
                    if on {
                        app.compare_presets.insert(name.clone());
                    } else {
                        app.compare_presets.remove(name);
                    }
                }
            }
        });
        ui.horizontal(|ui| {
            ui.label("Option values");
            ui.add(egui::TextEdit::singleline(&mut app.compare_spec).hint_text("effort=5,7,9  or  lossless:distance=0,0.5,1").desired_width(260.0));
            ui.weak("applied to each checked setting; empty = compare them as they are");
        });
        let mut bases = Vec::new();
        if same_as.is_none() && app.compare_current {
            bases.push((probe::CURRENT.to_string(), current.clone()));
        }
        bases.extend(app.settings.presets.iter().filter(|(n, _)| app.compare_presets.contains(*n)).map(|(n, p)| (n.clone(), p.clone())));
        let planned = probe::compare_variants(&bases, Some(&app.compare_spec));
        ui.separator();
        ui.horizontal_wrapped(|ui| {
            ui.label("Random samples");
            samples_changed = ui
                .add(egui::DragValue::new(&mut app.settings.gui.probe_samples).range(1..=1000))
                .on_hover_text("Images to encode. The picks are the same every time; a larger number keeps them and adds more.")
                .changed();
            if ui
                .add_enabled(!job.probing, egui::Button::new("Probe current setting"))
                .on_hover_text("Encode the samples with the settings this job will use")
                .clicked()
            {
                reprobe = true;
            }
            let runs = planned.as_ref().map_or(0, |v| v.len());
            let label = if runs == 1 { "Probe 1 setting comparison".to_string() } else { format!("Probe {runs} settings comparison") };
            if ui
                .add_enabled(!job.probing && runs > 0, egui::Button::new(label))
                .on_hover_text("Encode the same samples with each checked setting and compare them")
                .clicked()
            {
                run_compare = planned.as_ref().ok().cloned();
            }
            if job.probing {
                ui.spinner();
                ui.label("encoding samples…");
            }
        });
        ui.horizontal_wrapped(|ui| {
            let kept = app.engine.probe_cache_len();
            if kept > 0
                && ui
                    .add_enabled(!job.probing, egui::Button::new("Forget earlier results").small())
                    .on_hover_text(format!(
                        "Probes reuse files already encoded with the same settings ({kept} kept). Forget them to encode and time everything again."
                    ))
                    .clicked()
            {
                app.engine.clear_probe_cache();
            }
            match &planned {
                Err(e) => {
                    ui.colored_label(Color32::from_rgb(230, 80, 70), format!("Option values: {e}"));
                }
                Ok(_) if bases.is_empty() => {
                    ui.weak("Check at least one setting.");
                }
                Ok(_) => {}
            }
        });
    });
    if !open {
        app.probe_job = None;
        app.compare_job = None;
    }
    if samples_changed {
        app.mark_settings();
    }
    let n = app.settings.gui.probe_samples.max(1);
    if reprobe {
        app.engine.probe_job(id, Vec::new(), n);
    }
    if let Some(v) = run_compare {
        app.compare_variants = v.clone();
        app.engine.probe_job(id, v, n);
    }
    if let Some((label, p)) = apply {
        app.engine.set_job_profiles(&[id], Some((label.clone(), p)));
        app.flash(format!("{} will use “{label}”", job.name));
    }
    if let Some(convert) = gate {
        app.engine.gate_decision(id, convert);
    }
}
