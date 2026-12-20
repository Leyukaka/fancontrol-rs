//! fancontrol-rs - modern fan control for Windows.
//!
//! CLI harness: mock and/or real PawnIO Super I/O sensors.
//! Full GUI arrives in Phase 2.

// GUI subsystem: Windows never auto-allocates a console for this binary (no flash on
// double-click/Explorer launch). CLI output is restored by re-attaching to a parent
// console at startup when one exists - see `attach_parent_console_for_cli`.
#![windows_subsystem = "windows"]

use clap::{Parser, Subcommand};
use fancontrol_core::{
    ChannelMap, ControlId, CurveEvalState, FanCurve, Profile, ProviderRegistry, SensorKind,
    evaluate_curve, evaluate_profile_step, load_profile, save_profile,
};
use fancontrol_pawnio::PawnioProvider;
use fancontrol_plugins::{HostSensorProvider, MockProvider};
use fancontrol_ui::BackendStatus;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Parser, Debug)]
#[command(
    name = "fancontrol-rs",
    about = "Modern fan control for Windows (Rust + PawnIO)",
    version
)]
struct Cli {
    /// Include mock sensors/controls (**opt-in**; product default is hardware/host only)
    #[arg(long, global = true)]
    mock: bool,

    /// Hardware/host only (no mock). Default product mode; kept for scripts. Same as omitting `--mock`.
    #[arg(long, global = true)]
    hw_only: bool,

    /// Skip probing PawnIO Super I/O
    #[arg(long, global = true)]
    no_hw: bool,

    /// Allow real hardware PWM writes (accepted for scripts; writes are **on by default**).
    #[arg(long, global = true)]
    allow_hw_write: bool,

    /// Disable hardware PWM writes (read-only sensors / CLI / UI).
    #[arg(long, global = true)]
    read_only: bool,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// List discovered sensors
    ListSensors,
    /// List controllable fans
    ListControls,
    /// Read a sensor value by id
    Read {
        /// Sensor id (e.g. mock.cpu_temp or pawnio.0.temp.CPUTIN)
        id: String,
    },
    /// Set fan duty cycle (0-100).
    /// Hardware (`pawnio.*`) writes are on by default; use `--read-only` to block. Mock always allowed.
    SetDuty {
        /// Control id
        id: String,
        /// Duty percent 0..=100
        percent: u8,
    },
    /// Show PawnIO backend + Super I/O detection
    BackendStatus,
    /// Probe Super I/O chips only
    Detect,
    /// Diagnose SSD/HDD temperature sources (DeviceIoControl paths, no PowerShell).
    /// Prefer an elevated terminal so `\\.\PhysicalDriveN` opens.
    SampleStorage {
        /// Samples spaced by interval-ms (to check if temps change)
        #[arg(long, default_value_t = 3)]
        times: u32,
        #[arg(long, default_value_t = 5000)]
        interval_ms: u64,
    },
    /// Read-only snapshot: temps + fan RPMs + current duties (no writes)
    Sample {
        /// How many times to sample
        #[arg(long, default_value_t = 1)]
        times: u32,
        /// Delay between samples in ms
        #[arg(long, default_value_t = 1000)]
        interval_ms: u64,
        /// Show empty / n/a channels too
        #[arg(long)]
        all: bool,
    },
    /// Live read-only monitor (Ctrl+C to stop)
    Watch {
        /// Interval between samples in ms
        #[arg(long, default_value_t = 1000)]
        interval_ms: u64,
        /// Show empty channels
        #[arg(long)]
        all: bool,
    },
    /// Demo curve on mock (does not touch hardware fans)
    Demo {
        #[arg(long, default_value_t = 10)]
        seconds: u64,
        #[arg(long, default_value_t = 40.0)]
        temp: f64,
    },
    /// Apply a saved profile in a loop.
    /// Default is **dry-run** (compute duties only). Real set_duty needs `--apply`
    /// (and must not use `--read-only`).
    Run {
        /// Profile id (default: default)
        #[arg(long, default_value = "default")]
        profile: String,
        /// Seconds to run (finite)
        #[arg(long, default_value_t = 30)]
        seconds: u64,
        /// Interval between steps in ms
        #[arg(long, default_value_t = 1000)]
        interval_ms: u64,
        /// Actually call set_duty (writes are on by default; do not pass --read-only)
        #[arg(long)]
        apply: bool,
    },
    /// Safe single-control write probe: set duty briefly, sample, **restore**.
    /// Prefer a case fan. Use without `--read-only` (writes are on by default).
    TestDuty {
        /// Control id (e.g. pawnio.0.ctrl0)
        #[arg(long)]
        control: String,
        /// Temporary duty percent to apply
        #[arg(long)]
        percent: u8,
        /// How long to hold the test duty before restore (ms)
        #[arg(long, default_value_t = 3000)]
        hold_ms: u64,
    },
    /// Save a profile (mock by default, or hardware bindings with --hw)
    InitProfile {
        /// Bind to first live NCT668x CPU temp + ctrl0/ctrl1 style ids
        #[arg(long)]
        hw: bool,
        /// Profile id
        #[arg(long, default_value = "default")]
        id: String,
    },
    /// List saved profile ids
    ListProfiles,
    /// Write / update channel-map.json display names (owner NCT668x seed)
    MapInit {
        /// Overwrite existing map with seed
        #[arg(long)]
        force: bool,
    },
    /// List USB HID devices, flag known lighting controllers, dump their feature reports.
    /// Read-only (no writes). See specs/08-lighting.md.
    RgbProbe,
    /// Experimental: solid color on MSI Mystic Light ARGB headers (USB 0DB0:0076).
    /// Sends only the direct color report; blocked by `--read-only`.
    RgbSet {
        /// Color as RRGGBB hex (000000 = off)
        color: String,
        /// JARGB header index (0 = JARGB1); omit for all headers
        #[arg(long)]
        header: Option<u8>,
        /// LEDs to fill per header
        #[arg(long, default_value_t = 60)]
        leds: usize,
    },
    /// Launch desktop UI (egui). Default when no subcommand. Flags: --mock, --hw-only, --read-only, --no-hw
    Ui,
}

/// Registry the console Ctrl+C / close handler hands back to firmware.
static CTRL_HANDLER_REGISTRY: OnceLock<Arc<ProviderRegistry>> = OnceLock::new();

/// Hands every written control back to BIOS SmartFan when dropped (normal end,
/// `?` early return, panic unwind) and on Ctrl+C / console close, so a CLI write
/// session never leaves a fan pinned at a manual duty.
struct FirmwareRestoreGuard(Arc<ProviderRegistry>);

impl FirmwareRestoreGuard {
    fn install(reg: &Arc<ProviderRegistry>) -> Self {
        #[cfg(windows)]
        if CTRL_HANDLER_REGISTRY.set(Arc::clone(reg)).is_ok() {
            use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
            use windows_sys::core::BOOL;

            unsafe extern "system" fn on_console_ctrl(_ctrl_type: u32) -> BOOL {
                if let Some(reg) = CTRL_HANDLER_REGISTRY.get() {
                    reg.restore_all();
                }
                // FALSE: fall through to the default handler (process exit).
                0
            }
            // SAFETY: registers a plain `extern "system"` fn with no captured state.
            if unsafe { SetConsoleCtrlHandler(Some(on_console_ctrl), 1) } == 0 {
                tracing::warn!(
                    "could not install Ctrl+C handler; fans restore only on normal exit"
                );
            }
        }
        Self(Arc::clone(reg))
    }
}

impl Drop for FirmwareRestoreGuard {
    fn drop(&mut self) {
        self.0.restore_all();
    }
}

/// Assemble the providers. `host_enabled` gates the GPU / SSD sensors live.
fn build_registry(
    include_mock: bool,
    include_hw: bool,
    allow_hw_write: bool,
    host_enabled: Arc<AtomicBool>,
) -> (ProviderRegistry, BackendStatus) {
    let mut reg = ProviderRegistry::new();
    let mut status = BackendStatus::Disabled;
    if include_mock {
        reg.register(MockProvider::new());
    }
    if include_hw {
        let p = PawnioProvider::probe(allow_hw_write);
        let report = p.detection_report();
        tracing::info!(
            devices = p.device_count(),
            write_enabled = p.write_enabled(),
            "PawnIO provider probed\n{report}"
        );
        if p.device_count() == 0 {
            tracing::warn!("no supported Super I/O HWM opened");
        }
        status = if fancontrol_pawnio::is_available() {
            let detail = report
                .lines()
                .find(|l| l.starts_with("slot") || l.contains("Super I/O"));
            BackendStatus::Ok(detail.unwrap_or("executor open").to_string())
        } else if fancontrol_pawnio::is_installed() {
            BackendStatus::NeedsAdmin
        } else {
            BackendStatus::NotInstalled
        };
        reg.register(p);
    }
    reg.register(HostSensorProvider::with_enabled(host_enabled));
    (reg, status)
}

fn main() -> anyhow::Result<()> {
    attach_parent_console_for_cli();
    init_logging();

    let cli = Cli::parse();
    // Default product launch: hardware/host ON, mock OFF, PWM writes ON, subcommand UI.
    // --mock for dev sensors; --read-only / --no-hw for diagnostics.
    let include_mock = cli.mock && !cli.hw_only;
    let include_hw = !cli.no_hw;
    // Writes **enabled by default**. Only `--read-only` disables PWM.
    // `--allow-hw-write` remains valid for old scripts (no-op when already default-on).
    let allow_hw_write = !cli.read_only;
    let _ = cli.allow_hw_write;

    if allow_hw_write {
        tracing::warn!("hardware PWM writes enabled (default; use --read-only to disable)");
    }
    if include_mock {
        tracing::info!("mock provider enabled (--mock)");
    }

    // Every CLI command wants the host sensors.
    let cli_registry = |allow_write: bool| {
        let host_enabled = Arc::new(AtomicBool::new(true));
        build_registry(include_mock, include_hw, allow_write, host_enabled).0
    };

    // Double-click / bare `fancontrol-rs.exe` → desktop UI
    match cli.command.unwrap_or(Commands::Ui) {
        Commands::ListSensors => {
            let reg = cli_registry(allow_hw_write);
            let map = ChannelMap::load_or_seed().unwrap_or_default();
            println!("Sensors:");
            let sensors = reg.sensors();
            let sample = reg.sample();
            for s in &sensors {
                let value = sample.sensors.get(s.id.as_str());
                let unit = s.unit.as_deref().unwrap_or("");
                let val_str = value
                    .map(|v| format!("{v:.1}{unit}"))
                    .unwrap_or_else(|| "n/a".into());
                let label = map.sensor_name(s.id.as_str(), &s.name);
                println!(
                    "  [{kind:?}] {id} - {label} = {val}  (provider: {prov})",
                    kind = s.kind,
                    id = s.id,
                    val = val_str,
                    prov = s.provider,
                );
            }
            if sensors.is_empty() {
                println!("  (none - try without --hw-only, or check backend-status)");
            }
        }
        Commands::ListControls => {
            let reg = cli_registry(allow_hw_write);
            let map = ChannelMap::load_or_seed().unwrap_or_default();
            println!("Controls (duty is read-only current PWM %):");
            let duties = reg.sample().duties;
            for c in reg.controls() {
                let duty_str = duties
                    .get(c.id.as_str())
                    .map(|d| format!("{d}%"))
                    .unwrap_or_else(|| "n/a".into());
                let label = map.control_name(c.id.as_str(), &c.name);
                println!(
                    "  {id} - {label}  duty={duty}  writable={writable}  (provider: {prov})",
                    id = c.id,
                    duty = duty_str,
                    writable = c.writable,
                    prov = c.provider,
                );
            }
        }
        Commands::Read { id } => {
            let reg = cli_registry(false);
            let sample = reg.sample();
            for e in &sample.errors {
                eprintln!("warn: {e}");
            }
            let v = sample
                .sensors
                .get(&id)
                .ok_or_else(|| anyhow::anyhow!("no reading for sensor {id}"))?;
            println!("{id} = {v}");
        }
        Commands::SetDuty { id, percent } => {
            if id.starts_with("pawnio.") && !allow_hw_write {
                anyhow::bail!(
                    "refusing hardware write on {id}: --read-only is set.\n\
                     Drop --read-only to allow PWM, e.g.: fancontrol-rs set-duty {id} {percent}"
                );
            }
            if id.starts_with("pawnio.") {
                eprintln!(
                    "WARNING: writing real hardware duty on {id} → {percent}%. Ctrl+C now to abort…"
                );
                thread::sleep(Duration::from_millis(1500));
            }
            let reg = cli_registry(allow_hw_write);
            let cid = ControlId::new(id);
            reg.set_duty(&cid, percent)?;
            match reg.sample().duties.get(cid.as_str()) {
                Some(now) => println!("Set {cid} → {now}%"),
                None => println!("Set {cid} → {percent}% (no duty readback)"),
            }
        }
        Commands::BackendStatus => {
            println!("{}", fancontrol_pawnio::status_message());
            println!("available={}", fancontrol_pawnio::is_available());
            let p = PawnioProvider::probe(false);
            println!("\nProvider probe:\n{}", p.detection_report());
            println!("opened_devices={}", p.device_count());
            println!("hw_write_enabled={}", p.write_enabled());
        }
        Commands::SampleStorage { times, interval_ms } => {
            #[cfg(windows)]
            {
                use fancontrol_plugins::storage_win::diagnose_storage_temps;
                let n = times.max(1);
                for i in 0..n {
                    println!("=== sample-storage {}/{} ===", i + 1, n);
                    let rows = diagnose_storage_temps();
                    if rows.is_empty() {
                        println!("(no PhysicalDrive opened - run as Administrator, or no disks)");
                    }
                    for d in &rows {
                        println!(
                            "  drive{}  {}  chosen={:?} ({})  nvme={:?}  device_prop={:?}  adapter_prop={:?}",
                            d.index,
                            d.name,
                            d.chosen_c,
                            d.chosen_source.as_deref().unwrap_or("-"),
                            d.nvme_c,
                            d.device_prop_c,
                            d.adapter_prop_c,
                        );
                    }
                    if i + 1 < n {
                        thread::sleep(Duration::from_millis(interval_ms.max(500)));
                    }
                }
            }
            #[cfg(not(windows))]
            {
                anyhow::bail!("sample-storage is Windows-only");
            }
        }
        Commands::Detect => match fancontrol_pawnio::detect_chips() {
            Ok(chips) if chips.is_empty() => println!("No Super I/O chips detected."),
            Ok(chips) => {
                for c in chips {
                    println!(
                        "slot{} port=0x{:02X} chip={} hwm={}",
                        c.slot,
                        c.register_port,
                        c.chip.name(),
                        c.hwm_report()
                    );
                }
            }
            Err(e) => anyhow::bail!("detect failed: {e}"),
        },
        Commands::Sample {
            times,
            interval_ms,
            all,
        } => {
            let reg = cli_registry(false);
            let map = ChannelMap::load_or_seed().unwrap_or_default();
            let times = times.max(1);
            for n in 0..times {
                if times > 1 {
                    println!("--- sample {}/{} ---", n + 1, times);
                }
                print_sample(&reg, &map, all);
                if n + 1 < times {
                    thread::sleep(Duration::from_millis(interval_ms));
                }
            }
        }
        Commands::Watch { interval_ms, all } => {
            let reg = cli_registry(false);
            let map = ChannelMap::load_or_seed().unwrap_or_default();
            println!("Watching (read-only). Ctrl+C to stop.\n");
            loop {
                let ts = chrono_like_now();
                println!("======== {ts} ========");
                print_sample(&reg, &map, all);
                println!();
                thread::sleep(Duration::from_millis(interval_ms.max(200)));
            }
        }
        Commands::Demo { seconds, temp } => {
            run_demo(seconds, temp)?;
        }
        Commands::TestDuty {
            control,
            percent,
            hold_ms,
        } => {
            run_test_duty(&control, percent, hold_ms, allow_hw_write, cli_registry)?;
        }
        Commands::Run {
            profile,
            seconds,
            interval_ms,
            apply,
        } => {
            let do_apply = apply;
            if do_apply && include_hw && !allow_hw_write {
                anyhow::bail!(
                    "refusing profile apply with hardware: drop --read-only and pass --apply. \
                     Default is dry-run / read-only."
                );
            }
            if do_apply && include_hw {
                eprintln!("WARNING: profile apply will write hardware duties. 1.5s to abort…");
                thread::sleep(Duration::from_millis(1500));
            }
            let reg = Arc::new(cli_registry(allow_hw_write && do_apply));
            let _restore = do_apply.then(|| FirmwareRestoreGuard::install(&reg));
            let profile = load_profile(&profile)?;
            let mut states: HashMap<String, CurveEvalState> = HashMap::new();
            // Run for `seconds` of wall time, whatever the interval (it used to run
            // `seconds` iterations, i.e. seconds * interval_ms plus read time).
            let deadline = Instant::now() + Duration::from_secs(seconds.max(1));
            let mode = if do_apply { "APPLY" } else { "DRY-RUN" };
            println!(
                "Running profile '{}' for {seconds}s (interval={interval_ms}ms mode={mode})",
                profile.name
            );
            let mut i: u64 = 0;
            while Instant::now() < deadline {
                let mut temps = reg.sample().sensors;
                let temp_ids: HashSet<String> = reg
                    .sensors()
                    .into_iter()
                    .filter(|s| s.kind == SensorKind::Temperature)
                    .map(|s| s.id.as_str().to_string())
                    .collect();
                temps.retain(|id, _| temp_ids.contains(id));
                let step = evaluate_profile_step(&profile, &temps, &mut states);
                for err in &step.errors {
                    eprintln!("  warn: {err}");
                }
                for (ctrl, duty) in &step.duties {
                    if !do_apply {
                        println!("  t={i:03} {ctrl} → {duty}% (dry-run)");
                    } else {
                        match reg.set_duty(&ControlId::new(ctrl.clone()), *duty) {
                            Ok(()) => println!("  t={i:03} {ctrl} → {duty}%"),
                            Err(e) => eprintln!("  t={i:03} {ctrl} set failed: {e}"),
                        }
                    }
                }
                if step.duties.is_empty() {
                    println!("  t={i:03} no assignments applied (temps={temps:?})");
                }
                i += 1;
                let left = deadline.saturating_duration_since(Instant::now());
                thread::sleep(Duration::from_millis(interval_ms).min(left));
            }
        }
        Commands::InitProfile { hw, id } => {
            let mut profile = Profile::new(&id, if hw { "Hardware default" } else { "Default" });
            profile.curves.push(FanCurve::linear(
                "quiet",
                "Quiet linear",
                30.0,
                75.0,
                25,
                100,
            ));
            if hw {
                // Matches owner NCT668x layout from validated sample.
                profile
                    .assignments
                    .insert("pawnio.0.ctrl0".into(), "quiet".into());
                profile
                    .sensor_bindings
                    .insert("pawnio.0.ctrl0".into(), "pawnio.0.temp.CPU".into());
                // Optional second channel if present
                profile
                    .assignments
                    .insert("pawnio.0.ctrl1".into(), "quiet".into());
                profile
                    .sensor_bindings
                    .insert("pawnio.0.ctrl1".into(), "pawnio.0.temp.CPU".into());
            } else {
                profile
                    .assignments
                    .insert("mock.cpu_fan".into(), "quiet".into());
                profile
                    .sensor_bindings
                    .insert("mock.cpu_fan".into(), "mock.cpu_temp".into());
            }
            let path = save_profile(&profile)?;
            println!("Wrote profile to {}", path.display());
            if hw {
                println!("Tip: dry-run with: cargo run -- --hw-only run --profile {id}");
            }
        }
        Commands::ListProfiles => match fancontrol_core::list_profiles() {
            Ok(ids) if ids.is_empty() => println!("No profiles saved yet. Try: init-profile"),
            Ok(ids) => {
                println!("Profiles:");
                for id in ids {
                    match load_profile(&id) {
                        Ok(p) => println!("  {} - {} ({} curves)", p.id, p.name, p.curves.len()),
                        Err(e) => println!("  {id} (error: {e})"),
                    }
                }
            }
            Err(e) => println!("Could not list profiles: {e}"),
        },
        Commands::MapInit { force } => {
            let path = if force {
                ChannelMap::write_seed()?
            } else {
                let (p, created) = ChannelMap::init_seed_if_missing()?;
                if !created {
                    println!(
                        "Map already exists at {} (use --force to overwrite)",
                        p.display()
                    );
                    return Ok(());
                }
                p
            };
            println!("Wrote channel map to {}", path.display());
            println!("Edit labels there; sample/ui will pick them up.");
        }
        Commands::RgbProbe => {
            #[cfg(windows)]
            run_rgb_probe();
            #[cfg(not(windows))]
            anyhow::bail!("rgb-probe is Windows-only");
        }
        Commands::RgbSet {
            color,
            header,
            leds,
        } => {
            if !allow_hw_write {
                anyhow::bail!("refusing RGB write: --read-only is set");
            }
            #[cfg(windows)]
            run_rgb_set(&color, header, leds)?;
            #[cfg(not(windows))]
            {
                let _ = (color, header, leds);
                anyhow::bail!("rgb-set is Windows-only");
            }
        }
        Commands::Ui => {
            // Off until the UI has loaded the user's Options toggle.
            let host_enabled = Arc::new(AtomicBool::new(false));
            let (registry, backend) = build_registry(
                include_mock,
                include_hw,
                allow_hw_write,
                Arc::clone(&host_enabled),
            );
            let opts = fancontrol_ui::UiOptions {
                registry,
                backend,
                host_enabled,
                allow_hw_write,
            };
            // Ensure seed map exists for labels
            let _ = ChannelMap::init_seed_if_missing();
            fancontrol_ui::run(opts).map_err(|e| anyhow::anyhow!(e))?;
        }
    }

    Ok(())
}

/// Log to the console and to `fancontrol-rs.log` in the config dir (truncated at
/// each launch). The UI is a GUI-subsystem exe, so console redirection is not a
/// reliable way to get its log: PowerShell `*>` even returns at once and leaves an
/// unread pipe, which blocked logging and froze the window on exit.
fn init_logging() {
    use tracing_subscriber::{EnvFilter, fmt, prelude::*};

    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let file = fancontrol_core::config_dir().ok().and_then(|dir| {
        std::fs::create_dir_all(&dir).ok()?;
        std::fs::File::create(dir.join("fancontrol-rs.log")).ok()
    });
    let file_layer = file.map(|f| {
        let writer = std::sync::Mutex::new(f);
        fmt::layer().with_ansi(false).with_writer(writer)
    });
    tracing_subscriber::registry()
        .with(filter)
        .with(fmt::layer())
        .with(file_layer)
        .init();
}

/// Re-attach to the launching terminal's console, if one exists, since this binary
/// is compiled as a GUI-subsystem app (so Windows never auto-allocates a console -
/// no flash on double-click). Double-click / Explorer launches have no parent
/// console, so `AttachConsole` simply fails and we proceed console-less into the UI.
#[cfg(windows)]
fn attach_parent_console_for_cli() {
    use windows_sys::Win32::System::Console::{
        ATTACH_PARENT_PROCESS, AttachConsole, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
    };

    // SAFETY: documented Win32 API; failure (no parent console) is a normal, expected
    // outcome for a double-click launch and simply means we proceed console-less.
    let attached = unsafe { AttachConsole(ATTACH_PARENT_PROCESS) } != 0;
    if !attached {
        return;
    }
    reopen_std_handle(STD_OUTPUT_HANDLE, "CONOUT$");
    reopen_std_handle(STD_ERROR_HANDLE, "CONOUT$");
    reopen_std_handle(STD_INPUT_HANDLE, "CONIN$");
}

/// Point a standard handle at the just-attached console, but only if it isn't
/// already valid - i.e. only when the shell didn't already redirect that stream to
/// a file or pipe (`> out.txt`, `| something`), which must be left untouched.
#[cfg(windows)]
fn reopen_std_handle(which: u32, file_name: &str) {
    use windows_sys::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::Console::{GetStdHandle, SetStdHandle};

    // SAFETY: `which` is one of the STD_*_HANDLE constants; this is a plain query.
    let current = unsafe { GetStdHandle(which) };
    if !current.is_null() && current != INVALID_HANDLE_VALUE {
        return;
    }
    let name: Vec<u16> = file_name.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: `name` is a valid null-terminated wide string naming the console stream
    // we just attached to; other args are the standard "open an existing handle" set.
    let handle = unsafe {
        CreateFileW(
            name.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        )
    };
    if handle != INVALID_HANDLE_VALUE {
        // SAFETY: `handle` was just successfully opened above.
        unsafe { SetStdHandle(which, handle) };
    }
}

#[cfg(not(windows))]
fn attach_parent_console_for_cli() {}

fn chrono_like_now() -> String {
    // Avoid extra dep: local time via system clock formatting.
    use std::time::{SystemTime, UNIX_EPOCH};
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("unix={secs}")
}

/// One block of `sample` output. A row without text has no value worth showing;
/// `--all` lists it as `n/a`.
fn print_section(
    title: &str,
    none: &str,
    ids: impl Iterator<Item = (String, Option<String>)>,
    show_all: bool,
) {
    println!("{title}:");
    let mut any = false;
    for (id, line) in ids {
        match line {
            Some(line) => {
                any = true;
                println!("  {id:>28}  {line}");
            }
            None if show_all => println!("  {id:>28}  n/a"),
            None => {}
        }
    }
    if !any {
        println!("  ({none})");
    }
}

fn print_sample(reg: &ProviderRegistry, map: &ChannelMap, show_all: bool) {
    let sensors = reg.sensors();
    let sample = reg.sample();
    let rows = |kind: SensorKind, format: fn(f64) -> String, hide: fn(&str, f64) -> bool| {
        let (sensors, sample) = (&sensors, &sample);
        sensors
            .iter()
            .filter(move |s| s.kind == kind)
            .map(move |s| {
                let id = s.id.as_str();
                let line = sample
                    .sensors
                    .get(id)
                    .filter(|v| show_all || !hide(id, **v))
                    .map(|v| format!("{}  ({})", format(*v), map.sensor_name(id, &s.name)));
                (id.to_string(), line)
            })
    };
    print_section(
        "Temperatures",
        "none with valid readings",
        rows(
            SensorKind::Temperature,
            |v| format!("{v:6.1} °C"),
            |_, _| false,
        ),
        show_all,
    );
    print_section(
        "Power",
        "none yet - package W needs 2+ samples; use --all or re-run",
        rows(
            SensorKind::Power,
            |v| format!("{v:7.1} W"),
            // First-tick 0 W package samples: ΔE/Δt needs 2 reads.
            |id, v| v <= 0.0 && id.contains("power.package"),
        ),
        show_all,
    );
    print_section(
        "Fan RPM",
        "none with valid readings",
        rows(
            SensorKind::FanRpm,
            |v| format!("{v:7.0} RPM"),
            |_, v| v < 1.0,
        ),
        show_all,
    );
    let duties = reg.controls().into_iter().map(|c| {
        let id = c.id.as_str();
        let line = sample
            .duties
            .get(id)
            .filter(|d| show_all || **d > 0)
            .map(|d| {
                format!(
                    "{d:3}%  {}  writable={}  rpm={}",
                    map.control_name(id, &c.name),
                    c.writable,
                    c.rpm_sensor.as_ref().map_or("-", |s| s.as_str())
                )
            });
        (id.to_string(), line)
    });
    print_section(
        "Control duty (read)",
        "none with non-zero duty - use --all to list zeros",
        duties,
        show_all,
    );
    for e in &sample.errors {
        eprintln!("warn: {e}");
    }
}

fn run_test_duty(
    control: &str,
    percent: u8,
    hold_ms: u64,
    allow_hw_write: bool,
    registry: impl Fn(bool) -> ProviderRegistry,
) -> anyhow::Result<()> {
    if control.starts_with("pawnio.") && !allow_hw_write {
        anyhow::bail!(
            "refusing hardware test-duty: --read-only is set (or writes disabled).\n\
             Example:\n  fancontrol-rs --hw-only test-duty --control {control} --percent {percent}"
        );
    }
    let percent = percent.min(100);
    let reg = Arc::new(registry(allow_hw_write));
    // Declared before any write: also covers `?` returns and Ctrl+C mid-hold.
    let _restore = FirmwareRestoreGuard::install(&reg);
    let cid = ControlId::new(control);

    let rpm_id = reg
        .controls()
        .into_iter()
        .find(|c| c.id == cid)
        .and_then(|c| c.rpm_sensor);
    let read = || {
        let sample = reg.sample();
        let rpm = rpm_id
            .as_ref()
            .and_then(|id| sample.sensors.get(id.as_str()));
        (sample.duties.get(control).copied(), rpm.copied())
    };
    let (baseline_duty, baseline_rpm) = read();

    println!("test-duty on {control}");
    match baseline_duty {
        Some(b) => {
            println!("  baseline duty={b}%  rpm={baseline_rpm:?}");
            println!("  will set {percent}% for {hold_ms}ms then restore {b}%");
        }
        None => {
            println!("  baseline duty=auto (BIOS)  rpm={baseline_rpm:?}");
            println!("  will set {percent}% for {hold_ms}ms then restore BIOS auto");
        }
    }
    eprintln!("WARNING: real PWM write in 2s - Ctrl+C to abort…");
    thread::sleep(Duration::from_secs(2));

    reg.set_duty(&cid, percent)?;
    // NCT668x PWM-out register can lag one EC poll after a command write.
    thread::sleep(Duration::from_millis(100));
    let (after, _) = read();
    println!("  applied duty={after:?}% (target {percent}%)");

    let steps = (hold_ms / 500).max(1);
    for i in 0..steps {
        thread::sleep(Duration::from_millis(500));
        let (d, rpm) = read();
        println!("  hold {i}: duty={d:?}% rpm={rpm:?}");
    }

    if let Some(b) = baseline_duty {
        println!("  restoring baseline {b}%…");
        reg.set_duty(&cid, b)?;
        thread::sleep(Duration::from_millis(500));
        let (restored, rpm_restored) = read();
        println!("  restored duty={restored:?}% rpm={rpm_restored:?}");
        if restored != Some(b) {
            eprintln!("warn: restored duty {restored:?}% != baseline {b}%");
        }
    } else {
        println!("  restoring BIOS auto…");
        reg.restore_all();
        thread::sleep(Duration::from_millis(500));
        let (_, rpm_restored) = read();
        println!("  restored BIOS auto  rpm={rpm_restored:?}");
    }
    Ok(())
}

#[cfg(windows)]
fn run_rgb_probe() {
    use fancontrol_lighting::{hid, lookup_known, msi_mystic};

    let devices = hid::enumerate();
    println!("HID interfaces: {}", devices.len());
    for d in &devices {
        let known = lookup_known(d.vid, d.pid);
        println!(
            "{mark} {vid:04X}:{pid:04X} v{ver:04X}  usage {up:04X}:{u:04X}  \
             in/out/feature {i}/{o}/{f}  {mfr} / {prod}  serial={serial}",
            mark = if known.is_some() { "*" } else { " " },
            vid = d.vid,
            pid = d.pid,
            ver = d.version,
            up = d.usage_page,
            u = d.usage,
            i = d.input_len,
            o = d.output_len,
            f = d.feature_len,
            mfr = d.manufacturer.as_deref().unwrap_or("-"),
            prod = d.product.as_deref().unwrap_or("-"),
            serial = d.serial.as_deref().unwrap_or("-"),
        );
        if let Some(k) = known {
            println!("    known: {} ({})", k.name, k.status);
            println!("    path: {}", d.path);
        }
    }

    let msi = devices
        .iter()
        .filter(|d| d.vid == msi_mystic::VID && d.pid == msi_mystic::PID);
    for d in msi {
        println!("\n=== MSI Mystic Light ({}) ===", d.path);
        if usize::from(d.feature_len) != msi_mystic::REPORT_LEN {
            println!(
                "NOTE: feature report length {} (reference board: {})",
                d.feature_len,
                msi_mystic::REPORT_LEN
            );
        }
        let dev = match hid::HidDevice::open(&d.path) {
            Ok(dev) => dev,
            Err(e) => {
                println!("  {e}");
                continue;
            }
        };
        let len = usize::from(d.feature_len).max(msi_mystic::REPORT_LEN);
        // GET_FEATURE only: reading reports never changes the lighting.
        for report_id in 0x50..=0x52u8 {
            match dev.get_feature(report_id, len) {
                Ok(buf) => {
                    println!("-- feature 0x{report_id:02X} ({} bytes)", buf.len());
                    print_hex_trimmed(&buf);
                }
                Err(e) => println!("-- feature 0x{report_id:02X}: {e}"),
            }
        }
    }
}

#[cfg(windows)]
fn run_rgb_set(color: &str, header: Option<u8>, leds: usize) -> anyhow::Result<()> {
    use fancontrol_lighting::{Rgb, hid, msi_mystic};

    let rgb = Rgb::from_hex(color)?;
    let info = hid::enumerate()
        .into_iter()
        .find(|d| d.vid == msi_mystic::VID && d.pid == msi_mystic::PID)
        .ok_or_else(|| anyhow::anyhow!("MSI Mystic Light 0DB0:0076 not found (see rgb-probe)"))?;
    if usize::from(info.feature_len) != msi_mystic::REPORT_LEN {
        anyhow::bail!(
            "refusing RGB write: feature report length is {} here, the known protocol uses {}. \
             Please share the rgb-probe output.",
            info.feature_len,
            msi_mystic::REPORT_LEN
        );
    }
    let dev = hid::HidDevice::open(&info.path)?;
    let colors = vec![rgb; leds];
    let headers: Vec<u8> = match header {
        Some(h) => vec![h],
        None => (0..msi_mystic::ARGB_HEADERS).collect(),
    };
    for h in headers {
        let frame = msi_mystic::direct_frame(h, &colors)?;
        dev.set_feature(&frame)?;
        println!("JARGB{} <- #{} x{leds} LEDs", h + 1, rgb.to_hex());
    }
    Ok(())
}

/// Hex dump, 16 bytes per row, trailing zero bytes summarized.
#[cfg(windows)]
fn print_hex_trimmed(buf: &[u8]) {
    let used = buf.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
    for (row, chunk) in buf[..used].chunks(16).enumerate() {
        let hex: Vec<String> = chunk.iter().map(|b| format!("{b:02X}")).collect();
        println!("  {:04X}: {}", row * 16, hex.join(" "));
    }
    if used < buf.len() {
        println!("  ({} trailing zero bytes)", buf.len() - used);
    }
}

fn run_demo(seconds: u64, start_temp: f64) -> anyhow::Result<()> {
    let mock = MockProvider::new();
    mock.set_sensor_value("mock.cpu_temp", start_temp);

    let mut reg = ProviderRegistry::new();
    reg.register(mock.clone());

    let curve = FanCurve::linear("demo", "Demo", 30.0, 80.0, 20, 100);
    let mut state = CurveEvalState::default();
    let control = ControlId::new("mock.cpu_fan");

    println!(
        "Demo: applying curve '{}' for {seconds}s (start temp={start_temp}°C) [mock only]",
        curve.name
    );

    let steps = seconds.max(1);
    for i in 0..steps {
        let t = start_temp + (i as f64) * 2.5 - if i > steps / 2 { 8.0 } else { 0.0 };
        mock.set_sensor_value("mock.cpu_temp", t);
        let duty = evaluate_curve(&curve, t, Some(&mut state));
        reg.set_duty(&control, duty)?;
        let rpm = reg.sample().sensors["mock.cpu_fan_rpm"];
        println!("  t={i:02}  temp={t:5.1}°C  duty={duty:3}%  rpm={rpm:.0}");
        thread::sleep(Duration::from_millis(400));
    }
    Ok(())
}
