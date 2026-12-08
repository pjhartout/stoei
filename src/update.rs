use std::fs;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use flate2::read::GzDecoder;
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::paths;

mod http;

pub const HTTP_HELPER_COMMAND: &str = http::COMMAND;

const REPO: &str = "pjhartout/stoei";
const MAX_ARCHIVE: u64 = 256 * 1024 * 1024;
const MAX_CACHE_BYTES: u64 = 4096;

#[derive(Clone)]
pub struct ReleaseClient {
    pub api_base: String,
    pub download_base: String,
}

impl Default for ReleaseClient {
    fn default() -> Self {
        Self {
            api_base: "https://api.github.com".into(),
            download_base: "https://github.com".into(),
        }
    }
}

pub fn semver(version: &str) -> Option<[u64; 3]> {
    let mut parts = version.trim().trim_start_matches('v').split('.');
    let out = [
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
    ];
    parts.next().is_none().then_some(out)
}

pub fn is_newer(current: &str, latest: &str) -> bool {
    match (semver(current), semver(latest)) {
        (Some(current), Some(latest)) => latest > current,
        _ => false,
    }
}

pub fn asset_name(tag: &str, os: &str, arch: &str) -> Result<String, String> {
    if semver(tag).is_none() {
        return Err("invalid release tag".into());
    }
    if os != "linux" {
        return Err(format!("unsupported OS: {os}"));
    }
    let arch = match arch {
        "x86_64" | "amd64" => "amd64",
        "aarch64" | "arm64" => "arm64",
        _ => return Err(format!("unsupported architecture: {arch}")),
    };
    Ok(format!(
        "stoei_{}_linux_{arch}.tar.gz",
        tag.trim_start_matches('v')
    ))
}

pub fn run_http_helper(arguments: &[String], output: &mut impl Write) -> Result<(), String> {
    http::helper(arguments, output)
}

impl ReleaseClient {
    pub fn latest(&self) -> Result<String, String> {
        self.latest_with_cancel(&AtomicBool::new(false))
    }

    pub fn latest_with_cancel(&self, cancelled: &AtomicBool) -> Result<String, String> {
        let helper = std::env::current_exe().map_err(|err| err.to_string())?;
        self.latest_with_helper(&helper, cancelled)
    }

    /// Uses an explicit stoei executable so embedders can keep HTTP work in its helper process.
    pub fn latest_with_helper(
        &self,
        helper: &Path,
        cancelled: &AtomicBool,
    ) -> Result<String, String> {
        #[derive(Deserialize)]
        struct Release {
            tag_name: String,
        }
        let url = format!("{}/repos/{REPO}/releases/latest", self.api_base);
        let body = http::fetch(
            helper,
            &url,
            Duration::from_secs(10),
            1024 * 1024,
            cancelled,
        )?;
        let release: Release = serde_json::from_slice(&body).map_err(|err| err.to_string())?;
        if semver(&release.tag_name).is_none() {
            return Err("release lookup: invalid tag".into());
        }
        Ok(release.tag_name)
    }

    pub fn latest_cached(&self) -> Result<String, String> {
        self.latest_cached_with_cancel(&AtomicBool::new(false))
    }

    pub fn latest_cached_with_cancel(&self, cancelled: &AtomicBool) -> Result<String, String> {
        if cancelled.load(Ordering::Relaxed) {
            return Err("HTTP request cancelled".into());
        }
        let now = chrono::Utc::now().timestamp();
        let result = match paths::cache() {
            Ok(path) => cached_lookup(&path, now, || self.latest_with_cancel(cancelled)),
            Err(_) => self.latest_with_cancel(cancelled),
        };
        if cancelled.load(Ordering::Relaxed) {
            Err("HTTP request cancelled".into())
        } else {
            result
        }
    }

    pub fn apply(&self, tag: &str, destination: &Path) -> Result<(), String> {
        self.apply_with_cancel(tag, destination, &AtomicBool::new(false))
    }

    pub fn apply_with_cancel(
        &self,
        tag: &str,
        destination: &Path,
        cancelled: &AtomicBool,
    ) -> Result<(), String> {
        let helper = std::env::current_exe().map_err(|err| err.to_string())?;
        self.apply_with_helper(tag, destination, &helper, cancelled)
    }

    pub fn apply_with_helper(
        &self,
        tag: &str,
        destination: &Path,
        helper: &Path,
        cancelled: &AtomicBool,
    ) -> Result<(), String> {
        let name = asset_name(tag, std::env::consts::OS, std::env::consts::ARCH)?;
        let base = format!("{}/{REPO}/releases/download/{tag}/", self.download_base);
        let archive = http::fetch(
            helper,
            &(base.clone() + &name),
            Duration::from_secs(300),
            MAX_ARCHIVE,
            cancelled,
        )?;
        let checksums = http::fetch(
            helper,
            &(base + "checksums.txt"),
            Duration::from_secs(10),
            1024 * 1024,
            cancelled,
        )?;
        let want = checksum_for(&String::from_utf8_lossy(&checksums), &name)?;
        let got = format!("{:x}", Sha256::digest(&archive));
        if got != want {
            return Err(format!(
                "checksum mismatch for {name}: got {got} want {want}"
            ));
        }
        let binary = extract_binary(&archive)?;
        if cancelled.load(Ordering::Relaxed) {
            return Err("HTTP request cancelled".into());
        }
        replace_binary(destination, &binary)
    }
}

pub fn cached_lookup(
    path: &Path,
    now: i64,
    lookup: impl FnOnce() -> Result<String, String>,
) -> Result<String, String> {
    match lookup() {
        Ok(tag) => {
            let _ = write_cached_tag(path, &tag, now);
            Ok(tag)
        }
        Err(err) => read_cached_tag(path).ok_or(err),
    }
}

fn write_cached_tag(path: &Path, tag: &str, now: i64) -> std::io::Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    writeln!(file, "{tag} {now}")?;
    file.persist(path)?;
    Ok(())
}

fn read_cached_tag(path: &Path) -> Option<String> {
    let mut raw = String::new();
    fs::File::open(path)
        .ok()?
        .take(MAX_CACHE_BYTES + 1)
        .read_to_string(&mut raw)
        .ok()?;
    if raw.len() as u64 > MAX_CACHE_BYTES {
        return None;
    }
    let tag = raw.split_whitespace().next()?;
    semver(tag).map(|_| tag.to_owned())
}

pub fn checksum_for(checksums: &str, name: &str) -> Result<String, String> {
    for line in checksums.lines() {
        let fields: Vec<_> = line.split_whitespace().take(3).collect();
        if fields.len() == 2 && fields[1] == name {
            let digest = fields[0];
            if digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return Ok(digest.to_ascii_lowercase());
            }
            return Err(format!("invalid checksum for {name}"));
        }
    }
    Err(format!("no checksum for {name}"))
}

pub fn extract_binary(archive: &[u8]) -> Result<Vec<u8>, String> {
    let mut archive = tar::Archive::new(GzDecoder::new(archive));
    for entry in archive.entries().map_err(|err| err.to_string())?.take(1024) {
        let mut entry = entry.map_err(|err| err.to_string())?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let path = entry.path().map_err(|err| err.to_string())?;
        if path.file_name().is_some_and(|name| name == "stoei") {
            if entry.size() > MAX_ARCHIVE {
                return Err("binary exceeds size limit".into());
            }
            let mut binary = Vec::new();
            entry
                .by_ref()
                .take(MAX_ARCHIVE + 1)
                .read_to_end(&mut binary)
                .map_err(|err| err.to_string())?;
            if binary.is_empty() || binary.len() as u64 > MAX_ARCHIVE {
                return Err("invalid binary size".into());
            }
            return Ok(binary);
        }
    }
    Err("stoei binary not found in archive".into())
}

pub fn replace_binary(destination: &Path, binary: &[u8]) -> Result<(), String> {
    let parent = destination.parent().ok_or("binary path has no parent")?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent).map_err(|err| err.to_string())?;
    temporary.write_all(binary).map_err(|err| err.to_string())?;
    {
        use std::os::unix::fs::PermissionsExt;
        temporary
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o755))
            .map_err(|err| err.to_string())?;
    }
    temporary
        .as_file()
        .sync_all()
        .map_err(|err| err.to_string())?;
    temporary
        .persist(destination)
        .map_err(|err| err.to_string())?;
    Ok(())
}

pub fn run(current: &str, output: &mut impl Write) -> Result<(), String> {
    run_with_cancel(current, output, &AtomicBool::new(false))
}

pub fn run_with_cancel(
    current: &str,
    output: &mut impl Write,
    cancelled: &AtomicBool,
) -> Result<(), String> {
    let result = apply_update(current, output, cancelled);
    if !cancelled.load(Ordering::Relaxed) {
        let cleanup_result = clean_legacy_logs_for_update(output);
        if result.is_ok() {
            cleanup_result?;
        }
    }
    result
}

fn apply_update(
    current: &str,
    output: &mut impl Write,
    cancelled: &AtomicBool,
) -> Result<(), String> {
    let client = ReleaseClient::default();
    let latest = client.latest_with_cancel(cancelled)?;
    writeln!(output, "current {current} → latest {latest}").map_err(|err| err.to_string())?;
    if semver(current).is_some() && !is_newer(current, &latest) {
        writeln!(output, "already up to date").map_err(|err| err.to_string())?;
        return Ok(());
    }
    let executable = std::env::current_exe()
        .and_then(fs::canonicalize)
        .map_err(|err| err.to_string())?;
    client.apply_with_cancel(&latest, &executable, cancelled)?;
    writeln!(output, "updated {} ✓ checksum", executable.display()).map_err(|err| err.to_string())
}

fn clean_legacy_logs_for_update(output: &mut impl Write) -> Result<(), String> {
    let Ok(data_dir) = paths::data_dir() else {
        return Ok(());
    };
    report_legacy_cleanup(&paths::cleanup_legacy_logs(&data_dir), output)
}

fn report_legacy_cleanup(
    outcome: &paths::LegacyCleanup,
    output: &mut impl Write,
) -> Result<(), String> {
    if let Some(summary) = outcome.summary() {
        writeln!(output, "{summary}").map_err(|err| err.to_string())?;
    }
    for error in &outcome.errors {
        writeln!(output, "warning: could not clean legacy files: {error}")
            .map_err(|err| err.to_string())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs::FileTimes;
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;

    #[test]
    fn version_and_assets_remain_compatible() {
        assert!(is_newer("0.9.0", "v0.10.0"));
        assert!(!is_newer("dev", "v1.0.0"));
        assert!(!is_newer("1.0.0", "v1.0.0"));
        assert_eq!(
            asset_name("v1.2.3", "linux", "x86_64").unwrap(),
            "stoei_1.2.3_linux_amd64.tar.gz"
        );
        assert_eq!(
            asset_name("v1.2.3", "linux", "aarch64").unwrap(),
            "stoei_1.2.3_linux_arm64.tar.gz"
        );
        assert!(asset_name("../latest", "linux", "x86_64").is_err());
        assert!(asset_name("v1.2.3", "windows", "x86_64").is_err());
        assert!(asset_name("v1.2.3", "macos", "aarch64").is_err());
        assert!(asset_name("v1.2.3", "darwin", "x86_64").is_err());
        assert!(asset_name("v1.2.3", "linux", "powerpc64le").is_err());
    }

    #[test]
    fn cancelled_release_checks_skip_helpers_and_cache_fallback() {
        let client = ReleaseClient {
            api_base: "http://127.0.0.1:1".into(),
            download_base: "http://127.0.0.1:1".into(),
        };
        let cancelled = AtomicBool::new(true);
        assert_eq!(
            client.latest_with_cancel(&cancelled),
            Err("HTTP request cancelled".into())
        );
        assert_eq!(
            client.latest_cached_with_cancel(&cancelled),
            Err("HTTP request cancelled".into())
        );
    }

    #[test]
    fn fresh_cache_is_revalidated_and_the_last_release_is_available_offline() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("latest-release");
        fs::write(&path, "v1.2.3 1000\n").unwrap();
        assert_eq!(
            cached_lookup(&path, 1001, || Ok("v1.2.4".into())).unwrap(),
            "v1.2.4"
        );
        assert_eq!(
            cached_lookup(&path, 1002, || Err("offline".into())).unwrap(),
            "v1.2.4"
        );
        for invalid in [
            "dev 1000\n".into(),
            format!("v1.2.3 {}", "x".repeat(MAX_CACHE_BYTES as usize)),
        ] {
            fs::write(&path, invalid).unwrap();
            assert_eq!(
                cached_lookup(&path, 1003, || Err("offline".into())),
                Err("offline".into())
            );
        }
    }

    #[test]
    fn checksum_and_archive_validation_precede_replacement() {
        let checksum = "a".repeat(64);
        assert_eq!(
            checksum_for(&format!("{checksum}  exact.tar.gz\n"), "exact.tar.gz").unwrap(),
            checksum
        );
        assert!(checksum_for("bad exact.tar.gz", "exact.tar.gz").is_err());
        assert!(extract_binary(b"not gzip").is_err());
        let mut archive = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_size(3);
        header.set_mode(0o755);
        header.set_cksum();
        archive
            .append_data(&mut header, "stoei", &b"exe"[..])
            .unwrap();
        let tar = archive.into_inner().unwrap();
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gzip.write_all(&tar).unwrap();
        assert_eq!(extract_binary(&gzip.finish().unwrap()).unwrap(), b"exe");
    }

    #[test]
    fn update_cleanup_clears_legacy_logs_and_keeps_journal() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("stoei");
        let now: SystemTime = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        fs::create_dir_all(data.join("logs")).unwrap();
        fs::write(data.join("logs/stoei_2026-06-23.log"), "old").unwrap();
        fs::write(data.join("jobs.jsonl"), "{\"ID\":\"1\"}\n").unwrap();

        let mut output = Vec::new();
        let outcome = paths::cleanup_legacy_logs_at(&data, now, Duration::from_secs(3600));
        report_legacy_cleanup(&outcome, &mut output).unwrap();
        assert_eq!(String::from_utf8(output).unwrap(), "cleared legacy logs\n");
        assert!(!data.join("logs").exists());
        assert!(data.join("jobs.jsonl").exists());

        let stale = data.join("jobs-old.tmp");
        fs::File::create(&stale)
            .unwrap()
            .set_times(FileTimes::new().set_modified(now - Duration::from_secs(7200)))
            .unwrap();
        let mut stale_out = Vec::new();
        let stale_outcome = paths::cleanup_legacy_logs_at(&data, now, Duration::from_secs(3600));
        report_legacy_cleanup(&stale_outcome, &mut stale_out).unwrap();
        assert_eq!(
            String::from_utf8(stale_out).unwrap(),
            "cleared 1 stale journal temp file\n"
        );
        assert!(!stale.exists());

        let mut empty_out = Vec::new();
        let empty = paths::cleanup_legacy_logs_at(&data, now, Duration::from_secs(3600));
        report_legacy_cleanup(&empty, &mut empty_out).unwrap();
        assert!(empty_out.is_empty());
    }
}
