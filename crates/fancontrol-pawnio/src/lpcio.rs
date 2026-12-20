//! LpcIO module wrapper (port I/O + Super I/O config space).
//!
//! **Important:** `ioctl_select_slot` resets the module state (including allowed
//! BARs). After `find_bars`, do **not** call `select_slot` again or HWM port
//! I/O will return ACCESS_DENIED until bars are rediscovered.

use crate::session::PawnSession;

pub struct LpcIo {
    session: PawnSession,
}

impl LpcIo {
    pub fn open() -> Result<Self, String> {
        Ok(Self {
            session: PawnSession::open_embedded("LpcIO")?,
        })
    }

    /// Slot 0 = ports 0x2E/0x2F, slot 1 = 0x4E/0x4F.
    ///
    /// Resets BAR allow-list - must call `find_bars` again before HWM PIO.
    pub fn select_slot(&self, slot: u32) -> Result<(), String> {
        self.session
            .execute("ioctl_select_slot", &[slot as u64], 0)?;
        Ok(())
    }

    pub fn find_bars(&self) -> Result<(), String> {
        self.session.execute("ioctl_find_bars", &[], 0)?;
        Ok(())
    }

    /// Enter Winbond/Nuvoton config, discover BARs (must include HWM), exit config.
    /// Leaves the session ready for PIO to the hardware-monitor region.
    ///
    /// `clear_io_space_lock` is banked NCT679x only. NCT668x reg `0x28` is not
    /// that lock; LibreHardwareMonitor does not write it on NCT668x.
    pub fn setup_nuvoton_hwm_bars(
        &self,
        slot: u8,
        register_port: u16,
        clear_io_space_lock: bool,
    ) -> Result<(), String> {
        self.select_slot(slot as u32)?;
        // Enter config mode
        self.write_port(register_port, 0x87)?;
        self.write_port(register_port, 0x87)?;
        if let Err(e) = self.find_bars() {
            // Never leave the chip in config mode on an error path.
            let _ = self.write_port(register_port, 0xAA);
            return Err(format!("find_bars failed (HWM ports will be denied): {e}"));
        }
        // Select HWM logical device. Clear the IO-space lock only for banked NCT679x.
        let _ = self.select_ldn(0x0B);
        if clear_io_space_lock
            && let Ok(options) = self.superio_inb(0x28)
            && options & 0x10 != 0
        {
            let _ = self.superio_outb(0x28, options & !0x10);
        }
        // Exit config - BARs stay in module memory
        let _ = self.write_port(register_port, 0xAA);
        Ok(())
    }

    /// Enter ITE IT87xx config mode, discover BARs (must include EC/HWM LDN 0x04),
    /// and exit config mode (primary port 0x2E only; 0x4E chips like IT8792/IT87952
    /// must not receive the exit sequence or re-enter when already active).
    pub fn setup_ite_hwm_bars(&self, slot: u8, register_port: u16) -> Result<(), String> {
        self.select_slot(slot as u32)?;
        let already_entered = register_port == 0x4E
            && self
                .superio_inw(0x20)
                .is_ok_and(|id| id != 0 && id != 0xFFFF);
        if !already_entered {
            self.write_port(register_port, 0x87)?;
            self.write_port(register_port, 0x01)?;
            self.write_port(register_port, 0x55)?;
            self.write_port(
                register_port,
                if register_port == 0x4E { 0xAA } else { 0x55 },
            )?;
        }
        let exit_ite = || {
            if register_port != 0x4E {
                let _ = self.write_port(register_port, 0x02);
                let _ = self.write_port(register_port + 1, 0x02);
            }
        };
        if let Err(e) = self.find_bars() {
            exit_ite();
            return Err(format!("find_bars failed (HWM ports will be denied): {e}"));
        }
        exit_ite();
        Ok(())
    }

    /// Check whether an ITE secondary chip at `0x4E` has LDN `0x0F` (SMFI) active
    /// (reg `0x30` non-zero on two reads), indicating Gigabyte's secondary EC may
    /// be running on it. Caller must hold the `ISA` bus guard.
    pub fn check_ite_smfi_active(&self) -> bool {
        let Ok(()) = self.select_ldn(0x0F) else {
            return false;
        };
        let Ok(first) = self.superio_inb(0x30) else {
            return false;
        };
        std::thread::sleep(std::time::Duration::from_millis(1));
        let Ok(second) = self.superio_inb(0x30) else {
            return false;
        };
        first == second && first != 0
    }

    pub fn read_port(&self, port: u16) -> Result<u8, String> {
        let out = self.session.execute("ioctl_pio_inb", &[port as u64], 1)?;
        Ok(first_word(&out, "ioctl_pio_inb")? as u8)
    }

    pub fn write_port(&self, port: u16, value: u8) -> Result<(), String> {
        self.session
            .execute("ioctl_pio_outb", &[port as u64, value as u64], 0)?;
        Ok(())
    }

    pub fn superio_inb(&self, reg: u8) -> Result<u8, String> {
        let out = self
            .session
            .execute("ioctl_superio_inb", &[reg as u64], 1)?;
        Ok(first_word(&out, "ioctl_superio_inb")? as u8)
    }

    pub fn superio_inw(&self, reg: u8) -> Result<u16, String> {
        let out = self
            .session
            .execute("ioctl_superio_inw", &[reg as u64], 1)?;
        Ok(first_word(&out, "ioctl_superio_inw")? as u16)
    }

    pub fn superio_outb(&self, reg: u8, value: u8) -> Result<(), String> {
        self.session
            .execute("ioctl_superio_outb", &[reg as u64, value as u64], 0)?;
        Ok(())
    }

    pub fn select_ldn(&self, ldn: u8) -> Result<(), String> {
        self.superio_outb(0x07, ldn)
    }
}

/// First output word of a PawnIO read. An empty reply is an error: turning it
/// into 0 read as a stopped fan, and could be saved as the firmware PWM byte
/// that the BIOS hand-back writes back on exit.
fn first_word(out: &[u64], what: &str) -> Result<u64, String> {
    out.first()
        .copied()
        .ok_or_else(|| format!("{what}: PawnIO returned no data"))
}
