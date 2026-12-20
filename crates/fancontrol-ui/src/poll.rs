//! Background hardware polling → UI snapshot.

use fancontrol_core::{
    ChannelMap, ControlDescriptor, ProviderRegistry, Sample, SensorDescriptor, SensorKind,
    cpu_temp_seed_priority,
};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    pub temps: Vec<(String, String, f64)>,
    pub fans: Vec<(String, String, f64)>,
    pub controls: Vec<ControlSnap>,
    /// Aggregated host GPU metrics for the GPU detail panel (nvidia-smi multi-metric).
    pub gpus: Vec<GpuSnap>,
    /// All series eligible for the multi-sensor graph (temps + GPU power/util/…).
    pub plottable: Vec<PlottableSensor>,
    pub cpu_temp: Option<f64>,
    /// Sensor id behind `cpu_temp`, so the UI can seed a sensor picker with it.
    pub cpu_temp_id: Option<String>,
    /// Sensor id of the first host GPU core temp (`host.gpu{index}` alias), so the UI
    /// can seed a sensor picker with it. `None` on machines without a supported
    /// discrete GPU (no `nvidia-smi`, AMD/Intel not probed).
    pub gpu_temp_id: Option<String>,
    /// Assembled CPU package power/temp for the CPU detail panel.
    pub cpu: CpuSnap,
    pub error: Option<String>,
    pub tick: u64,
}

/// CPU package metrics for the CPU detail panel (`cpu_panel.rs`).
///
/// `load_pct` is left `None` here - it comes from the Activity deck sampler, which
/// runs independently of the poll thread; the UI layer fills it in per frame.
#[derive(Debug, Clone, Default)]
pub struct CpuSnap {
    pub temp_c: Option<f64>,
    pub power_w: Option<f64>,
    pub power_limit_w: Option<f64>,
    pub load_pct: Option<f64>,
}

/// One live value that can be selected on the graph (any unit).
#[derive(Debug, Clone)]
pub struct PlottableSensor {
    pub id: String,
    pub label: String,
    pub value: f64,
    pub kind: SensorKind,
    pub unit: Option<String>,
}

/// One discrete GPU as assembled from host sensor ids (`host.gpu{N}.*`).
#[derive(Debug, Clone, Default)]
pub struct GpuSnap {
    /// Adapter index from nvidia-smi (for multi-GPU labels / future UI).
    #[allow(dead_code)]
    pub index: u32,
    /// Friendly name from the alias sensor (`GPU 0 (RTX …)`).
    pub name: String,
    pub temp_core: Option<f64>,
    pub temp_memory: Option<f64>,
    /// Always `None` with the current nvidia-smi path (hotspot needs NvAPI).
    pub temp_hotspot: Option<f64>,
    pub power_w: Option<f64>,
    pub power_limit_w: Option<f64>,
    pub util_gpu: Option<f64>,
    pub util_mem: Option<f64>,
    pub clock_graphics_mhz: Option<f64>,
    pub clock_memory_mhz: Option<f64>,
    pub fan_percent: Option<f64>,
    pub mem_used_mib: Option<f64>,
    pub mem_total_mib: Option<f64>,
}

#[derive(Debug, Clone)]
pub struct ControlSnap {
    pub id: String,
    pub label: String,
    pub duty: Option<u8>,
    pub rpm: Option<f64>,
    pub writable: bool,
}

pub type SharedSnapshot = Arc<Mutex<Snapshot>>;
pub type SharedMap = Arc<Mutex<ChannelMap>>;

pub fn spawn_poller(
    reg: Arc<ProviderRegistry>,
    map: SharedMap,
    interval: Duration,
) -> SharedSnapshot {
    let shared = Arc::new(Mutex::new(Snapshot::default()));
    let out = Arc::clone(&shared);
    thread::Builder::new()
        .name("fancontrol-poll".into())
        .spawn(move || {
            // Starts at 1: tick 0 marks the empty default snapshot before the first poll.
            let mut tick = 1u64;
            // Re-list each tick so host provider enable/disable is live.
            loop {
                let start = Instant::now();
                let map_snap = map.lock().map(|g| g.clone()).unwrap_or_default();
                let snap = build_snapshot(
                    &reg.sensors(),
                    &reg.controls(),
                    &reg.sample(),
                    &map_snap,
                    tick,
                );
                if let Ok(mut g) = shared.lock() {
                    *g = snap;
                }
                tick = tick.wrapping_add(1);
                let elapsed = start.elapsed();
                if elapsed < interval {
                    thread::sleep(interval - elapsed);
                }
            }
        })
        .expect("spawn poller");
    out
}

fn build_snapshot(
    sensors: &[SensorDescriptor],
    controls: &[ControlDescriptor],
    sample: &Sample,
    map: &ChannelMap,
    tick: u64,
) -> Snapshot {
    let mut snap = Snapshot {
        error: sample.errors.first().cloned(),
        tick,
        ..Snapshot::default()
    };
    let mut cpu_prio = u8::MAX;
    let mut gpu_names: HashMap<u32, String> = HashMap::new();

    for s in sensors {
        let id = s.id.as_str();
        let Some(&value) = sample.sensors.get(id) else {
            continue;
        };
        let label = map.sensor_name(id, &s.name).to_string();
        let is_gpu = id.starts_with("host.gpu") || id.starts_with("mock.gpu");
        let sio_temp = id
            .strip_prefix("pawnio.")
            .and_then(|rest| rest.split_once(".temp."));
        match s.kind {
            SensorKind::Temperature
                if value != 0.0 || sio_temp.is_some() || id.starts_with("host.gpu") =>
            {
                if let Some((_, name)) = sio_temp {
                    // Prefer CPU / PECI_0 / CPUTIN over "first temp" (banked NCT).
                    let prio = cpu_temp_seed_priority(name).min(cpu_temp_seed_priority(&label));
                    if prio < cpu_prio {
                        cpu_prio = prio;
                        snap.cpu_temp = Some(value);
                        snap.cpu_temp_id = Some(id.to_string());
                    }
                }
                // `host.gpu{N}` is the short alias of `host.gpu{N}.temp.core`.
                let gpu_index = id
                    .strip_prefix("host.gpu")
                    .and_then(|rest| rest.parse::<u32>().ok());
                if let Some(index) = gpu_index {
                    gpu_names.insert(index, label.clone());
                }
                if snap.gpu_temp_id.is_none() && (gpu_index.is_some() || id == "mock.gpu_temp") {
                    snap.gpu_temp_id = Some(id.to_string());
                }
                // Skip `.temp.core` duplicate of the short alias in Temps/graph picker.
                if id.ends_with(".temp.core") {
                    continue;
                }
                snap.temps.push((id.to_string(), label.clone(), value));
            }
            SensorKind::FanRpm => {
                if value >= 0.0 {
                    snap.fans.push((id.to_string(), label, value));
                }
                continue;
            }
            SensorKind::Power | SensorKind::Load | SensorKind::Voltage | SensorKind::Other
                if value.is_finite() && (is_gpu || s.kind == SensorKind::Power) => {}
            _ => continue,
        }
        snap.plottable.push(PlottableSensor {
            id: id.to_string(),
            label,
            value,
            kind: s.kind,
            unit: s.unit.clone(),
        });
    }

    for c in controls {
        let id = c.id.as_str();
        snap.controls.push(ControlSnap {
            id: id.to_string(),
            label: map.control_name(id, &c.name).to_string(),
            duty: sample.duties.get(id).copied(),
            rpm: c
                .rpm_sensor
                .as_ref()
                .and_then(|rpm| sample.sensors.get(rpm.as_str()).copied()),
            writable: c.writable,
        });
    }

    snap.fans.sort_by(|a, b| a.0.cmp(&b.0));
    snap.controls.sort_by(|a, b| a.id.cmp(&b.id));
    snap.temps.sort_by(|a, b| a.1.cmp(&b.1));
    snap.plottable.sort_by(|a, b| a.label.cmp(&b.label));

    let first = |ids: [&str; 2]| ids.iter().find_map(|id| sample.sensors.get(*id).copied());
    snap.cpu = CpuSnap {
        temp_c: snap.cpu_temp,
        power_w: first(["host.cpu.power.package", "mock.cpu_power"]),
        power_limit_w: first(["host.cpu.power.limit", "mock.cpu_power_limit"]),
        load_pct: None,
    };
    snap.gpus = assemble_gpu_snaps(&sample.sensors, &gpu_names);
    snap
}

/// Build [`GpuSnap`] entries from flat host/mock sensor values.
fn assemble_gpu_snaps(vals: &HashMap<String, f64>, names: &HashMap<u32, String>) -> Vec<GpuSnap> {
    // Discover GPU indices from any host.gpu{N}… id.
    let mut indices: Vec<u32> = vals
        .keys()
        .filter_map(|id| {
            let rest = id.strip_prefix("host.gpu")?;
            let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            digits.parse().ok()
        })
        .collect();
    indices.sort_unstable();
    indices.dedup();

    let mut out: Vec<GpuSnap> = indices
        .into_iter()
        .map(|index| {
            let prefix = format!("host.gpu{index}");
            let get = |suffix: &str| vals.get(&format!("{prefix}.{suffix}")).copied();
            let name = names
                .get(&index)
                .cloned()
                .or_else(|| vals.get(&prefix).map(|_| format!("GPU {index}")))
                .unwrap_or_else(|| format!("GPU {index}"));
            GpuSnap {
                index,
                name,
                temp_core: vals.get(&prefix).copied().or_else(|| get("temp.core")),
                temp_memory: get("temp.memory"),
                temp_hotspot: None, // nvidia-smi does not expose hotspot
                power_w: get("power.draw"),
                power_limit_w: get("power.limit"),
                util_gpu: get("load.gpu"),
                util_mem: get("load.mem"),
                clock_graphics_mhz: get("clock.graphics"),
                clock_memory_mhz: get("clock.memory"),
                fan_percent: get("fan"),
                mem_used_mib: get("mem.used"),
                mem_total_mib: get("mem.total"),
            }
        })
        .collect();

    // Mock path: single synthetic GPU when no host NVIDIA metrics.
    if out.is_empty()
        && let Some(&core) = vals.get("mock.gpu_temp")
    {
        out.push(GpuSnap {
            index: 0,
            name: "GPU (mock)".into(),
            temp_core: Some(core),
            temp_memory: vals.get("mock.gpu_temp_memory").copied(),
            temp_hotspot: None,
            power_w: vals.get("mock.gpu_power").copied(),
            power_limit_w: vals.get("mock.gpu_power_limit").copied(),
            util_gpu: vals.get("mock.gpu_load").copied(),
            util_mem: vals.get("mock.gpu_load_mem").copied(),
            clock_graphics_mhz: vals.get("mock.gpu_clock").copied(),
            clock_memory_mhz: vals.get("mock.gpu_clock_mem").copied(),
            fan_percent: vals.get("mock.gpu_fan").copied(),
            mem_used_mib: vals.get("mock.gpu_mem_used").copied(),
            mem_total_mib: vals.get("mock.gpu_mem_total").copied(),
        });
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use fancontrol_core::{ControlId, SensorId};

    fn temp(id: &str) -> SensorDescriptor {
        SensorDescriptor {
            id: SensorId::new(id),
            name: id.into(),
            kind: SensorKind::Temperature,
            provider: "test".into(),
            unit: Some("°C".into()),
        }
    }

    #[test]
    fn channels_without_a_reading_are_left_out_without_error() {
        let sensors = [
            temp("pawnio.0.temp.CPU"),
            temp("pawnio.0.temp.MOS"),
            temp("host.gpu0"),
            temp("host.gpu0.temp.core"),
        ];
        let controls = [ControlDescriptor {
            id: ControlId::new("pawnio.0.ctrl0"),
            name: "CPU".into(),
            provider: "test".into(),
            writable: true,
            rpm_sensor: Some(SensorId::new("pawnio.0.fan0")),
        }];
        let sample = Sample {
            sensors: [
                ("pawnio.0.temp.CPU", 55.0),
                ("pawnio.0.fan0", 900.0),
                ("host.gpu0", 40.0),
                ("host.gpu0.temp.core", 40.0),
            ]
            .map(|(id, v)| (id.to_string(), v))
            .into(),
            ..Sample::default()
        };
        let snap = build_snapshot(&sensors, &controls, &sample, &ChannelMap::default(), 1);

        let ids: Vec<&str> = snap.temps.iter().map(|t| t.0.as_str()).collect();
        assert_eq!(ids, ["host.gpu0", "pawnio.0.temp.CPU"]);
        assert_eq!(snap.error, None);
        assert_eq!(snap.cpu_temp_id.as_deref(), Some("pawnio.0.temp.CPU"));
        assert_eq!(snap.gpu_temp_id.as_deref(), Some("host.gpu0"));
        assert_eq!(snap.gpus.len(), 1);
        assert_eq!(snap.controls[0].duty, None);
        assert_eq!(snap.controls[0].rpm, Some(900.0));
    }
}
