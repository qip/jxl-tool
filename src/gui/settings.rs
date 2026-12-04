//! Settings side panel.

use eframe::egui;
use egui::{Color32, RichText};

use super::{App, SettingsTab};
use crate::cjxlopts::{self, Kind, Level, OptDef};
use crate::config::{CpuPriority, ExistingPolicy, GateAction, OptionSet, OriginalsPolicy, PngTextPolicy, IoPriority};
use crate::formats::Group;
use crate::passwords;

pub(crate) fn settings_panel(app: &mut App, ui: &mut egui::Ui) {
    ui.add_space(4.0);
    ui.horizontal_wrapped(|ui| {
        for (t, label) in [
            (SettingsTab::Encoding, "Encoding"),
            (SettingsTab::Output, "Formats & output"),
            (SettingsTab::Gate, "Probe gate"),
            (SettingsTab::Originals, "Originals"),
            (SettingsTab::Passwords, "Passwords"),
            (SettingsTab::Performance, "Performance"),
            (SettingsTab::Tools, "Tools"),
        ] {
            ui.selectable_value(&mut app.tab, t, label);
        }
    });
    ui.separator();
    egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
        let before = app.settings.clone();
        match app.tab {
            SettingsTab::Encoding => encoding(app, ui),
            SettingsTab::Output => output(app, ui),
            SettingsTab::Gate => gate(app, ui),
            SettingsTab::Originals => originals(app, ui),
            SettingsTab::Passwords => passwords_tab(app, ui),
            SettingsTab::Performance => performance(app, ui),
            SettingsTab::Tools => tools(app, ui),
        }
        if app.settings != before {
            app.mark_settings();
        }
        ui.add_space(8.0);
        ui.weak("Changes are saved automatically and apply to jobs that start afterwards.");
    });
}

// ---------------------------------------------------------------- encoding

fn default_value(def: &OptDef) -> String {
    match def.kind {
        Kind::Flag => "1".into(),
        Kind::Int(lo, hi) => (if (lo..=hi).contains(&0) { 0 } else { lo }).to_string(),
        Kind::Float(lo, hi) => (if (lo..=hi).contains(&1.0) { 1.0 } else { lo }).to_string(),
        Kind::Choice(c) => c.first().map(|x| x.0.to_string()).unwrap_or_default(),
        Kind::Text => String::new(),
    }
}

fn value_widget(ui: &mut egui::Ui, def: &OptDef, set: &mut OptionSet) {
    let Some(v) = set.values.get_mut(def.key) else {
        match crate::cjxlopts::tool_default(def.key) {
            Some(d) => {
                let shown = match def.kind {
                    Kind::Choice(c) => c.iter().find(|x| x.0 == d).map_or(d, |x| x.1),
                    _ => d,
                };
                ui.weak(format!("{shown} (this tool's default)"));
            }
            None => {
                ui.weak("cjxl default");
            }
        }
        return;
    };
    match def.kind {
        Kind::Flag => {
            ui.weak("on");
        }
        Kind::Int(lo, hi) => {
            let mut x: i64 = v.parse().unwrap_or(lo);
            if ui.add(egui::DragValue::new(&mut x).range(lo..=hi)).changed() {
                *v = x.to_string();
            }
        }
        Kind::Float(lo, hi) => {
            let mut x: f64 = v.parse().unwrap_or(lo);
            if ui.add(egui::DragValue::new(&mut x).range(lo..=hi).speed(0.05).max_decimals(3)).changed() {
                *v = format!("{}", (x * 1000.0).round() / 1000.0);
            }
        }
        Kind::Choice(choices) => {
            let cur = choices.iter().find(|c| c.0 == v.as_str()).map(|c| format!("{} — {}", c.0, c.1)).unwrap_or_else(|| v.clone());
            egui::ComboBox::from_id_salt(("opt", def.key)).selected_text(cur).width(190.0).show_ui(ui, |ui| {
                for (k, label) in choices {
                    ui.selectable_value(v, k.to_string(), format!("{k} — {label}"));
                }
            });
        }
        Kind::Text => {
            ui.add(egui::TextEdit::singleline(v).desired_width(180.0));
        }
    }
}

fn encoding(app: &mut App, ui: &mut egui::Ui) {
    let tools = app.engine.tools();
    let caps = &tools.caps;
    // Presets.
    ui.horizontal_wrapped(|ui| {
        ui.label("Preset");
        let current = app.settings.preset.clone().filter(|p| app.settings.presets.get(p) == Some(&app.settings.profiles));
        let mut chosen: Option<String> = None;
        egui::ComboBox::from_id_salt("preset").selected_text(current.clone().unwrap_or_else(|| "(custom)".into())).width(220.0).show_ui(ui, |ui| {
            for name in app.settings.presets.keys() {
                if ui.selectable_label(current.as_deref() == Some(name), name).clicked() {
                    chosen = Some(name.clone());
                }
            }
        });
        if let Some(n) = chosen {
            app.settings.apply_preset(&n);
            app.renaming_preset = None;
        }
        if let Some(c) = &current {
            if app.renaming_preset.is_none() && ui.small_button("✏").on_hover_text("Rename this preset").clicked() {
                app.renaming_preset = Some((c.clone(), c.clone()));
                ui.memory_mut(|m| m.request_focus(egui::Id::unique("preset_rename")));
            }
            if ui.small_button("🗑").on_hover_text("Delete this preset").clicked() {
                app.settings.delete_preset(c);
                app.renaming_preset = None;
            }
        }
    });
    if let Some((old, typed)) = app.renaming_preset.as_mut() {
        let mut done = false;
        ui.horizontal_wrapped(|ui| {
            ui.label("Rename to");
            let edit = ui.add(egui::TextEdit::singleline(typed).id(egui::Id::unique("preset_rename")).desired_width(200.0));
            let name = typed.trim().to_string();
            let taken = name != *old && app.settings.presets.contains_key(&name);
            let ok = !name.is_empty() && !taken;
            let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if (ui.add_enabled(ok, egui::Button::new("Rename")).clicked() || (enter && ok)) && name != *old {
                if let Ok(new) = app.settings.rename_preset(old, &name) {
                    app.engine.rename_job_preset(old, &new);
                    if app.compare_presets.remove(old.as_str()) {
                        app.compare_presets.insert(new.clone());
                    }
                    if app.compare_same_as.as_deref() == Some(old.as_str()) {
                        app.compare_same_as = Some(new);
                    }
                }
                done = true;
            } else if enter && name == *old {
                done = true;
            }
            if ui.button("Cancel").clicked() || (edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Escape))) {
                done = true;
            }
            if taken {
                ui.colored_label(ui.visuals().warn_fg_color, "a preset has that name");
            }
        });
        if done {
            app.renaming_preset = None;
        }
    }
    ui.horizontal_wrapped(|ui| {
        ui.add(egui::TextEdit::singleline(&mut app.new_preset_name).hint_text("new preset name").desired_width(200.0));
        if ui.add_enabled(!app.new_preset_name.trim().is_empty(), egui::Button::new("Save as preset")).clicked() {
            app.settings.save_preset(&app.new_preset_name.clone());
            app.new_preset_name.clear();
        }
    });
    ui.separator();
    ui.horizontal_wrapped(|ui| {
        ui.label("Options for");
        for g in Group::ALL {
            ui.selectable_value(&mut app.group_tab, g, g.label());
        }
    });
    ui.horizontal_wrapped(|ui| {
        ui.checkbox(&mut app.show_advanced, "Advanced");
        ui.checkbox(&mut app.show_expert, "Expert");
        if ui.small_button("Copy to other groups").on_hover_text("Use this group's options for the other two groups as well").clicked() {
            let src = app.settings.profiles.get(app.group_tab).clone();
            for g in Group::ALL {
                if g != app.group_tab {
                    let dst = app.settings.profiles.get_mut(g);
                    for (k, v) in &src.values {
                        if g == Group::Jpeg && k == "lossless_jpeg" {
                            continue;
                        }
                        dst.values.insert(k.clone(), v.clone());
                    }
                }
            }
        }
    });
    let g = app.group_tab;
    let (show_adv, show_exp) = (app.show_advanced, app.show_expert);
    let set = app.settings.profiles.get_mut(g);
    for level in [Level::Basic, Level::Advanced, Level::Expert] {
        if level == Level::Advanced && !show_adv || level == Level::Expert && !show_exp {
            continue;
        }
        let title = match level {
            Level::Basic => "Basic",
            Level::Advanced => "Advanced",
            Level::Expert => "Expert",
        };
        egui::CollapsingHeader::new(title).id_salt(("lvl", title, g.key())).default_open(true).show(ui, |ui| {
            egui::Grid::new(("grid", title, g.key())).num_columns(2).striped(true).show(ui, |ui| {
                for def in cjxlopts::OPTIONS.iter().filter(|d| d.level == level) {
                    let supported = !caps.known || caps.supports(def);
                    let mut on = set.values.contains_key(def.key);
                    let mut label = def.label.to_string();
                    if !supported {
                        label.push_str(" (n/a)");
                    }
                    let hover = format!("{}\n\n{}{}", def.help, def.flag, if supported { "" } else { "\nNot supported by the installed cjxl." });
                    if ui.add_enabled(supported, egui::Checkbox::new(&mut on, label)).on_hover_text(hover).changed() {
                        if on {
                            set.values.insert(def.key.to_string(), default_value(def));
                            if def.key == "distance" {
                                set.values.remove("quality");
                            }
                            if def.key == "quality" {
                                set.values.remove("distance");
                            }
                        } else {
                            set.values.remove(def.key);
                        }
                    }
                    ui.add_enabled_ui(supported, |ui| value_widget(ui, def, set));
                    ui.end_row();
                }
            });
        });
    }
    ui.horizontal_wrapped(|ui| {
        ui.label("Extra args");
        ui.add(egui::TextEdit::singleline(&mut set.extra_args).hint_text("passed to cjxl as-is").desired_width(f32::INFINITY));
    });
    ui.add_space(4.0);
    ui.label(RichText::new("Command").strong());
    let preview = cjxlopts::preview(set, caps, app.settings.perf.threads_per_process);
    ui.add(egui::Label::new(RichText::new(preview).monospace()).wrap());
    let set = app.settings.profiles.get(g);
    let (warnings, errors) = cjxlopts::check(set, g, caps);
    for w in warnings {
        ui.colored_label(Color32::from_rgb(230, 160, 30), format!("⚠ {w}"));
    }
    for e in errors {
        ui.colored_label(Color32::from_rgb(230, 80, 70), format!("✖ {e}"));
    }
    if !cjxlopts::is_lossless(set, g) {
        ui.weak("Lossy for this group: results can only be checked for decodability, not compared to the original.");
    }
}

// ---------------------------------------------------------------- output

fn output(app: &mut App, ui: &mut egui::Ui) {
    let s = &mut app.settings;
    ui.label(RichText::new("Convert these formats").strong());
    ui.horizontal_wrapped(|ui| {
        let f = &mut s.formats;
        ui.checkbox(&mut f.jpeg, "JPEG");
        ui.checkbox(&mut f.png, "PNG/APNG");
        ui.checkbox(&mut f.gif, "GIF");
        ui.checkbox(&mut f.bmp, "BMP");
        ui.checkbox(&mut f.tiff, "TIFF");
        ui.checkbox(&mut f.webp, "WebP (lossless)");
        ui.checkbox(&mut f.tga, "TGA");
        ui.checkbox(&mut f.pnm, "PNM/PAM/PFM");
        ui.checkbox(&mut f.qoi, "QOI");
    });
    ui.weak("Lossy/animated WebP, multi-page TIFF and existing JXL are always left as they are.");
    ui.separator();
    ui.label(RichText::new("PNG text chunks").strong()).on_hover_text("cjxl keeps eXIf and XMP but drops other tEXt/zTXt/iTXt chunks (SD prompts, ComfyUI workflows, comments…)");
    ui.horizontal_wrapped(|ui| {
        ui.radio_value(&mut s.output.png_text, PngTextPolicy::Xmp, "Carry into XMP");
        ui.radio_value(&mut s.output.png_text, PngTextPolicy::Drop, "Drop");
        ui.radio_value(&mut s.output.png_text, PngTextPolicy::Skip, "Skip such files");
    });
    ui.label(RichText::new("Color profile and IPTC").strong());
    ui.checkbox(&mut s.output.keep_icc, "Keep the source ICC profile in lossy outputs").on_hover_text(
        "cjxl swaps the profile for the nearest built-in color space when encoding lossy. This puts the exact          profile back. sRGB stays as cjxl codes it. Color-managed viewers use the profile; decoders without          color management (djxl's default) then output linear sRGB.",
    );
    ui.checkbox(&mut s.output.iptc_to_xmp, "Carry IPTC into XMP").on_hover_text(
        "JPEG XL has no IPTC. IPTC that isn't already in the Exif/XMP is logged as a warning; with this on,          the whole IPTC block goes into the XMP instead (base64, jxliptc:IIM). JPEG transcodes keep their IPTC          for the rebuild to JPEG either way.",
    );
    ui.separator();
    ui.label(RichText::new("Output").strong());
    ui.horizontal_wrapped(|ui| {
        let mut mirror = s.output.out_dir.is_some();
        ui.checkbox(&mut mirror, "Write to another folder");
        if mirror && s.output.out_dir.is_none() {
            s.output.out_dir = rfd::FileDialog::new().set_title("Output folder").pick_folder();
        } else if !mirror {
            s.output.out_dir = None;
        }
        if let Some(d) = &s.output.out_dir {
            ui.label(d.display().to_string());
            if ui.small_button("Change…").clicked() {
                if let Some(d) = rfd::FileDialog::new().set_title("Output folder").pick_folder() {
                    s.output.out_dir = Some(d);
                }
            }
        } else {
            ui.weak("(next to the originals)");
        }
    });
    ui.horizontal_wrapped(|ui| {
        ui.label("When the output exists");
        egui::ComboBox::from_id_salt("existing")
            .selected_text(match s.output.existing {
                ExistingPolicy::Skip => "Skip",
                ExistingPolicy::Overwrite => "Overwrite",
                ExistingPolicy::Rename => "Rename",
            })
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut s.output.existing, ExistingPolicy::Skip, "Skip");
                ui.selectable_value(&mut s.output.existing, ExistingPolicy::Overwrite, "Overwrite");
                ui.selectable_value(&mut s.output.existing, ExistingPolicy::Rename, "Rename");
            });
    });
    ui.horizontal_wrapped(|ui| {
        ui.label("Keep the original when a file saves less than");
        ui.add(egui::DragValue::new(&mut s.output.min_file_saving_pct).range(0.0..=90.0).suffix(" %"));
    });
    ui.checkbox(&mut s.output.restore_parent_mtime, "Keep folders' modification times");
    ui.separator();
    ui.label(RichText::new("Archives").strong());
    ui.checkbox(&mut s.output.archives_in_folders, "Convert archives found in folders");
    ui.checkbox(&mut s.output.smart_root, "Use the archive's single top folder as the output folder");
    ui.horizontal_wrapped(|ui| {
        ui.checkbox(&mut s.output.nested_archives, "Extract archives inside archives, depth");
        ui.add_enabled(s.output.nested_archives, egui::DragValue::new(&mut s.output.max_nested_depth).range(1..=16));
    });
    if cfg!(target_os = "linux") {
        ui.checkbox(&mut s.output.nested_rar_tmpfs, "Nested RAR via /dev/shm (tmpfs)");
    } else {
        ui.weak("Nested RAR archives are copied as-is (UnRAR can't read from memory).");
    }
    ui.horizontal_wrapped(|ui| {
        ui.label("Zip name encoding (non-UTF-8)");
        egui::ComboBox::from_id_salt("zipenc").selected_text(s.output.zip_encoding.clone()).show_ui(ui, |ui| {
            for e in ["auto", "utf8", "cp932", "gbk", "big5", "euc-kr", "cp437", "cp866", "windows-1252", "windows-1251"] {
                ui.selectable_value(&mut s.output.zip_encoding, e.to_string(), e);
            }
        });
    });
}

// ---------------------------------------------------------------- gate

fn gate(app: &mut App, ui: &mut egui::Ui) {
    let g = &mut app.settings.gate;
    ui.checkbox(&mut g.enabled, RichText::new("Probe folders and archives before converting").strong());
    ui.add_enabled_ui(g.enabled, |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.label("Minimum projected saving");
            ui.add(egui::DragValue::new(&mut g.min_saving_pct).range(0.0..=90.0).suffix(" %"));
        });
        ui.horizontal_wrapped(|ui| {
            ui.label("Samples");
            ui.add(egui::DragValue::new(&mut g.samples).range(1..=256));
            ui.label("up to");
            ui.add(egui::DragValue::new(&mut g.max_samples).range(1..=1024)).on_hover_text("More samples are taken while the result is too close to the threshold to call");
        });
        ui.horizontal_wrapped(|ui| {
            ui.label("Below the threshold");
            ui.radio_value(&mut g.action, GateAction::Skip, "Skip the job");
            ui.radio_value(&mut g.action, GateAction::Hold, "Hold for my decision");
            ui.radio_value(&mut g.action, GateAction::Convert, "Convert anyway (log only)");
        });
        ui.checkbox(&mut g.per_group, "Folders: decide per format group (e.g. skip PNGs, still convert JPEGs)");
    });
    ui.separator();
    ui.checkbox(&mut g.early_abort, RichText::new("Early abort for archives").strong());
    ui.add_enabled_ui(g.early_abort, |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.label("Check the real saving after");
            let mut pct = g.early_abort_fraction * 100.0;
            if ui.add(egui::DragValue::new(&mut pct).range(1.0..=100.0).suffix(" %")).changed() {
                g.early_abort_fraction = pct / 100.0;
            }
            ui.label("of an archive's images");
        });
        ui.weak(format!("Stops and deletes the partial output when the saving is below {}%. The archive itself is never touched.", g.min_saving_pct));
    });
}

// ---------------------------------------------------------------- originals

fn originals(app: &mut App, ui: &mut egui::Ui) {
    let o = &mut app.settings.originals;
    ui.label(RichText::new("After a successful conversion").strong());
    ui.radio_value(&mut o.policy, OriginalsPolicy::Keep, "Keep originals");
    ui.radio_value(&mut o.policy, OriginalsPolicy::Recycle, "Move originals to the Recycle Bin / trash").on_hover_text(
        "Network and removable drives have no Recycle Bin: there originals are moved into a \"jxl-recycled\" folder in the job's folder, under their own paths, to move back or delete all at once.",
    );
    let was = o.policy;
    ui.radio_value(&mut o.policy, OriginalsPolicy::Delete, RichText::new("Delete originals permanently").color(Color32::from_rgb(230, 80, 70)));
    if o.policy == OriginalsPolicy::Delete && was != OriginalsPolicy::Delete {
        app.confirm_delete_originals = true;
    }
    ui.add_space(4.0);
    ui.checkbox(&mut o.verify, "Verify lossless results before removing originals");
    ui.weak("JPEG: djxl must rebuild the identical file. Other lossless images: pixels are compared. Lossy and animated results can only be checked for decoding.");
    ui.weak("Archives are only removed when every entry succeeded; multi-volume RAR sets go together.");
    ui.weak("Originals whose metadata would be lost (a warning in the log, e.g. IPTC in a lossy re-encode or an ICC profile) are kept. A lossless JPEG transcode keeps its IPTC for the JPEG rebuild, so that original can go.");
    ui.weak("Without a Recycle Bin (network and removable drives), \"recycled\" originals go to a jxl-recycled folder in the job's folder.");
    if app.confirm_delete_originals {
        let mut close = false;
        egui::Modal::new(egui::Id::unique("confirm_delete")).show(ui.ctx(), |ui| {
            ui.heading("Delete originals permanently?");
            ui.label("Originals will be deleted (not recycled) after each successful conversion. This can't be undone.");
            ui.horizontal_wrapped(|ui| {
                if ui.button("Yes, delete originals").clicked() {
                    close = true;
                }
                if ui.button("No, keep them").clicked() {
                    app.settings.originals.policy = OriginalsPolicy::Keep;
                    close = true;
                }
            });
        });
        if close {
            app.confirm_delete_originals = false;
        }
    }
}

// ---------------------------------------------------------------- passwords

fn passwords_tab(app: &mut App, ui: &mut egui::Ui) {
    ui.checkbox(&mut app.settings.use_saved_passwords, "Try the saved passwords for encrypted archives");
    ui.weak(if cfg!(windows) {
        "Stored encrypted for your Windows account (DPAPI). Never written to logs, reports or the saved queue."
    } else {
        "Stored in a file readable only by you (0600). Never written to logs, reports or the saved queue."
    });
    small_truncated(ui, passwords::store_path().display().to_string());
    ui.separator();
    let mut list = app.saved_passwords.clone();
    let mut changed = false;
    ui.horizontal_wrapped(|ui| {
        ui.strong(format!("{} saved, tried in this order", list.len()));
        ui.toggle_value(&mut app.reveal_passwords, "👁 Reveal");
    });
    let mut action: Option<(usize, i32)> = None;
    egui::Grid::new("pwlist").num_columns(2).striped(true).show(ui, |ui| {
        for (i, p) in list.iter().enumerate() {
            ui.monospace(if app.reveal_passwords { p.clone() } else { passwords::mask(p) });
            ui.horizontal_wrapped(|ui| {
                if ui.small_button("⬆").clicked() {
                    action = Some((i, -1));
                }
                if ui.small_button("⬇").clicked() {
                    action = Some((i, 1));
                }
                if ui.small_button("🗑").clicked() {
                    action = Some((i, 0));
                }
            });
            ui.end_row();
        }
    });
    if let Some((i, d)) = action {
        match d {
            0 => {
                list.remove(i);
            }
            -1 if i > 0 => list.swap(i, i - 1),
            1 if i + 1 < list.len() => list.swap(i, i + 1),
            _ => {}
        }
        changed = true;
    }
    ui.horizontal_wrapped(|ui| {
        let r = ui.add(egui::TextEdit::singleline(&mut app.new_password).password(!app.reveal_passwords).hint_text("add a password").desired_width(220.0));
        let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
        if (ui.button("Add").clicked() || enter) && !app.new_password.is_empty() {
            if !list.contains(&app.new_password) {
                list.push(std::mem::take(&mut app.new_password));
                changed = true;
            }
            app.new_password.clear();
        }
    });
    if changed {
        match app.engine.set_saved_passwords(list.clone()) {
            Ok(()) => app.saved_passwords = list,
            Err(e) => app.flash(format!("Could not save passwords: {e}")),
        }
    }
}

// ---------------------------------------------------------------- performance

fn performance(app: &mut App, ui: &mut egui::Ui) {
    let p = &mut app.settings.perf;
    let eff = p.effective_workers();
    egui::Grid::new("perf").num_columns(2).show(ui, |ui| {
        ui.label("Parallel cjxl processes");
        ui.add(egui::DragValue::new(&mut p.workers).range(0..=256).custom_formatter(move |v, _| if v == 0.0 { format!("auto ({eff})") } else { format!("{v}") }));
        ui.end_row();
        ui.label("Threads per cjxl");
        ui.add(egui::DragValue::new(&mut p.threads_per_process).range(1..=64));
        ui.end_row();
        ui.label("CPU priority");
        ui.horizontal_wrapped(|ui| {
            for c in [CpuPriority::Idle, CpuPriority::Below, CpuPriority::Normal] {
                ui.radio_value(&mut p.priority, c, c.label());
            }
        });
        ui.end_row();
        ui.label("Read-ahead memory").on_hover_text("Image files and archive entries are read into memory in batches ahead of the encoders: reading stops when this is full.");
        ui.add(egui::DragValue::new(&mut p.memory_budget_mb).range(64..=65536).suffix(" MB"));
        ui.end_row();
        ui.label("Read next batch below").on_hover_text("The next batch is read when the files waiting in the read-ahead memory are down to this share of it (or a worker has nothing left to do). Between batches the disk is left alone.");
        ui.add(egui::DragValue::new(&mut p.refill_pct).range(0..=90).suffix(" %"));
        ui.end_row();
        ui.label("Write batch").on_hover_text("Workers only encode; one writer writes every output, one after another. Outputs wait in the read-ahead memory and are written in one go when they reach this size (at most half the memory), when the encoders have nothing left to do, or when a job is stopped. 0: write each as soon as it is encoded.");
        ui.add(egui::DragValue::new(&mut p.write_batch_mb).range(0..=65536).suffix(" MB"));
        ui.end_row();
        ui.label("Disk I/O priority").on_hover_text("Of the tool's reading of sources and writing of outputs. Lower lets other programs use the disk first. Windows: UnRAR and the tar fallback read at normal priority. Linux: needs the BFQ I/O scheduler.");
        ui.horizontal_wrapped(|ui| {
            for c in [IoPriority::Normal, IoPriority::Low, IoPriority::VeryLow] {
                ui.radio_value(&mut p.io_priority, c, c.label());
            }
        });
        ui.end_row();
    });
    ui.weak("Worker count, CPU priority and memory apply immediately; I/O priority from the next file.");
    ui.separator();
    ui.checkbox(&mut app.settings.gui.log_files, "Show every file in the log");
}

// ---------------------------------------------------------------- tools

/// One line of small text that never widens the panel: truncated, full text on hover.
fn small_truncated(ui: &mut egui::Ui, text: String) {
    ui.add(egui::Label::new(RichText::new(&text).small()).truncate()).on_hover_text(text);
}

fn path_row(ui: &mut egui::Ui, label: &str, value: &mut Option<std::path::PathBuf>, found: &crate::tools::Tool) {
    ui.horizontal(|ui| {
        ui.add_sized([48.0, 18.0], egui::Label::new(label));
        let mut s = value.as_ref().map(|p| p.display().to_string()).unwrap_or_default();
        let w = (ui.available_width() - 36.0).clamp(120.0, 360.0);
        if ui.add(egui::TextEdit::singleline(&mut s).hint_text("auto (next to jxl-tool, then PATH)").desired_width(w)).changed() {
            *value = if s.trim().is_empty() { None } else { Some(s.trim().into()) };
        }
        if ui.small_button("…").clicked() {
            if let Some(f) = rfd::FileDialog::new().pick_file() {
                *value = Some(f);
            }
        }
    });
    ui.horizontal(|ui| {
        ui.add_space(56.0);
        match &found.path {
            Some(p) => small_truncated(ui, format!("{} {}", p.display(), found.version)),
            None => {
                ui.small(RichText::new("not found").color(Color32::from_rgb(230, 80, 70)));
            }
        }
    });
    ui.add_space(2.0);
}

fn tools(app: &mut App, ui: &mut egui::Ui) {
    let t = app.engine.tools();
    path_row(ui, "cjxl", &mut app.settings.tools.cjxl, &t.cjxl);
    path_row(ui, "djxl", &mut app.settings.tools.djxl, &t.djxl);
    path_row(ui, "bsdtar", &mut app.settings.tools.bsdtar, &t.bsdtar);
    if t.caps.known {
        ui.weak(format!("cjxl reports {} options; options it doesn't know are grayed out.", t.caps.flags.len()));
    }
    if ui.button("Detect again").clicked() {
        app.engine.rediscover_tools();
    }
    ui.separator();
    ui.label(RichText::new("Integration").strong());
    #[cfg(windows)]
    {
        if ui.button("Add “JPEG XL (jxl-tool)” to Explorer's Send to menu").clicked() {
            match create_sendto_shortcut() {
                Ok(p) => app.flash(format!("Created {}", p.display())),
                Err(e) => app.flash(format!("Could not create the shortcut: {e}")),
            }
        }
        ui.weak("Sending files or folders there adds them to this window (or starts it).");
    }
    ui.horizontal(|ui| {
        ui.label("Config:");
        small_truncated(ui, crate::config::config_path().display().to_string());
    });
}

#[cfg(windows)]
fn create_sendto_shortcut() -> Result<std::path::PathBuf, String> {
    use std::os::windows::process::CommandExt;
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let appdata = std::env::var("APPDATA").map_err(|e| e.to_string())?;
    let lnk = std::path::Path::new(&appdata).join(r"Microsoft\Windows\SendTo\JPEG XL (jxl-tool).lnk");
    let q = |s: &std::path::Path| s.display().to_string().replace('\'', "''");
    let script = format!(
        "$s=(New-Object -ComObject WScript.Shell).CreateShortcut('{}'); $s.TargetPath='{}'; $s.WorkingDirectory='{}'; $s.Description='Convert to JPEG XL with jxl-tool'; $s.Save()",
        q(&lnk),
        q(&exe),
        q(exe.parent().unwrap_or(std::path::Path::new(".")))
    );
    let st = std::process::Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .creation_flags(0x0800_0000)
        .status()
        .map_err(|e| e.to_string())?;
    if st.success() { Ok(lnk) } else { Err(format!("powershell exited with {st}")) }
}
