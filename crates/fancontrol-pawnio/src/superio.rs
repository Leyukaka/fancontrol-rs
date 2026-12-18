//! Super I/O chip detection and Nuvoton banked hardware-monitor access.
//!
//! Detection sequences adapted from LibreHardwareMonitor (MPL-2.0).
//! Sensor register maps for the common NCT679x family (not NCT668x EC).

use crate::lpcio::LpcIo;
use crate::mutex_isa::IsaBusGuard;
use crate::nct668::HwmSample;
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

const CHIP_ID_REGISTER: u8 = 0x20;
const CHIP_REVISION_REGISTER: u8 = 0x21;
const BASE_ADDRESS_REGISTER: u8 = 0x60;
const WINBOND_NUVOTON_HWM_LDN: u8 = 0x0B;
const NUVOTON_IO_SPACE_LOCK: u8 = 0x28;
const ADDR_OFF: u16 = 0x05;
const DATA_OFF: u16 = 0x06;
const BANK_SELECT: u8 = 0x4E;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SuperIoChip {
    Unknown {
        id: u8,
        revision: u8,
    },
    /// Generic banked Nuvoton NCT6779/NCT679x-class (not 668x).
    NctBanked {
        id: u8,
        revision: u8,
    },
    Nct668x {
        id: u8,
        revision: u8,
    },
    It87 {
        chip_id: u16,
        version: u8,
    },
}

impl SuperIoChip {
    pub fn name(&self) -> String {
        match self {
            SuperIoChip::Unknown { id, revision } => {
                format!("Unknown SuperIO id=0x{id:02X} rev=0x{revision:02X}")
            }
            SuperIoChip::NctBanked { id, revision } => {
                format!("Nuvoton NCT(banked) id=0x{id:02X} rev=0x{revision:02X}")
            }
            SuperIoChip::Nct668x { id, revision } => {
                format!("Nuvoton NCT668x id=0x{id:02X} rev=0x{revision:02X}")
            }
            SuperIoChip::It87 { chip_id, version } => {
                if let Some(model) = ite_chip_model(*chip_id) {
                    format!("ITE {model} (0x{chip_id:04X} v{version})")
                } else {
                    format!("ITE IT87xx chip=0x{chip_id:04X} v{version}")
                }
            }
        }
    }

    pub fn supports_banked_hwm(&self) -> bool {
        matches!(self, SuperIoChip::NctBanked { .. })
    }

    pub fn supports_nct668_ec(&self) -> bool {
        matches!(self, SuperIoChip::Nct668x { .. })
    }

    pub fn supports_it87_hwm(&self) -> bool {
        matches!(self, SuperIoChip::It87 { chip_id, .. } if ite_chip_model(*chip_id).is_some())
    }

    pub fn has_hwm_driver(&self) -> bool {
        self.supports_banked_hwm() || self.supports_nct668_ec() || self.supports_it87_hwm()
    }
}

/// Known ITE Super I/O chip IDs (matching LibreHardwareMonitor `LpcIO.cs`).
pub fn ite_chip_model(chip_id: u16) -> Option<&'static str> {
    match chip_id {
        0x8613 => Some("IT8613E"),
        0x8620 => Some("IT8620E"),
        0x8625 => Some("IT8625E"),
        0x8628 => Some("IT8628E"),
        0x8631 => Some("IT8631E"),
        0x8638 => Some("IT8638E"),
        0x8655 => Some("IT8655E"),
        0x8665 => Some("IT8665E"),
        0x8686 => Some("IT8686E"),
        0x8688 => Some("IT8688E"),
        0x8689 => Some("IT8689E"),
        0x8695 => Some("IT87952E"),
        0x8696 => Some("IT8696E"),
        0x8705 => Some("IT8705F"),
        0x8712 => Some("IT8712F"),
        0x8716 => Some("IT8716F"),
        0x8718 => Some("IT8718F"),
        0x8720 => Some("IT8720F"),
        0x8721 => Some("IT8721F"),
        0x8726 => Some("IT8726F"),
        0x8728 => Some("IT8728F"),
        0x8733 => Some("IT8792E"),
        0x8771 => Some("IT8771E"),
        0x8772 => Some("IT8772E"),
        0x8790 => Some("IT8790E"),
        _ => None,
    }
}

fn classify_winbond(id: u8, revision: u8) -> SuperIoChip {
    // NCT668x family uses EC-style page/index/data access.
    // 0xD5/0x92 = NCT6687D (or MSI NCT6687DR variant - same EC bus, mode bits differ on write).
    if matches!(id, 0xC7) || matches!((id, revision), (0xD4, 0x40 | 0x41) | (0xD5, 0x92)) {
        return SuperIoChip::Nct668x { id, revision };
    }
    // Known banked NCT / Winbond monitor chips (subset of LHM map).
    let banked = matches!(
        id,
        0xB4 | 0xC3 | 0xC4 | 0xC5 | 0xC8 | 0xC9 | 0xD1 | 0xD3 | 0xD4 | 0xD8
    ) || matches!(
        (id, revision & 0xF0),
        (0xB4, 0x70) | (0xC3, 0x30) | (0xC5, 0x60) | (0xC4, 0x50)
    );
    if banked
        || matches!(
            id,
            0xC8 | 0xC9 | 0xD1 | 0xD3 | 0xD4 | 0xD8 | 0xB4 | 0xC3 | 0xC5
        )
    {
        SuperIoChip::NctBanked { id, revision }
    } else {
        SuperIoChip::Unknown { id, revision }
    }
}

#[derive(Debug, Clone)]
pub struct DetectedChip {
    pub slot: u8,
    pub register_port: u16,
    pub chip: SuperIoChip,
    pub hwm_address: Option<u16>,
    /// Set when `hwm_address` is missing: raw `0x60`/`0x61` reads and config errors.
    pub hwm_note: Option<String>,
}

impl DetectedChip {
    /// Text after `hwm=` in detect / status lines.
    pub fn hwm_report(&self) -> String {
        match self.hwm_address {
            Some(addr) => format!("Some(\"0x{addr:04X}\")"),
            None => match &self.hwm_note {
                Some(note) => format!("None ({note})"),
                None => "None".to_string(),
            },
        }
    }
}

/// Two reads of `0x60`/`0x61` must match. Low bits `0x05` mean the register
/// holds the index port (`base + 5`); mask that back to the 8-byte HWM base.
/// `0x0A25` on some MSI AM5 NCT668x boards is `0x0A20`.
fn normalize_hwm_base(addr: u16, verify: u16) -> Option<u16> {
    if addr != verify {
        return None;
    }
    let addr = if (addr & 0x07) == 0x05 {
        addr & 0xFFF8
    } else {
        addr
    };
    if addr >= 0x100 && (addr & 0xF007) == 0 {
        Some(addr)
    } else {
        None
    }
}

/// Reg `0x28` bit 4 is the HWM IO-space lock on banked NCT679x. NCT668x does
/// not have that lock. Touch it only after both base reads agree, matching
/// LibreHardwareMonitor.
fn io_space_lock_applies(chip: &SuperIoChip, addr: u16, verify: u16) -> bool {
    chip.supports_banked_hwm() && addr == verify
}

fn clear_io_space_lock_bit(options: u8) -> Option<u8> {
    (options & 0x10 != 0).then_some(options & !0x10)
}

fn hwm_reject_note(addr: u16, verify: u16, errors: &[String]) -> String {
    let reason = if addr != verify {
        "mismatch"
    } else {
        "rejected"
    };
    let pair = format!("addr=0x{addr:04X} verify=0x{verify:04X} {reason}");
    if errors.is_empty() {
        pair
    } else {
        format!("{}; {pair}", errors.join("; "))
    }
}

/// Detect Super I/O chips on both LPC slots (read-only config probes).
pub fn detect_chips() -> Result<Vec<DetectedChip>, String> {
    let _guard = IsaBusGuard::acquire(Duration::from_millis(200));
    let lpc = LpcIo::open()?;
    let mut found = Vec::new();

    for slot in 0u8..2 {
        lpc.select_slot(slot as u32)?;
        let reg_port: u16 = if slot == 0 { 0x2E } else { 0x4E };

        // --- Winbond / Nuvoton / Fintek enter ---
        // Every `?` below first exits config mode, so an I/O error never leaves
        // the chip in config mode for the next tool.
        let exit_winbond = |lpc: &LpcIo| {
            let _ = lpc.write_port(reg_port, 0xAA);
        };
        lpc.write_port(reg_port, 0x87)?;
        lpc.write_port(reg_port, 0x87)
            .inspect_err(|_| exit_winbond(&lpc))?;
        let id = lpc
            .superio_inb(CHIP_ID_REGISTER)
            .inspect_err(|_| exit_winbond(&lpc))?;
        let revision = lpc
            .superio_inb(CHIP_REVISION_REGISTER)
            .inspect_err(|_| exit_winbond(&lpc))?;

        let mut unknown_winbond: Option<(u8, u8)> = None;
        if id != 0 && id != 0xFF {
            let chip = classify_winbond(id, revision);
            if chip.has_hwm_driver() {
                let mut hwm_note = None;
                let mut probe_errors = Vec::new();
                if let Err(e) = lpc.find_bars() {
                    probe_errors.push(format!("find_bars: {e}"));
                }
                if let Err(e) = lpc.select_ldn(WINBOND_NUVOTON_HWM_LDN) {
                    probe_errors.push(format!("select_ldn: {e}"));
                }
                let addr = lpc
                    .superio_inw(BASE_ADDRESS_REGISTER)
                    .inspect_err(|_| exit_winbond(&lpc))?;
                thread::sleep(Duration::from_millis(1));
                let verify = lpc
                    .superio_inw(BASE_ADDRESS_REGISTER)
                    .inspect_err(|_| exit_winbond(&lpc))?;
                if io_space_lock_applies(&chip, addr, verify)
                    && let Ok(options) = lpc.superio_inb(NUVOTON_IO_SPACE_LOCK)
                    && let Some(cleared) = clear_io_space_lock_bit(options)
                {
                    let _ = lpc.superio_outb(NUVOTON_IO_SPACE_LOCK, cleared);
                }
                let hwm = normalize_hwm_base(addr, verify);
                if hwm.is_none() {
                    hwm_note = Some(hwm_reject_note(addr, verify, &probe_errors));
                }
                exit_winbond(&lpc);

                found.push(DetectedChip {
                    slot,
                    register_port: reg_port,
                    chip,
                    hwm_address: hwm,
                    hwm_note,
                });
                continue;
            }
            // Unknown to Winbond/Nuvoton: fall through to ITE probe (ITE chips on
            // Gigabyte boards often answer 0x20/0x21 before IT87 enter, e.g. 0x8689).
            unknown_winbond = Some((id, revision));
        }
        exit_winbond(&lpc);

        // --- ITE IT87 enter ---
        // On 0x4E (e.g. IT8792E / IT87952E), read chip ID first: if already active
        // (not 0x0000 / 0xFFFF), do not re-enter (re-entering corrupts IT8792 ID).
        let exit_ite = |lpc: &LpcIo| {
            // Exit (primary port 0x2E only; 0x4E secondary chips stay untouched)
            if reg_port != 0x4E {
                let _ = lpc.write_port(reg_port, 0x02);
                let _ = lpc.write_port(reg_port + 1, 0x02);
            }
        };
        let pre_id = if reg_port == 0x4E {
            lpc.superio_inw(CHIP_ID_REGISTER).ok()
        } else {
            None
        };
        let chip_id = match pre_id {
            Some(id) if id != 0 && id != 0xFFFF => id,
            _ => {
                lpc.write_port(reg_port, 0x87)?;
                lpc.write_port(reg_port, 0x01)?;
                lpc.write_port(reg_port, 0x55)?;
                lpc.write_port(reg_port, if reg_port == 0x4E { 0xAA } else { 0x55 })?;
                lpc.superio_inw(CHIP_ID_REGISTER)
                    .inspect_err(|_| exit_ite(&lpc))?
            }
        };
        if ite_chip_model(chip_id).is_some() {
            let mut probe_errors = Vec::new();
            if let Err(e) = lpc.find_bars() {
                probe_errors.push(format!("find_bars: {e}"));
            }
            if let Err(e) = lpc.select_ldn(0x04) {
                probe_errors.push(format!("select_ldn: {e}"));
            }
            let addr = lpc
                .superio_inw(BASE_ADDRESS_REGISTER)
                .inspect_err(|_| exit_ite(&lpc))?;
            thread::sleep(Duration::from_millis(1));
            let verify = lpc
                .superio_inw(BASE_ADDRESS_REGISTER)
                .inspect_err(|_| exit_ite(&lpc))?;
            let version = lpc.superio_inb(0x22).map(|v| v & 0x0F).unwrap_or(0);
            exit_ite(&lpc);

            let hwm = normalize_hwm_base(addr, verify);
            let hwm_note = hwm
                .is_none()
                .then(|| hwm_reject_note(addr, verify, &probe_errors));
            found.push(DetectedChip {
                slot,
                register_port: reg_port,
                chip: SuperIoChip::It87 { chip_id, version },
                hwm_address: hwm,
                hwm_note,
            });
            continue;
        }
        if chip_id != 0 && chip_id != 0xFFFF {
            exit_ite(&lpc);
        }
        if let Some((id, revision)) = unknown_winbond {
            found.push(DetectedChip {
                slot,
                register_port: reg_port,
                chip: SuperIoChip::Unknown { id, revision },
                hwm_address: None,
                hwm_note: None,
            });
        }
    }

    Ok(found)
}

/// Live banked Nuvoton HWM access for one chip.
pub struct NctBankedDevice {
    lpc: LpcIo,
    hwm: u16,
    #[allow(dead_code)]
    chip: SuperIoChip,
    /// Last known duties 0..=100 (software cache; HW may differ until written).
    duties: Mutex<Vec<u8>>,
    /// Firmware (mode, pwm command) bytes saved before our first write per control,
    /// written back by [`Self::restore_auto`].
    initial: Mutex<Vec<Option<(u8, u8)>>>,
    fan_count: usize,
    control_count: usize,
}

const BANKED_MODE_REGS: [u16; 7] = [0x102, 0x202, 0x302, 0x802, 0x902, 0xA02, 0xB02];
const BANKED_CMD_REGS: [u16; 7] = [0x109, 0x209, 0x309, 0x809, 0x909, 0xA09, 0xB09];

impl NctBankedDevice {
    pub fn try_open(detected: &DetectedChip) -> Result<Self, String> {
        if !detected.chip.supports_banked_hwm() {
            return Err("chip is not a banked NCT HWM".into());
        }
        let hwm = detected
            .hwm_address
            .ok_or_else(|| "no HWM address for chip".to_string())?;

        let lpc = LpcIo::open()?;
        {
            let _g = IsaBusGuard::acquire(Duration::from_millis(200));
            // Once only - select_slot again would clear BARs.
            lpc.setup_nuvoton_hwm_bars(
                detected.slot,
                detected.register_port,
                detected.chip.supports_banked_hwm(),
            )?;
            // Smoke-test banked index/data ports
            lpc.read_port(hwm + ADDR_OFF).map_err(|e| {
                format!(
                    "HWM port 0x{:04X} not readable after find_bars: {e}",
                    hwm + ADDR_OFF
                )
            })?;
        }

        // Classic NCT679x: up to 7 fans/controls
        let fan_count = 7;
        let control_count = 7;
        Ok(Self {
            lpc,
            hwm,
            chip: detected.chip,
            duties: Mutex::new(vec![0u8; control_count]),
            initial: Mutex::new(vec![None; control_count]),
            fan_count,
            control_count,
        })
    }

    pub fn hwm_address(&self) -> u16 {
        self.hwm
    }

    pub fn fan_count(&self) -> usize {
        self.fan_count
    }

    pub fn control_count(&self) -> usize {
        self.control_count
    }

    fn read_byte(&self, address: u16) -> Result<u8, String> {
        let bank = (address >> 8) as u8;
        let register = (address & 0xFF) as u8;
        self.lpc.write_port(self.hwm + ADDR_OFF, BANK_SELECT)?;
        self.lpc.write_port(self.hwm + DATA_OFF, bank)?;
        self.lpc.write_port(self.hwm + ADDR_OFF, register)?;
        self.lpc.read_port(self.hwm + DATA_OFF)
    }

    fn write_byte(&self, address: u16, value: u8) -> Result<(), String> {
        let bank = (address >> 8) as u8;
        let register = (address & 0xFF) as u8;
        self.lpc.write_port(self.hwm + ADDR_OFF, BANK_SELECT)?;
        self.lpc.write_port(self.hwm + DATA_OFF, bank)?;
        self.lpc.write_port(self.hwm + ADDR_OFF, register)?;
        self.lpc.write_port(self.hwm + DATA_OFF, value)
    }

    /// Read a temperature °C from a primary register (optional half-bit).
    pub fn read_temp_c(
        &self,
        reg: u16,
        half_reg: Option<(u16, u8)>,
    ) -> Result<Option<f64>, String> {
        let _g = IsaBusGuard::acquire(Duration::from_millis(50));
        self.read_temp_c_unlocked(reg, half_reg)
    }

    fn read_temp_c_unlocked(
        &self,
        reg: u16,
        half_reg: Option<(u16, u8)>,
    ) -> Result<Option<f64>, String> {
        let raw = self.read_byte(reg)? as i8;
        let mut value = (raw as i16) << 1;
        if let Some((hr, bit)) = half_reg {
            value |= ((self.read_byte(hr)? >> bit) & 1) as i16;
        }
        let t = 0.5 * f64::from(value);
        // Exactly 0 °C means an unwired source (e.g. PECI_0 on boards without PECI);
        // same rule as the NCT668x path, so it can't win the CPU-temp priority.
        if !(-55.0..=125.0).contains(&t) || t == 0.0 {
            Ok(None)
        } else {
            Ok(Some(t))
        }
    }

    /// 13-bit fan count → RPM (LHM formula).
    pub fn read_fan_rpm(&self, index: usize) -> Result<Option<f64>, String> {
        let _g = IsaBusGuard::acquire(Duration::from_millis(50));
        self.read_fan_rpm_unlocked(index)
    }

    fn read_fan_rpm_unlocked(&self, index: usize) -> Result<Option<f64>, String> {
        if index >= self.fan_count {
            return Ok(None);
        }
        // fan count registers 0x4B0, 0x4B2, ...
        let base = 0x4B0u16 + (index as u16) * 2;
        let high = self.read_byte(base)?;
        let low = self.read_byte(base + 1)?;
        let count = (u16::from(high) << 5) | (u16::from(low) & 0x1F);
        const MAX: u16 = 0x1FFF;
        const MIN: u16 = 0x15;
        if count < MAX {
            if count >= MIN {
                Ok(Some(1.35e6 / f64::from(count)))
            } else {
                Ok(None)
            }
        } else {
            Ok(Some(0.0))
        }
    }

    /// Current PWM output as percent 0..=100.
    pub fn read_duty_percent(&self, index: usize) -> Result<u8, String> {
        let _g = IsaBusGuard::acquire(Duration::from_millis(50));
        self.read_duty_percent_unlocked(index)
    }

    fn read_duty_percent_unlocked(&self, index: usize) -> Result<u8, String> {
        if index >= self.control_count {
            return Err("control index out of range".into());
        }
        // PWM out regs for classic NCT679x
        let regs: [u16; 7] = [0x001, 0x003, 0x011, 0x013, 0x015, 0x017, 0x029];
        let value = self.read_byte(regs[index])?;
        Ok(((f64::from(value) / 2.55).round() as u8).min(100))
    }

    /// Every temp, fan and duty under one bus lock: one global ISA mutex wait per
    /// poll instead of one per register (about 21 on a 7-channel chip).
    pub fn sample_all(&self) -> Result<HwmSample, String> {
        let _g = IsaBusGuard::acquire(Duration::from_millis(200));
        let mut s = HwmSample::default();
        for ts in self.temp_sources() {
            let v = self.read_temp_c_unlocked(ts.reg, ts.half)?;
            s.temps.push((ts.name.to_string(), v));
        }
        for i in 0..self.fan_count {
            s.fans.push((i, self.read_fan_rpm_unlocked(i)?));
        }
        for i in 0..self.control_count {
            s.duties.push((i, self.read_duty_percent_unlocked(i).ok()));
        }
        Ok(s)
    }

    /// Set manual PWM duty 0..=100. **Writes hardware.**
    pub fn set_duty_percent(&self, index: usize, percent: u8) -> Result<(), String> {
        if index >= self.control_count {
            return Err("control index out of range".into());
        }
        let percent = percent.min(100);
        let pwm = ((f64::from(percent) * 2.55).round() as u16).min(255) as u8;
        let (mode_reg, cmd_reg) = (BANKED_MODE_REGS[index], BANKED_CMD_REGS[index]);

        let _g = IsaBusGuard::acquire_for_write(Duration::from_millis(1000))?;
        {
            let mut initial = self.initial.lock().unwrap_or_else(|e| e.into_inner());
            if initial[index].is_none() {
                // Save firmware state before the first manual write (restored on exit).
                initial[index] = Some((self.read_byte(mode_reg)?, self.read_byte(cmd_reg)?));
            }
        }
        // Do not select_slot (clears BARs).
        self.write_byte(mode_reg, 0)?;
        self.write_byte(cmd_reg, pwm)?;
        if let Ok(mut d) = self.duties.lock() {
            d[index] = percent;
        }
        Ok(())
    }

    /// Write back the firmware mode / command bytes saved before our first write,
    /// returning every touched control to BIOS SmartFan. **Writes hardware.**
    pub fn restore_auto(&self) -> Result<(), String> {
        let _g = IsaBusGuard::acquire(Duration::from_millis(1000));
        let mut initial = self.initial.lock().unwrap_or_else(|e| e.into_inner());
        let mut first_err = None;
        for (index, saved) in initial.iter_mut().enumerate() {
            let Some((mode, cmd)) = *saved else { continue };
            let res = self
                .write_byte(BANKED_CMD_REGS[index], cmd)
                .and_then(|()| self.write_byte(BANKED_MODE_REGS[index], mode));
            match res {
                Ok(()) => *saved = None,
                Err(e) => {
                    first_err.get_or_insert(format!("ctrl{index}: {e}"));
                }
            }
        }
        first_err.map_or(Ok(()), Err)
    }

    /// Named temperature sources (common NCT679x).
    pub fn temp_sources(&self) -> Vec<TempSource> {
        vec![
            TempSource {
                name: "PECI_0",
                reg: 0x073,
                half: Some((0x074, 7)),
            },
            TempSource {
                name: "CPUTIN",
                reg: 0x075,
                half: Some((0x076, 7)),
            },
            TempSource {
                name: "SYSTIN",
                reg: 0x077,
                half: Some((0x078, 7)),
            },
            TempSource {
                name: "AUXTIN0",
                reg: 0x079,
                half: Some((0x07A, 7)),
            },
        ]
    }
}

/// One temperature channel description for banked NCT HWM.
#[derive(Debug, Clone, Copy)]
pub struct TempSource {
    pub name: &'static str,
    pub reg: u16,
    pub half: Option<(u16, u8)>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_hwm_base_accepts_aligned_and_index_port() {
        let cases = [
            (0x0A20, 0x0A20, Some(0x0A20)),
            (0x0A25, 0x0A25, Some(0x0A20)),
            (0x0105, 0x0105, Some(0x0100)),
            (0x0A25, 0x0A20, None),
            (0x0A20, 0x0A30, None),
            (0x0000, 0x0000, None),
            (0x0005, 0x0005, None),
            (0x00A0, 0x00A0, None),
            (0x0A21, 0x0A21, None),
            (0xFFFF, 0xFFFF, None),
            (0x1A20, 0x1A20, None),
        ];
        for (addr, verify, expected) in cases {
            assert_eq!(
                normalize_hwm_base(addr, verify),
                expected,
                "addr={addr:#06X} verify={verify:#06X}"
            );
        }
    }

    #[test]
    fn io_space_lock_only_on_banked_nct_after_matching_reads() {
        let nct668 = classify_winbond(0xD5, 0x92);
        assert!(matches!(
            nct668,
            SuperIoChip::Nct668x {
                id: 0xD5,
                revision: 0x92
            }
        ));
        assert!(!nct668.supports_banked_hwm());
        assert!(!io_space_lock_applies(&nct668, 0x0A20, 0x0A20));
        assert!(!io_space_lock_applies(&nct668, 0x0A25, 0x0A25));

        let nct6686 = classify_winbond(0xD4, 0x40);
        assert!(matches!(nct6686, SuperIoChip::Nct668x { .. }));
        assert!(!io_space_lock_applies(&nct6686, 0x0A20, 0x0A20));

        let nct6683 = classify_winbond(0xC7, 0x00);
        assert!(matches!(nct6683, SuperIoChip::Nct668x { .. }));
        assert!(!io_space_lock_applies(&nct6683, 0x0A20, 0x0A20));

        let banked = classify_winbond(0xD8, 0x02);
        assert!(banked.supports_banked_hwm());
        assert!(io_space_lock_applies(&banked, 0x0290, 0x0290));
        assert!(!io_space_lock_applies(&banked, 0x0290, 0x0280));
        assert_eq!(clear_io_space_lock_bit(0x10), Some(0x00));
        assert_eq!(clear_io_space_lock_bit(0x1A), Some(0x0A));
        assert_eq!(clear_io_space_lock_bit(0x0F), None);

        // 0xD4 outside the 6686/6687 revisions stays on the banked path.
        let nct6796 = classify_winbond(0xD4, 0x23);
        assert!(nct6796.supports_banked_hwm());
        assert!(io_space_lock_applies(&nct6796, 0x0290, 0x0290));

        let unknown = classify_winbond(0x01, 0x00);
        assert!(matches!(unknown, SuperIoChip::Unknown { .. }));
        assert!(!io_space_lock_applies(&unknown, 0x0290, 0x0290));

        let ite = SuperIoChip::It87 {
            chip_id: 0x8689,
            version: 0,
        };
        assert!(!io_space_lock_applies(&ite, 0x0290, 0x0290));
        assert!(ite.supports_it87_hwm());
        assert!(ite.has_hwm_driver());
        assert_eq!(ite.name(), "ITE IT8689E (0x8689 v0)");

        let ite2 = SuperIoChip::It87 {
            chip_id: 0x8695,
            version: 1,
        };
        assert!(ite2.supports_it87_hwm());
        assert_eq!(ite2.name(), "ITE IT87952E (0x8695 v1)");
    }

    #[test]
    fn hwm_report_shows_raw_pair_when_base_is_rejected() {
        assert_eq!(
            hwm_reject_note(0x0A21, 0x0A21, &[]),
            "addr=0x0A21 verify=0x0A21 rejected"
        );
        assert_eq!(
            hwm_reject_note(
                0x0A20,
                0x0B20,
                &["find_bars: no bars".into(), "select_ldn: denied".into()]
            ),
            "find_bars: no bars; select_ldn: denied; addr=0x0A20 verify=0x0B20 mismatch"
        );

        let rejected = DetectedChip {
            slot: 1,
            register_port: 0x4E,
            chip: SuperIoChip::Nct668x {
                id: 0xD5,
                revision: 0x92,
            },
            hwm_address: None,
            hwm_note: Some("find_bars: denied; addr=0x0000 verify=0x0000 rejected".into()),
        };
        assert_eq!(
            rejected.hwm_report(),
            "None (find_bars: denied; addr=0x0000 verify=0x0000 rejected)"
        );

        let ok = DetectedChip {
            slot: 1,
            register_port: 0x4E,
            chip: SuperIoChip::Nct668x {
                id: 0xD5,
                revision: 0x92,
            },
            hwm_address: Some(0x0A20),
            hwm_note: None,
        };
        assert_eq!(ok.hwm_report(), "Some(\"0x0A20\")");

        let bare = DetectedChip {
            slot: 0,
            register_port: 0x2E,
            chip: SuperIoChip::Unknown {
                id: 0x01,
                revision: 0x00,
            },
            hwm_address: None,
            hwm_note: None,
        };
        assert_eq!(bare.hwm_report(), "None");
    }
}
