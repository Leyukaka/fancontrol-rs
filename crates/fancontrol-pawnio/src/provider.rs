//! Plugin provider bridging Super I/O hardware into fancontrol traits.

use crate::cpu_power::CpuPower;
use crate::device::SuperIoDevice;
use crate::dimm_temp::DimmTemp;
use crate::superio::detect_chips;
use fancontrol_core::{
    ControlDescriptor, ControlId, Provider, ProviderError, Sample, SensorDescriptor, SensorId,
    SensorKind,
};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Sensor ids for CPU/DRAM power (host-facing, PawnIO MSR backend).
const CPU_POWER_PACKAGE_ID: &str = "host.cpu.power.package";
const CPU_POWER_LIMIT_ID: &str = "host.cpu.power.limit";
const RAM_POWER_ID: &str = "host.ram.power";

/// DIMM SMBus reads are slow (bus arbitration, per-byte transactions) and the
/// value barely moves - cache aggressively.
const DIMM_TEMP_SAMPLE_TTL: Duration = Duration::from_secs(3);

/// (index, temperature °C) pairs from the last DIMM SMBus sample.
type DimmTempSample = Vec<(usize, f64)>;

pub struct PawnioProvider {
    devices: Vec<SuperIoDevice>,
    detect_notes: Vec<String>,
    write_enabled: bool,
    /// AMD or Intel package power (PawnIO MSR). `None` when unavailable.
    cpu_power: Option<CpuPower>,
    /// Whether limit / DRAM sensors should be advertised (Intel RAPL).
    cpu_power_has_limit: bool,
    cpu_power_has_dram: bool,
    /// Experimental DDR5 DIMM temperature (SMBus SPD hub). `None` when no
    /// SMBus module opened or no DDR5 DIMM answered the probe.
    dimm_temp: Option<DimmTemp>,
    dimm_temp_cache: Mutex<Option<(Instant, DimmTempSample)>>,
}

impl PawnioProvider {
    /// Open every supported chip. `write_enabled = false` blocks all PWM writes.
    /// May end up with no device (see [`Self::detection_report`]).
    pub fn probe(write_enabled: bool) -> Self {
        let (cpu_power, cpu_power_note, has_limit, has_dram) = match CpuPower::try_open() {
            Ok((p, label)) => {
                // Probe once so we know which optional sensors to list.
                let (has_limit, has_dram) = match p.sample() {
                    Ok(s) => (s.limit_w.is_some(), s.dram_w.is_some()),
                    Err(_) => (false, false),
                };
                (
                    Some(p),
                    format!("{CPU_POWER_PACKAGE_ID}: {label} available"),
                    has_limit,
                    has_dram,
                )
            }
            Err(e) => {
                tracing::debug!(error = %e, "CPU package power unavailable");
                (
                    None,
                    format!("{CPU_POWER_PACKAGE_ID}: unavailable ({e})"),
                    false,
                    false,
                )
            }
        };

        let dimm_temp = match DimmTemp::try_open() {
            Ok(d) => Some(d),
            Err(e) => {
                tracing::debug!(error = %e, "DIMM temp (SMBus) unavailable");
                None
            }
        };
        let dimm_temp_note = match &dimm_temp {
            Some(d) if d.dimm_count() > 0 => format!(
                "host.dimm.temp: {} DDR5 DIMM(s) via {}",
                d.dimm_count(),
                d.module_label()
            ),
            Some(d) => format!(
                "host.dimm.temp: {} opened, no DDR5 SPD hub answered",
                d.module_label()
            ),
            None => "host.dimm.temp: unavailable (no SMBus module opened)".into(),
        };

        let mut notes = vec![
            if write_enabled {
                "mode=READ+WRITE (hardware writes enabled)".into()
            } else {
                "mode=READ-ONLY (hardware writes blocked by --read-only)".into()
            },
            cpu_power_note,
            dimm_temp_note,
        ];
        let mut devices = Vec::new();
        match detect_chips() {
            Ok(chips) if chips.is_empty() => notes.push("no Super I/O chip detected".into()),
            Ok(chips) => {
                for c in &chips {
                    notes.push(format!(
                        "slot{} @0x{:02X}: {} hwm={}",
                        c.slot,
                        c.register_port,
                        c.chip.name(),
                        c.hwm_report()
                    ));
                    match SuperIoDevice::try_open(c) {
                        Ok(dev) => {
                            notes.push(format!(
                                "  opened {} HWM at 0x{:04X} (temps={} fans={} ctrls={})",
                                dev.kind_label(),
                                dev.hwm_address(),
                                dev.temp_sources().len(),
                                dev.fan_count(),
                                dev.controls().len()
                            ));
                            devices.push(dev);
                        }
                        Err(e) => notes.push(format!("  open skipped/failed: {e}")),
                    }
                }
            }
            Err(e) => notes.push(format!("Super I/O detect failed: {e}")),
        }
        Self {
            devices,
            detect_notes: notes,
            write_enabled,
            cpu_power,
            cpu_power_has_limit: has_limit,
            cpu_power_has_dram: has_dram,
            dimm_temp,
            dimm_temp_cache: Mutex::new(None),
        }
    }

    /// Cached DIMM temperature sample (slow SMBus reads).
    fn dimm_temp_sample(&self) -> DimmTempSample {
        let now = Instant::now();
        if let Ok(g) = self.dimm_temp_cache.lock()
            && let Some((t, s)) = g.as_ref()
            && now.duration_since(*t) < DIMM_TEMP_SAMPLE_TTL
        {
            return s.clone();
        }
        let Some(dimm_temp) = self.dimm_temp.as_ref() else {
            return Vec::new();
        };
        let s = dimm_temp.sample_all();
        if let Ok(mut g) = self.dimm_temp_cache.lock() {
            *g = Some((now, s.clone()));
        }
        s
    }

    /// Resolve `pawnio.{device}.ctrl{slot}`.
    fn control(&self, id: &ControlId) -> Option<(&SuperIoDevice, usize)> {
        let (di, slot) = id.as_str().strip_prefix("pawnio.")?.split_once(".ctrl")?;
        let dev = self.devices.get(di.parse::<usize>().ok()?)?;
        Some((dev, slot.parse().ok()?))
    }

    pub fn write_enabled(&self) -> bool {
        self.write_enabled
    }

    pub fn detection_report(&self) -> String {
        self.detect_notes.join("\n")
    }

    pub fn device_count(&self) -> usize {
        self.devices.len()
    }
}

impl Provider for PawnioProvider {
    fn name(&self) -> &str {
        "pawnio"
    }

    fn sensors(&self) -> Vec<SensorDescriptor> {
        let mut out = Vec::new();
        for (di, dev) in self.devices.iter().enumerate() {
            for ts in dev.temp_sources() {
                out.push(SensorDescriptor {
                    id: SensorId::new(format!("pawnio.{di}.temp.{}", ts.name)),
                    name: format!("SIO{di} {}", ts.name),
                    kind: SensorKind::Temperature,
                    provider: "pawnio".into(),
                    unit: Some("°C".into()),
                });
            }
            for fi in 0..dev.fan_count() {
                out.push(SensorDescriptor {
                    id: SensorId::new(format!("pawnio.{di}.fan{fi}")),
                    name: format!("SIO{di} Fan {fi}"),
                    kind: SensorKind::FanRpm,
                    provider: "pawnio".into(),
                    unit: Some("RPM".into()),
                });
            }
        }
        let power = [
            (
                CPU_POWER_PACKAGE_ID,
                "CPU Package Power",
                self.cpu_power.is_some(),
            ),
            (
                CPU_POWER_LIMIT_ID,
                "CPU Power limit (TDP-ish)",
                self.cpu_power_has_limit,
            ),
            (RAM_POWER_ID, "DRAM Power", self.cpu_power_has_dram),
        ];
        for (id, name, _) in power.into_iter().filter(|p| p.2) {
            out.push(SensorDescriptor {
                id: SensorId::new(id),
                name: name.into(),
                kind: SensorKind::Power,
                provider: "host".into(),
                unit: Some("W".into()),
            });
        }
        if let Some(dimm_temp) = &self.dimm_temp {
            for i in 0..dimm_temp.dimm_count() {
                out.push(SensorDescriptor {
                    id: SensorId::new(format!("host.dimm{i}.temp")),
                    name: format!("DIMM {i} Temp"),
                    kind: SensorKind::Temperature,
                    provider: "host".into(),
                    unit: Some("°C".into()),
                });
            }
        }
        out
    }

    /// One bus lock per Super I/O device, then CPU power and DIMM temperatures.
    fn sample(&self) -> Sample {
        let mut out = Sample::default();
        for (di, dev) in self.devices.iter().enumerate() {
            match dev.sample_all() {
                Ok(s) => {
                    for (name, t) in s.temps {
                        out.sensors.insert(format!("pawnio.{di}.temp.{name}"), t);
                    }
                    for (fi, rpm) in s.fans {
                        out.sensors.insert(format!("pawnio.{di}.fan{fi}"), rpm);
                    }
                    for (slot, duty) in s.duties {
                        out.duties.insert(format!("pawnio.{di}.ctrl{slot}"), duty);
                    }
                }
                Err(e) => {
                    tracing::warn!(di, error = %e, "HWM sample failed");
                    out.errors.push(format!("Super I/O {di}: {e}"));
                }
            }
        }
        match self.cpu_power.as_ref().map(CpuPower::sample) {
            Some(Ok(s)) => {
                let power = [
                    (CPU_POWER_PACKAGE_ID, Some(s.package_w)),
                    (CPU_POWER_LIMIT_ID, s.limit_w),
                    (RAM_POWER_ID, s.dram_w),
                ];
                for (id, watts) in power {
                    out.sensors.extend(watts.map(|w| (id.to_string(), w)));
                }
            }
            Some(Err(e)) => out.errors.push(format!("CPU power: {e}")),
            None => {}
        }
        for (i, t) in self.dimm_temp_sample() {
            out.sensors.insert(format!("host.dimm{i}.temp"), t);
        }
        out
    }

    fn controls(&self) -> Vec<ControlDescriptor> {
        let mut out = Vec::new();
        for (di, dev) in self.devices.iter().enumerate() {
            for c in dev.controls() {
                out.push(ControlDescriptor {
                    id: ControlId::new(format!("pawnio.{di}.ctrl{}", c.slot)),
                    name: format!("SIO{di} Control {}", c.slot),
                    provider: "pawnio".into(),
                    writable: self.write_enabled && c.writable,
                    rpm_sensor: Some(SensorId::new(format!("pawnio.{di}.fan{}", c.fan))),
                });
            }
        }
        out
    }

    fn set_duty(&self, id: &ControlId, percent: u8) -> Result<(), ProviderError> {
        let (dev, slot) = self
            .control(id)
            .ok_or_else(|| ProviderError::ControlNotFound(id.to_string()))?;
        if !self.write_enabled {
            return Err(ProviderError::NotWritable(format!(
                "{id}: hardware writes disabled (read-only mode). Re-run without --read-only when ready."
            )));
        }
        dev.set_duty_percent(slot, percent)
            .map_err(ProviderError::Io)
    }

    fn release(&self, id: &ControlId) -> Result<(), ProviderError> {
        let (dev, slot) = self
            .control(id)
            .ok_or_else(|| ProviderError::ControlNotFound(id.to_string()))?;
        if !self.write_enabled {
            return Ok(());
        }
        dev.release(slot).map_err(ProviderError::Io)
    }

    fn restore_auto(&self) -> Result<(), ProviderError> {
        if !self.write_enabled {
            return Ok(());
        }
        let mut first_err = None;
        for (di, dev) in self.devices.iter().enumerate() {
            if let Err(e) = dev.restore_auto() {
                first_err.get_or_insert(ProviderError::Io(format!("device {di}: {e}")));
            }
        }
        first_err.map_or(Ok(()), Err)
    }
}
