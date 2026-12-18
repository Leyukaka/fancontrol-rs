//! Unified Super I/O device handle (banked NCT + EC NCT668x + ITE IT87xx).

use crate::it87::It87Device;
use crate::nct668::{HwmSample, Nct668Device};
use crate::superio::{DetectedChip, NctBankedDevice, TempSource};

pub enum SuperIoDevice {
    Banked(NctBankedDevice),
    Nct668(Nct668Device),
    It87(It87Device),
}

impl SuperIoDevice {
    pub fn try_open(detected: &DetectedChip) -> Result<Self, String> {
        match detected.chip {
            crate::superio::SuperIoChip::NctBanked { .. } => {
                NctBankedDevice::try_open(detected).map(Self::Banked)
            }
            crate::superio::SuperIoChip::Nct668x { .. } => {
                Nct668Device::try_open(detected).map(Self::Nct668)
            }
            crate::superio::SuperIoChip::It87 { .. } => {
                It87Device::try_open(detected).map(Self::It87)
            }
            _ => Err(format!("no HWM driver for chip {}", detected.chip.name())),
        }
    }

    pub fn hwm_address(&self) -> u16 {
        match self {
            Self::Banked(d) => d.hwm_address(),
            Self::Nct668(d) => d.hwm_address(),
            Self::It87(d) => d.hwm_address(),
        }
    }

    pub fn kind_label(&self) -> &'static str {
        match self {
            Self::Banked(_) => "banked",
            Self::Nct668(d) => d.layout_label(),
            Self::It87(d) => d.kind_label(),
        }
    }

    pub fn fan_count(&self) -> usize {
        match self {
            Self::Banked(d) => d.fan_count(),
            Self::Nct668(d) => d.fan_count(),
            Self::It87(d) => d.fan_count(),
        }
    }

    /// (control_slot, optional paired fan index)
    pub fn control_slots(&self) -> Vec<(usize, Option<usize>)> {
        match self {
            Self::Banked(d) => (0..d.control_count()).map(|i| (i, Some(i))).collect(),
            Self::Nct668(d) => d
                .control_slots()
                .into_iter()
                .map(|(slot, _)| (slot, d.rpm_index_for_control(slot)))
                .collect(),
            Self::It87(d) => (0..d.control_count()).map(|i| (i, Some(i))).collect(),
        }
    }

    pub fn temp_sources(&self) -> Vec<TempSource> {
        match self {
            Self::Banked(d) => d.temp_sources(),
            Self::Nct668(d) => d.temp_sources(),
            Self::It87(d) => d.temp_sources(),
        }
    }

    pub fn read_temp_named(&self, name: &str) -> Result<Option<f64>, String> {
        match self {
            Self::Banked(d) => {
                for ts in d.temp_sources() {
                    if ts.name == name {
                        return d.read_temp_c(ts.reg, ts.half);
                    }
                }
                Err(format!("unknown temp {name}"))
            }
            Self::Nct668(d) => {
                for ts in d.temp_sources() {
                    if ts.name == name {
                        return d.read_temp_c(ts.reg);
                    }
                }
                Err(format!("unknown temp {name}"))
            }
            Self::It87(d) => {
                for ts in d.temp_sources() {
                    if ts.name == name {
                        return d.read_temp_c(ts.reg);
                    }
                }
                Err(format!("unknown temp {name}"))
            }
        }
    }

    pub fn read_fan_rpm(&self, index: usize) -> Result<Option<f64>, String> {
        match self {
            Self::Banked(d) => d.read_fan_rpm(index),
            Self::Nct668(d) => d.read_fan_rpm(index),
            Self::It87(d) => d.read_fan_rpm(index),
        }
    }

    pub fn read_duty_percent(&self, control_slot: usize) -> Result<u8, String> {
        match self {
            Self::Banked(d) => d.read_duty_percent(control_slot),
            Self::Nct668(d) => d.read_duty_percent(control_slot),
            Self::It87(d) => d.read_duty_percent(control_slot),
        }
    }

    pub fn set_duty_percent(&self, control_slot: usize, percent: u8) -> Result<(), String> {
        match self {
            Self::Banked(d) => d.set_duty_percent(control_slot, percent),
            Self::Nct668(d) => d.set_duty_percent(control_slot, percent),
            Self::It87(d) => d.set_duty_percent(control_slot, percent),
        }
    }

    /// Hand every control we wrote back to BIOS SmartFan. **Writes hardware.**
    pub fn restore_auto(&self) -> Result<(), String> {
        match self {
            Self::Banked(d) => d.restore_auto(),
            Self::Nct668(d) => d.restore_auto(),
            Self::It87(d) => d.restore_auto(),
        }
    }

    /// Batch sample: every register read under a single bus lock.
    pub fn sample_all(&self) -> Result<HwmSample, String> {
        match self {
            Self::Nct668(d) => d.sample_all(),
            Self::Banked(d) => d.sample_all(),
            Self::It87(d) => d.sample_all(),
        }
    }
}
