#![allow(
    unused_imports,
    unused_variables,
    unused_mut,
    unreachable_code,
    dead_code
)]
#![deny(clippy::indexing_slicing)]
#[cfg(all(feature = "jemalloc", unix))]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;
#[cfg(all(feature = "jemalloc", feature = "release-dist", unix))]
mod jemalloc_malloc_conf {
    /// jemalloc looks up `extern const char *malloc_conf`, a thin pointer, not a Rust `&[u8]` fat pointer.
    #[repr(transparent)]
    struct MallocConfPtr(*const u8);
    unsafe impl Sync for MallocConfPtr {}
    static CONF: [u8; 63] = *b"prof:true,prof_active:false,lg_prof_sample:19,prof_final:false\0";
    #[cfg(not(any(target_os = "macos", target_os = "ios")))]
    #[used]
    #[unsafe(export_name = "malloc_conf")]
    static MALLOC_CONF: MallocConfPtr = MallocConfPtr(CONF.as_ptr());
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    #[used]
    #[unsafe(export_name = "_rjem_malloc_conf")]
    static MALLOC_CONF: MallocConfPtr = MallocConfPtr(CONF.as_ptr());
}
use anyhow::Result;
use std::io::Write;
use std::net::SocketAddr;
use std::num::NonZeroUsize;
use tokio_util::sync::CancellationToken;
use xai_grok_pager::app::{
    Command, EARLY_PREFETCH_WAIT, PagerArgs,
};
use xai_grok_pager::client_identity::PAGER_CLIENT_VERSION;
use xai_grok_shell::agent::config::Config as AgentConfig;
use xai_grok_telemetry::process_info::{
    Entrypoint, Interactivity, ProcessIdentity, ReleaseChannel, set_identity, set_release_channel,
};
fn process_identity(command: Option<&Command>, is_interactive: bool) -> Option<ProcessIdentity> {
    use xai_grok_telemetry::process_info::LeaderMode::Standalone;
    let (entrypoint, interactivity) = match command {
        Some(
            Command::Inspect { .. }
            | Command::Doctor(_)
            | Command::Models
            | Command::Export(_)
            | Command::DiskUsage(_),
        ) => (Entrypoint::Cli, Interactivity::Unattended),
        None if is_interactive => return None,
        None => (Entrypoint::Headless, Interactivity::Unattended),
    };
    Some(ProcessIdentity {
        entrypoint,
        leader: Standalone,
        interactivity,
    })
}
/// True when this command later boots an agent (`spawn_grok_shell` / agent subcommand) that heals managed policy after `apply_sandbox`.
fn command_needs_pre_sandbox_policy_heal(command: Option<&Command>) -> bool {
    match command {
        None | Some(Command::Models) => true,
        Some(
            Command::Inspect { .. }
            | Command::Doctor(_)
            | Command::Export(_)
            | Command::DiskUsage(_),
        ) => false,
    }
}
use std::env;
use xai_grok_update::enforce_version_policy_or_exit;
use xai_grok_update::{UpdateConfig, auto_update};
#[cfg(all(feature = "test-seams", debug_assertions))]
mod test_seam {
    const TEST_TRUSTED_PUBKEY_FILE_ENV: &str = "GROK_TEST_TRUSTED_PUBKEY_FILE";
    pub(super) fn install() {
        let Ok(path) = std::env::var(TEST_TRUSTED_PUBKEY_FILE_ENV) else {
            return;
        };
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) => {
                eprintln!("grok test-seams: cannot read {path}: {e}");
                return;
            }
        };
        let Some(separator) = bytes.iter().position(|byte| *byte == b'\n') else {
            eprintln!("grok test-seams: pubkey file lacks a key_id separator");
            return;
        };
        let (key_id, rest) = bytes.split_at(separator);
        let Some(public_key) = rest.get(1..) else {
            return;
        };
        let Ok(key_id) = std::str::from_utf8(key_id) else {
            eprintln!("grok test-seams: key_id is not utf8");
            return;
        };
        let key_id = key_id.trim();
        if public_key.len() != 32 {
            eprintln!(
                "grok test-seams: pubkey must be 32 bytes, found {}",
                public_key.len()
            );
            return;
        }
        xai_grok_config::signed_policy::test_seam::set_embedded_keys(Some(&[(key_id, public_key)]));
    }
}
const HEADLESS_ENTRYPOINT: &str = "headless";
/// Initialize simple tracing for non-TUI agent modes.
fn init_tracing_simple(app_entrypoint: &'static str) {
    use tracing_subscriber::{EnvFilter, Layer as _, fmt, layer::SubscriberExt as _};
    use xai_grok_telemetry::debug_log::RMCP_SSE_NOISE_TARGET;
    let default_filter = if app_entrypoint == HEADLESS_ENTRYPOINT {
        "off"
    } else {
        "error"
    };
    let env_filter = match EnvFilter::try_from_default_env() {
        Ok(filter) => filter.add_directive(
            format!("{RMCP_SSE_NOISE_TARGET}=error")
                .parse()
                .expect("static rmcp directive must parse"),
        ),
        Err(_) => EnvFilter::new(default_filter),
    };
    let fmt_layer = fmt::layer()
        .with_target(false)
        .with_ansi(true)
        .with_writer(std::io::stderr);
    let registry = tracing_subscriber::registry()
        .with(fmt_layer.with_filter(env_filter))
        .with(xai_grok_telemetry::sampling_log::layer())
        .with(xai_grok_telemetry::span_profile::layer(app_entrypoint))
        .with(xai_grok_telemetry::instrumentation::layer())
        .with(xai_grok_telemetry::hooks_log::layer())
        .with(xai_grok_telemetry::otel_layer::build_otel_layer(
            xai_grok_telemetry::otel_layer::OtelClientInfo {
                client_name: "grok-pager",
                client_version: xai_grok_version::VERSION,
                service_version: env!("VERSION_WITH_COMMIT"),
                app_entrypoint,
            },
            xai_grok_shell::agent::init::build_default_otel_layer_config(),
        ));
    xai_grok_telemetry::debug_log::install_firehose(registry, app_entrypoint);
    xai_grok_telemetry::external::init(
        xai_grok_shell::agent::config::resolve_external_otel_config(
            xai_grok_telemetry::external::config::ExternalClientInfo {
                service_version: env!("VERSION_WITH_COMMIT").to_owned(),
                client_version: xai_grok_version::VERSION.to_owned(),
                app_entrypoint: app_entrypoint.to_owned(),
            },
        ),
    );
}
fn env_flag_enabled(value: &str) -> bool {
    !matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "" | "0" | "false" | "off" | "no"
    )
}
fn load_grok_com_config_for_settings() -> xai_grok_shell::auth::GrokComConfig {
    xai_grok_shell::config::load_agent_config_disk_only()
        .map(|cfg| cfg.grok_com_config)
        .unwrap_or_default()
}
/// Flush observability, then exit. Used by the agent/headless signal handler.
/// Does NOT write terminal escape codes; agent mode never enables TUI modes.
/// The TUI has its own signal handler (`app::signal_handler`) that does the full crossterm teardown.
fn shutdown_and_flush_telemetry(exit_code: i32) -> ! {
    {
        let _exit_span = tracing::info_span!("teardown.process_exit").entered();
        xai_grok_telemetry::sentry::flush_on_shutdown();
    }
    xai_grok_telemetry::otel_layer::shutdown_otel();
    xai_grok_telemetry::debug_log::flush();
    finalize_span_profile();
    std::process::exit(exit_code);
}
fn finalize_span_profile() {
    if let Some(path) = xai_grok_telemetry::span_profile::finalize() {
        eprintln!("prong: span profile written to {}", path.display());
    }
}
/// Raise the per-process fd soft limit toward the hard limit. A 1024 limit fails with EMFILE under a ~100-session
/// wave. Best-effort: never blocks startup (containers/cgroups may pin limits).
#[cfg(unix)]
fn raise_fd_limit() {
    #[cfg(target_os = "macos")]
    const TARGET: libc::rlim_t = 8192;
    #[cfg(not(target_os = "macos"))]
    const TARGET: libc::rlim_t = 65536;
    unsafe {
        let mut rlim = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut rlim) != 0 {
            return;
        }
        let new_cur = rlim.rlim_max.min(TARGET);
        if new_cur <= rlim.rlim_cur {
            return;
        }
        let old = rlim.rlim_cur;
        rlim.rlim_cur = new_cur;
        if libc::setrlimit(libc::RLIMIT_NOFILE, &rlim) == 0 {
            tracing::trace!(old, new = new_cur, "raised RLIMIT_NOFILE");
        }
    }
}
#[cfg(not(unix))]
fn raise_fd_limit() {}
/// Clears `args.command` so the regular subcommand match doesn't try to handle it. The only gate is the feature
/// flag: a disabled dashboard (`[dashboard].enabled = false` / `GROK_AGENT_DASHBOARD=0`) is a CLI error. It fires
/// here, before the TUI starts, because the welcome view silently drops the equivalent runtime toast.
fn flag_dashboard_at_startup_if_requested(_args: &mut PagerArgs) -> Result<()> {
    Ok(())
}
/// Kick off background work that overlaps startup. Add new prewarms here.
fn schedule_startup_prewarm() {
    xai_grok_shell::agent::mvp_agent::warm_async_http_client();
}
fn configure_process_env(mut args: PagerArgs) -> Result<PagerArgs> {
    flag_dashboard_at_startup_if_requested(&mut args)?;
    let args = args.apply_cwd()?;
    unsafe {
        if args.chat() {
            std::env::set_var(xai_grok_shell::agent::chat_modes::GROK_CHAT_MODE_ENV, "1");
        }
        if let Some(socket) = args.leader_socket.as_deref() {
            std::env::set_var(xai_grok_shell::leader::LEADER_SOCKET_ENV, socket);
        }
        if args.log_sampling {
            std::env::set_var("GROK_LOG_SAMPLING", "1");
        }
        if let Some(path) = args.debug_file.as_deref() {
            std::env::set_var("GROK_DEBUG_LOG", path);
            std::env::remove_var("GROK_LOG_FILE");
        }
        if args.debug || args.debug_file.is_some() {
            if std::env::var_os("GROK_DEBUG_LOG").is_none() {
                std::env::set_var("GROK_DEBUG_LOG", "1");
            }
            if std::env::var_os("GROK_HOOKS_LOG").is_none() {
                std::env::set_var("GROK_HOOKS_LOG", "1");
            }
        }
    }
    Ok(args)
}
const RUNTIME_SHUTDOWN_GRACE: std::time::Duration = std::time::Duration::from_secs(2);
const GROK_WORKER_THREADS_ENV: &str = "GROK_WORKER_THREADS";
/// tokio defaults to one worker per logical CPU.
/// On a host with hundreds of CPUs that can exhaust a cgroup thread budget at startup and abort under `panic = "abort"`.
/// A terminal UI is I/O-bound, so cap at 8.
const DEFAULT_MAX_WORKER_THREADS: NonZeroUsize = NonZeroUsize::new(8).unwrap();
/// How `GROK_WORKER_THREADS` resolved.
#[derive(Debug, PartialEq, Eq)]
enum WorkerCount {
    Accepted(NonZeroUsize),
    Clamped {
        requested: i128,
        used: NonZeroUsize,
        cores: NonZeroUsize,
    },
    Ignored {
        value: String,
        used: NonZeroUsize,
    },
}
impl WorkerCount {
    fn used(&self) -> NonZeroUsize {
        match self {
            Self::Accepted(used) | Self::Clamped { used, .. } | Self::Ignored { used, .. } => *used,
        }
    }
    fn notice(&self) -> Option<String> {
        match self {
            Self::Accepted(_) => None,
            Self::Clamped {
                requested,
                used,
                cores,
            } => Some(format!(
                "grok: clamped {GROK_WORKER_THREADS_ENV}={requested} to {used} (valid range is 1..={cores})"
            )),
            Self::Ignored { value, .. } => Some(format!(
                "grok: ignoring {GROK_WORKER_THREADS_ENV}={value:?} (not a valid integer)"
            )),
        }
    }
}
fn cli_worker_threads() -> NonZeroUsize {
    let cores = std::thread::available_parallelism().unwrap_or(NonZeroUsize::MIN);
    let resolved = match std::env::var(GROK_WORKER_THREADS_ENV) {
        Ok(value) => worker_threads_from(Some(&value), cores),
        Err(std::env::VarError::NotPresent) => worker_threads_from(None, cores),
        Err(std::env::VarError::NotUnicode(value)) => WorkerCount::Ignored {
            value: value.to_string_lossy().into_owned(),
            used: default_worker_threads(cores),
        },
    };
    if let Some(notice) = resolved.notice() {
        eprintln!("{notice}");
    }
    resolved.used()
}
fn worker_threads_from(env_override: Option<&str>, cores: NonZeroUsize) -> WorkerCount {
    match env_override {
        Some(value) => resolve_worker_override(value, cores),
        None => WorkerCount::Accepted(default_worker_threads(cores)),
    }
}
fn default_worker_threads(cores: NonZeroUsize) -> NonZeroUsize {
    cores.min(DEFAULT_MAX_WORKER_THREADS)
}
fn resolve_worker_override(value: &str, cores: NonZeroUsize) -> WorkerCount {
    let Ok(requested) = value.trim().parse::<i128>() else {
        return WorkerCount::Ignored {
            value: value.to_owned(),
            used: default_worker_threads(cores),
        };
    };
    let clamped = requested.clamp(1, cores.get() as i128) as usize;
    let used = NonZeroUsize::new(clamped).expect("clamp floor of 1 guarantees non-zero");
    if requested == used.get() as i128 {
        WorkerCount::Accepted(used)
    } else {
        WorkerCount::Clamped {
            requested,
            used,
            cores,
        }
    }
}
/// A plain runtime drop blocks forever on an uncancellable in-flight blocking task.
/// `shutdown_timeout` abandons it after `grace` so exit can't hang.
fn run_and_shutdown<F: std::future::Future>(
    runtime: tokio::runtime::Runtime,
    fut: F,
    grace: std::time::Duration,
) -> F::Output {
    let output = runtime.block_on(fut);
    runtime.shutdown_timeout(grace);
    output
}
/// Return freed-but-retained jemalloc pages to the OS. Resuming a long session then doesn't leave hundreds of MB of
/// dead pages counted against the process for its lifetime.
#[cfg(all(feature = "jemalloc", unix))]
fn purge_jemalloc_retained_pages() {
    static NAME: &[u8] = b"arena.4096.purge\0";
    let ret = unsafe {
        tikv_jemalloc_sys::mallctl(
            NAME.as_ptr().cast(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            0,
        )
    };
    if ret != 0 {
        static WARN_ONCE: std::sync::Once = std::sync::Once::new();
        WARN_ONCE.call_once(|| {
            tracing::warn!(
                errno = ret,
                "jemalloc arena purge mallctl failed; retained-page release is inert"
            );
        });
    }
}
/// Allocator gauges for the memory trace (`memory_trace` hook): advance the jemalloc epoch so the `stats.*` reads are current, then read each gauge.
/// Returns `None` if any mallctl fails (trace records the absence).
/// Uses the `tikv-jemalloc-ctl` raw helpers (shared with the heap-profile hooks below) instead of hand-rolled mallctl.
#[cfg(all(feature = "jemalloc", unix))]
fn jemalloc_allocator_stats() -> Option<xai_grok_pager::memory_trace::AllocatorStats> {
    /// SAFETY: callers pass fixed NUL-terminated `stats.*` size_t ctl names.
    unsafe fn gauge(name: &[u8]) -> Option<u64> {
        unsafe {
            tikv_jemalloc_ctl::raw::read::<usize>(name)
                .ok()
                .map(|v| v as u64)
        }
    }
    unsafe {
        tikv_jemalloc_ctl::raw::write(b"epoch\0", 1u64).ok()?;
        Some(xai_grok_pager::memory_trace::AllocatorStats {
            allocated: gauge(b"stats.allocated\0")?,
            active: gauge(b"stats.active\0")?,
            resident: gauge(b"stats.resident\0")?,
            mapped: gauge(b"stats.mapped\0")?,
            retained: gauge(b"stats.retained\0")?,
            metadata: gauge(b"stats.metadata\0")?,
        })
    }
}
/// Full jemalloc statistics dump for threshold snapshots (`malloc_stats_print` default human-readable format, arena detail included).
/// This is the artifact the GCS memory-trace upload ships for offline analysis.
/// Raw `tikv_jemalloc_sys` because jemalloc-ctl has no callback-form stats_print.
#[cfg(all(feature = "jemalloc", unix))]
fn jemalloc_stats_dump() -> String {
    unsafe extern "C" fn append(opaque: *mut std::ffi::c_void, msg: *const std::ffi::c_char) {
        unsafe {
            let out = &mut *opaque.cast::<String>();
            out.push_str(&std::ffi::CStr::from_ptr(msg).to_string_lossy());
        }
    }
    let mut out = String::new();
    unsafe {
        tikv_jemalloc_sys::malloc_stats_print(
            Some(append),
            (&raw mut out).cast(),
            std::ptr::null(),
        );
    }
    out
}
#[cfg(all(feature = "jemalloc", unix))]
fn jemalloc_heap_stats() -> Option<xai_grok_shell::heap_profile::JemallocStats> {
    unsafe {
        tikv_jemalloc_ctl::raw::write(b"epoch\0", 1u64).ok()?;
        let allocated = tikv_jemalloc_ctl::raw::read::<usize>(b"stats.allocated\0").ok()? as u64;
        let resident = tikv_jemalloc_ctl::raw::read::<usize>(b"stats.resident\0").ok()? as u64;
        Some(xai_grok_shell::heap_profile::JemallocStats {
            allocated,
            resident,
        })
    }
}
#[cfg(all(feature = "jemalloc", unix))]
fn jemalloc_set_prof_active(active: bool) -> bool {
    unsafe { tikv_jemalloc_ctl::raw::write(b"prof.active\0", active).is_ok() }
}
#[cfg(all(test, feature = "jemalloc", unix))]
fn jemalloc_read_prof_active() -> Option<bool> {
    unsafe { tikv_jemalloc_ctl::raw::read::<bool>(b"prof.active\0").ok() }
}
#[cfg(all(feature = "jemalloc", unix))]
fn jemalloc_prof_available() -> bool {
    unsafe { tikv_jemalloc_ctl::raw::read::<bool>(b"opt.prof\0").unwrap_or(false) }
}
#[cfg(all(feature = "jemalloc", unix))]
fn jemalloc_dump_to_path(path: &std::path::Path) -> Result<(), String> {
    use std::os::unix::ffi::OsStrExt;
    if !jemalloc_prof_available() {
        return Err("opt.prof false".into());
    }
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(|e| e.to_string())?;
    unsafe { tikv_jemalloc_ctl::raw::write(b"prof.dump\0", c.as_ptr()) }.map_err(|e| e.to_string())
}
#[cfg(all(feature = "jemalloc", unix))]
fn install_heap_profile_hooks() {
    xai_grok_shell::heap_profile::install(xai_grok_shell::heap_profile::HeapProfileHooks {
        stats: jemalloc_heap_stats,
        set_prof_active: jemalloc_set_prof_active,
        dump_to_path: jemalloc_dump_to_path,
        prof_available: jemalloc_prof_available,
    });
}
fn version_text(channel_label: &str) -> String {
    format!(
        "prong {}\n",
        xai_grok_version::display_version_with_commit(
            xai_grok_version::full_version(),
            channel_label,
        )
    )
}
fn write_version(writer: &mut impl std::io::Write, channel_label: &str) -> std::io::Result<()> {
    writer.write_all(version_text(channel_label).as_bytes())
}
/// The leader gets its own crash directory: `install()` opens `last-crash.bin` with `O_TRUNC`, so a pager and a
/// leader sharing one directory would each wipe the other's pending crash blob on start.
fn crash_dir_for(_args: &PagerArgs) -> std::path::PathBuf {
    xai_grok_shell::util::grok_home::grok_home().join("crash")
}
fn dispatch_version_if_requested(args: &PagerArgs) -> bool {
    if !args.version {
        return false;
    }
    if let Err(error) = write_version(
        &mut std::io::stdout().lock(),
        xai_grok_update::channel_label(),
    ) {
        eprintln!("Error: {error}");
        std::process::exit(1);
    }
    true
}
fn dispatch_doctor_if_requested(args: &PagerArgs) -> bool {
    let Some(Command::Doctor(doctor_args)) = &args.command else {
        return false;
    };
    if let Err(error) = xai_grok_pager::doctor_cmd::run(doctor_args.clone()) {
        eprintln!("Error: {error:#}");
        std::process::exit(1);
    }
    true
}
fn main() {
    xai_grok_version::set_full_version(env!("VERSION_WITH_COMMIT"));
    xai_grok_telemetry::startup::mark_process_start();
    if let Some(code) = xai_grok_pager::app::mermaid_worker::maybe_run_render_subprocess() {
        std::process::exit(code);
    }
    if let Some(code) = xai_grok_pager::voice::maybe_run_capture_subprocess() {
        std::process::exit(code);
    }
    set_release_channel(ReleaseChannel::from_label(
        xai_grok_update::channel_name().unwrap_or_default(),
    ));
    let args = PagerArgs::parse_cli();
    if let Some(mode) = args.effective_cli_session_mode() {
        xai_grok_shell::freehand::set_cli_session_mode(mode);
    }
    if dispatch_version_if_requested(&args) || dispatch_doctor_if_requested(&args) {
        return;
    }
    if args.setup_guide {
        xai_grok_pager::app::print_config_guide();
        return;
    }
    xai_grok_pager_minimal::install();
    #[cfg(all(feature = "test-seams", debug_assertions))]
    test_seam::install();
    #[cfg(all(feature = "jemalloc", unix))]
    xai_grok_pager::memory_release::install_release_hook(purge_jemalloc_retained_pages);
    #[cfg(all(feature = "jemalloc", unix))]
    {
        xai_grok_pager::memory_trace::install_allocator_stats_provider(jemalloc_allocator_stats);
        xai_grok_pager::memory_trace::install_allocator_dump_provider(jemalloc_stats_dump);
    }
    #[cfg(all(feature = "jemalloc", unix))]
    install_heap_profile_hooks();
    unsafe {
        xai_grok_shell::agent::external_otel_pin::strip_conflicting_process_env();
    }
    let args = configure_process_env(args).unwrap_or_else(|err| {
        eprintln!("prong: {err:#}");
        std::process::exit(1);
    });
    xai_grok_pager::memory_trace::start(xai_grok_pager::memory_trace::default_dir());
    raise_fd_limit();
    if let Err(e) = xai_grok_config::validate_requirements() {
        eprintln!("Couldn't start Grok: {e}");
        eprintln!();
        eprintln!(
            "Update Grok to a version the policy allows, or ask your administrator \
             to fix the managed requirements."
        );
        std::process::exit(2);
    }
    let _sentry_guard = xai_grok_telemetry::sentry::init(xai_grok_telemetry::sentry::Config {
        client: "grok-pager",
        client_version: PAGER_CLIENT_VERSION,
        release: env!("VERSION_WITH_COMMIT"),
        disabled: xai_grok_shell::agent::config::is_error_reporting_disabled_sync(),
    });
    xai_grok_pager::docs::extract_user_guide_docs(&xai_grok_shell::util::grok_home::grok_home());
    xai_crash_handler::install_terminal_restore_only();
    if xai_grok_shell::util::config::load_crash_handler_enabled_sync() {
        let crash_dir = crash_dir_for(&args);
        if let Some(report) = xai_crash_handler::check_previous_crash(&crash_dir) {
            eprintln!("Grok crashed during your last session.");
            eprintln!("  Signal:  {}", report.signal_name);
            eprintln!("  Version: {}", report.app_version);
            eprintln!("  Report:  {}", report.report_path.display());
            eprintln!();
        }
        if !xai_crash_handler::install(xai_crash_handler::CrashHandlerConfig {
            app_version: env!("VERSION_WITH_COMMIT").to_string(),
            crash_dir: crash_dir.clone(),
        }) {
            eprintln!(
                "warning: crash handler enabled but failed to install (check permissions on {})",
                crash_dir.display()
            );
        }
    }
    let workers = cli_worker_threads();
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder.worker_threads(workers.get()).enable_all();
    let runtime =
        xai_tty_utils::runtime::build_with_blocking_pool(&mut builder).unwrap_or_else(|e| {
            eprintln!("prong: failed to start tokio runtime: {e}");
            shutdown_and_flush_telemetry(1);
        });
    let result = run_and_shutdown(runtime, async_main(args), RUNTIME_SHUTDOWN_GRACE);
    xai_grok_telemetry::debug_log::flush();
    if let Err(e) = result {
        xai_tty_utils::restore_native_stderr();
        finalize_span_profile();
        let report = match e.downcast_ref::<xai_grok_pager::app::StartupFailure>() {
            Some(startup) => startup.user_report(),
            None => {
                if let Some(guide) =
                    e.downcast_ref::<xai_grok_pager::app::FirstRunGuideError>()
                {
                    guide.to_string()
                } else {
                    format!("Error: {e:#}")
                }
            }
        };
        xai_grok_pager::best_effort_stderr::eprint_line(&report);
        drop(_sentry_guard);
        std::process::exit(1);
    }
    finalize_span_profile();
}
#[tracing::instrument(level = "debug", skip_all)]
async fn async_main(mut args: PagerArgs) -> Result<()> {
    xai_grok_extra_ca::ensure_default_crypto_provider();
    let is_interactive = args.command.is_none()
        && args.single.is_none()
        && args.prompt_json.is_none()
        && args.prompt_file.is_none();
    xai_grok_shell::http::set_client_name(if is_interactive {
        xai_grok_workspace::permission::ClientType::GrokPager
    } else {
        xai_grok_workspace::permission::ClientType::Generic
    });
    schedule_startup_prewarm();
    args.pin_local_resume_target()?;
    let saved_profile = args.saved_resume_profile();
    let sandbox_profile_arg = match args.startup_sandbox_profile(saved_profile.as_deref()) {
        xai_grok_pager::app::cli::SandboxStartup::Apply(profile) => profile,
        xai_grok_pager::app::cli::SandboxStartup::Conflict { requested, saved } => {
            eprintln!(
                "error: cannot resume this session under sandbox profile '{requested}' — \
                 it was created with '{saved}'. Omit --sandbox to resume with '{saved}', \
                 or start a new session to use '{requested}'."
            );
            std::process::exit(1);
        }
    };
    if args.trust {
        use xai_grok_workspace::folder_trust::{grant_folder_trust, report_cli_trust_grant};
        match std::env::current_dir() {
            Ok(cwd) => report_cli_trust_grant(&grant_folder_trust(&cwd)),
            Err(e) => {
                tracing::warn!(error = %e, "--trust: failed to resolve cwd; folder not trusted");
                let _ = writeln!(
                    std::io::stderr(),
                    "error: --trust: failed to resolve cwd; folder not trusted: {e}"
                );
            }
        }
    }
    if command_needs_pre_sandbox_policy_heal(args.command.as_ref()) {
        match xai_grok_shell::config::load_agent_config_disk_only() {
            Ok(agent_cfg) => {
                let auth_manager =
                    std::sync::Arc::new(xai_grok_login::AuthManager::new_with_proxy_base_url(
                        &xai_grok_shell::util::grok_home::grok_home(),
                        agent_cfg.grok_com_config.clone(),
                        agent_cfg.endpoints.proxy_url(),
                    ));
                auth_manager.configure_refresher(
                    agent_cfg.grok_com_config.auth_provider_command.clone(),
                    None,
                );
                xai_grok_cloud_config::managed_config::ensure_managed_policy_present(&auth_manager)
                    .await;
            }
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "managed policy: skipped session-start heal (disk config load failed)"
                );
            }
        }
    }
    xai_grok_shell::config::apply_sandbox(
        None,
        sandbox_profile_arg.as_deref(),
        args.cwd.as_deref(),
    );
    if let Some(identity) = process_identity(args.command.as_ref(), is_interactive) {
        set_identity(identity);
    }
    let update_config = build_update_config();
    if let Some(command) = args.command.take() {
        match command {
            Command::Doctor(_) => {
                unreachable!("doctor was consumed before runtime startup")
            }
            Command::Inspect { json } => {
                let cwd = std::env::current_dir().unwrap_or_default();
                xai_grok_shell::inspect::inspect(&cwd, json).await?;
                return Ok(());
            }
            Command::Models => {
                init_tracing_simple("cli");
                let _otel_guard = xai_grok_telemetry::otel_layer::otel_guard();
                let agent_config = xai_grok_shell::config::load_agent_config_disk_only()
                    .map_err(|e| anyhow::anyhow!("Failed to create agent config: {e}"))?;
                return xai_grok_pager::models::list_available_models(&agent_config).await;
            }
            Command::DiskUsage(disk_usage_args) => {
                init_tracing_simple("cli");
                let _otel_guard = xai_grok_telemetry::otel_layer::otel_guard();
                return xai_grok_pager::disk_usage_cmd::run(disk_usage_args);
            }
            Command::Export(export_args) => {
                init_tracing_simple("cli");
                let agent_config = xai_grok_shell::config::load_agent_config_disk_only()
                    .unwrap_or_default();
                let effective_mode = xai_grok_shell::freehand::resolve_session_mode(
                    args.effective_cli_session_mode(),
                    &agent_config,
                );
                xai_grok_shell::freehand::set_cli_session_mode(effective_mode);
                if effective_mode.uses_freehand_runtime() {
                    return xai_grok_pager::freehand_cmd::run_export(export_args);
                }
                return xai_grok_pager::export_cmd::run(export_args);
            }
        }
    }
    {
        let probe_cfg =
            xai_grok_shell::config::load_agent_config_disk_only().unwrap_or_default();
        let effective_mode = xai_grok_shell::freehand::resolve_session_mode(
            args.effective_cli_session_mode(),
            &probe_cfg,
        );
        xai_grok_shell::freehand::set_cli_session_mode(effective_mode);
    }
    let headless_prompt = xai_grok_pager::headless::HeadlessPrompt::from_args(
        args.single.as_deref(),
        args.prompt_json.as_deref(),
        args.prompt_file.as_deref(),
    )?;
    if headless_prompt.is_some() || args.memory_flush {
        if args.memory_flush
            && headless_prompt.is_none()
            && args.resume_session.is_none()
            && !args.continue_last_session
        {
            anyhow::bail!("--memory-flush without a prompt requires --resume/-r or --continue/-c");
        }
        init_tracing_simple(HEADLESS_ENTRYPOINT);
        let _otel_guard = xai_grok_telemetry::otel_layer::otel_guard();
        enforce_version_policy_or_exit();
        let launch_yolo = xai_grok_shell::util::config::effective_yolo_for_launch(
            args.yolo,
            args.permission_mode_flag.as_deref(),
            None,
        );
        if let Some(warning) = launch_yolo.blocked_warning {
            eprintln!("prong: {warning}");
        }
        let json_schema = args
            .json_schema
            .as_deref()
            .map(xai_grok_pager::headless::parse_json_schema)
            .transpose()?;
        if json_schema.is_some()
            && args.output_format == xai_grok_pager::headless::OutputFormat::Plain
        {
            args.output_format = xai_grok_pager::headless::OutputFormat::Json;
        }
        let memory_enabled_override = args.memory_enabled_override();
        let memory_flush = args.memory_flush;
        return xai_grok_pager::headless::run_single_turn(
            headless_prompt,
            args.verbatim,
            xai_grok_pager::headless::HeadlessOptions {
                session_id: args.session_id.clone(),
                resume: args.resume_session,
                resume_title_pinned: args.resume_target_pinned,
                cwd: args.cwd,
                yolo: launch_yolo.yolo,
                trust: args.trust,
                output_format: args.output_format,
                include_partial_messages: args.include_partial_messages,
                json_schema,
                model: args.model,
                rules: args.rules,
                system_prompt_override: args.system_prompt_override.clone(),
                continue_last_session: args.continue_last_session,
                fork_session: args.fork_session,
                worktree: args.worktree,
                worktree_ref: args.worktree_ref,
                restore_code: args.restore_code,
                agent: args.agent.clone(),
                agents_json: args.agents_json.clone(),
                cli_tools: args.cli_tools.clone(),
                cli_disallowed_tools: args.cli_disallowed_tools.clone(),
                disable_web_search: args.disable_web_search,
                allow_rules: args.allow_rules.clone(),
                deny_rules: args.deny_rules.clone(),
                max_turns: args.max_turns,
                permission_mode_flag: args.permission_mode_flag.clone(),
                reasoning_effort: args.reasoning_effort.clone(),
                wait_for_background: !args.no_wait_for_background,
                background_wait_timeout: std::time::Duration::from_secs(
                    args.background_wait_timeout_secs,
                ),
                memory_flush,
                memory_enabled_override,
            },
        )
        .await;
    }
    enforce_version_policy_or_exit();
    let _otel_guard = xai_grok_telemetry::otel_layer::otel_guard();
    type UpdateWaitHandle = tokio::task::JoinHandle<std::io::Result<std::process::ExitStatus>>;
    let bg_update_wait: std::sync::Arc<tokio::sync::Mutex<Option<UpdateWaitHandle>>> =
        std::sync::Arc::new(tokio::sync::Mutex::new(None));
    let check_updates = should_check_for_updates(args.no_auto_update);
    let bg_update_rx: Option<tokio::sync::oneshot::Receiver<Option<auto_update::UpdateAvailable>>> =
        if check_updates {
            let update_config = update_config.clone();
            let wait_slot = bg_update_wait.clone();
            let (tx, rx) = tokio::sync::oneshot::channel();
            tokio::spawn(async move {
                let check = auto_update::check_update_background(&update_config).await;
                if let Some(mut child) = check.download {
                    *wait_slot.lock().await = Some(tokio::spawn(async move { child.wait().await }));
                }
                let _ = tx.send(check.update);
            });
            Some(rx)
        } else {
            None
        };
    let result = xai_grok_pager::app::run(args, bg_update_rx).await;
    xai_grok_sandbox::flush();
    match result {
        Ok(true) => {
            let adopted = bg_update_wait.lock().await.take();
            let grok = "grok";
            if finish_update_on_exit(adopted, &update_config).await {
                eprintln!("Update installed. Run `{grok}` to start.");
            } else {
                eprintln!("Update did not complete. Run `{grok} update` to retry.");
            }
            Ok(())
        }
        Ok(false) => Ok(()),
        Err(e) => Err(e),
    }
}
/// Returns `true` when an update path completed without a reported failure. It falls back to a fresh blocking `grok
/// update` only when there is no waiter or the child failed. (No waiter means the spawn failed or no download was
/// needed because the target was already on disk.).
#[tracing::instrument(level = "debug", skip_all)]
async fn finish_update_on_exit(
    adopted: Option<tokio::task::JoinHandle<std::io::Result<std::process::ExitStatus>>>,
    update_config: &UpdateConfig,
) -> bool {
    let run_blocking = |reason: Option<String>| async move {
        if let Some(reason) = reason {
            eprintln!("{reason}");
        }
        run_update_blocking(update_config).await
    };
    match adopted {
        Some(handle) => {
            eprintln!("Waiting for the update download to finish...");
            match handle.await {
                Ok(Ok(status)) if status.success() => true,
                Ok(Ok(status)) => {
                    run_blocking(Some(format!(
                        "Background update exited with {status}; retrying..."
                    )))
                    .await
                }
                Ok(Err(e)) => {
                    run_blocking(Some(format!(
                        "Could not wait for the background update ({e}); retrying..."
                    )))
                    .await
                }
                Err(join_err) => {
                    run_blocking(Some(format!(
                        "Background update waiter failed ({join_err}); retrying..."
                    )))
                    .await
                }
            }
        }
        None => run_blocking(None).await,
    }
}
/// Build an [`UpdateConfig`] from the current environment and config files.
fn build_update_config() -> UpdateConfig {
    let environment = xai_grok_shell::env::GrokBuildEnvironment::from_flags(false, false);
    let mut config = UpdateConfig::from_environment(&environment);
    config.deployment_key =
        xai_grok_shell::agent::config::EndpointsConfig::default().deployment_key;
    config.npm_registry = std::env::var("GROK_NPM_REGISTRY")
        .ok()
        .or_else(xai_grok_shell::util::config::load_npm_registry_sync);
    if let Ok(root) = xai_grok_shell::config::load_effective_config_disk_only()
        && let Some(ch) = xai_grok_shell::util::config::channel_from_toml_opt(&root)
    {
        config.channel = ch;
    }
    config
}
/// Ctrl+U quit-for-update: the user asked for this install. `run_update_if_available` reports its
/// own failures to stderr; only a hard Err counts as "did not complete".
async fn run_update_blocking(update_config: &UpdateConfig) -> bool {
    auto_update::run_update_if_available(
        auto_update::UpdateRunMode::Blocking,
        false,
        auto_update::CliUpdateTrigger::UserCommand,
        update_config,
    )
    .await
    .is_ok()
}
/// Central gate for auto-update checks; add new suppression rules here, not at call sites.
fn should_check_for_updates(no_auto_update_flag: bool) -> bool {
    if cfg!(debug_assertions) {
        return false;
    }
    !is_opted_out_of_updates(no_auto_update_flag)
}
fn is_opted_out_of_updates(no_auto_update_flag: bool) -> bool {
    no_auto_update_flag
        || std::env::var_os("GROK_DISABLE_AUTOUPDATER")
            .is_some_and(|v| env_flag_enabled(&v.to_string_lossy()))
}
/// Gate for the stdio agent's background auto-update: only the direct stdio agent, from the managed install.
fn stdio_auto_update_enabled(
    is_stdio: bool,
    use_leader: bool,
    updates_enabled: bool,
    managed_install: bool,
) -> bool {
    is_stdio && !use_leader && updates_enabled && managed_install
}
/// True when `exe` is the binary `<grok_home>/bin/grok` resolves to, the install that adopts a staged update on
/// respawn. Both sides are canonicalized; any failure reports unmanaged and skips the update. The npm shim
/// hardcodes `~/.grok`, so a custom `GROK_HOME` skips here too.
fn is_managed_install(exe: Option<std::path::PathBuf>, grok_home: &std::path::Path) -> bool {
    if grok_home.as_os_str().is_empty() {
        return false;
    }
    let Some(exe) = exe else {
        return false;
    };
    let managed = xai_grok_config::grok_application_in(grok_home);
    match (dunce::canonicalize(&exe), dunce::canonicalize(&managed)) {
        (Ok(exe), Ok(managed)) => exe == managed,
        _ => false,
    }
}
/// Map the mutually-exclusive channel flags to a channel name.
/// clap enforces that at most one is set, so the order is irrelevant.
fn get_channel_switch(alpha: bool, stable: bool, enterprise: bool) -> Option<&'static str> {
    if alpha {
        Some("alpha")
    } else if stable {
        Some("stable")
    } else if enterprise {
        Some("enterprise")
    } else {
        None
    }
}
/// Handle `grok-pager update [--check] [--json] [--force-reinstall] [--version X] [--alpha|--stable|--enterprise]`.
/// --trigger is the one representation; --auto is the compat alias from older parents.
/// Unknown values fall back to user_command (a human is the only caller that can produce them).
fn resolve_update_trigger(flag: Option<&str>, auto: bool) -> auto_update::CliUpdateTrigger {
    if let Some(flag) = flag {
        match flag.parse() {
            Ok(t) => return t,
            Err(e) => tracing::warn!("{e}; recording user_command"),
        }
    }
    if auto {
        auto_update::CliUpdateTrigger::AutoBackground
    } else {
        auto_update::CliUpdateTrigger::UserCommand
    }
}
#[tracing::instrument(level = "debug", skip_all)]
async fn run_update_command(
    check: bool,
    json: bool,
    force_reinstall: bool,
    version: Option<String>,
    channel_switch: Option<&str>,
    trigger: auto_update::CliUpdateTrigger,
    base_update_config: &UpdateConfig,
) -> Result<()> {
    if json && !check {
        anyhow::bail!("--json requires --check");
    }
    let mut update_config = base_update_config.clone();
    if check {
        if version.is_some() {
            anyhow::bail!("--version cannot be used with --check");
        }
        auto_update::apply_channel_switch(channel_switch, &mut update_config).await;
        let status = auto_update::check_update_status(&update_config).await;
        auto_update::print_update_status(&status, json)?;
        return Ok(());
    }
    if let Some(ref v) = version
        && semver::Version::parse(v).is_err()
    {
        anyhow::bail!(
            "'{}' is not a valid version. Expected semver like 0.1.150",
            v
        );
    }
    let telemetry_cfg = xai_grok_shell::config::load_agent_config_disk_only()
        .map_err(|e| tracing::warn!("grok update: telemetry init skipped (agent config: {e})"))
        .ok();
    if let Some(agent_cfg) = telemetry_cfg {
        let auth_manager =
            std::sync::Arc::new(xai_grok_login::AuthManager::new_with_proxy_base_url(
                &xai_grok_shell::util::grok_home::grok_home(),
                agent_cfg.grok_com_config.clone(),
                agent_cfg.endpoints.proxy_url(),
            ));
        xai_grok_shell::agent::init::update_telemetry_config(&agent_cfg, &auth_manager);
    }
    let result = auto_update::run_update(
        force_reinstall,
        version.as_deref(),
        channel_switch,
        &mut update_config,
        trigger,
    )
    .await;
    if let Ok(Some(installed_version)) = &result {
        signal_leaders_to_relaunch(installed_version).await;
    }
    xai_grok_telemetry::session_ctx::drain_pending(xai_grok_telemetry::session_ctx::CLI_DRAIN)
        .await;
    result?;
    Ok(())
}
/// After a successful `grok update`, ask any running leader on this machine that is older than `installed_version`
/// to relaunch onto the new binary. Best-effort and non-fatal: discovery/connect/control failures are logged and
/// skipped.
#[tracing::instrument(level = "debug", skip_all)]
async fn signal_leaders_to_relaunch(installed_version: &str) {
    for d in xai_grok_shell::leader::discover_leaders().await {
        if d.classification != xai_grok_shell::leader::LeaderDiscoveryState::Reachable {
            continue;
        }
        let Some(socket_path) = d.socket_path.clone() else {
            continue;
        };
        if let Some(ref live) = d.live_info
            && !xai_grok_shell::leader::leader_is_older_than(
                &live.leader_binary_version,
                installed_version,
            )
        {
            continue;
        }
        let client = match xai_grok_shell::leader::LeaderClient::connect(
            socket_path,
            "grok-pager-update",
            xai_grok_shell::leader::ClientMode::Stdio,
            xai_grok_shell::leader::ClientCapabilities::default(),
        )
        .await
        {
            Ok(c) => c,
            Err(e) => {
                tracing::debug!(error = %e, "Could not connect to leader to signal relaunch");
                continue;
            }
        };
        if !client.registration().supports_relaunch() {
            client.cancel();
            continue;
        }
        match client
            .send_control(xai_grok_shell::leader::ControlCommand::RelaunchForUpdate {
                to_version: installed_version.to_string(),
            })
            .await
        {
            Ok(Ok(xai_grok_shell::leader::ControlPayload::Relaunching {
                from_version,
                to_version,
                ..
            })) => {
                eprintln!("  ↻ Relaunching shared session (leader {from_version} → {to_version})…");
            }
            Ok(Ok(xai_grok_shell::leader::ControlPayload::RelaunchDeclined { reason })) => {
                tracing::debug!(%reason, "Leader declined relaunch");
            }
            Ok(Ok(_)) => {}
            Ok(Err(e)) => {
                tracing::debug!(error = %e.message, "Leader relaunch control error");
            }
            Err(e) => {
                tracing::debug!(error = %e, "Leader relaunch ack not received (leader may be exiting)");
            }
        }
        client.cancel();
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn embedded_agent_commands_heal_managed_policy_before_sandboxing() {
        for args in [
            vec!["grok"],
            vec!["grok", "dashboard"],
            vec!["grok", "models"],
            vec!["grok", "worktree", "list"],
        ] {
            let args = PagerArgs::try_parse_from(args).unwrap();
            assert!(
                command_needs_pre_sandbox_policy_heal(args.command.as_ref()),
                "{args:?}"
            );
        }
    }
    #[test]
    fn utility_commands_skip_managed_policy_heal() {
        for args in [
            vec!["grok", "inspect"],
            vec!["grok", "version"],
        ] {
            let args = PagerArgs::try_parse_from(args).unwrap();
            assert!(
                !command_needs_pre_sandbox_policy_heal(args.command.as_ref()),
                "{args:?}"
            );
        }
    }
    #[test]
    fn default_caps_the_core_count() {
        let nz = |n| NonZeroUsize::new(n).unwrap();
        assert_eq!(default_worker_threads(nz(360)), DEFAULT_MAX_WORKER_THREADS);
        assert_eq!(default_worker_threads(nz(4)), nz(4));
    }
    #[test]
    fn worker_threads_from_selects_default_or_override() {
        let nz = |n| NonZeroUsize::new(n).unwrap();
        let cores = nz(360);
        assert_eq!(
            worker_threads_from(None, cores),
            WorkerCount::Accepted(default_worker_threads(cores))
        );
        assert_eq!(
            worker_threads_from(Some("16"), cores),
            WorkerCount::Accepted(nz(16))
        );
    }
    #[test]
    fn override_in_range_is_used_without_a_notice() {
        let nz = |n| NonZeroUsize::new(n).unwrap();
        let cores = nz(360);
        assert_eq!(
            resolve_worker_override("16", cores),
            WorkerCount::Accepted(nz(16))
        );
        assert_eq!(resolve_worker_override("16", cores).notice(), None);
        assert_eq!(resolve_worker_override(" 8 ", cores).used().get(), 8);
        assert_eq!(
            resolve_worker_override("360", cores),
            WorkerCount::Accepted(cores)
        );
    }
    #[test]
    fn override_out_of_range_is_clamped_with_a_notice() {
        let nz = |n| NonZeroUsize::new(n).unwrap();
        let cores = nz(360);
        assert_eq!(
            resolve_worker_override("100000", cores),
            WorkerCount::Clamped {
                requested: 100000,
                used: cores,
                cores
            }
        );
        assert_eq!(
            resolve_worker_override("0", cores),
            WorkerCount::Clamped {
                requested: 0,
                used: nz(1),
                cores
            }
        );
        assert_eq!(
            resolve_worker_override("-1", cores),
            WorkerCount::Clamped {
                requested: -1,
                used: nz(1),
                cores
            }
        );
        assert_eq!(
            resolve_worker_override("100000", cores).notice().unwrap(),
            "grok: clamped GROK_WORKER_THREADS=100000 to 360 (valid range is 1..=360)"
        );
    }
    #[test]
    fn override_unparseable_is_ignored_with_a_notice() {
        let cores = NonZeroUsize::new(360).unwrap();
        for value in ["abc", "", "99999999999999999999999999999999999999999"] {
            let ignored = resolve_worker_override(value, cores);
            assert!(matches!(ignored, WorkerCount::Ignored { .. }), "{value}");
            assert_eq!(ignored.used(), default_worker_threads(cores), "{value}");
        }
        assert_eq!(
            resolve_worker_override("abc", cores).notice().unwrap(),
            "grok: ignoring GROK_WORKER_THREADS=\"abc\" (not a valid integer)"
        );
    }
    #[test]
    fn version_output_writer_preserves_channel_aware_contract() {
        xai_grok_version::set_full_version(env!("VERSION_WITH_COMMIT"));
        for (label, expected_suffix) in [
            (" [alpha]", " [alpha]\n"),
            (" [stable]", " [stable]\n"),
            ("", ")\n"),
        ] {
            let mut output = Vec::new();
            write_version(&mut output, label).unwrap();
            let output = String::from_utf8(output).unwrap();
            assert!(output.starts_with("grok "));
            assert!(output.contains(env!("VERSION_WITH_COMMIT")));
            assert!(output.ends_with(expected_suffix), "{output:?}");
        }
    }
    #[test]
    fn version_setup_and_doctor_are_distinct_early_intents() {
        let version = PagerArgs::try_parse_from(["prong", "--version"]).unwrap();
        assert!(version.version);
        assert!(!version.setup_guide);
        assert!(version.command.is_none());
        let short = PagerArgs::try_parse_from(["prong", "-v"]).unwrap();
        assert!(short.version);
        assert!(short.command.is_none());
        let setup = PagerArgs::try_parse_from(["prong", "--setup"]).unwrap();
        assert!(setup.setup_guide);
        assert!(!setup.version);
        assert!(setup.command.is_none());
    }
    #[cfg(all(feature = "jemalloc", unix))]
    struct TempHeapDump(std::path::PathBuf);
    #[cfg(all(feature = "jemalloc", unix))]
    impl TempHeapDump {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "grok-jemalloc-{label}-{}-{}.heap",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0)
            ));
            Self(path)
        }
        fn path(&self) -> &std::path::Path {
            &self.0
        }
        fn assert_nonempty_dump(&self) {
            let meta = std::fs::metadata(&self.0).expect("dump file missing after prof.dump");
            assert!(meta.len() > 0, "empty dump file");
        }
    }
    #[cfg(all(feature = "jemalloc", unix))]
    impl Drop for TempHeapDump {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    #[cfg(all(feature = "jemalloc", unix))]
    fn require_opt_prof() -> bool {
        if jemalloc_prof_available() {
            return true;
        }
        eprintln!(
            "skip jemalloc prof checks: opt.prof false \
             (release-dist static conf, or MALLOC_CONF=prof:true,prof_active:false,lg_prof_sample={})",
            xai_grok_shell::heap_profile::LG_PROF_SAMPLE
        );
        false
    }
    #[cfg(all(feature = "jemalloc", unix))]
    fn assert_prof_active(expected: bool) {
        assert_eq!(jemalloc_read_prof_active(), Some(expected));
    }
    /// Restores process-global `prof.active` on drop (panic-safe for serial tests).
    #[cfg(all(feature = "jemalloc", unix))]
    struct ProfActiveGuard {
        previous: bool,
    }
    #[cfg(all(feature = "jemalloc", unix))]
    impl ProfActiveGuard {
        fn set(active: bool) -> Self {
            let previous = jemalloc_read_prof_active().unwrap_or(false);
            assert!(
                jemalloc_set_prof_active(active),
                "failed to set prof.active={active}"
            );
            Self { previous }
        }
    }
    #[cfg(all(feature = "jemalloc", unix))]
    impl Drop for ProfActiveGuard {
        fn drop(&mut self) {
            let _ = jemalloc_set_prof_active(self.previous);
        }
    }
    #[cfg(all(feature = "jemalloc", unix))]
    fn assert_stats_sane(stats: xai_grok_shell::heap_profile::JemallocStats) {
        assert!(stats.allocated > 0, "allocated={}", stats.allocated);
        assert!(stats.resident > 0, "resident={}", stats.resident);
        assert!(
            stats.resident >= stats.allocated,
            "resident {} < allocated {}",
            stats.resident,
            stats.allocated
        );
    }
    #[cfg(all(feature = "jemalloc", unix))]
    #[test]
    #[serial_test::serial(jemalloc_heap_profile)]
    fn jemalloc_stats_readable_after_epoch() {
        assert_stats_sane(jemalloc_heap_stats().expect("stats readable"));
    }
    #[cfg(all(feature = "jemalloc", unix))]
    #[test]
    #[serial_test::serial(jemalloc_heap_profile)]
    fn jemalloc_prof_active_round_trip_and_dump() {
        if !require_opt_prof() {
            return;
        }
        assert_prof_active(false);
        {
            let _guard = ProfActiveGuard::set(true);
            assert_prof_active(true);
        }
        assert_prof_active(false);
        let dump = TempHeapDump::new("direct");
        jemalloc_dump_to_path(dump.path()).expect("prof.dump");
        dump.assert_nonempty_dump();
    }
    #[cfg(all(feature = "jemalloc", unix))]
    #[test]
    #[serial_test::serial(jemalloc_heap_profile)]
    fn jemalloc_dump_rejects_interior_nul_path() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        use std::path::Path;
        if !require_opt_prof() {
            return;
        }
        let path = Path::new(OsStr::from_bytes(b"/tmp/grok-jemalloc-\0.heap"));
        let err = jemalloc_dump_to_path(path).expect_err("interior NUL must fail");
        assert!(
            err.to_ascii_lowercase().contains("nul"),
            "unexpected error: {err}"
        );
    }
    #[cfg(all(feature = "jemalloc", unix))]
    #[test]
    #[serial_test::serial(jemalloc_heap_profile)]
    fn install_heap_profile_hooks_wires_shell_apis() {
        install_heap_profile_hooks();
        assert_stats_sane(
            xai_grok_shell::heap_profile::stats().expect("shell stats after install"),
        );
        if !require_opt_prof() {
            assert!(!xai_grok_shell::heap_profile::prof_available());
            return;
        }
        assert!(xai_grok_shell::heap_profile::prof_available());
        assert_prof_active(false);
        {
            let _guard = ProfActiveGuard::set(true);
            assert_prof_active(true);
            assert!(xai_grok_shell::heap_profile::set_prof_active(true));
            assert_prof_active(true);
        }
        assert_prof_active(false);
        assert!(xai_grok_shell::heap_profile::set_prof_active(false));
        assert_prof_active(false);
        let dump = TempHeapDump::new("shell");
        xai_grok_shell::heap_profile::dump_to_path(dump.path()).expect("shell dump");
        dump.assert_nonempty_dump();
    }
    #[cfg(unix)]
    #[test]
    fn is_managed_install_matches_only_the_bin_grok_target() {
        let home =
            std::env::temp_dir().join(format!("grok-pager-managed-install-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join("bin")).unwrap();
        std::fs::create_dir_all(home.join("downloads")).unwrap();
        assert!(!is_managed_install(
            Some(home.join("bin").join("grok")),
            &home
        ));
        assert!(!is_managed_install(None, &home));
        assert!(!is_managed_install(
            Some(home.join("bin").join("grok")),
            std::path::Path::new("")
        ));
        let target = home.join("downloads").join("grok-1.2.3");
        std::fs::write(&target, b"binary").unwrap();
        std::os::unix::fs::symlink(&target, home.join("bin").join("grok")).unwrap();
        assert!(is_managed_install(
            Some(home.join("bin").join("grok")),
            &home
        ));
        assert!(is_managed_install(Some(target.clone()), &home));
        let pinned = home.join("bin").join("grok-9.9.9");
        std::fs::write(&pinned, b"binary").unwrap();
        assert!(!is_managed_install(Some(pinned), &home));
        let _ = std::fs::remove_dir_all(&home);
    }
    /// Pins the gate composition; a dropped conjunct fails its named case.
    #[test]
    fn stdio_auto_update_requires_direct_stdio_enabled_and_managed() {
        assert!(stdio_auto_update_enabled(true, false, true, true));
        assert!(
            !stdio_auto_update_enabled(true, true, true, true),
            "leader bridge"
        );
        assert!(
            !stdio_auto_update_enabled(false, false, true, true),
            "non-stdio"
        );
        assert!(
            !stdio_auto_update_enabled(true, false, false, true),
            "updates off"
        );
        assert!(
            !stdio_auto_update_enabled(true, false, true, false),
            "pinned binary"
        );
    }
    use clap::Parser as _;
    /// `grok dashboard` flags the startup hook without forcing leader mode.
    /// The dashboard is independent of leader mode, so the launch keeps whatever leader setting the user (or config) chose.
    #[serial_test::serial(GROK_AGENT_DASHBOARD)]
    #[test]
    fn dashboard_subcommand_flags_startup_without_forcing_leader() {
        let mut args = PagerArgs::try_parse_from(["grok", "dashboard"]).unwrap();
        assert!(!args.leader, "fixture: no explicit --leader");
        flag_dashboard_at_startup_if_requested(&mut args).unwrap();
        assert!(!args.leader, "dashboard must NOT force leader mode");
        assert!(
            args.command.is_none(),
            "soft subcommand must be consumed so the interactive path runs",
        );
        assert_eq!(
            std::env::var("GROK_OPEN_DASHBOARD_AT_STARTUP").as_deref(),
            Ok("1"),
            "startup hook flag must be set",
        );
        unsafe { std::env::remove_var("GROK_OPEN_DASHBOARD_AT_STARTUP") };
    }
    /// `grok dashboard --no-leader` is allowed.
    /// The dashboard does not require a leader, so the combination launches into the dashboard in non-leader mode.
    #[serial_test::serial(GROK_AGENT_DASHBOARD)]
    #[test]
    fn dashboard_subcommand_allows_no_leader() {
        let mut args = PagerArgs::try_parse_from(["grok", "--no-leader", "dashboard"]).unwrap();
        flag_dashboard_at_startup_if_requested(&mut args)
            .expect("--no-leader + dashboard must be allowed");
        assert!(args.no_leader, "--no-leader must be preserved");
        assert!(!args.leader, "dashboard must not force leader mode");
        assert!(
            args.command.is_none(),
            "soft subcommand must be consumed so the interactive path runs",
        );
        assert_eq!(
            std::env::var("GROK_OPEN_DASHBOARD_AT_STARTUP").as_deref(),
            Ok("1"),
            "startup hook flag must be set",
        );
        unsafe { std::env::remove_var("GROK_OPEN_DASHBOARD_AT_STARTUP") };
    }
    /// `GROK_AGENT_DASHBOARD=0` disables the feature; the subcommand must error visibly before the TUI starts.
    #[serial_test::serial(GROK_AGENT_DASHBOARD)]
    #[test]
    fn dashboard_subcommand_errors_when_disabled() {
        unsafe { std::env::set_var("GROK_AGENT_DASHBOARD", "0") };
        let mut args = PagerArgs::try_parse_from(["grok", "dashboard"]).unwrap();
        let result = flag_dashboard_at_startup_if_requested(&mut args);
        unsafe { std::env::remove_var("GROK_AGENT_DASHBOARD") };
        let err = result.expect_err("disabled dashboard must error");
        assert!(err.to_string().contains("disabled"), "got: {err}");
        assert!(
            std::env::var("GROK_OPEN_DASHBOARD_AT_STARTUP").is_err(),
            "failure path must not flag the startup hook",
        );
    }
    #[test]
    fn workspace_command_gate_resolution() {
        use xai_grok_shell::util::config::RemoteSettings;
        let on = RemoteSettings {
            workspace_command_enabled: Some(true),
            ..RemoteSettings::default()
        };
        let off = RemoteSettings::default();
        assert_eq!(
            workspace_command_gate(None, Some(&on)),
            WorkspaceGate::Enabled
        );
        assert_eq!(
            workspace_command_gate(None, Some(&off)),
            WorkspaceGate::Disabled
        );
        assert_eq!(workspace_command_gate(None, None), WorkspaceGate::Unknown);
        assert_eq!(
            workspace_command_gate(Some(true), Some(&off)),
            WorkspaceGate::Enabled
        );
        assert_eq!(
            workspace_command_gate(Some(true), None),
            WorkspaceGate::Enabled
        );
        assert_eq!(
            workspace_command_gate(Some(false), Some(&on)),
            WorkspaceGate::Disabled
        );
        assert_eq!(
            workspace_command_gate(Some(false), None),
            WorkspaceGate::Disabled
        );
    }
    #[serial_test::serial(GROK_WORKSPACE_COMMAND)]
    #[test]
    fn workspace_command_env_override_parsing() {
        unsafe { std::env::remove_var("GROK_WORKSPACE_COMMAND") };
        assert_eq!(workspace_command_env_override(), None);
        unsafe { std::env::set_var("GROK_WORKSPACE_COMMAND", "1") };
        assert_eq!(workspace_command_env_override(), Some(true));
        unsafe { std::env::set_var("GROK_WORKSPACE_COMMAND", "off") };
        assert_eq!(workspace_command_env_override(), Some(false));
        unsafe { std::env::remove_var("GROK_WORKSPACE_COMMAND") };
    }
    fn multi_thread_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("build runtime")
    }
    #[test]
    fn run_and_shutdown_is_fast_without_blocking_work() {
        use std::time::{Duration, Instant};
        let runtime = multi_thread_runtime();
        let grace = Duration::from_secs(5);
        let start = Instant::now();
        let out = run_and_shutdown(runtime, async { 42_u32 }, grace);
        let elapsed = start.elapsed();
        assert_eq!(out, 42, "must pass the future's output through");
        assert!(
            elapsed < grace,
            "clean teardown took {elapsed:?}; grace must be a ceiling, not a floor",
        );
    }
}
