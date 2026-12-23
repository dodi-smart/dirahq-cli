//! `dirad` — the resident Dira daemon binary.
//!
//! All the wiring lives in the [`dirad`] library crate so integration tests can
//! stand up the same daemon; this binary just initializes tracing and calls
//! [`dirad::run`].
//!
//! On windows this is a windows-subsystem binary (DIRASH-0048). A console binary
//! launched by Task Scheduler or the Run key gets a console window of its own,
//! which stayed open and empty for as long as the daemon ran (every logon, and
//! after every `dira update`), and closing it shut the daemon down. A
//! windows-subsystem process never gets one. It logs to a file anyway.
#![cfg_attr(windows, windows_subsystem = "windows")]

fn main() -> anyhow::Result<()> {
    // Children (git, plugin scripts, the background updater) must not hold
    // whatever handles this process was started with.
    dira_core::process::disinherit_std_handles();
    // How a service manager says which instance this is. Before anything resolves
    // a path, and while the process is single-threaded. In the environment so the
    // children (`dira update --auto`, plugin scripts) belong to it too.
    if let Some(name) = instance_arg(std::env::args().skip(1)) {
        std::env::set_var(dira_core::instance::ENV_INSTANCE, name);
    }
    // The daemon takes no other real CLI args, but answer `--version`/`-V` directly so
    // it can be inspected the same way as `dira` (e.g. by a service script).
    if std::env::args()
        .skip(1)
        .any(|a| a == "--version" || a == "-V")
    {
        // A windows-subsystem process starts with no console. Borrow the
        // terminal's, only on this path: attaching on a normal start would tie
        // the daemon to whatever console launched it, and closing that console
        // would then stop the daemon.
        #[cfg(windows)]
        unsafe {
            windows_sys::Win32::System::Console::AttachConsole(
                windows_sys::Win32::System::Console::ATTACH_PARENT_PROCESS,
            );
        }
        println!(
            "dirad {} (schema {})",
            env!("CARGO_PKG_VERSION"),
            dira_contract::SCHEMA_VERSION
        );
        return Ok(());
    }

    // On windows the daemon is spawned with all three stdio handles nulled and
    // no console, so anything written to stdout goes nowhere — which is why a
    // days-long capture outage left nothing to diagnose. Log to a size-capped
    // file there (and anywhere `DIRA_LOG_DIR` asks). macOS keeps stdout because
    // the launchd plist already redirects it; Linux keeps it for journald.
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| "dirad=info,warn".into());
    match dirad::logfile::log_dir().and_then(|d| dirad::logfile::RollingLog::open(&d).ok()) {
        Some(log) => tracing_subscriber::fmt()
            .with_env_filter(filter)
            // No SGR escapes in a file nobody is going to `cat` with a pager.
            .with_ansi(false)
            .with_writer(std::sync::Mutex::new(log))
            .init(),
        None => tracing_subscriber::fmt().with_env_filter(filter).init(),
    }

    // Resolve the system local UTC offset while the process is still single-threaded
    // — before building the multithreaded tokio runtime. `current_local_offset()`
    // errors once other threads exist, so this MUST run first for `report_local_day`
    // to resolve a real local day boundary instead of always falling back to UTC.
    dirad::init_local_offset();

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(dirad::run())
}

/// The value of `--instance <name>` or `--instance=<name>`. A missing value
/// becomes a name that is never valid, so a broken unit file fails to start
/// instead of starting the default instance.
fn instance_arg(mut args: impl Iterator<Item = String>) -> Option<String> {
    while let Some(arg) = args.next() {
        if arg == "--instance" {
            return Some(args.next().filter(|v| !v.is_empty()).unwrap_or("?".into()));
        }
        if let Some(v) = arg.strip_prefix("--instance=") {
            return Some(if v.is_empty() { "?".into() } else { v.into() });
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_instance_argument_is_read_and_a_missing_value_is_not_the_default() {
        let arg = |a: &[&str]| instance_arg(a.iter().map(|s| s.to_string()));
        assert_eq!(arg(&["--instance", "dev"]).as_deref(), Some("dev"));
        assert_eq!(arg(&["--instance=dev"]).as_deref(), Some("dev"));
        assert_eq!(arg(&[]), None);
        for broken in [&["--instance"][..], &["--instance="], &["--instance", ""]] {
            let got = arg(broken).unwrap();
            assert!(dira_core::instance::Instance::parse(&got).is_err());
        }
    }
}
