//! Options side panel. Each `ui_*_section` returning `bool` reports a changed setting
//! that still has to be saved.

use super::*;

impl FanApp {
    pub(super) fn ui_options_panel(&mut self, ui: &mut egui::Ui, snap: &Snapshot) {
        egui::Panel::right("settings")
            .resizable(true)
            .default_size(300.0)
            .show(ui, |ui| {
                ui.heading(t!("options.heading").to_string());
                ui.separator();
                ui.label(t!("options.backend_heading").to_string());
                let status_text = match &self.status {
                    BackendStatus::Disabled => t!("registry.hw_probe_disabled").to_string(),
                    BackendStatus::Ok(detail) => {
                        t!("registry.pawnio_ok", detail = detail).to_string()
                    }
                    BackendStatus::NeedsAdmin => t!("registry.needs_admin").to_string(),
                    BackendStatus::NotInstalled => t!("registry.not_installed").to_string(),
                };
                ui.small(status_text);
                ui.small(
                    t!(
                        "top_bar.debug_counts",
                        temps = snap.temps.len(),
                        fans = snap.fans.len(),
                        controls = snap.controls.len(),
                        tick = snap.tick
                    )
                    .to_string(),
                );
                ui.separator();
                let mut dirty = false;
                dirty |= ui
                    .checkbox(
                        &mut self.settings.hide_zero_rpm,
                        t!("options.hide_zero_rpm").to_string(),
                    )
                    .changed();
                dirty |= ui
                    .checkbox(
                        &mut self.settings.hide_zero_duty_controls,
                        t!("options.hide_zero_duty_controls").to_string(),
                    )
                    .changed();
                ui.separator();

                // Everything below can get long (graph sensors, metrics, updates, …);
                // scroll it so the Close button below always stays reachable.
                egui::ScrollArea::vertical()
                    .id_salt("options_scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        self.ui_about_section(ui);
                        dirty |= self.ui_updates_section(ui);
                        self.ui_theme_section(ui);
                        self.ui_language_section(ui);
                        dirty |= self.ui_graph_section(ui, snap);
                        dirty |= self.ui_panels_section(ui);
                        dirty |= self.ui_activity_section(ui);
                        dirty |= self.ui_metrics_section(ui);
                    });

                if dirty {
                    self.settings.clamp_graph_options();
                    self.settings.save();
                }
                ui.separator();
                if ui.button(t!("common.close").to_string()).clicked() {
                    self.show_settings = false;
                }
            });
    }

    fn ui_updates_section(&mut self, ui: &mut egui::Ui) -> bool {
        let mut dirty = false;
        egui::CollapsingHeader::new(t!("options.section_updates").to_string())
            .default_open(true)
            .show(ui, |ui| {
                ui.add_space(2.0);
                let big_button = egui::Button::new(
                    egui::RichText::new(t!("options.check_updates_button").to_string())
                        .size(16.0)
                        .strong(),
                );
                if ui
                    .add_sized([ui.available_width(), 36.0], big_button)
                    .clicked()
                {
                    self.updates.check_now();
                }
                match self.updates.status() {
                    Some(UpdateStatus::Checking) => {
                        ui.small(t!("options.checking").to_string());
                    }
                    Some(UpdateStatus::UpToDate) => {
                        ui.small(
                            t!("options.up_to_date", version = env!("CARGO_PKG_VERSION"))
                                .to_string(),
                        );
                    }
                    Some(UpdateStatus::Available { version, url }) => {
                        ui.colored_label(
                            theme::ok(ui.visuals()),
                            t!("options.new_version_available", version = version).to_string(),
                        );
                        ui.hyperlink_to(t!("options.open_release_page").to_string(), url);
                    }
                    Some(UpdateStatus::Error(e)) => {
                        ui.colored_label(
                            theme::warn(ui.visuals()),
                            t!("options.check_failed", error = e).to_string(),
                        );
                    }
                    None => {}
                }
                ui.add_space(6.0);
                ui.separator();
                let mut launch = self.settings.launch_on_startup;
                if ui
                    .checkbox(&mut launch, t!("options.launch_on_startup").to_string())
                    .on_hover_text(t!("options.launch_on_startup_tooltip").to_string())
                    .changed()
                {
                    match crate::autostart::set_enabled(launch) {
                        Ok(()) => {
                            self.settings.launch_on_startup = launch;
                            self.settings.startup_prompt_shown = true;
                            dirty = true;
                        }
                        Err(e) => {
                            self.profile_status =
                                Some(format!("{}: {e}", t!("options.launch_on_startup_err")));
                        }
                    }
                }
            });
        dirty
    }

    fn ui_theme_section(&mut self, ui: &mut egui::Ui) {
        egui::CollapsingHeader::new(t!("options.section_theme").to_string())
            .default_open(false)
            .show(ui, |ui| {
                egui::ComboBox::from_id_salt("theme_pick")
                    .selected_text(self.settings.theme.label())
                    .show_ui(ui, |ui| {
                        for choice in ThemeChoice::ALL {
                            let selected = self.settings.theme == choice;
                            if ui.selectable_label(selected, choice.label()).clicked() && !selected
                            {
                                self.settings.theme = choice;
                                theme::apply(ui.ctx(), choice);
                                self.settings.save();
                            }
                        }
                    });
                if ui
                    .checkbox(
                        &mut self.settings.system_font,
                        t!("options.system_font").to_string(),
                    )
                    .changed()
                {
                    let lang = self.settings.language.as_deref().unwrap_or("en");
                    theme::install_fonts(ui.ctx(), self.settings.system_font, lang);
                    self.settings.save();
                }
            });
    }

    fn ui_language_section(&mut self, ui: &mut egui::Ui) {
        egui::CollapsingHeader::new(t!("options.section_language").to_string())
            .default_open(false)
            .show(ui, |ui| {
                let current_lang = self
                    .settings
                    .language
                    .clone()
                    .unwrap_or_else(|| "en".to_string());
                egui::ComboBox::from_id_salt("language_pick")
                    .selected_text(display_name_for(&current_lang))
                    .show_ui(ui, |ui| {
                        for code in SUPPORTED {
                            let selected = current_lang == code;
                            if ui
                                .selectable_label(selected, display_name_for(code))
                                .clicked()
                                && !selected
                            {
                                self.settings.language = Some(code.to_string());
                                rust_i18n::set_locale(code);
                                // CJK face follows the language.
                                theme::install_fonts(ui.ctx(), self.settings.system_font, code);
                                if let Some(tray) = &self.tray {
                                    tray.retranslate();
                                }
                                self.settings.save();
                            }
                        }
                    });
            });
    }

    fn ui_graph_section(&mut self, ui: &mut egui::Ui, snap: &Snapshot) -> bool {
        let mut dirty = false;
        egui::CollapsingHeader::new(t!("options.section_graph_sensors").to_string())
            .default_open(true)
            .show(ui, |ui| {
                dirty |= ui
                    .checkbox(
                        &mut self.settings.show_graph_panel,
                        t!("options.show_sensors_graph").to_string(),
                    )
                    .changed();
                ui.add_space(4.0);
                ui.label(t!("options.graph_style_heading").to_string());
                let current_style = self.settings.graph_style;
                egui::ComboBox::from_id_salt("graph_style_pick")
                    .selected_text(t!(current_style.display_key()).to_string())
                    .show_ui(ui, |ui| {
                        for style in GraphStyle::ALL {
                            let enabled =
                                style == GraphStyle::Classic || self.shader_backend_available;
                            let selected = current_style == style;
                            ui.add_enabled_ui(enabled, |ui| {
                                if ui
                                    .selectable_label(selected, t!(style.display_key()).to_string())
                                    .on_disabled_hover_text(
                                        t!("options.shader_unavailable").to_string(),
                                    )
                                    .clicked()
                                    && !selected
                                {
                                    self.settings.graph_style = style;
                                    self.settings.save();
                                }
                            });
                        }
                    });
                if self.settings.graph_style.is_shader() {
                    ui.colored_label(
                        theme::warn(ui.visuals()),
                        t!("options.shader_gpu_warning").to_string(),
                    );
                    dirty |= ui
                        .add(
                            egui::Slider::new(&mut self.settings.shader_speed, 0.0..=3.0)
                                .text(t!("options.shader_speed").to_string()),
                        )
                        .changed();
                    ui.horizontal(|ui| {
                        ui.label(t!("options.fps_label").to_string());
                        for fps in SHADER_FPS_ALLOWED {
                            let selected = self.settings.shader_fps == fps;
                            let label = if fps >= 90 {
                                format!("{fps} ⚠")
                            } else {
                                format!("{fps}")
                            };
                            let resp = ui.selectable_label(selected, label);
                            let resp = if fps >= 90 {
                                resp.on_hover_text(t!("options.fps_high_usage").to_string())
                            } else {
                                resp
                            };
                            if resp.clicked() && !selected {
                                self.settings.shader_fps = fps;
                                dirty = true;
                            }
                        }
                    });
                    ui.horizontal(|ui| {
                        ui.label(t!("options.fractal_color_a").to_string());
                        dirty |= ui
                            .color_edit_button_rgb(&mut self.settings.shader_color_a)
                            .changed();
                        ui.label(t!("options.fractal_color_b").to_string());
                        dirty |= ui
                            .color_edit_button_rgb(&mut self.settings.shader_color_b)
                            .changed();
                    });
                }
                ui.add_space(4.0);
                ui.label(t!("options.graph_sensors_heading").to_string());
                ui.small(t!("options.graph_sensors_note").to_string());
                // Sensors graph plots temperature only (GPU/CPU power and
                // load live in their own panels) - only offer temp sensors
                // here so the picker matches what the graph can show.
                let temps: Vec<_> = snap
                    .plottable
                    .iter()
                    .filter(|p| p.kind == SensorKind::Temperature)
                    .collect();
                if temps.is_empty() {
                    ui.small(t!("dashboard.none").to_string());
                } else {
                    for p in &temps {
                        let mut checked = self.settings.graph_sensor_ids.iter().any(|s| s == &p.id);
                        if ui.checkbox(&mut checked, p.label.as_str()).changed() {
                            if checked {
                                self.settings.graph_sensor_ids.push(p.id.clone());
                            } else {
                                self.settings.graph_sensor_ids.retain(|s| s != &p.id);
                            }
                            self.settings.save();
                        }
                    }
                }
                if self.settings.graph_sensor_ids.len() > 6 {
                    ui.small(t!("options.graph_sensors_many_note").to_string());
                }
            });
        dirty
    }

    fn ui_panels_section(&mut self, ui: &mut egui::Ui) -> bool {
        let mut dirty = false;
        egui::CollapsingHeader::new(t!("options.section_gpu_cpu").to_string())
            .default_open(true)
            .show(ui, |ui| {
                if ui
                    .checkbox(
                        &mut self.settings.show_gpu_panel,
                        t!("options.show_gpu_panel").to_string(),
                    )
                    .changed()
                {
                    dirty = true;
                }
                if ui
                    .checkbox(
                        &mut self.settings.show_cpu_panel,
                        t!("options.show_cpu_panel").to_string(),
                    )
                    .changed()
                {
                    dirty = true;
                }
                if ui
                    .checkbox(
                        &mut self.settings.show_host_sensors,
                        t!("options.show_host_sensors").to_string(),
                    )
                    .changed()
                {
                    self.host_enabled
                        .store(self.settings.show_host_sensors, Ordering::Relaxed);
                    dirty = true;
                }
                ui.small(t!("options.host_sensor_note").to_string());
                ui.add_space(4.0);
                dirty |= ui
                    .checkbox(
                        &mut self.settings.auto_apply_curves,
                        t!("options.auto_apply_curves").to_string(),
                    )
                    .changed();
                if self.settings.auto_apply_curves && !self.allow_hw_write {
                    ui.colored_label(
                        theme::warn(ui.visuals()),
                        t!("options.auto_apply_needs_write").to_string(),
                    );
                }
                ui.add_space(4.0);
                ui.label(t!("options.rgb_heading").to_string());
                ui.small(t!("options.rgb_note").to_string());
                ui.add_space(4.0);
                ui.label(t!("options.names_heading").to_string());
                ui.small(t!("options.names_note").to_string());
            });
        dirty
    }

    fn ui_activity_section(&mut self, ui: &mut egui::Ui) -> bool {
        let mut dirty = false;
        egui::CollapsingHeader::new(t!("options.section_activity").to_string())
            .default_open(false)
            .show(ui, |ui| {
                if ui
                    .checkbox(
                        &mut self.settings.show_activity_deck,
                        t!("options.show_activity_deck").to_string(),
                    )
                    .changed()
                {
                    self.apply_activity_deck_gate();
                    dirty = true;
                }
                if self.settings.show_activity_deck {
                    ui.indent("activity_opts", |ui| {
                        ui.horizontal(|ui| {
                            ui.label(t!("options.activity_mode").to_string());
                            for (mode, key) in [
                                (ActivityMode::Both, "options.activity_mode_both"),
                                (ActivityMode::LoadOnly, "options.activity_mode_load"),
                                (ActivityMode::ProcessesOnly, "options.activity_mode_procs"),
                            ] {
                                if ui
                                    .selectable_value(
                                        &mut self.settings.activity_mode,
                                        mode,
                                        t!(key).to_string(),
                                    )
                                    .changed()
                                {
                                    fancontrol_plugins::cpu_activity::set_sample_processes(
                                        !matches!(mode, ActivityMode::LoadOnly),
                                    );
                                    dirty = true;
                                }
                            }
                        });
                        ui.horizontal(|ui| {
                            ui.label(t!("options.activity_top_n").to_string());
                            for n in [5_u8, 8, 10, 12, 16, 20] {
                                if ui
                                    .selectable_value(
                                        &mut self.settings.activity_top_n,
                                        n,
                                        n.to_string(),
                                    )
                                    .changed()
                                {
                                    dirty = true;
                                }
                            }
                        });
                    });
                }
            });
        dirty
    }

    fn ui_metrics_section(&mut self, ui: &mut egui::Ui) -> bool {
        let mut dirty = false;
        egui::CollapsingHeader::new(t!("options.section_host_metrics").to_string())
            .default_open(false)
            .show(ui, |ui| {
                ui.label(t!("options.metrics_heading").to_string());
                ui.small(t!("options.metrics_note").to_string());
                if ui
                    .checkbox(
                        &mut self.settings.metrics_store_enabled,
                        t!("options.metrics_store_enabled").to_string(),
                    )
                    .changed()
                {
                    dirty = true;
                    if self.settings.metrics_store_enabled {
                        self.metrics_sink = SqliteMetricsStore::spawn(SqliteStoreConfig {
                            path: default_metrics_db_path()
                                .unwrap_or_else(|| std::path::PathBuf::from("metrics.sqlite")),
                            retention_days: u32::from(self.settings.metrics_retention_days.max(1)),
                            flush_ms: 500,
                        });
                    } else {
                        self.metrics_sink = None;
                    }
                }
                if self.settings.metrics_store_enabled {
                    ui.horizontal(|ui| {
                        ui.label(t!("options.metrics_sample_secs").to_string());
                        for s in [2_u16, 5, 10, 30] {
                            if ui
                                .selectable_value(
                                    &mut self.settings.metrics_sample_secs,
                                    s,
                                    format!("{s}s"),
                                )
                                .changed()
                            {
                                dirty = true;
                            }
                        }
                    });
                    ui.horizontal(|ui| {
                        ui.label(t!("options.metrics_retention_days").to_string());
                        for d in [1_u16, 7, 30, 90] {
                            if ui
                                .selectable_value(
                                    &mut self.settings.metrics_retention_days,
                                    d,
                                    format!("{d}d"),
                                )
                                .changed()
                            {
                                dirty = true;
                                if let Some(store) = &self.metrics_sink {
                                    store.set_retention_and_purge(u32::from(d));
                                }
                            }
                        }
                    });
                    if let Some(path) = default_metrics_db_path() {
                        ui.small(format!("{} {}", t!("options.metrics_path"), path.display()));
                    }
                    let exporting = self.pending_export.is_some();
                    if ui
                        .add_enabled(
                            !exporting,
                            egui::Button::new(t!("options.metrics_export_csv").to_string()),
                        )
                        .clicked()
                        && let Some(store) = &self.metrics_sink
                        && let Ok(dir) = fancontrol_core::config_dir()
                    {
                        let exports = dir.join("exports");
                        let _ = std::fs::create_dir_all(&exports);
                        let name = format!(
                            "metrics-{}.csv",
                            std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map(|d| d.as_secs())
                                .unwrap_or(0)
                        );
                        let path = exports.join(name);
                        match store.start_export_csv(&path) {
                            Ok(rx) => self.pending_export = Some((path, rx)),
                            Err(e) => {
                                self.profile_status =
                                    Some(format!("{}: {e}", t!("options.metrics_export_err")));
                            }
                        }
                    }
                }
                ui.add_space(4.0);
                if ui
                    .checkbox(
                        &mut self.settings.otel_enabled,
                        t!("options.otel_enabled").to_string(),
                    )
                    .changed()
                {
                    dirty = true;
                    self.otel_sink = if self.settings.otel_enabled {
                        OtlpSink::spawn(self.settings.otel_endpoint.clone())
                    } else {
                        None
                    };
                }
                if self.settings.otel_enabled {
                    ui.horizontal(|ui| {
                        ui.label(t!("options.otel_endpoint").to_string());
                        // Apply on Enter / focus loss, not per keystroke: each
                        // change started a new exporter and rewrote settings.
                        if ui
                            .text_edit_singleline(&mut self.settings.otel_endpoint)
                            .lost_focus()
                        {
                            dirty = true;
                            self.otel_sink = OtlpSink::spawn(self.settings.otel_endpoint.clone());
                        }
                    });
                    ui.small(t!("options.otel_deferred_note").to_string());
                }
            });
        dirty
    }
}
