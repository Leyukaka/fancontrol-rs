//! NCT668x EC-style hardware monitor (NCT6683/6686/6687 / 6687DR-style).
//!
//! Register map / fan-config protocol adapted from LibreHardwareMonitor `Nct677X` (MPL-2.0).
//! Owner board: id=0xD5 rev=0x92 → NCT6687DR-class EC.
//!
//! **Note:** System-fan headers (ctrl9-15) are often driven by the motherboard
//! SmartFan engine. Without the DR fan-config phase (request → manual bit →
//! command → done), writes look like they "snap back" to a BIOS curve (e.g. 60%).

use crate::bus_mutex::ISA;
use crate::device::{percent_to_pwm, pwm_to_percent};
use crate::lpcio::LpcIo;
use crate::superio::{DetectedChip, SuperIoChip, TempSource};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

const EC_PAGE_OFF: u16 = 0x04;
const EC_INDEX_OFF: u16 = 0x05;
const EC_DATA_OFF: u16 = 0x06;
const EC_PAGE_SELECT: u8 = 0xFF;
const INIT_REG: u16 = 0x180;

const TEMP_REGS: &[(&str, u16)] = &[
    ("CPU", 0x100),
    ("System", 0x102),
    ("MOS", 0x104),
    ("PCH", 0x106),
    ("CPU_Socket", 0x108),
    ("PCIE_1", 0x10A),
    ("M2_1", 0x10C),
    ("PCIE_2", 0x10E),
    ("T_Sensor_8", 0x110),
    ("T_Sensor_9", 0x112),
    ("T_Sensor_10", 0x114),
];

const FAN_RPM_CLASSIC: &[u16] = &[
    0x140, 0x142, 0x144, 0x146, 0x148, 0x14A, 0x14C, 0x14E, 0x150, 0x152, 0x154, 0x156, 0x158,
    0x15A, 0x15C, 0x15E, 0x852,
];

/// LHM NCT6687DR tach order.
const FAN_RPM_DR: &[u16] = &[
    0x140, 0x142, 0x144, 0x146, 0x148, 0x14A, 0x14C, 0x14E, 0x150, 0x152, 0x15E, 0x15C, 0x15A,
    0x158, 0x156, 0x154,
];

/// One PWM output channel.
#[derive(Clone, Copy)]
struct Channel {
    /// Duty readback register.
    out: u16,
    /// Software control, `None` when only the BIOS can drive the header.
    write: Option<WriteRegs>,
    /// Paired tachometer index.
    rpm_idx: usize,
}

#[derive(Clone, Copy)]
struct WriteRegs {
    cmd: u16,
    /// Register and mask of the manual-mode bit.
    mode: u16,
    mask: u8,
}

const fn channel(out: u16, cmd: u16, mode: u16, bit: u8, rpm_idx: usize) -> Option<Channel> {
    let mask = 1 << bit;
    Some(Channel {
        out,
        write: Some(WriteRegs { cmd, mode, mask }),
        rpm_idx,
    })
}

const fn bios_only(out: u16, rpm_idx: usize) -> Option<Channel> {
    Some(Channel {
        out,
        write: None,
        rpm_idx,
    })
}

const CLASSIC_CHANNELS: [Option<Channel>; 8] = [
    channel(0x160, 0xA28, 0xA00, 0, 0),
    channel(0x161, 0xA29, 0xA00, 1, 1),
    channel(0x162, 0xA2A, 0xA00, 2, 2),
    channel(0x163, 0xA2B, 0xA00, 3, 3),
    channel(0x164, 0xA2C, 0xA00, 4, 4),
    channel(0x165, 0xA2D, 0xA00, 5, 5),
    channel(0x166, 0xA2E, 0xA00, 6, 6),
    channel(0x167, 0xA2F, 0xA00, 7, 7),
];

/// NCT6687DR channels (LHM), indexed by control slot.
const DR_CHANNELS: [Option<Channel>; 16] = [
    channel(0x160, 0xA28, 0xA00, 0, 0), // CPU
    channel(0x161, 0xA29, 0xA00, 1, 1), // Pump
    channel(0x162, 0xA2A, 0xA00, 2, 2), // Chipset
    channel(0x163, 0xA2B, 0xA00, 3, 3), // EZ-Connect
    bios_only(0x164, 4),
    bios_only(0x165, 5),
    bios_only(0x166, 6),
    bios_only(0x167, 7),
    None,
    channel(0xC93, 0x8E9, 0x80F, 1, 9), // SYSFAN7
    // SYSFAN1-6 (LHM order)
    channel(0xE05, 0x265, 0x80F, 7, 10),
    channel(0xE04, 0x264, 0x80F, 6, 11),
    channel(0xE03, 0x263, 0x80F, 5, 12),
    channel(0xE02, 0x262, 0x80F, 4, 13),
    channel(0xE01, 0x261, 0x80F, 3, 14),
    channel(0xE00, 0x260, 0x80F, 2, 15),
];

// Fan engine status (Linux nct6687d / LHM)
const REG_FAN_ENGINE_STS: u16 = 0xCF8;
const FAN_CFG_LOCK: u8 = 1 << 6;
const FAN_CFG_PHASE: u8 = 1 << 3;
const FAN_CFG_INVALID: u8 = 1 << 4;
const FAN_CFG_CHECK_DONE: u8 = 1 << 5;
const FAN_CFG_REQ: u8 = 0x80;
const FAN_CFG_DONE: u8 = 0x40;
const FAN_PWM_REQUEST: u16 = 0xA01;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Layout {
    Classic,
    Dr,
}

pub struct Nct668Device {
    lpc: LpcIo,
    hwm: u16,
    layout: Layout,
    /// Indexed by control slot (`None` = hole in the layout).
    channels: &'static [Option<Channel>],
    fan_rpm_regs: &'static [u16],
    /// Firmware pwm command saved before our first write per control slot,
    /// written back by [`Self::restore_auto`] (which always clears the manual bit).
    initial: Mutex<Vec<Option<u8>>>,
}

impl Nct668Device {
    pub fn try_open(detected: &DetectedChip) -> Result<Self, String> {
        match detected.chip {
            SuperIoChip::Nct668x { .. } => {}
            _ => return Err("not an NCT668x chip".into()),
        }
        let hwm = detected
            .hwm_address
            .ok_or_else(|| "no HWM address for NCT668x".to_string())?;

        let lpc = LpcIo::open()?;
        {
            let _g = ISA.acquire(Duration::from_millis(200));
            lpc.setup_nuvoton_hwm_bars(
                detected.slot,
                detected.register_port,
                detected.chip.supports_banked_hwm(),
            )?;
        }

        let mut dev = Self {
            lpc,
            hwm,
            layout: Layout::Classic,
            channels: &CLASSIC_CHANNELS,
            fan_rpm_regs: FAN_RPM_CLASSIC,
            initial: Mutex::default(),
        };

        {
            let _g = ISA.acquire(Duration::from_millis(100));
            dev.lpc.read_port(hwm + EC_PAGE_OFF).map_err(|e| {
                format!(
                    "HWM port 0x{:04X} not readable after find_bars: {e}.",
                    hwm + EC_PAGE_OFF
                )
            })?;
        }

        {
            let _g = ISA.acquire(Duration::from_millis(100));
            // Monitoring init (same as LibreHardwareMonitor's NCT6687D setup): needed
            // to read temps, so it also runs in a read-only session. Only write a
            // register that differs, so an already-initialised EC is left untouched.
            if let Ok(data) = dev.read_byte(INIT_REG)
                && data & 0x80 == 0
                && let Err(e) = dev.write_byte(INIT_REG, data | 0x80)
            {
                tracing::debug!(error = %e, "NCT668x monitor enable write failed");
            }
            for (a, v) in [
                (0x1BB, 0x61),
                (0x1BC, 0x62),
                (0x1BD, 0x63),
                (0x1BE, 0x64),
                (0x1BF, 0x65),
            ] {
                if dev.read_byte(a).is_ok_and(|cur| cur == v) {
                    continue;
                }
                if let Err(e) = dev.write_byte(a, v) {
                    tracing::debug!(reg = a, error = %e, "NCT668x temp source write failed");
                }
            }
        }

        // 0xD5/0x92 and boards with live extended outs → DR protocol
        let force_dr = matches!(
            detected.chip,
            SuperIoChip::Nct668x {
                id: 0xD5,
                revision: 0x92
            }
        );
        if force_dr || dev.probe_extended_outs() {
            dev.apply_dr_layout();
            tracing::info!("NCT668x: DR layout + fan-config write protocol");
        } else {
            tracing::info!("NCT668x: classic 8-channel layout");
        }

        dev.initial = Mutex::new(vec![None; dev.channels.len()]);
        Ok(dev)
    }

    fn probe_extended_outs(&self) -> bool {
        let _g = ISA.acquire(Duration::from_millis(80));
        for ch in DR_CHANNELS.iter().skip(9).flatten() {
            if let Ok(v) = self.read_byte(ch.out)
                && (5..=250).contains(&v)
            {
                return true;
            }
        }
        false
    }

    fn apply_dr_layout(&mut self) {
        self.layout = Layout::Dr;
        self.fan_rpm_regs = FAN_RPM_DR;
        self.channels = &DR_CHANNELS;
    }

    pub fn hwm_address(&self) -> u16 {
        self.hwm
    }

    pub fn layout_label(&self) -> &'static str {
        match self.layout {
            Layout::Classic => "nct668-classic",
            Layout::Dr => "nct668-dr",
        }
    }

    pub fn fan_count(&self) -> usize {
        self.fan_rpm_regs.len()
    }

    /// (control slot, paired fan index).
    pub fn control_slots(&self) -> Vec<(usize, usize)> {
        self.live_channels()
            .map(|(slot, ch)| (slot, ch.rpm_idx))
            .collect()
    }

    fn live_channels(&self) -> impl Iterator<Item = (usize, Channel)> {
        self.channels
            .iter()
            .enumerate()
            .filter_map(|(slot, ch)| Some((slot, (*ch)?)))
    }

    fn channel(&self, control_slot: usize) -> Result<Channel, String> {
        self.channels
            .get(control_slot)
            .copied()
            .flatten()
            .ok_or_else(|| "control not available on this layout".into())
    }

    pub fn temp_sources(&self) -> Vec<TempSource> {
        TEMP_REGS
            .iter()
            .copied()
            .map(|(name, reg)| TempSource {
                name,
                reg,
                half: None,
            })
            .collect()
    }

    fn wait_ec_ready(&self) -> Result<(), String> {
        let deadline = Instant::now() + Duration::from_millis(500);
        loop {
            let access = self.lpc.read_port(self.hwm + EC_PAGE_OFF)?;
            if access == EC_PAGE_SELECT || Instant::now() >= deadline {
                if access != EC_PAGE_SELECT {
                    let _ = self.lpc.write_port(self.hwm + EC_PAGE_OFF, EC_PAGE_SELECT);
                }
                return Ok(());
            }
            thread::sleep(Duration::from_millis(1));
        }
    }

    /// Caller must hold the `ISA` bus guard for the whole batch when using repeatedly.
    fn read_byte(&self, address: u16) -> Result<u8, String> {
        let page = (address >> 8) as u8;
        let index = (address & 0xFF) as u8;
        self.wait_ec_ready()?;
        self.lpc.write_port(self.hwm + EC_PAGE_OFF, page)?;
        self.lpc.write_port(self.hwm + EC_INDEX_OFF, index)?;
        let result = self.lpc.read_port(self.hwm + EC_DATA_OFF)?;
        // Keep page selected for same-page follow-ups; free only if needed by protocol.
        // Always free to stay compatible with other tools between bytes is safer for
        // single-register paths; batch path uses read_byte_batch-friendly sequence.
        let _ = self.lpc.write_port(self.hwm + EC_PAGE_OFF, EC_PAGE_SELECT);
        Ok(result)
    }

    fn write_byte(&self, address: u16, value: u8) -> Result<(), String> {
        let page = (address >> 8) as u8;
        let index = (address & 0xFF) as u8;
        self.wait_ec_ready()?;
        self.lpc.write_port(self.hwm + EC_PAGE_OFF, page)?;
        self.lpc.write_port(self.hwm + EC_INDEX_OFF, index)?;
        self.lpc.write_port(self.hwm + EC_DATA_OFF, value)?;
        let _ = self.lpc.write_port(self.hwm + EC_PAGE_OFF, EC_PAGE_SELECT);
        Ok(())
    }

    /// Full HWM sample under **one** ISA/process lock (major poll speedup).
    pub fn sample_all(&self) -> Result<HwmSample, String> {
        let _g = ISA.acquire(Duration::from_millis(200));
        let mut sample = HwmSample::default();

        for ts in TEMP_REGS {
            let value = self.read_byte(ts.1)? as i8;
            let half = (self.read_byte(ts.1.wrapping_add(1))? >> 7) & 1;
            let t = f64::from(value) + 0.5 * f64::from(half);
            let v = if !(-55.0..=125.0).contains(&t) || t == 0.0 {
                None
            } else {
                Some(t)
            };
            sample.temps.push((ts.0.to_string(), v));
        }

        for (i, &reg) in self.fan_rpm_regs.iter().enumerate() {
            let high = self.read_byte(reg)?;
            let low = self.read_byte(reg + 1)?;
            let rpm = decode_fan_rpm(reg, high, low);
            sample.fans.push((i, rpm));
        }

        for (slot, ch) in self.live_channels() {
            let duty = pwm_to_percent(self.read_byte(ch.out)?);
            sample.duties.push((slot, Some(duty)));
        }

        Ok(sample)
    }

    fn update_byte(&self, address: u16, and_mask: u8, or_mask: u8) -> Result<(), String> {
        let v = self.read_byte(address)?;
        self.write_byte(address, (v & and_mask) | or_mask)
    }

    pub fn read_temp_c(&self, reg: u16) -> Result<Option<f64>, String> {
        let _g = ISA.acquire(Duration::from_millis(50));
        let value = self.read_byte(reg)? as i8;
        let half = (self.read_byte(reg.wrapping_add(1))? >> 7) & 1;
        let t = f64::from(value) + 0.5 * f64::from(half);
        if !(-55.0..=125.0).contains(&t) || t == 0.0 {
            Ok(None)
        } else {
            Ok(Some(t))
        }
    }

    pub fn read_fan_rpm(&self, index: usize) -> Result<Option<f64>, String> {
        if index >= self.fan_rpm_regs.len() {
            return Ok(None);
        }
        let _g = ISA.acquire(Duration::from_millis(50));
        let reg = self.fan_rpm_regs[index];
        let high = self.read_byte(reg)?;
        let low = self.read_byte(reg + 1)?;
        Ok(decode_fan_rpm(reg, high, low))
    }

    pub fn read_duty_percent(&self, control_slot: usize) -> Result<u8, String> {
        let ch = self.channel(control_slot)?;
        let _g = ISA.acquire(Duration::from_millis(50));
        Ok(pwm_to_percent(self.read_byte(ch.out)?))
    }

    pub fn set_duty_percent(&self, control_slot: usize, percent: u8) -> Result<(), String> {
        let ch = self.channel(control_slot)?;
        let regs = ch.write.ok_or_else(|| {
            format!("control {control_slot} is not software-mappable on this board (BIOS-only)")
        })?;
        let pwm = percent_to_pwm(percent);

        let _g = ISA.acquire_for_write(Duration::from_millis(1500))?;

        {
            let mut initial = self.initial.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(saved @ None) = initial.get_mut(control_slot) {
                // Save firmware command before the first manual write (restored on exit).
                if self.read_byte(regs.mode)? & regs.mask != 0 {
                    // Left manual by an earlier run that could not restore (crash,
                    // kill, pre-v0.5.6 build): exit still hands it back to SmartFan.
                    tracing::info!(
                        control_slot,
                        "header already in manual mode before first write"
                    );
                }
                *saved = Some(self.read_byte(regs.cmd)?);
            }
        }

        self.write_duty(control_slot, regs, true, pwm)?;

        // Verify EC accepted (read OUT). BIOS may still reclaim later.
        thread::sleep(Duration::from_millis(80));
        if let Ok(actual) = self.read_byte(ch.out) {
            let diff = i16::from(pwm_to_percent(actual)) - i16::from(percent.min(100));
            if diff.abs() > 8 {
                tracing::warn!(
                    control_slot,
                    percent,
                    actual,
                    "duty readback differs - EC/BIOS may still drive this header (SmartFan)"
                );
            }
        }
        Ok(())
    }

    /// Clear the manual bit and write back the command saved before our first
    /// write, returning every touched control to BIOS SmartFan. The manual bit is
    /// always cleared, not restored: an earlier run may have left it set, and
    /// restoring that would keep the header pinned. **Writes hardware.**
    pub fn restore_auto(&self) -> Result<(), String> {
        let _g = ISA.acquire(Duration::from_millis(1500));
        let mut initial = self.initial.lock().unwrap_or_else(|e| e.into_inner());
        let mut first_err = None;
        for (slot, saved) in initial.iter_mut().enumerate() {
            let Some(cmd) = *saved else {
                continue;
            };
            let regs = self.channel(slot)?.write;
            let res = regs.map_or(Ok(()), |regs| self.write_duty(slot, regs, false, cmd));
            match res {
                Ok(()) => {
                    tracing::info!(slot, "control handed back to SmartFan");
                    *saved = None;
                }
                Err(e) => {
                    first_err.get_or_insert(format!("ctrl{slot}: {e}"));
                }
            }
        }
        first_err.map_or(Ok(()), Err)
    }

    /// Program one channel. `manual = false` clears the manual bit (hands the header
    /// back to SmartFan).
    fn write_duty(
        &self,
        slot: usize,
        regs: WriteRegs,
        manual: bool,
        pwm: u8,
    ) -> Result<(), String> {
        match self.layout {
            Layout::Classic => self.set_duty_classic(regs, manual, pwm),
            Layout::Dr => self.set_duty_dr(slot, regs, manual, pwm),
        }
    }

    fn set_duty_classic(&self, regs: WriteRegs, manual: bool, pwm: u8) -> Result<(), String> {
        self.write_byte(FAN_PWM_REQUEST, FAN_CFG_REQ)?;
        thread::sleep(Duration::from_millis(50));
        self.update_byte(regs.mode, !regs.mask, if manual { regs.mask } else { 0 })?;
        self.write_byte(regs.cmd, pwm)?;
        self.write_byte(FAN_PWM_REQUEST, FAN_CFG_DONE)?;
        thread::sleep(Duration::from_millis(50));
        Ok(())
    }

    /// LHM / Linux-style fan configuration phase for NCT6687DR.
    fn set_duty_dr(
        &self,
        control_slot: usize,
        regs: WriteRegs,
        manual: bool,
        pwm: u8,
    ) -> Result<(), String> {
        let WriteRegs { cmd, mode, mask } = regs;

        // Retry up to 3 times if EC rejects config (INVALID bit)
        let mut confirmed = false;
        for attempt in 0..3 {
            if !self.start_fan_cfg_update()? {
                tracing::debug!(attempt, "fan cfg phase start timeout");
            }
            // Set (or clear) manual-mode bit, write PWM command (not the OUT sensor reg)
            self.update_byte(mode, !mask, if manual { mask } else { 0 })?;
            self.write_byte(cmd, pwm)?;
            if self.complete_fan_cfg_update()? {
                confirmed = true;
                break;
            }
            tracing::debug!(attempt, "fan cfg rejected/invalid, retry");
            thread::sleep(Duration::from_millis(20));
        }

        if !confirmed {
            // Last attempt: leave command programmed anyway
            let _ = self.write_byte(cmd, pwm);
            tracing::warn!(
                control_slot,
                "EC did not confirm fan-config for ctrl{control_slot}; \
                 BIOS SmartFan may reclaim duty (often ~60%). \
                 Prefer ctrl0-ctrl3 if possible, or set this header to 'manual/full speed' in BIOS."
            );
        }
        Ok(())
    }

    fn start_fan_cfg_update(&self) -> Result<bool, String> {
        let engine = self.read_byte(REG_FAN_ENGINE_STS)?;
        if engine & FAN_CFG_LOCK == 0 && engine & FAN_CFG_PHASE != 0 {
            return Ok(true);
        }

        let deadline = Instant::now() + Duration::from_millis(800);
        while Instant::now() < deadline {
            let engine = self.read_byte(REG_FAN_ENGINE_STS)?;
            if engine & FAN_CFG_PHASE == 0 {
                let req = self.read_byte(FAN_PWM_REQUEST)?;
                if req & FAN_CFG_REQ == 0 {
                    break;
                }
            }
            thread::sleep(Duration::from_millis(1));
        }

        // RMW set CFG_REQ
        self.update_byte(FAN_PWM_REQUEST, !FAN_CFG_REQ, FAN_CFG_REQ)?;
        thread::sleep(Duration::from_millis(10));

        let deadline = Instant::now() + Duration::from_millis(800);
        while Instant::now() < deadline {
            let engine = self.read_byte(REG_FAN_ENGINE_STS)?;
            if engine & FAN_CFG_LOCK == 0 && engine & FAN_CFG_PHASE != 0 {
                return Ok(true);
            }
            thread::sleep(Duration::from_millis(1));
        }
        Ok(false)
    }

    fn complete_fan_cfg_update(&self) -> Result<bool, String> {
        let engine = self.read_byte(REG_FAN_ENGINE_STS)?;
        if engine & FAN_CFG_LOCK != 0 || engine & FAN_CFG_PHASE == 0 {
            return Ok(false);
        }
        // RMW set CFG_DONE
        self.update_byte(FAN_PWM_REQUEST, !FAN_CFG_DONE, FAN_CFG_DONE)?;
        thread::sleep(Duration::from_millis(10));

        let deadline = Instant::now() + Duration::from_millis(800);
        while Instant::now() < deadline {
            let engine = self.read_byte(REG_FAN_ENGINE_STS)?;
            if engine & FAN_CFG_CHECK_DONE != 0 {
                break;
            }
            thread::sleep(Duration::from_millis(1));
        }
        let engine = self.read_byte(REG_FAN_ENGINE_STS)?;
        Ok(engine & FAN_CFG_INVALID == 0)
    }
}

/// One complete HWM poll (temps by name, fans by index, duties by control slot).
#[derive(Debug, Clone, Default)]
pub struct HwmSample {
    pub temps: Vec<(String, Option<f64>)>,
    pub fans: Vec<(usize, Option<f64>)>,
    pub duties: Vec<(usize, Option<u8>)>,
}

fn decode_fan_rpm(reg: u16, high: u8, low: u8) -> Option<f64> {
    if high == 0xFF && (low == 0xF8 || low == 0xFF || low == 0x00) {
        return None;
    }
    if reg == 0x852 {
        let count = (u16::from(high) << 5) | (u16::from(low) & 0x1F);
        if count >= 0x1FFF {
            return Some(0.0);
        }
        if count < 0x15 {
            return None;
        }
        return Some(1.35e6 / f64::from(count));
    }
    let rpm = (u16::from(high) << 8) | u16::from(low);
    if rpm == 0xFFFF {
        None
    } else {
        Some(f64::from(rpm))
    }
}
