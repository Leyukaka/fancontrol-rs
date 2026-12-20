//! Built-in host (GPU / storage / CPU load) and mock providers.

pub mod cpu_activity;
pub mod host;
pub mod mock;
#[cfg(windows)]
pub mod storage_win;

pub use cpu_activity::{ActivitySnapshot, ProcessRow};
pub use host::HostSensorProvider;
pub use mock::MockProvider;
