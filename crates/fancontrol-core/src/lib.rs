//! Domain models and business logic for fancontrol-rs.
//!
//! Pure logic only: sensors/controls descriptors, fan curves, profiles,
//! and config paths. No hardware access lives here.

pub mod channel_map;
pub mod config;
pub mod control_loop;
pub mod controller;
pub mod curve;
pub mod error;
pub mod models;
pub mod profile;
pub mod provider;
pub mod temp_source;

pub use channel_map::ChannelMap;
pub use config::{config_dir, ensure_config_dirs, profiles_dir, write_atomic};
pub use control_loop::{
    ControlStepResult, FAILSAFE_AFTER_MISSING_STEPS, FAILSAFE_DUTY, evaluate_profile_step,
    evaluate_profile_step_at,
};
pub use controller::{ControlConfig, Controller};
pub use curve::{CurveEvalState, apply_response_time, evaluate_curve};
pub use error::{CoreError, Result};
pub use models::{
    ControlDescriptor, ControlId, CurveId, CurvePoint, FanCurve, MetricSample, Profile, ProfileId,
    SensorDescriptor, SensorId, SensorKind,
};
pub use profile::{list_profiles, load_profile, save_profile};
pub use provider::{Provider, ProviderError, ProviderRegistry, Sample};
pub use temp_source::{
    cpu_temp_seed_priority, is_cpu_temp_candidate, pick_cpu_temp_id, resolve_curve_temp_sensor,
    temp_sensor_short_name,
};
