mod preview;

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::{Arc, atomic::AtomicBool};
use std::time::{Duration, SystemTime};

use stoei::{VERSION, config, engine, paths, update};

fn usage() -> &'static str {
    "stoei — a terminal UI for monitoring Slurm jobs\n\nUsage:\n  stoei                launch the TUI\n  stoei update         replace this binary with the latest release\n  stoei preview-update show a sample update notice\n  stoei reset          clear the persistent job journal and legacy logs\n  stoei version        print the version"
}

fn reset(path: &Path) -> Result<(), String> {
    reset_at(path, SystemTime::now(), &mut std::io::stderr())
}

fn reset_at(path: &Path, now: SystemTime, warnings: &mut impl Write) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|err| err.to_string())?;
    }
    let lock_path = path.with_file_name(format!(
        "{}.lock",
        path.file_name()
            .ok_or("invalid journal path")?
            .to_string_lossy()
    ));
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(lock_path)
        .map_err(|err| err.to_string())?;
    lock.lock().map_err(|err| err.to_string())?;
    for path in [
        path.to_path_buf(),
        path.with_file_name("sacct-reconcile.stamp"),
    ] {
        match fs::remove_file(path) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.to_string()),
        }
    }
    if let Some(parent) = path.parent() {
        let cleanup = paths::cleanup_legacy_logs_at(parent, now, Duration::ZERO);
        for error in cleanup.errors {
            let _ = writeln!(warnings, "stoei: warning: legacy cleanup: {error}");
        }
    }
    Ok(())
}

fn start() -> Result<(), String> {
    let config_path = paths::config()?;
    let (config, error) = match config::load_file(&config_path) {
        Ok(config) => (config, None),
        Err(error) => (config::Config::default(), Some(error)),
    };
    engine::run(config, config_path, paths::journal()?, error)
}

struct UpdateSignals(Vec<signal_hook::SigId>);

impl Drop for UpdateSignals {
    fn drop(&mut self) {
        for signal in self.0.drain(..) {
            signal_hook::low_level::unregister(signal);
        }
    }
}

fn update_command() -> Result<(), String> {
    let cancelled = Arc::new(AtomicBool::new(false));
    let _signals = {
        use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
        let mut signals = UpdateSignals(Vec::with_capacity(3));
        for signal in [SIGINT, SIGTERM, SIGHUP] {
            signals.0.push(
                signal_hook::flag::register(signal, Arc::clone(&cancelled))
                    .map_err(|err| err.to_string())?,
            );
        }
        signals
    };
    update::run_with_cancel(VERSION, &mut std::io::stdout(), &cancelled)
}

fn main() -> std::process::ExitCode {
    let result = match std::env::args().nth(1).as_deref() {
        Some(update::HTTP_HELPER_COMMAND) => update::run_http_helper(
            &std::env::args().skip(2).collect::<Vec<_>>(),
            &mut std::io::stdout(),
        ),
        Some("--version" | "-v" | "version") => {
            println!("stoei {VERSION}");
            Ok(())
        }
        Some("--help" | "-h" | "help") => {
            println!("{}", usage());
            Ok(())
        }
        Some("reset") => paths::journal()
            .and_then(|path| reset(&path))
            .map(|()| println!("stoei: cleared the job journal")),
        Some("update") => update_command(),
        Some("preview-update") => preview::update_notice(),
        Some(command) => {
            eprintln!("stoei: unknown command {command:?}\n\n{}", usage());
            return std::process::ExitCode::from(2);
        }
        None => start(),
    };
    match result {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("stoei: {err}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::UNIX_EPOCH;

    use super::*;

    #[test]
    fn reset_clears_journal_stamp_legacy_logs_and_temp_files() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("stoei");
        let journal = data.join("jobs.jsonl");
        let stamp = data.join("sacct-reconcile.stamp");
        let temp = data.join("jobs-inprogress.tmp");
        fs::create_dir_all(data.join("logs")).unwrap();
        fs::write(&journal, "{\"ID\":\"1\"}\n").unwrap();
        fs::write(&stamp, "").unwrap();
        fs::write(&temp, "partial").unwrap();
        fs::write(data.join("logs/stoei_2026-06-23.log"), "old").unwrap();

        let now = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let mut warnings = Vec::new();
        reset_at(&journal, now, &mut warnings).unwrap();
        assert!(warnings.is_empty());
        assert!(!journal.exists());
        assert!(!stamp.exists());
        assert!(!temp.exists());
        assert!(!data.join("logs").exists());
    }
}
