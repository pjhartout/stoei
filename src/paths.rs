use std::env;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

pub const JOURNAL_TEMP_PREFIX: &str = "jobs-";
pub const JOURNAL_TEMP_SUFFIX: &str = ".tmp";
const STALE_TMP_AGE: Duration = Duration::from_secs(60 * 60);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LegacyCleanup {
    pub removed_legacy_logs: bool,
    pub removed_stale_temps: usize,
    pub errors: Vec<String>,
}

impl LegacyCleanup {
    pub fn summary(&self) -> Option<String> {
        let noun = if self.removed_stale_temps == 1 {
            "file"
        } else {
            "files"
        };
        match (self.removed_legacy_logs, self.removed_stale_temps) {
            (true, 0) => Some("cleared legacy logs".into()),
            (true, n) => Some(format!(
                "cleared legacy logs and {n} stale journal temp {noun}"
            )),
            (false, n) if n > 0 => Some(format!("cleared {n} stale journal temp {noun}")),
            _ => None,
        }
    }
}

fn nonempty(name: &str) -> Option<OsString> {
    env::var_os(name).filter(|value| !value.is_empty())
}

fn home() -> Result<PathBuf, String> {
    nonempty("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| "cannot resolve home directory".to_owned())
}

pub fn config() -> Result<PathBuf, String> {
    if let Some(path) = nonempty("STOEI_CONFIG_DIR") {
        return Ok(PathBuf::from(path).join("config.yaml"));
    }
    let base = match nonempty("XDG_CONFIG_HOME") {
        Some(path) => PathBuf::from(path),
        None => home()?.join(".config"),
    };
    Ok(base.join("stoei/config.yaml"))
}

pub fn data_dir() -> Result<PathBuf, String> {
    let base = match nonempty("XDG_DATA_HOME") {
        Some(path) => PathBuf::from(path),
        None => home()?.join(".local/share"),
    };
    Ok(base.join("stoei"))
}

pub fn journal() -> Result<PathBuf, String> {
    Ok(data_dir()?.join("jobs.jsonl"))
}

pub fn cache() -> Result<PathBuf, String> {
    let base = match nonempty("XDG_CACHE_HOME") {
        Some(path) => PathBuf::from(path),
        None => home()?.join(".cache"),
    };
    Ok(base.join("stoei/latest-release"))
}

pub fn cleanup_legacy_logs(data_dir: &Path) -> LegacyCleanup {
    cleanup_legacy_logs_at(data_dir, SystemTime::now(), STALE_TMP_AGE)
}

pub fn cleanup_legacy_logs_at(
    data_dir: &Path,
    now: SystemTime,
    min_tmp_age: Duration,
) -> LegacyCleanup {
    let mut outcome = LegacyCleanup::default();
    let logs_dir = data_dir.join("logs");
    match fs::symlink_metadata(&logs_dir) {
        Ok(meta) if !meta.file_type().is_symlink() && meta.file_type().is_dir() => {
            match fs::remove_dir_all(&logs_dir) {
                Ok(()) => outcome.removed_legacy_logs = true,
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => outcome
                    .errors
                    .push(format!("{}: {err}", logs_dir.display())),
            }
        }
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => outcome
            .errors
            .push(format!("{}: {err}", logs_dir.display())),
    }
    let entries = match fs::read_dir(data_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return outcome,
        Err(err) => {
            outcome
                .errors
                .push(format!("{}: {err}", data_dir.display()));
            return outcome;
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => {
                outcome
                    .errors
                    .push(format!("{}: {err}", data_dir.display()));
                continue;
            }
        };
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !(name.starts_with(JOURNAL_TEMP_PREFIX) && name.ends_with(JOURNAL_TEMP_SUFFIX)) {
            continue;
        }
        let path = entry.path();
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => {
                outcome.errors.push(format!("{}: {err}", path.display()));
                continue;
            }
        };
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            continue;
        }
        if !min_tmp_age.is_zero() {
            let Ok(modified) = meta.modified() else {
                continue;
            };
            if now.duration_since(modified).unwrap_or(Duration::ZERO) < min_tmp_age {
                continue;
            }
        }
        match fs::remove_file(&path) {
            Ok(()) => outcome.removed_stale_temps += 1,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => outcome.errors.push(format!("{}: {err}", path.display())),
        }
    }
    outcome
}

#[cfg(test)]
mod tests {
    use std::fs::FileTimes;
    use std::os::unix::fs::symlink;
    use std::time::UNIX_EPOCH;

    use super::*;

    fn fixed_time() -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(1_700_000_000)
    }

    #[test]
    fn cleanup_removes_legacy_logs_and_only_stale_journal_temps() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("stoei");
        let now = fixed_time();
        let empty = cleanup_legacy_logs_at(&data, now, STALE_TMP_AGE);
        assert_eq!(empty, LegacyCleanup::default());
        assert_eq!(empty.summary(), None);

        fs::create_dir_all(data.join("logs")).unwrap();
        fs::write(data.join("logs/stoei_2026-06-23.log"), "old log").unwrap();
        fs::write(data.join("jobs.jsonl"), "{\"ID\":\"1\"}\n").unwrap();

        let stale = data.join("jobs-stale.tmp");
        let fresh = data.join("jobs-fresh.tmp");
        let old_time = now - Duration::from_secs(7200);
        fs::File::create(&stale)
            .unwrap()
            .set_times(FileTimes::new().set_modified(old_time))
            .unwrap();
        fs::File::create(&fresh)
            .unwrap()
            .set_times(FileTimes::new().set_modified(now))
            .unwrap();

        let first = cleanup_legacy_logs_at(&data, now, STALE_TMP_AGE);
        assert!(first.removed_legacy_logs);
        assert_eq!(first.removed_stale_temps, 1);
        assert!(first.errors.is_empty());
        assert_eq!(
            first.summary().as_deref(),
            Some("cleared legacy logs and 1 stale journal temp file")
        );
        assert!(!data.join("logs").exists());
        assert!(!stale.exists());
        assert!(fresh.exists());
        assert!(data.join("jobs.jsonl").exists());

        assert_eq!(
            cleanup_legacy_logs_at(&data, now, STALE_TMP_AGE),
            LegacyCleanup::default()
        );
        let forced = cleanup_legacy_logs_at(&data, now, Duration::ZERO);
        assert!(!forced.removed_legacy_logs);
        assert_eq!(forced.removed_stale_temps, 1);
        assert_eq!(
            forced.summary().as_deref(),
            Some("cleared 1 stale journal temp file")
        );
        assert!(!fresh.exists());
    }

    #[test]
    fn cleanup_does_not_follow_or_delete_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("stoei");
        let outside = dir.path().join("outside");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("keep.txt"), "keep").unwrap();
        symlink(&outside, data.join("logs")).unwrap();
        symlink(outside.join("keep.txt"), data.join("jobs-link.tmp")).unwrap();

        let outcome = cleanup_legacy_logs_at(&data, fixed_time(), Duration::ZERO);
        assert_eq!(outcome, LegacyCleanup::default());
        assert!(outside.join("keep.txt").exists());
        assert!(fs::symlink_metadata(data.join("logs")).is_ok());
        assert!(fs::symlink_metadata(data.join("jobs-link.tmp")).is_ok());
    }
}
