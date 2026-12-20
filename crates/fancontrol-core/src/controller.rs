//! Owns every fan write: curve duties, manual duties and the hand-back to the BIOS.
//!
//! Synchronous and free of I/O besides the [`ProviderRegistry`], so one thread (UI)
//! or a plain loop (CLI) can drive it: [`Controller::tick`] once per hardware sample.

use crate::control_loop::{ControlStepResult, evaluate_profile_step_at};
use crate::curve::CurveEvalState;
use crate::models::{ControlId, Profile};
use crate::provider::{ProviderError, ProviderRegistry};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// A manual duty wins over the control's curve for this long.
const MANUAL_HOLD: Duration = Duration::from_millis(1500);
/// Report the requested duty for this long: the readback lags behind a write.
const ECHO_HOLD: Duration = Duration::from_secs(2);
/// Pause between two attempts to hand a control back to the BIOS.
const RELEASE_RETRY: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq)]
pub struct ControlConfig {
    pub profile: Profile,
    /// Apply the profile's curves on every tick.
    pub curves_on: bool,
    /// The one write gate: false in a read-only session or before the user's consent.
    pub writes: bool,
}

/// A control this session has written to, i.e. taken from the BIOS.
#[derive(Debug)]
struct Held {
    by_curve: bool,
    /// Duty on the hardware, `None` after a failed write.
    duty: Option<u8>,
    at: Instant,
}

#[derive(Debug)]
enum Request {
    Duty(u8),
    Release { not_before: Instant },
}

pub struct Controller {
    reg: Arc<ProviderRegistry>,
    cfg: ControlConfig,
    states: HashMap<String, CurveEvalState>,
    held: HashMap<String, Held>,
    /// Newest user request per control; an older one is never replayed.
    requests: BTreeMap<String, Request>,
    errors: BTreeMap<String, String>,
    apply_once: bool,
}

impl Controller {
    pub fn new(reg: Arc<ProviderRegistry>, cfg: ControlConfig) -> Self {
        Self {
            reg,
            cfg,
            states: HashMap::new(),
            held: HashMap::new(),
            requests: BTreeMap::new(),
            errors: BTreeMap::new(),
            apply_once: false,
        }
    }

    /// Adopt a new configuration. A control we hold that just lost its curve (set to
    /// "None", profile switch, deleted curve) goes back to the BIOS, even if a slider
    /// moved it last.
    pub fn configure(&mut self, cfg: ControlConfig, now: Instant) {
        if cfg.profile.id != self.cfg.profile.id || cfg.writes != self.cfg.writes {
            self.states.clear();
        }
        let mut orphans: Vec<String> = self.held.keys().cloned().collect();
        orphans.retain(|id| self.has_curve(id));
        self.cfg = cfg;
        orphans.retain(|id| !self.has_curve(id));
        for id in orphans {
            self.release(id, now);
        }
    }

    /// Request a manual duty. Ignored while writes are gated.
    pub fn set_duty(&mut self, id: String, percent: u8) {
        if self.cfg.writes {
            self.requests.insert(id, Request::Duty(percent.min(100)));
        }
    }

    /// Request the hand-back of one control to the BIOS.
    pub fn release(&mut self, id: String, now: Instant) {
        self.requests
            .insert(id, Request::Release { not_before: now });
    }

    /// Apply the curves on the next tick even when `curves_on` is false.
    pub fn apply_once(&mut self) {
        self.apply_once = true;
    }

    /// Carry out the user's requests without waiting for the next sample.
    pub fn run_requests(&mut self, now: Instant) {
        for (id, request) in std::mem::take(&mut self.requests) {
            match request {
                Request::Duty(duty) if self.cfg.writes => self.write(&id, duty, false, now),
                Request::Duty(_) => {}
                // Never written: the BIOS still drives it.
                Request::Release { .. } if !self.held.contains_key(&id) => {}
                // A curve took the control over again in the meantime.
                Request::Release { .. } if self.cfg.curves_on && self.has_curve(&id) => {}
                Request::Release { not_before } if now < not_before => {
                    self.requests.insert(id, request);
                }
                Request::Release { .. } => self.hand_back(id, now),
            }
        }
    }

    /// One control step on a fresh set of temperatures (sensor id → °C).
    pub fn tick(&mut self, temps: &HashMap<String, f64>, now: Instant) -> ControlStepResult {
        self.run_requests(now);
        let once = std::mem::take(&mut self.apply_once);
        if !self.cfg.curves_on && !once {
            return ControlStepResult::default();
        }
        let step = evaluate_profile_step_at(&self.cfg.profile, temps, &mut self.states, now);
        if self.cfg.writes {
            for (id, &duty) in &step.duties {
                if let Some(held) = self.held.get_mut(id) {
                    if !held.by_curve && now < held.at + MANUAL_HOLD {
                        continue;
                    }
                    if held.duty == Some(duty) {
                        held.by_curve = true;
                        continue;
                    }
                }
                self.requests.remove(id);
                self.write(id, duty, true, now);
            }
        }
        step
    }

    /// Duty to show for a control, given its hardware readback.
    pub fn shown_duty(&self, id: &str, readback: Option<u8>, now: Instant) -> Option<u8> {
        self.held
            .get(id)
            .filter(|held| now < held.at + ECHO_HOLD)
            .and_then(|held| held.duty)
            .or(readback)
    }

    /// Duty the control's curve currently asks for.
    pub fn curve_duty(&self, id: &str) -> Option<u8> {
        self.states.get(id).and_then(|s| s.applied_duty)
    }

    /// Held at a manual duty, as opposed to a curve or the BIOS.
    pub fn is_manual(&self, id: &str) -> bool {
        self.held.get(id).is_some_and(|held| !held.by_curve)
    }

    /// Controls whose last write or hand-back failed.
    pub fn errors(&self) -> &BTreeMap<String, String> {
        &self.errors
    }

    fn has_curve(&self, id: &str) -> bool {
        let profile = &self.cfg.profile;
        profile
            .assignments
            .get(id)
            .is_some_and(|curve| profile.find_curve(curve).is_some())
    }

    fn write(&mut self, id: &str, duty: u8, by_curve: bool, now: Instant) {
        let result = self.reg.set_duty(&ControlId::new(id), duty);
        // Held even on error: the write may have got as far as the manual-mode bit.
        self.held.insert(
            id.to_string(),
            Held {
                by_curve,
                duty: result.is_ok().then_some(duty),
                at: now,
            },
        );
        match result {
            Ok(()) => self.errors.remove(id),
            Err(e) => self.errors.insert(id.to_string(), e.to_string()),
        };
    }

    fn hand_back(&mut self, id: String, now: Instant) {
        match self.reg.release(&ControlId::new(id.as_str())) {
            Ok(()) | Err(ProviderError::ControlNotFound(_)) => {
                self.held.remove(&id);
                self.states.remove(&id);
                self.errors.remove(&id);
            }
            Err(e) => {
                tracing::warn!(control = %id, error = %e, "hand-back to BIOS failed, will retry");
                self.errors.insert(id.clone(), e.to_string());
                let not_before = now + RELEASE_RETRY;
                self.requests.insert(id, Request::Release { not_before });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control_loop::{FAILSAFE_AFTER_MISSING_STEPS, FAILSAFE_DUTY};
    use crate::models::{FanCurve, SensorDescriptor};
    use crate::provider::{Provider, Sample};
    use std::sync::Mutex;

    const FAN: &str = "fan1";

    #[derive(Debug, Clone, PartialEq)]
    enum Call {
        Set(String, u8),
        Release(String),
        RestoreAll,
    }
    use Call::{Release, RestoreAll, Set};

    /// Records every hardware call; fails while `fail` is set.
    #[derive(Clone, Default)]
    struct FakeHardware {
        calls: Arc<Mutex<Vec<Call>>>,
        fail: Arc<Mutex<bool>>,
    }

    impl FakeHardware {
        fn record(&self, call: Call) -> Result<(), ProviderError> {
            self.calls.lock().unwrap().push(call);
            if *self.fail.lock().unwrap() {
                return Err(ProviderError::Io("bus busy".into()));
            }
            Ok(())
        }
        fn fail(&self, on: bool) {
            *self.fail.lock().unwrap() = on;
        }
        fn take(&self) -> Vec<Call> {
            std::mem::take(&mut self.calls.lock().unwrap())
        }
    }

    impl Provider for FakeHardware {
        fn name(&self) -> &str {
            "fake"
        }
        fn sensors(&self) -> Vec<SensorDescriptor> {
            Vec::new()
        }
        fn sample(&self) -> Sample {
            Sample::default()
        }
        fn set_duty(&self, id: &ControlId, percent: u8) -> Result<(), ProviderError> {
            self.record(Set(id.to_string(), percent))
        }
        fn release(&self, id: &ControlId) -> Result<(), ProviderError> {
            self.record(Release(id.to_string()))
        }
        fn restore_auto(&self) -> Result<(), ProviderError> {
            self.record(RestoreAll)
        }
    }

    /// Curve 30 °C → 20 %, 70 °C → 100 %, assigned to [`FAN`].
    fn config() -> ControlConfig {
        let mut profile = Profile::new("a", "a");
        profile
            .curves
            .push(FanCurve::linear("c", "c", 30.0, 70.0, 20, 100));
        profile.curves[0].hysteresis_c = 0.0;
        profile.assignments.insert(FAN.into(), "c".into());
        ControlConfig {
            profile,
            curves_on: true,
            writes: true,
        }
    }

    fn without_curve() -> ControlConfig {
        let mut cfg = config();
        cfg.profile.assignments.clear();
        cfg
    }

    fn setup(cfg: ControlConfig) -> (Controller, FakeHardware, Arc<ProviderRegistry>) {
        let hw = FakeHardware::default();
        let mut reg = ProviderRegistry::new();
        reg.register(hw.clone());
        let reg = Arc::new(reg);
        (Controller::new(Arc::clone(&reg), cfg), hw, reg)
    }

    fn cpu(t: f64) -> HashMap<String, f64> {
        HashMap::from([("pawnio.0.temp.CPU".to_string(), t)])
    }

    fn set(duty: u8) -> Call {
        Set(FAN.into(), duty)
    }

    fn released() -> Call {
        Release(FAN.into())
    }

    fn secs(s: u64) -> Duration {
        Duration::from_secs(s)
    }

    #[test]
    fn writes_only_when_the_curve_duty_changes() {
        let (mut c, hw, _) = setup(config());
        let t0 = Instant::now();
        c.tick(&cpu(50.0), t0);
        c.tick(&cpu(50.0), t0 + secs(1));
        assert_eq!(hw.take(), [set(60)]);
        c.tick(&cpu(70.0), t0 + secs(2));
        assert_eq!(hw.take(), [set(100)]);
    }

    #[test]
    fn failed_write_is_retried_and_reported() {
        let (mut c, hw, _) = setup(config());
        let t0 = Instant::now();
        hw.fail(true);
        c.tick(&cpu(50.0), t0);
        assert!(c.errors().contains_key(FAN));
        assert_eq!(c.shown_duty(FAN, Some(33), t0), Some(33));
        hw.fail(false);
        c.tick(&cpu(50.0), t0 + secs(1));
        assert_eq!(hw.take(), [set(60), set(60)]);
        assert!(c.errors().is_empty());
    }

    #[test]
    fn failsafe_after_missing_samples_then_recovers() {
        let (mut c, hw, _) = setup(config());
        let t0 = Instant::now();
        for _ in 1..FAILSAFE_AFTER_MISSING_STEPS {
            c.tick(&HashMap::new(), t0);
            assert_eq!(hw.take(), []);
        }
        c.tick(&HashMap::new(), t0);
        assert_eq!(hw.take(), [set(FAILSAFE_DUTY)]);
        c.tick(&cpu(30.0), t0 + secs(1));
        assert_eq!(hw.take(), [set(20)]);
    }

    #[test]
    fn closed_gate_means_no_write_at_all() {
        let mut cfg = config();
        cfg.writes = false;
        let (mut c, hw, _) = setup(cfg);
        let t0 = Instant::now();
        c.set_duty(FAN.into(), 80);
        c.apply_once();
        for _ in 0..=FAILSAFE_AFTER_MISSING_STEPS {
            c.tick(&HashMap::new(), t0);
        }
        c.release(FAN.into(), t0);
        c.tick(&cpu(50.0), t0);
        assert_eq!(hw.take(), []);

        // Consent given: the misses counted behind the gate are forgotten.
        c.configure(config(), t0);
        c.tick(&HashMap::new(), t0);
        assert_eq!(hw.take(), []);
        c.tick(&cpu(50.0), t0);
        assert_eq!(hw.take(), [set(60)]);
    }

    #[test]
    fn manual_duty_holds_then_the_curve_resumes() {
        let (mut c, hw, _) = setup(config());
        let t0 = Instant::now();
        c.tick(&cpu(50.0), t0);
        c.set_duty(FAN.into(), 80);
        c.set_duty(FAN.into(), 90);
        c.run_requests(t0);
        // Only the newest request reaches the hardware.
        assert_eq!(hw.take(), [set(60), set(90)]);
        assert!(c.is_manual(FAN));
        c.tick(&cpu(50.0), t0 + secs(1));
        assert_eq!(hw.take(), []);
        c.tick(&cpu(50.0), t0 + secs(2));
        assert_eq!(hw.take(), [set(60)]);
        assert!(!c.is_manual(FAN));
    }

    #[test]
    fn apply_once_runs_a_single_step_with_curves_off() {
        let mut cfg = config();
        cfg.curves_on = false;
        let (mut c, hw, _) = setup(cfg);
        let t0 = Instant::now();
        c.tick(&cpu(50.0), t0);
        assert_eq!(hw.take(), []);
        c.apply_once();
        c.tick(&cpu(50.0), t0);
        c.tick(&cpu(70.0), t0);
        assert_eq!(hw.take(), [set(60)]);
    }

    #[test]
    fn losing_the_curve_hands_the_fan_back_once() {
        let (mut c, hw, _) = setup(config());
        let t0 = Instant::now();
        c.tick(&cpu(50.0), t0);
        hw.take();
        c.configure(without_curve(), t0);
        c.tick(&cpu(50.0), t0);
        c.tick(&cpu(70.0), t0 + secs(1));
        assert_eq!(hw.take(), [released()]);
        assert_eq!(c.shown_duty(FAN, Some(35), t0), Some(35));

        // Same curve, same duty as before: must be written again.
        c.configure(config(), t0);
        c.tick(&cpu(50.0), t0 + secs(2));
        assert_eq!(hw.take(), [set(60)]);
    }

    #[test]
    fn slider_touched_fan_is_handed_back_when_it_loses_its_curve() {
        let (mut c, hw, _) = setup(config());
        let t0 = Instant::now();
        c.tick(&cpu(50.0), t0);
        c.set_duty(FAN.into(), 90);
        c.run_requests(t0);
        hw.take();
        c.configure(without_curve(), t0);
        c.run_requests(t0);
        assert_eq!(hw.take(), [released()]);
    }

    #[test]
    fn apply_once_does_not_outlive_its_tick() {
        let (mut c, hw, _) = setup(config());
        let t0 = Instant::now();
        c.apply_once();
        c.tick(&cpu(50.0), t0);
        hw.take();
        let mut cfg = config();
        cfg.curves_on = false;
        c.configure(cfg, t0);
        c.tick(&cpu(70.0), t0 + secs(1));
        assert_eq!(hw.take(), []);
    }

    #[test]
    fn assignment_to_a_missing_curve_hands_back_too() {
        let (mut c, hw, _) = setup(config());
        let t0 = Instant::now();
        c.tick(&cpu(50.0), t0);
        hw.take();
        let mut cfg = config();
        cfg.profile.curves.clear();
        c.configure(cfg, t0);
        c.tick(&cpu(50.0), t0);
        assert_eq!(hw.take(), [released()]);
    }

    #[test]
    fn untouched_fan_is_never_released() {
        let (mut c, hw, _) = setup(without_curve());
        let t0 = Instant::now();
        c.release(FAN.into(), t0);
        c.tick(&cpu(50.0), t0);
        assert_eq!(hw.take(), []);
    }

    #[test]
    fn manual_fan_without_curve_stays_until_released() {
        let (mut c, hw, _) = setup(without_curve());
        let t0 = Instant::now();
        c.set_duty(FAN.into(), 40);
        c.tick(&cpu(50.0), t0);
        c.configure(without_curve(), t0);
        c.tick(&cpu(50.0), t0 + secs(10));
        assert_eq!(hw.take(), [set(40)]);
        c.release(FAN.into(), t0 + secs(11));
        c.run_requests(t0 + secs(11));
        assert_eq!(hw.take(), [released()]);
        assert!(!c.is_manual(FAN));
    }

    #[test]
    fn failed_release_is_retried_with_a_pause() {
        let (mut c, hw, _) = setup(config());
        let t0 = Instant::now();
        c.tick(&cpu(50.0), t0);
        hw.take();
        hw.fail(true);
        c.configure(without_curve(), t0);
        c.tick(&cpu(50.0), t0);
        // Further profile edits do not cut the pause short.
        c.configure(without_curve(), t0 + secs(1));
        c.tick(&cpu(50.0), t0 + secs(1));
        assert_eq!(hw.take(), [released()]);
        assert!(c.errors().contains_key(FAN));
        hw.fail(false);
        c.tick(&cpu(50.0), t0 + RELEASE_RETRY);
        assert_eq!(hw.take(), [released()]);
        assert!(c.errors().is_empty());
    }

    #[test]
    fn nothing_is_written_after_restore_all() {
        let (mut c, hw, reg) = setup(config());
        let t0 = Instant::now();
        c.tick(&cpu(50.0), t0);
        hw.take();
        reg.restore_all();
        reg.restore_all();
        c.tick(&cpu(70.0), t0 + secs(1));
        c.configure(without_curve(), t0);
        c.tick(&cpu(70.0), t0 + secs(2));
        assert_eq!(hw.take(), [RestoreAll]);
    }
}
