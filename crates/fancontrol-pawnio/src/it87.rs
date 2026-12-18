//! ITE IT87xx / IT86xx Environment Controller (HWM) driver over PawnIO LpcIO.
//!
//! Register maps, chip quirks (including IT8689E `0x7F` PWM control mode),
//! tachometer formulas, and firmware restore logic adapted from
//! LibreHardwareMonitor `IT87XX.cs` (MPL-2.0).

use crate::gigabyte_ec::GigabyteEc;
use crate::lpcio::LpcIo;
use crate::mutex_isa::IsaBusGuard;
use crate::nct668::HwmSample;
use crate::superio::{DetectedChip, SuperIoChip, TempSource};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

const ADDR_OFF: u16 = 0x05;
const DATA_OFF: u16 = 0x06;

const CONFIGURATION_REGISTER: u8 = 0x00;
const BANK_REGISTER: u8 = 0x06; // bits 5-6 select bank
const FAN_TACHOMETER_DIVISOR_REGISTER: u8 = 0x0B;
const FAN_TACHOMETER_16BIT_REGISTER_ALT: u8 = 0x0B;
const FAN_TACHOMETER_16BIT_REGISTER: u8 = 0x0C;
const FAN_MAIN_CTRL_REG: u8 = 0x13;
const TEMPERATURE_BASE_REG: u8 = 0x29;
const VENDOR_ID_REGISTER: u8 = 0x58;

const ITE_VENDOR_IDS: [u8; 2] = [0x90, 0x7F];

const FAN_PWM_CTRL_REG_DEFAULT: [u8; 6] = [0x15, 0x16, 0x17, 0x7F, 0xA7, 0xAF];
const FAN_PWM_CTRL_REG_ALT: [u8; 6] = [0x15, 0x16, 0x17, 0x1E, 0x1F, 0x92];
const FAN_PWM_CTRL_REG_IT8792: [u8; 3] = [0x15, 0x16, 0x17];
const FAN_PWM_CTRL_EXT_REG: [u8; 6] = [0x63, 0x6B, 0x73, 0x7B, 0xA3, 0xAB];

const FAN_TACHOMETER_REG: [u8; 6] = [0x0D, 0x0E, 0x0F, 0x80, 0x82, 0x4C];
const FAN_TACHOMETER_EXT_REG: [u8; 6] = [0x18, 0x19, 0x1A, 0x81, 0x83, 0x4D];
const FAN_TACHOMETER_REG_ALT: [u8; 6] = [0x0D, 0x0E, 0x0F, 0x80, 0x82, 0x93];
const FAN_TACHOMETER_EXT_REG_ALT: [u8; 6] = [0x18, 0x19, 0x1A, 0x81, 0x83, 0x94];

const TEMP_NAMES_PRIMARY: [&str; 7] =
    ["System", "Chipset", "CPU", "Temp4", "VRM", "Temp6", "Temp7"];
const TEMP_NAMES_SECONDARY: [&str; 7] = [
    "Temp1", "Temp2", "Temp3", "Temp4", "Temp5", "Temp6", "Temp7",
];

#[derive(Debug, Clone, Copy)]
struct ChipProfile {
    temp_count: usize,
    fan_count: usize,
    control_count: usize,
    has_ext_reg: bool,
    has_alt_6th_fan_reg: bool,
    requires_bank_select: bool,
    skip_config_bit_check: bool,
    validate_selected_register: bool,
    pwm_ctrl_regs: &'static [u8],
}

fn chip_profile(chip_id: u16) -> ChipProfile {
    let (temp_count, fan_count, control_count) = match chip_id {
        0x8613 => (4, 5, 4), // IT8613E
        0x8620 => (3, 5, 5), // IT8620E
        0x8625 => (3, 6, 6), // IT8625E
        0x8628 => (6, 6, 6), // IT8628E
        0x8631 => (2, 2, 2), // IT8631E
        0x8638 => (2, 2, 2), // IT8638E
        0x8655 => (6, 3, 3), // IT8655E
        0x8665 => (6, 6, 6), // IT8665E
        0x8686 => (7, 6, 5), // IT8686E
        0x8688 => (6, 6, 5), // IT8688E
        0x8689 => (6, 6, 6), // IT8689E
        0x8695 => (3, 3, 3), // IT87952E
        0x8696 => (6, 6, 6), // IT8696E
        0x8705 => (3, 3, 3), // IT8705F
        0x8733 => (3, 3, 3), // IT8792E
        _ => (3, 5, 3),
    };

    let has_ext_reg = matches!(
        chip_id,
        0x8721
            | 0x8728
            | 0x8665
            | 0x8686
            | 0x8688
            | 0x8689
            | 0x8695
            | 0x8628
            | 0x8625
            | 0x8620
            | 0x8613
            | 0x8733
            | 0x8655
            | 0x8631
            | 0x8638
            | 0x8696
            | 0x8772
    );

    let pwm_ctrl_regs: &'static [u8] = match chip_id {
        0x8665 | 0x8625 => &FAN_PWM_CTRL_REG_ALT,
        0x8733 => &FAN_PWM_CTRL_REG_IT8792,
        _ => &FAN_PWM_CTRL_REG_DEFAULT,
    };

    ChipProfile {
        temp_count,
        fan_count,
        control_count,
        has_ext_reg,
        has_alt_6th_fan_reg: matches!(chip_id, 0x8665 | 0x8625),
        requires_bank_select: matches!(chip_id, 0x8655 | 0x8665),
        skip_config_bit_check: matches!(chip_id, 0x8655 | 0x8665),
        validate_selected_register: chip_id != 0x8688,
        pwm_ctrl_regs,
    }
}

/// Firmware PWM register state saved before our first manual write to a header.
#[derive(Debug, Clone, Copy)]
struct SavedPwmState {
    pwm_ctrl: u8,
    pwm_ext: u8,
    output_mode_enabled: bool,
}

/// Live ITE IT87xx / IT86xx hardware-monitor access for one Super I/O chip.
pub struct It87Device {
    lpc: LpcIo,
    hwm: u16,
    slot: u8,
    chip_id: u16,
    profile: ChipProfile,
    has_16bit_fan_counter: bool,
    fans_disabled: Vec<bool>,
    initial: Mutex<Vec<Option<SavedPwmState>>>,
    /// True when this is a secondary `0x4E` chip (`IT8790E`/`IT8792E`/`IT87952E`)
    /// with SMFI active, where Gigabyte's EC may override PWM writes.
    gigabyte_ec_candidate: bool,
    /// Opened lazily on the first PWM write so read-only sessions never touch
    /// ISA-bridge MMIO decode state.
    gigabyte_ec: OnceLock<Option<GigabyteEc>>,
}

impl It87Device {
    pub fn try_open(detected: &DetectedChip) -> Result<Self, String> {
        let SuperIoChip::It87 { chip_id, version } = detected.chip else {
            return Err("chip is not an ITE IT87xx HWM".into());
        };
        if !detected.chip.supports_it87_hwm() {
            return Err(format!("unsupported ITE chip id 0x{chip_id:04X}"));
        }
        let hwm = detected
            .hwm_address
            .ok_or_else(|| "no HWM address for ITE chip".to_string())?;

        let profile = chip_profile(chip_id);
        let lpc = LpcIo::open()?;
        let gigabyte_ec_candidate = {
            let _g = IsaBusGuard::acquire(Duration::from_millis(200));
            lpc.setup_ite_hwm_bars(detected.slot, detected.register_port)?;
            lpc.read_port(hwm + ADDR_OFF).map_err(|e| {
                format!(
                    "HWM port 0x{:04X} not readable after find_bars: {e}",
                    hwm + ADDR_OFF
                )
            })?;
            detected.register_port == 0x4E
                && matches!(chip_id, 0x8790 | 0x8733 | 0x8695)
                && lpc.check_ite_smfi_active()
        };

        let has_16bit_fan_counter =
            (chip_id != 0x8705 || version >= 3) && (chip_id != 0x8712 || version >= 8);

        let mut dev = Self {
            lpc,
            hwm,
            slot: detected.slot,
            chip_id,
            profile,
            has_16bit_fan_counter,
            fans_disabled: vec![false; profile.fan_count],
            initial: Mutex::new(vec![None; profile.control_count]),
            gigabyte_ec_candidate,
            gigabyte_ec: OnceLock::new(),
        };

        // Verify ITE vendor ID, EC configuration bit, and 16-bit fan enable mask.
        {
            let _g = IsaBusGuard::acquire(Duration::from_millis(200));
            if dev.profile.requires_bank_select {
                let _ = dev.select_bank_unlocked(0);
            }
            let vendor_id = dev
                .read_byte_unlocked(VENDOR_ID_REGISTER)?
                .ok_or_else(|| "ITE vendor ID register validation failed".to_string())?;
            if !ITE_VENDOR_IDS.contains(&vendor_id) {
                return Err(format!(
                    "unexpected ITE vendor ID 0x{vendor_id:02X} at 0x{hwm:04X}"
                ));
            }

            let config = dev
                .read_byte_unlocked(CONFIGURATION_REGISTER)?
                .ok_or_else(|| "ITE configuration register validation failed".to_string())?;
            if !dev.profile.skip_config_bit_check && (config & 0x10) == 0 {
                return Err(format!(
                    "ITE EC configuration register 0x{config:02X} missing bit 0x10"
                ));
            }

            if dev.has_16bit_fan_counter {
                let modes = dev
                    .read_byte_unlocked(FAN_TACHOMETER_16BIT_REGISTER)?
                    .ok_or_else(|| "ITE 16-bit fan mode register read failed".to_string())?;
                if dev.profile.fan_count >= 5 {
                    dev.fans_disabled[3] = (modes & (1 << 4)) == 0;
                    dev.fans_disabled[4] = (modes & (1 << 5)) == 0;
                }
                if dev.profile.fan_count >= 6 {
                    if chip_id == 0x8665 {
                        if let Some(alt) =
                            dev.read_byte_unlocked(FAN_TACHOMETER_16BIT_REGISTER_ALT)?
                        {
                            dev.fans_disabled[5] = (alt & (1 << 3)) == 0;
                        }
                    } else {
                        dev.fans_disabled[5] = (modes & (1 << 2)) == 0;
                    }
                }
            }
        }

        Ok(dev)
    }

    pub fn hwm_address(&self) -> u16 {
        self.hwm
    }

    pub fn kind_label(&self) -> &'static str {
        "it87"
    }

    pub fn fan_count(&self) -> usize {
        self.profile.fan_count
    }

    pub fn control_count(&self) -> usize {
        self.profile.control_count
    }

    /// Named temperature channels.
    ///
    /// Primary ITE chips (`slot == 0`, e.g. IT8689E/IT8688E/IT8686E/IT8696E on Gigabyte)
    /// wire index 2 (`0x2B`) to the CPU sensor; secondary slot 1 chips (e.g. IT87952E)
    /// carry board/PCIe/external sensors only.
    pub fn temp_sources(&self) -> Vec<TempSource> {
        let names = if self.slot == 0 && self.profile.temp_count >= 3 {
            &TEMP_NAMES_PRIMARY
        } else {
            &TEMP_NAMES_SECONDARY
        };
        (0..self.profile.temp_count)
            .map(|i| TempSource {
                name: names[i],
                reg: u16::from(TEMPERATURE_BASE_REG + i as u8),
                half: None,
            })
            .collect()
    }

    fn select_bank_unlocked(&self, bank_index: u8) -> Result<bool, String> {
        let Some(cur) = self.read_byte_unlocked(BANK_REGISTER)? else {
            return Ok(false);
        };
        let next = (cur & 0x9F) | ((bank_index & 0x03) << 5);
        self.write_byte_unlocked(BANK_REGISTER, next)?;
        Ok(true)
    }

    fn read_byte_unlocked(&self, register: u8) -> Result<Option<u8>, String> {
        self.lpc.write_port(self.hwm + ADDR_OFF, register)?;
        if self.profile.validate_selected_register {
            let selected = self.lpc.read_port(self.hwm + ADDR_OFF)?;
            if selected != register {
                return Ok(None);
            }
        }
        Ok(Some(self.lpc.read_port(self.hwm + DATA_OFF)?))
    }

    fn write_byte_unlocked(&self, register: u8, value: u8) -> Result<(), String> {
        self.lpc.write_port(self.hwm + ADDR_OFF, register)?;
        self.lpc.write_port(self.hwm + DATA_OFF, value)
    }

    pub fn read_temp_c(&self, reg: u16) -> Result<Option<f64>, String> {
        let _g = IsaBusGuard::acquire(Duration::from_millis(50));
        if self.profile.requires_bank_select && !self.select_bank_unlocked(0)? {
            return Ok(None);
        }
        self.read_temp_c_unlocked(reg as u8)
    }

    fn read_temp_c_unlocked(&self, reg: u8) -> Result<Option<f64>, String> {
        let Some(raw) = self.read_byte_unlocked(reg)? else {
            return Ok(None);
        };
        Ok(decode_temp_c(raw))
    }

    pub fn read_fan_rpm(&self, index: usize) -> Result<Option<f64>, String> {
        let _g = IsaBusGuard::acquire(Duration::from_millis(50));
        if self.profile.requires_bank_select && !self.select_bank_unlocked(0)? {
            return Ok(None);
        }
        self.read_fan_rpm_unlocked(index)
    }

    fn read_fan_rpm_unlocked(&self, index: usize) -> Result<Option<f64>, String> {
        if index >= self.profile.fan_count || self.fans_disabled[index] {
            return Ok(None);
        }
        if self.has_16bit_fan_counter {
            let low_reg = if self.profile.has_alt_6th_fan_reg {
                FAN_TACHOMETER_REG_ALT[index]
            } else {
                FAN_TACHOMETER_REG[index]
            };
            let high_reg = if self.profile.has_alt_6th_fan_reg {
                FAN_TACHOMETER_EXT_REG_ALT[index]
            } else {
                FAN_TACHOMETER_EXT_REG[index]
            };
            let Some(low) = self.read_byte_unlocked(low_reg)? else {
                return Ok(None);
            };
            let Some(high) = self.read_byte_unlocked(high_reg)? else {
                return Ok(None);
            };
            let count = u16::from(low) | (u16::from(high) << 8);
            Ok(decode_fan_rpm_16bit(count))
        } else {
            let Some(raw) = self.read_byte_unlocked(FAN_TACHOMETER_REG[index])? else {
                return Ok(None);
            };
            let divisor: u32 = if index < 2 {
                let Some(divs) = self.read_byte_unlocked(FAN_TACHOMETER_DIVISOR_REGISTER)? else {
                    return Ok(None);
                };
                1u32 << ((divs >> (3 * index)) & 0x07)
            } else {
                2
            };
            Ok(decode_fan_rpm_8bit(raw, divisor))
        }
    }

    pub fn read_duty_percent(&self, index: usize) -> Result<u8, String> {
        let _g = IsaBusGuard::acquire(Duration::from_millis(50));
        if self.profile.requires_bank_select && !self.select_bank_unlocked(0)? {
            return Err("bank select failed".into());
        }
        self.read_duty_percent_unlocked(index)?
            .ok_or_else(|| "automatic (BIOS SmartGuardian) mode".into())
    }

    fn read_duty_percent_unlocked(&self, index: usize) -> Result<Option<u8>, String> {
        if index >= self.profile.control_count {
            return Err("control index out of range".into());
        }
        let Some(ctrl) = self.read_byte_unlocked(self.profile.pwm_ctrl_regs[index])? else {
            return Ok(None);
        };
        if (ctrl & 0x80) != 0 {
            // Automatic (BIOS SmartGuardian) operation: hardware does not expose live duty %.
            return Ok(None);
        }
        if self.profile.has_ext_reg {
            let Some(ext) = self.read_byte_unlocked(FAN_PWM_CTRL_EXT_REG[index])? else {
                return Ok(None);
            };
            Ok(Some(ext_pwm_to_percent(ext)))
        } else {
            Ok(Some(legacy_pwm_to_percent(ctrl)))
        }
    }

    /// Batch-read all temps, fans, and duties under a single ISA bus guard.
    pub fn sample_all(&self) -> Result<HwmSample, String> {
        let _g = IsaBusGuard::acquire(Duration::from_millis(200));
        if self.profile.requires_bank_select && !self.select_bank_unlocked(0)? {
            return Err("ITE bank 0 select failed".into());
        }
        let mut s = HwmSample::default();
        for ts in self.temp_sources() {
            let v = self.read_temp_c_unlocked(ts.reg as u8)?;
            s.temps.push((ts.name.to_string(), v));
        }
        for i in 0..self.profile.fan_count {
            s.fans.push((i, self.read_fan_rpm_unlocked(i)?));
        }
        for i in 0..self.profile.control_count {
            let d = self.read_duty_percent_unlocked(i).ok().flatten();
            s.duties.push((i, d));
        }
        Ok(s)
    }

    /// Set manual PWM duty 0..=100. **Writes hardware.**
    pub fn set_duty_percent(&self, index: usize, percent: u8) -> Result<(), String> {
        if index >= self.profile.control_count {
            return Err("control index out of range".into());
        }
        let percent = percent.min(100);
        let pwm = percent_to_pwm(percent);

        let _g = IsaBusGuard::acquire_for_write(Duration::from_millis(1000))?;
        if self.profile.requires_bank_select && !self.select_bank_unlocked(0)? {
            return Err("ITE bank 0 select failed".into());
        }

        let mut initial = self.initial.lock().unwrap_or_else(|e| e.into_inner());
        let needs_main_ctrl =
            index < 3 && initial[index].is_none_or(|saved| !saved.output_mode_enabled);
        let fan_main_ctrl = if needs_main_ctrl {
            self.read_byte_unlocked(FAN_MAIN_CTRL_REG)?
                .ok_or_else(|| "failed to read FAN_MAIN_CTRL_REG".to_string())?
        } else {
            0
        };

        if initial[index].is_none() {
            let pwm_ctrl = self
                .read_byte_unlocked(self.profile.pwm_ctrl_regs[index])?
                .ok_or_else(|| "failed to save initial FAN_PWM_CTRL_REG".to_string())?;
            let pwm_ext = if self.profile.has_ext_reg {
                self.read_byte_unlocked(FAN_PWM_CTRL_EXT_REG[index])?
                    .ok_or_else(|| "failed to save initial FAN_PWM_CTRL_EXT_REG".to_string())?
            } else {
                0
            };
            let output_mode_enabled = index < 3 && (fan_main_ctrl & (1 << index)) != 0;
            initial[index] = Some(SavedPwmState {
                pwm_ctrl,
                pwm_ext,
                output_mode_enabled,
            });
        }

        let saved = initial[index].expect("saved above");
        // Lazily open and pause Gigabyte secondary-chip EC firmware on first write
        // so read-only probes never toggle ISA-bridge MMIO decode state.
        if self.gigabyte_ec_candidate {
            let ec = self
                .gigabyte_ec
                .get_or_init(|| match GigabyteEc::try_open() {
                    Ok(ec) => Some(ec),
                    Err(e) => {
                        tracing::debug!(error = %e, "Gigabyte secondary EC unavailable");
                        None
                    }
                });
            if let Some(ec) = ec {
                ec.set_enabled(false)?;
            }
        }
        if index < 3 && !saved.output_mode_enabled {
            self.write_byte_unlocked(FAN_MAIN_CTRL_REG, fan_main_ctrl | (1 << index))?;
        }

        if self.profile.has_ext_reg {
            let mode_byte = software_ctrl_byte(self.chip_id, saved.pwm_ctrl);
            self.write_byte_unlocked(self.profile.pwm_ctrl_regs[index], mode_byte)?;
            self.write_byte_unlocked(FAN_PWM_CTRL_EXT_REG[index], pwm)?;
        } else {
            self.write_byte_unlocked(self.profile.pwm_ctrl_regs[index], pwm >> 1)?;
        }

        Ok(())
    }

    /// Write back firmware PWM registers saved before our first manual write,
    /// returning every touched header to BIOS SmartFan / SmartGuardian. **Writes hardware.**
    pub fn restore_auto(&self) -> Result<(), String> {
        let _g = IsaBusGuard::acquire(Duration::from_millis(1000));
        if self.profile.requires_bank_select {
            let _ = self.select_bank_unlocked(0);
        }
        let mut initial = self.initial.lock().unwrap_or_else(|e| e.into_inner());
        let mut first_err = None;
        let mut any_restored = false;
        for (index, slot) in initial.iter_mut().enumerate() {
            let Some(saved) = *slot else { continue };
            any_restored = true;
            let res = (|| -> Result<(), String> {
                let fan_main_ctrl = if index < 3 {
                    self.read_byte_unlocked(FAN_MAIN_CTRL_REG)?
                } else {
                    None
                };
                self.write_byte_unlocked(self.profile.pwm_ctrl_regs[index], saved.pwm_ctrl)?;
                if index < 3
                    && let Some(cur) = fan_main_ctrl
                {
                    let is_enabled = (cur & (1 << index)) != 0;
                    if is_enabled != saved.output_mode_enabled {
                        self.write_byte_unlocked(FAN_MAIN_CTRL_REG, cur ^ (1 << index))?;
                    }
                }
                if self.profile.has_ext_reg {
                    self.write_byte_unlocked(FAN_PWM_CTRL_EXT_REG[index], saved.pwm_ext)?;
                }
                Ok(())
            })();
            match res {
                Ok(()) => {
                    tracing::info!(
                        chip = format_args!("0x{:04X}", self.chip_id),
                        index,
                        "ITE control handed back to BIOS"
                    );
                    *slot = None;
                }
                Err(e) => {
                    first_err.get_or_insert(format!("ctrl{index}: {e}"));
                }
            }
        }
        if any_restored
            && let Some(Some(ec)) = self.gigabyte_ec.get()
            && let Err(e) = ec.restore()
        {
            first_err.get_or_insert(format!("gigabyte_ec: {e}"));
        }
        first_err.map_or(Ok(()), Err)
    }
}

/// IT8689E requires writing `0x7F` to `FAN_PWM_CTRL_REG` to enter software duty
/// control; other extended-reg ITE chips clear bit 7 of the saved control byte.
fn software_ctrl_byte(chip_id: u16, saved_pwm_ctrl: u8) -> u8 {
    if chip_id == 0x8689 {
        0x7F
    } else {
        saved_pwm_ctrl & 0x7F
    }
}

fn decode_temp_c(raw: u8) -> Option<f64> {
    let signed = raw as i8;
    if signed > 0 && signed < i8::MAX {
        Some(f64::from(signed))
    } else {
        None
    }
}

fn decode_fan_rpm_16bit(count: u16) -> Option<f64> {
    if count > 0x3F {
        if count < 0xFFFF {
            Some(1.35e6 / (f64::from(count) * 2.0))
        } else {
            Some(0.0)
        }
    } else {
        None
    }
}

fn decode_fan_rpm_8bit(raw: u8, divisor: u32) -> Option<f64> {
    if raw > 0 {
        if raw < 0xFF {
            Some(1.35e6 / (f64::from(raw) * f64::from(divisor)))
        } else {
            Some(0.0)
        }
    } else {
        None
    }
}

fn percent_to_pwm(percent: u8) -> u8 {
    ((f64::from(percent.min(100)) * 2.55).round() as u16).min(255) as u8
}

fn ext_pwm_to_percent(raw: u8) -> u8 {
    ((f64::from(raw) * 100.0 / 255.0).round() as u8).min(100)
}

fn legacy_pwm_to_percent(ctrl: u8) -> u8 {
    ((f64::from(ctrl & 0x7F) * 100.0 / 127.0).round() as u8).min(100)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it8689e_profile_and_ctrl_byte() {
        let p = chip_profile(0x8689);
        assert_eq!((p.temp_count, p.fan_count, p.control_count), (6, 6, 6));
        assert!(p.has_ext_reg);
        assert!(p.validate_selected_register);
        assert_eq!(p.pwm_ctrl_regs, &FAN_PWM_CTRL_REG_DEFAULT);
        assert_eq!(software_ctrl_byte(0x8689, 0x80), 0x7F);
        assert_eq!(software_ctrl_byte(0x8689, 0x92), 0x7F);
        assert_eq!(software_ctrl_byte(0x8695, 0x92), 0x12);
    }

    #[test]
    fn it87952e_profile() {
        let p = chip_profile(0x8695);
        assert_eq!((p.temp_count, p.fan_count, p.control_count), (3, 3, 3));
        assert!(p.has_ext_reg);
        assert!(!p.requires_bank_select);
    }

    #[test]
    fn temp_decode_filters_unwired_and_invalid() {
        assert_eq!(decode_temp_c(0), None);
        assert_eq!(decode_temp_c(0x7F), None);
        assert_eq!(decode_temp_c(0x80), None);
        assert_eq!(decode_temp_c(0xFF), None);
        assert_eq!(decode_temp_c(42), Some(42.0));
    }

    #[test]
    fn fan_rpm_16bit_decode() {
        assert_eq!(decode_fan_rpm_16bit(0x0000), None);
        assert_eq!(decode_fan_rpm_16bit(0x003F), None);
        assert_eq!(decode_fan_rpm_16bit(0xFFFF), Some(0.0));
        let rpm = decode_fan_rpm_16bit(675).unwrap();
        assert!((rpm - 1000.0).abs() < 0.01);
    }

    #[test]
    fn pwm_percent_roundtrip() {
        assert_eq!(percent_to_pwm(0), 0);
        assert_eq!(percent_to_pwm(100), 255);
        assert_eq!(ext_pwm_to_percent(0), 0);
        assert_eq!(ext_pwm_to_percent(255), 100);
        assert_eq!(ext_pwm_to_percent(percent_to_pwm(50)), 50);
        assert_eq!(legacy_pwm_to_percent(0x7F), 100);
        assert_eq!(legacy_pwm_to_percent(0x00), 0);
    }
}
