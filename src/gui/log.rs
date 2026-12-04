//! Log panel with level filters, search and report export.

use eframe::egui;
use egui::{Color32, RichText};

use super::App;
use crate::engine::LogLevel;

pub(crate) fn log_panel(app: &mut App, ui: &mut egui::Ui) {
    ui.add_space(2.0);
    ui.horizontal(|ui| {
        ui.strong("Log");
        ui.toggle_value(&mut app.log_show[0], "Info");
        ui.toggle_value(&mut app.log_show[1], "Warnings");
        ui.toggle_value(&mut app.log_show[2], "Errors");
        if ui.checkbox(&mut app.settings.gui.log_files, "Files").on_hover_text("Log every converted/kept/skipped file").changed() {
            app.mark_settings();
        }
        ui.add(egui::TextEdit::singleline(&mut app.log_search).hint_text("filter").desired_width(160.0));
        if ui.button("Clear").clicked() {
            app.log.clear();
        }
        if ui.button("Copy").clicked() {
            let text: String = app.log.iter().map(|l| format!("{} [{:?}] {}\n", l.time.format("%H:%M:%S"), l.level, l.text)).collect();
            ui.ctx().copy_text(text);
        }
        if ui.button("Export report…").on_hover_text("Every processed file with sizes, ratio, time and outcome (CSV or JSON)").clicked() {
            if let Some(path) = rfd::FileDialog::new().set_file_name("jxl-tool-report.csv").add_filter("CSV", &["csv"]).add_filter("JSON", &["json"]).save_file() {
                match crate::report::write(&path, &app.engine.results()) {
                    Ok(()) => app.flash(format!("Report written to {}", path.display())),
                    Err(e) => app.flash(format!("Report failed: {e}")),
                }
            }
        }
    });
    ui.separator();
    let search = app.log_search.to_lowercase();
    let show = app.log_show;
    let lines: Vec<&super::LogLine> = app
        .log
        .iter()
        .filter(|l| match l.level {
            LogLevel::Info => show[0],
            LogLevel::Warn => show[1],
            LogLevel::Error => show[2],
        })
        .filter(|l| search.is_empty() || l.text.to_lowercase().contains(&search))
        .collect();
    let row_h = egui::TextStyle::Monospace.resolve(ui.style()).size + 4.0;
    egui::ScrollArea::vertical().auto_shrink([false, false]).stick_to_bottom(true).show_rows(ui, row_h, lines.len(), |ui, range| {
        for l in &lines[range] {
            let color = match l.level {
                LogLevel::Info if l.file => ui.visuals().weak_text_color(),
                LogLevel::Info => ui.visuals().text_color(),
                LogLevel::Warn => Color32::from_rgb(230, 160, 30),
                LogLevel::Error => Color32::from_rgb(230, 80, 70),
            };
            let job = l.job.map(|j| format!("#{j} ")).unwrap_or_default();
            ui.add(egui::Label::new(RichText::new(format!("{} {job}{}", l.time.format("%H:%M:%S"), l.text)).monospace().color(color)).truncate());
        }
    });
}
