# Architecture

## High-level design

```
┌─────────────────────────────────────────────────────┐
│                    fancontrol-rs                    │
│              (CLI + ui subcommand binary)           │
└───────────────────────┬─────────────────────────────┘
                        │
        ┌───────────────┼───────────────┐
        │               │               │
        ▼               ▼               ▼
┌───────────────┐ ┌──────────────┐ ┌────────────────┐
│ fancontrol-ui │ │fancontrol-   │ │ fancontrol-    │
│  (egui 0.35)  │ │   core       │ │   plugins      │
└───────────────┘ └──────┬───────┘ └───────┬────────┘
                         │                 │
                         ▼                 ▼
                ┌─────────────────┐  ┌─────────────┐
                │fancontrol-pawnio│  │ Host / mock │
                │  (PawnIO HWM)   │  │  providers  │
                └─────────────────┘  └─────────────┘
```

## Crates (workspace - current)

| Crate | Responsibility |
|-------|----------------|
| `fancontrol-core` | Domain models (Sensor, Control, Curve, Profile), curve eval, channel map, config paths, `MetricSample`, `Provider` trait + `ProviderRegistry` |
| `fancontrol-plugins` | Mock and host sensor providers |
| `fancontrol-pawnio` | PawnIOLib FFI, LpcIO modules, Super I/O detect, NCT668x EC HWM |
| `fancontrol-metrics` | Metric sinks: SQLite store, CSV export, OTEL (v0.4) |
| `fancontrol-ui` | Desktop UI (egui + eframe **0.36**): live view, sliders, curves, graph, options |
| `fancontrol-rs` | Binary: CLI harness + `ui` subcommand |

Workspace version: **0.7.7** (see root `Cargo.toml`).

## Key design decisions

### 1. Backend: PawnIO (not custom driver)

- Refuse to ship WinRing0-style vulnerable drivers.
- PawnIO is a system prerequisite (install from https://pawnio.eu/) - **not** embedded in the exe.
- Super I/O / EC access via vendored LpcIO module blobs + Rust control plane.

### 2. Plugin / provider system

- The `Provider` trait (hardware port) lives in `fancontrol-core`; backends depend on core only, and the binary is the single place that assembles them.
- **v1 shipping model**: official providers **compiled in** (mock, host, pawnio). Dynamic `.dll` plugins later.
- Host sensors avoid PowerShell: GPU multi-metric via fixed-path `nvidia-smi`; storage via `DeviceIoControl` temperature property.

### 3. UI choice (locked for v1)

- **egui + eframe 0.35** (see `specs/04-ui.md`).
- Hardware PWM writes **on by default** (product UI/CLI); UI reflects read-only vs write-enabled. Use `--read-only` to disable.
- Localization: 8 languages via `rust-i18n` (`crates/fancontrol-ui/locales/`), OS-locale default, live switch.
- Custom wgpu rendering: the shader graph styles (`crates/fancontrol-ui/src/shaders/mod.rs`) use `egui_wgpu::CallbackTrait` to run their own render pipeline inside an egui panel, rather than egui's own 2D vector painter used everywhere else. `ShaderGallery` lives in `callback_resources` (created once via `cc.wgpu_render_state`); each style's pipeline is compiled on first use in `prepare`. Reuse this pattern for any future GPU-accelerated widget.
- Renderer: wgpu on DirectX 12 only (`run_native` sets `Backends::DX12` and `MemoryHints::MemoryUsage`): egui-wgpu's default would also initialise Vulkan and GL and keep their driver state resident. `prefer_dx12_adapter` picks a hardware DX12 adapter, else WARP. `WGPU_BACKEND` (e.g. `vulkan`) overrides both the backend list and the selector.

### 4. Concurrency

- One hardware thread (`fancontrol-ui` `poll.rs`) reads every sensor, runs the core `Controller` (curves, manual duties, hand-back to the BIOS) and writes PWM. Fan control therefore does not depend on the window or its repaints; the UI sends commands and shows the published snapshot.
- If that thread stops publishing for 5 s (driver call that never returns, panic), the top bar and the tray icon say so. A blocked driver call keeps the bus lock, so no software failsafe is possible in that state.
- The CLI `run` command drives the same `Controller` from a plain loop.
- Process-level ISA / SIO locking in pawnio path (see AGENTS / code).

### 5. Data flow

```
Hardware (PawnIO) + Host (nvidia-smi / storage IOCTL) + Mock
        ↓
   Sensor / Control values
        ↓
   Core (curve evaluation, profiles) + MetricSample batch
        ↓
   Controller (hardware thread) → snapshot → UI (display) / CLI
   Metric sinks: SQLite / OTEL (opt-in, background)
        ↓
   Controller → ProviderRegistry::set_duty / release  (only if writes are allowed)
```

Metrics details: `specs/07-metrics-telemetry.md`.

## Configuration (Windows)

Under the `directories` crate project dir for `fancontrol-rs` (typically under `%APPDATA%`):

| File | Purpose |
|------|---------|
| `channel-map.json` | Display names for sensors/controls |
| `ui-settings.json` | Graph window/sample rate, hide 0 RPM, curve auto-apply, etc. |
| `profiles/*.json` | Fan profiles |

## Distribution

- GitHub Actions CI (fmt, clippy, test, release build) + CodeQL + cargo-audit + Dependabot.
- Tag `v*.*.*` → Release workflow (environment **`release`**: owner approval) publishes `fancontrol-rs.exe` + `.sha256`.
- Unsigned binaries today; signing roadmap in `docs/SIGNING_AND_DISTRIBUTION.md`.
