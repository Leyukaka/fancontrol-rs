//! Top visualization row: equal-height Sensors graph / GPU / CPU slots.

use super::*;
use crate::poll::{CpuSnap, Snapshot};

#[derive(Debug, Clone, Copy)]
pub(super) enum DomainPanel {
    Thermal,
    Gpu,
    Cpu,
}

impl DomainPanel {
    fn id(self) -> &'static str {
        match self {
            Self::Thermal => "thermal_graph_col",
            Self::Gpu => "gpu_detail_col",
            Self::Cpu => "cpu_detail_col",
        }
    }
}

impl FanApp {
    /// Fixed-height slot shared by Sensors / GPU / CPU columns so bottoms align.
    fn domain_column_slot(ui: &mut egui::Ui, row_h: f32, add_contents: impl FnOnce(&mut egui::Ui)) {
        ui.allocate_ui(egui::vec2(ui.available_width(), row_h), |ui| {
            ui.set_min_height(row_h);
            ui.set_max_height(row_h);
            egui::ScrollArea::vertical()
                .id_salt(ui.scope_id().with("domain_slot_scroll"))
                .max_height(row_h)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.set_min_height(row_h);
                    add_contents(ui);
                });
        });
    }

    /// Sensors / GPU / CPU panels side by side, or stacked when the window is narrow.
    pub(super) fn ui_domain_row(
        &mut self,
        ui: &mut egui::Ui,
        panels: &[DomainPanel],
        snap: &Snapshot,
        cpu: &CpuSnap,
        row_h: f32,
        room: f32,
    ) {
        // Below this per-column width, `ui.columns` no longer clips its content
        // to the column rect, so a wide GPU/CPU row visually bleeds into the
        // neighboring column (e.g. GPU overlaying Sensors). Stack vertically
        // instead of squeezing columns thinner than a metric row can shrink to.
        const MIN_DOMAIN_COL_WIDTH: f32 = 180.0;

        if let [only] = panels {
            self.ui_domain_panel(ui, *only, snap, cpu, row_h);
        } else if ui.available_width() / panels.len() as f32 >= MIN_DOMAIN_COL_WIDTH {
            ui.columns(panels.len(), |cols| {
                for (col, &panel) in cols.iter_mut().zip(panels) {
                    let col_rect = col.max_rect();
                    col.push_id(panel.id(), |ui| {
                        ui.set_clip_rect(col_rect);
                        self.ui_domain_panel(ui, panel, snap, cpu, row_h);
                    });
                }
            });
        } else {
            egui::ScrollArea::vertical()
                .id_salt("domain_stack_scroll")
                .max_height(room)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    for (i, &panel) in panels.iter().enumerate() {
                        if i > 0 {
                            ui.add_space(6.0);
                            ui.separator();
                        }
                        ui.push_id(panel.id(), |ui| {
                            self.ui_domain_panel(ui, panel, snap, cpu, row_h);
                        });
                    }
                });
        }
    }

    /// One Sensors / GPU / CPU panel at the shared row height.
    fn ui_domain_panel(
        &mut self,
        ui: &mut egui::Ui,
        panel: DomainPanel,
        snap: &Snapshot,
        cpu: &CpuSnap,
        row_h: f32,
    ) {
        match panel {
            DomainPanel::Thermal => {
                ui.allocate_ui(egui::vec2(ui.available_width(), row_h), |ui| {
                    ui.set_min_height(row_h);
                    ui.set_max_height(row_h);
                    self.ui_thermal_graph_block(ui, snap, row_h);
                });
            }
            DomainPanel::Gpu => Self::domain_column_slot(ui, row_h, |ui| {
                show_gpu_panel(ui, &snap.gpus, Some(&self.gpu_power_history));
            }),
            DomainPanel::Cpu => Self::domain_column_slot(ui, row_h, |ui| {
                show_cpu_panel(ui, cpu, Some(&self.cpu_power_history));
            }),
        }
    }

    /// Thermal / multi-metric graph (or shader style) for the top visualization row.
    /// `slot_h` is the **total** column height (equal to GPU/CPU slots); the plot uses
    /// remaining space after the legend so the three domain cards share one surface.
    fn ui_thermal_graph_block(&mut self, ui: &mut egui::Ui, snap: &Snapshot, slot_h: f32) {
        let live_temps: HashMap<&str, &str> = snap
            .plottable
            .iter()
            .filter(|p| p.kind == SensorKind::Temperature)
            .map(|p| (p.id.as_str(), p.label.as_str()))
            .collect();
        let (win, samp) = (
            self.settings.graph_window_minutes,
            self.settings.graph_sample_secs,
        );
        for id in &self.settings.graph_sensor_ids {
            self.histories.entry(id.clone()).or_insert_with(|| {
                let mut h = TempHistory::default();
                h.configure(win, samp);
                h
            });
        }
        // Sensors graph is temperature-only (see spec goal 2/8): GPU/CPU power ids some
        // users still have saved in `graph_sensor_ids` from before the CPU/GPU panels
        // existed are filtered out here (by live `SensorKind`, not stripped from
        // settings) rather than stripped from settings, so nothing is lost if a future
        // graph adds other units back. An id currently absent from the live snapshot
        // (e.g. a power sensor with PawnIO not elevated) is excluded too - its kind is
        // unknown, and showing an empty, uncategorized ghost series helps no one.
        let series: Vec<GraphSeries> = self
            .settings
            .graph_sensor_ids
            .iter()
            .filter_map(|id| Some((id, *live_temps.get(id.as_str())?)))
            // Index the drawn series, so the first visible line gets color 0 and the fill.
            .enumerate()
            .filter_map(|(i, (id, label))| {
                self.histories.get(id).map(|h| GraphSeries {
                    label,
                    palette_index: i,
                    history: h,
                })
            })
            .collect();
        let style = self.settings.graph_style;
        // Match GPU/CPU domain_card outer size: fill the slot, plot uses rest of height.
        let fill = egui::vec2(ui.available_width(), slot_h.max(40.0));
        ui.allocate_ui(fill, |ui| {
            ui.set_min_height(slot_h);
            ui.set_max_height(slot_h);
            // Reserve plot height from remaining space after group header (~legend).
            // header_budget: multi-sensor legend can wrap; keep plot usable.
            let header_budget = if series.len() > 1 { 56.0 } else { 36.0 };
            let plot_h = clamp_ui_height(ui.available_height() - header_budget, 70.0, slot_h);

            if style == GraphStyle::Classic || !self.shader_backend_available {
                show_temp_graph(
                    ui,
                    &series,
                    self.settings.graph_window_minutes,
                    &mut self.graph_axis_max,
                    plot_h,
                );
                if style.is_shader() {
                    ui.small(t!("graph.shader_fallback_note").to_string());
                }
            } else {
                let t = self.shader_clock.elapsed().as_secs_f32() * self.settings.shader_speed;
                let readings: Vec<(String, f32)> = series
                    .iter()
                    .filter_map(|s| s.history.last().map(|v| (s.label.to_string(), v)))
                    .collect();
                let signal = ThermalSignal::from_readings(readings);
                ui.allocate_ui(egui::vec2(ui.available_width(), plot_h), |ui| {
                    show_shader_panel(
                        ui,
                        style,
                        t,
                        signal,
                        self.settings.shader_color_a,
                        self.settings.shader_color_b,
                    );
                });
            }
            let leftover = ui.available_height();
            if leftover > 1.0 {
                ui.allocate_exact_size(
                    egui::vec2(ui.available_width(), leftover),
                    egui::Sense::hover(),
                );
            }
        });
    }
}
