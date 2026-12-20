//! In-memory mock provider for development without hardware.

use fancontrol_core::{
    ControlDescriptor, ControlId, Provider, ProviderError, Sample, SensorDescriptor, SensorId,
    SensorKind,
};
use std::sync::{Arc, Mutex, MutexGuard};

/// (id, name, kind, unit, initial value)
const SENSORS: [(&str, &str, SensorKind, &str, f64); 16] = [
    (
        "mock.cpu_temp",
        "CPU Package",
        SensorKind::Temperature,
        "°C",
        42.0,
    ),
    (
        "mock.gpu_temp",
        "GPU Core",
        SensorKind::Temperature,
        "°C",
        38.0,
    ),
    ("mock.gpu_power", "GPU Power", SensorKind::Power, "W", 55.0),
    (
        "mock.gpu_power_limit",
        "GPU Power limit",
        SensorKind::Power,
        "W",
        320.0,
    ),
    (
        "mock.cpu_power",
        "CPU Package Power",
        SensorKind::Power,
        "W",
        65.0,
    ),
    (
        "mock.cpu_power_limit",
        "CPU Power limit",
        SensorKind::Power,
        "W",
        142.0,
    ),
    (
        "mock.gpu_load",
        "GPU Utilization",
        SensorKind::Load,
        "%",
        12.0,
    ),
    (
        "mock.gpu_load_mem",
        "GPU Mem controller",
        SensorKind::Load,
        "%",
        8.0,
    ),
    (
        "mock.gpu_clock",
        "GPU Core clock",
        SensorKind::Other,
        "MHz",
        1200.0,
    ),
    (
        "mock.gpu_clock_mem",
        "GPU Mem clock",
        SensorKind::Other,
        "MHz",
        7000.0,
    ),
    ("mock.gpu_fan", "GPU Fan", SensorKind::Load, "%", 25.0),
    (
        "mock.gpu_mem_used",
        "GPU VRAM used",
        SensorKind::Other,
        "MiB",
        2048.0,
    ),
    (
        "mock.gpu_mem_total",
        "GPU VRAM total",
        SensorKind::Other,
        "MiB",
        12288.0,
    ),
    (
        "mock.cpu_fan_rpm",
        "CPU Fan",
        SensorKind::FanRpm,
        "RPM",
        900.0,
    ),
    (
        "mock.case_fan_rpm",
        "Case Fan",
        SensorKind::FanRpm,
        "RPM",
        700.0,
    ),
    (
        "mock.dimm0.temp",
        "DIMM 0 Temp",
        SensorKind::Temperature,
        "°C",
        41.0,
    ),
];

/// (id, name, rpm sensor, initial duty, rpm at 0 %, rpm per duty %)
const CONTROLS: [(&str, &str, &str, u8, f64, f64); 2] = [
    (
        "mock.cpu_fan",
        "CPU Fan",
        "mock.cpu_fan_rpm",
        30,
        400.0,
        18.0,
    ),
    (
        "mock.case_fan",
        "Case Fan",
        "mock.case_fan_rpm",
        25,
        300.0,
        12.0,
    ),
];

/// Simulated hardware: CPU/GPU metrics + two fans with writable duty.
///
/// `Clone` shares the same live state, so demos can mutate sensors while the
/// registry holds another handle.
#[derive(Debug, Clone)]
pub struct MockProvider {
    live: Arc<Mutex<Sample>>,
}

impl Default for MockProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl MockProvider {
    pub fn new() -> Self {
        let live = Sample {
            sensors: SENSORS.iter().map(|s| (s.0.to_string(), s.4)).collect(),
            duties: CONTROLS.iter().map(|c| (c.0.to_string(), c.3)).collect(),
            errors: Vec::new(),
        };
        Self {
            live: Arc::new(Mutex::new(live)),
        }
    }

    fn live(&self) -> MutexGuard<'_, Sample> {
        self.live.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Override a sensor value (tests / demos).
    pub fn set_sensor_value(&self, id: &str, value: f64) {
        self.live().sensors.insert(id.to_string(), value);
    }
}

impl Provider for MockProvider {
    fn name(&self) -> &str {
        "mock"
    }

    fn sensors(&self) -> Vec<SensorDescriptor> {
        SENSORS
            .iter()
            .map(|&(id, name, kind, unit, _)| SensorDescriptor {
                id: SensorId::new(id),
                name: name.into(),
                kind,
                provider: "mock".into(),
                unit: Some(unit.into()),
            })
            .collect()
    }

    fn sample(&self) -> Sample {
        self.live().clone()
    }

    fn controls(&self) -> Vec<ControlDescriptor> {
        CONTROLS
            .iter()
            .map(|&(id, name, rpm, ..)| ControlDescriptor {
                id: ControlId::new(id),
                name: name.into(),
                provider: "mock".into(),
                writable: true,
                rpm_sensor: Some(SensorId::new(rpm)),
            })
            .collect()
    }

    /// The simulated BIOS runs each fan at its initial duty.
    fn release(&self, id: &ControlId) -> Result<(), ProviderError> {
        let bios_duty = CONTROLS
            .iter()
            .find(|c| c.0 == id.as_str())
            .map_or(0, |c| c.3);
        self.set_duty(id, bios_duty)
    }

    fn set_duty(&self, id: &ControlId, percent: u8) -> Result<(), ProviderError> {
        let Some(&(control, _, rpm, _, base, per_duty)) =
            CONTROLS.iter().find(|c| c.0 == id.as_str())
        else {
            return Err(ProviderError::ControlNotFound(id.to_string()));
        };
        let percent = percent.min(100);
        let mut live = self.live();
        live.duties.insert(control.into(), percent);
        live.sensors
            .insert(rpm.into(), base + f64::from(percent) * per_duty);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mock_lists_and_reads() {
        let m = MockProvider::new();
        // 2 temps (CPU/GPU) + 9 GPU metrics + 2 CPU power + 2 fan RPM + 1 DIMM temp
        assert_eq!(m.sensors().len(), 16);
        assert_eq!(m.controls().len(), 2);
        let t = m.sample().sensors["mock.cpu_temp"];
        assert!((t - 42.0).abs() < f64::EPSILON);
        let p = m.sample().sensors["mock.gpu_power"];
        assert!((p - 55.0).abs() < f64::EPSILON);
        let cp = m.sample().sensors["mock.cpu_power"];
        assert!((cp - 65.0).abs() < f64::EPSILON);
        let cpl = m.sample().sensors["mock.cpu_power_limit"];
        assert!((cpl - 142.0).abs() < f64::EPSILON);
    }

    #[test]
    fn mock_set_duty_updates_rpm() {
        let m = MockProvider::new();
        m.set_duty(&ControlId::new("mock.cpu_fan"), 50).unwrap();
        assert_eq!(m.sample().duties["mock.cpu_fan"], 50);
        let rpm = m.sample().sensors["mock.cpu_fan_rpm"];
        assert!((rpm - (400.0 + 50.0 * 18.0)).abs() < 0.1);
    }
}
