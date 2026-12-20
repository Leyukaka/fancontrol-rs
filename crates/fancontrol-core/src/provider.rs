//! Hardware port: what a sensor / fan backend offers to the rest of the app.

use crate::models::{ControlDescriptor, ControlId, SensorDescriptor, SensorKind};
use std::collections::HashMap;
use std::sync::RwLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ProviderError {
    #[error("control not found: {0}")]
    ControlNotFound(String),

    #[error("control is not writable: {0}")]
    NotWritable(String),

    #[error("I/O error: {0}")]
    Io(String),
}

/// Every value readable right now, keyed by sensor / control id. A channel that has
/// no reading (disconnected header, BIOS-driven duty) is simply absent; `errors`
/// only holds real failures.
///
/// Units: °C, RPM, V, W, duty in percent.
#[derive(Debug, Clone, Default)]
pub struct Sample {
    pub sensors: HashMap<String, f64>,
    pub duties: HashMap<String, u8>,
    pub errors: Vec<String>,
}

impl Sample {
    /// The temperature readings only (curve input).
    pub fn temperatures(&self, sensors: &[SensorDescriptor]) -> HashMap<String, f64> {
        sensors
            .iter()
            .filter(|s| s.kind == SensorKind::Temperature)
            .filter_map(|s| Some((s.id.to_string(), *self.sensors.get(s.id.as_str())?)))
            .collect()
    }
}

/// A source of sensor readings, optionally with controllable fan outputs.
pub trait Provider: Send + Sync {
    /// Short stable name (e.g. `"mock"`, `"pawnio"`).
    fn name(&self) -> &str;

    fn sensors(&self) -> Vec<SensorDescriptor>;

    /// Read everything in one go, so a backend can batch its bus transactions.
    fn sample(&self) -> Sample;

    fn controls(&self) -> Vec<ControlDescriptor> {
        Vec::new()
    }

    /// Set duty cycle 0..=100 (%).
    fn set_duty(&self, id: &ControlId, _percent: u8) -> Result<(), ProviderError> {
        Err(ProviderError::ControlNotFound(id.to_string()))
    }

    /// Hand one control back to firmware; a later [`Self::set_duty`] takes it again.
    /// No-op for a control this provider has not written.
    fn release(&self, id: &ControlId) -> Result<(), ProviderError> {
        Err(ProviderError::ControlNotFound(id.to_string()))
    }

    /// Hand every control this provider has written back to firmware (BIOS
    /// SmartFan / auto) control. Called on exit so fans never stay pinned at
    /// the last manual duty.
    fn restore_auto(&self) -> Result<(), ProviderError> {
        Ok(())
    }
}

/// Aggregates multiple providers for discovery and access.
#[derive(Default)]
pub struct ProviderRegistry {
    providers: Vec<Box<dyn Provider>>,
    /// Set first thing in [`Self::restore_all`]; checked by writers under
    /// `write_gate` so no duty can land after the hand-back to firmware.
    released: AtomicBool,
    /// Writers hold the read side for the whole write; `restore_all` takes the
    /// write side to wait for an in-flight write to finish.
    write_gate: RwLock<()>,
}

impl ProviderRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, provider: impl Provider + 'static) {
        tracing::info!(provider = provider.name(), "registered provider");
        self.providers.push(Box::new(provider));
    }

    pub fn sensors(&self) -> Vec<SensorDescriptor> {
        self.providers.iter().flat_map(|p| p.sensors()).collect()
    }

    pub fn controls(&self) -> Vec<ControlDescriptor> {
        self.providers.iter().flat_map(|p| p.controls()).collect()
    }

    pub fn sample(&self) -> Sample {
        let mut all = Sample::default();
        for s in self.providers.iter().map(|p| p.sample()) {
            all.sensors.extend(s.sensors);
            all.duties.extend(s.duties);
            all.errors.extend(s.errors);
        }
        all
    }

    pub fn set_duty(&self, id: &ControlId, percent: u8) -> Result<(), ProviderError> {
        let _gate = self.write_gate.read().unwrap_or_else(|e| e.into_inner());
        if self.released.load(Ordering::SeqCst) {
            return Err(ProviderError::NotWritable(format!(
                "{id}: controls were handed back to firmware (shutting down)"
            )));
        }
        self.on_owner(id, |p| p.set_duty(id, percent.min(100)))
    }

    /// Hand one control back to firmware. Nothing left to do after [`Self::restore_all`].
    pub fn release(&self, id: &ControlId) -> Result<(), ProviderError> {
        let _gate = self.write_gate.read().unwrap_or_else(|e| e.into_inner());
        if self.released.load(Ordering::SeqCst) {
            return Ok(());
        }
        self.on_owner(id, |p| p.release(id))
    }

    /// Run `op` on the provider that knows `id`.
    fn on_owner(
        &self,
        id: &ControlId,
        op: impl Fn(&dyn Provider) -> Result<(), ProviderError>,
    ) -> Result<(), ProviderError> {
        for p in &self.providers {
            match op(p.as_ref()) {
                Err(ProviderError::ControlNotFound(_)) => continue,
                done => return done,
            }
        }
        Err(ProviderError::ControlNotFound(id.to_string()))
    }

    /// Hand all controls back to firmware auto mode and refuse later writes.
    ///
    /// Later writes are refused as soon as this starts. Waits (bounded) for an
    /// in-flight write to finish; past the timeout it restores anyway, then hands
    /// back a second time once the straggling writes are done.
    pub fn restore_all(&self) {
        if self.released.swap(true, Ordering::SeqCst) {
            return;
        }
        tracing::info!("handing controls back to firmware");
        let deadline = Instant::now() + Duration::from_secs(10);
        let gate = loop {
            match self.write_gate.try_write() {
                Ok(g) => break Some(g),
                Err(std::sync::TryLockError::Poisoned(e)) => break Some(e.into_inner()),
                Err(std::sync::TryLockError::WouldBlock) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(std::sync::TryLockError::WouldBlock) => break None,
            }
        };
        if gate.is_none() {
            tracing::warn!("a PWM write is still in flight after 10 s, restoring anyway");
        }
        self.restore_controls();
        if gate.is_none() {
            // Timed out: a write that already passed the `released` check (e.g. one
            // waiting on the bus lock) can still land after this restore and leave a
            // header in manual mode. Wait for it (bounded) and hand back once more;
            // providers re-save the firmware bytes on such a late write.
            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline {
                match self.write_gate.try_write() {
                    Ok(_) | Err(std::sync::TryLockError::Poisoned(_)) => {
                        self.restore_controls();
                        break;
                    }
                    Err(std::sync::TryLockError::WouldBlock) => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                }
            }
        }
    }

    fn restore_controls(&self) {
        for p in &self.providers {
            match p.restore_auto() {
                Ok(()) => tracing::info!(provider = p.name(), "controls handed back to firmware"),
                Err(e) => tracing::warn!(provider = p.name(), "restore to firmware failed: {e}"),
            }
        }
    }
}
