# Plugin System Specification

## Goals

- Allow third parties (and us) to add sensors and controls without forking core logic
- Keep the core small and stable

## Core trait (implemented)

Located in `fancontrol-core` (`provider.rs`):

```rust
pub trait Provider: Send + Sync {
    fn name(&self) -> &str;
    fn sensors(&self) -> Vec<SensorDescriptor>;
    fn sample(&self) -> Sample; // every reading at once; absent channels are left out
    // Fan outputs, optional:
    fn controls(&self) -> Vec<ControlDescriptor>;
    fn set_duty(&self, id: &ControlId, percent: u8) -> Result<(), ProviderError>;
    fn release(&self, id: &ControlId) -> Result<(), ProviderError>; // one fan back to the BIOS
    fn restore_auto(&self) -> Result<(), ProviderError>;
}
```

`ProviderRegistry` aggregates multiple providers for CLI and UI.

## Loading strategy

| Phase | Strategy |
|-------|----------|
| **v0.1.x (now)** | Official providers **compiled into** the binary |
| **Later** | Optional dynamic libraries + manifest under a `plugins/` directory |

### Built-in providers today

| Provider | Crate / module | Role |
|----------|----------------|------|
| Mock | `fancontrol-plugins::MockProvider` | Dev / `--no-hw` |
| Host | `fancontrol-plugins::HostSensorProvider` | GPU multi-metric + storage temps (read-only) |
| PawnIO | `fancontrol-pawnio::PawnioProvider` | Super I/O / NCT668x HWM |

## Official plugins (future)

- HWInfo shared memory
- AMD GPU helpers
- OEM-specific APIs (Dell, HP, Lenovo, ASUS, …) when justified

## Compatibility note

The original FanControl has a .NET plugin API. We do **not** aim for binary compatibility with those plugins. We design a clean Rust-first API.

## Safety

- Dynamic plugins must not weaken the `--read-only` write gate or introduce WinRing0.
- Contribution of a new chip/provider requires machine validation notes (see CONTRIBUTING + SUPPORTED_HARDWARE).
