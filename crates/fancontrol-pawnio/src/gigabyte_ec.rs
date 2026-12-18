//! Gigabyte secondary ITE Super I/O EC controller (`IT8790E` / `IT8792E` / `IT87952E`).
//!
//! Many Gigabyte motherboards run custom fan-control firmware on their secondary
//! ITE chip (`0x4E`) that periodically overwrites PWM duty registers. Disabling
//! the controller's enable byte at MMIO offset `0x947` via PawnIO's signed
//! `IsaBridgeEC` module lets regular IT87xx PWM writes stick, and restoring the
//! original byte hands control back to Gigabyte firmware on exit.
//!
//! Protocol adapted from LibreHardwareMonitor `IsaBridgeGigabyteController.cs`
//! and `PawnIo/IsaBridgeEc.cs` (MPL-2.0) + `namazso/PawnIO.Modules/IsaBridgeEC.p`.

use crate::session::PawnSession;
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

const SLOT_4E: u64 = 1;
const CONTROLLER_FAN_CONTROL_AREA: u64 = 0x900;
const CONTROLLER_ENABLE_REGISTER: u64 = 0x47;
const ENABLE_OFFSET: u64 = CONTROLLER_FAN_CONTROL_AREA + CONTROLLER_ENABLE_REGISTER;

const ACCESS_READ: u64 = 0;
const ACCESS_WRITE: u64 = 1;

const MMIO_ORIGINAL: u64 = (-1i64) as u64;
const MMIO_ENABLED_4E: u64 = 2;

#[derive(Debug, Default)]
struct EcState {
    current: Option<bool>,
    restore_enabled: Option<bool>,
}

/// Active handle to Gigabyte's secondary-chip EC fan controller via `IsaBridgeEC`.
pub struct GigabyteEc {
    session: PawnSession,
    state: Mutex<EcState>,
}

/// RAII guard that maps Super I/O MMIO, switches ISA-bridge decode to `0x4E`,
/// and always restores original ISA-bridge config + unmaps MMIO on drop.
struct MmioGuard<'a> {
    session: &'a PawnSession,
}

impl<'a> MmioGuard<'a> {
    fn enter(session: &'a PawnSession, original_state: Option<i64>) -> Result<Self, String> {
        session.execute("ioctl_map_superio_mmio", &[], 0)?;
        let need_enable = !matches!(original_state, Some(2));
        if need_enable
            && let Err(e) = session.execute("ioctl_iomem_mmio_set_state", &[MMIO_ENABLED_4E], 0)
        {
            let _ = session.execute("ioctl_unmap_superio_mmio", &[], 0);
            return Err(e);
        }
        Ok(Self { session })
    }
}

impl Drop for MmioGuard<'_> {
    fn drop(&mut self) {
        let _ = self
            .session
            .execute("ioctl_iomem_mmio_set_state", &[MMIO_ORIGINAL], 0);
        let _ = self.session.execute("ioctl_unmap_superio_mmio", &[], 0);
    }
}

impl GigabyteEc {
    /// Probe for Gigabyte's secondary-chip EC via `IsaBridgeEC`.
    ///
    /// Caller should hold [`crate::mutex_isa::IsaBusGuard`] because
    /// `ioctl_find_superio_mmio` probes Super I/O config space (`0x2E`/`0x4E`).
    pub fn try_open() -> Result<Self, String> {
        let session = PawnSession::open_embedded("IsaBridgeEC")?;
        let out = session.execute("ioctl_find_superio_mmio", &[], 6)?;
        if out.len() < 6 {
            return Err("ioctl_find_superio_mmio returned short response".into());
        }
        let base_4e = out[3];
        let size_4e = out[4];
        let chip_4e = out[5];
        if base_4e == 0 || size_4e == 0 {
            return Err(format!(
                "no slot1 (0x4E) Super I/O MMIO window found (chip=0x{chip_4e:04X})"
            ));
        }

        let org_out = session.execute("ioctl_iomem_mmio_get_org_state", &[], 1)?;
        let org_state = org_out
            .first()
            .copied()
            .ok_or_else(|| "ioctl_iomem_mmio_get_org_state returned no data".to_string())?
            as i64;

        let probe_byte = {
            let _mmio = MmioGuard::enter(&session, Some(org_state))?;
            read_mmio_u8(&session, SLOT_4E, ENABLE_OFFSET)?
        };

        if probe_byte == 0xFF {
            return Err("Gigabyte EC MMIO offset 0x947 read 0xFF (controller absent)".into());
        }

        tracing::info!(
            base = format_args!("0x{base_4e:08X}"),
            size = format_args!("0x{size_4e:X}"),
            chip = format_args!("0x{chip_4e:04X}"),
            initial_enable = probe_byte,
            "Gigabyte secondary EC detected via IsaBridgeEC"
        );

        Ok(Self {
            session,
            state: Mutex::new(EcState::default()),
        })
    }

    /// Enable or disable Gigabyte's secondary-chip fan controller.
    ///
    /// On the first call, reads and remembers the firmware's initial enable bit
    /// so [`Self::restore`] can put it back on exit.
    pub fn set_enabled(&self, enabled: bool) -> Result<(), String> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut changed = false;

        {
            let mut mmio: Option<MmioGuard<'_>> = None;
            if st.current.is_none() {
                let guard = MmioGuard::enter(&self.session, None)?;
                let raw = read_mmio_u8(&self.session, SLOT_4E, ENABLE_OFFSET)?;
                let cur = raw != 0;
                st.restore_enabled.get_or_insert(cur);
                st.current = Some(cur);
                mmio = Some(guard);
            }

            if st.current != Some(enabled) {
                if mmio.is_none() {
                    mmio = Some(MmioGuard::enter(&self.session, None)?);
                }
                write_mmio_u8(&self.session, SLOT_4E, ENABLE_OFFSET, u8::from(enabled))?;
                st.current = Some(enabled);
                changed = true;
            }
            // `mmio` drops here, restoring ISA-bridge decode before sleeping.
            drop(mmio);
        }

        if changed {
            tracing::info!(
                enabled,
                "Gigabyte secondary EC fan controller state updated"
            );
            // Match LHM: give EC firmware time to settle before PWM register writes.
            thread::sleep(Duration::from_millis(500));
        }

        Ok(())
    }

    /// Restore the firmware enable bit saved before our first pause.
    pub fn restore(&self) -> Result<(), String> {
        let orig = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.restore_enabled
        };
        if let Some(orig) = orig {
            self.set_enabled(orig)?;
        }
        Ok(())
    }
}

impl Drop for GigabyteEc {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

fn read_mmio_u8(session: &PawnSession, slot: u64, offset: u64) -> Result<u8, String> {
    let out = session.execute(
        "ioctl_access_superio_mmio",
        &[slot, offset, 1, ACCESS_READ, 0],
        1,
    )?;
    out.first()
        .copied()
        .map(|v| v as u8)
        .ok_or_else(|| format!("ioctl_access_superio_mmio read(0x{offset:X}) returned no data"))
}

fn write_mmio_u8(session: &PawnSession, slot: u64, offset: u64, value: u8) -> Result<(), String> {
    session.execute(
        "ioctl_access_superio_mmio",
        &[slot, offset, 1, ACCESS_WRITE, u64::from(value)],
        1,
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constants_match_isabridge_ec_abi() {
        assert_eq!(ENABLE_OFFSET, 0x947);
        assert_eq!(MMIO_ORIGINAL as i64, -1);
        assert_eq!(MMIO_ENABLED_4E, 2);
    }
}
