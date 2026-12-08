use std::collections::VecDeque;
use std::mem::size_of;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::Local;

pub(crate) const MAX_TOTAL_BYTES: usize = 128 * 1024;
const MAX_MESSAGE: usize = 512;
const LOG_TTL: Duration = Duration::from_secs(3600);

#[derive(Clone, Debug)]
pub struct LogEntry {
    pub timestamp: String,
    pub level: String,
    pub message: String,
}

struct StoredEntry {
    entry: LogEntry,
    recorded_at: Instant,
    text_bytes: usize,
}

#[derive(Clone)]
pub struct LogRing {
    entries: Arc<Mutex<LogEntries>>,
    max_bytes: usize,
    ttl: Duration,
}

impl Default for LogRing {
    fn default() -> Self {
        Self::with_limits(MAX_TOTAL_BYTES, LOG_TTL)
    }
}

#[derive(Default)]
struct LogEntries {
    revision: u64,
    text_bytes: usize,
    rows: VecDeque<StoredEntry>,
}

impl LogRing {
    pub(crate) fn with_limits(max_bytes: usize, ttl: Duration) -> Self {
        Self {
            entries: Arc::new(Mutex::new(LogEntries::default())),
            max_bytes,
            ttl,
        }
    }

    pub fn append(&self, level: &str, message: impl Into<String>) {
        self.append_inner(
            Local::now().format("%H:%M:%S").to_string(),
            level,
            message.into(),
            None,
        );
    }

    #[cfg(test)]
    pub(crate) fn append_at(&self, timestamp: String, level: &str, message: String, now: Instant) {
        self.append_inner(timestamp, level, message, Some(now));
    }

    fn append_inner(
        &self,
        mut timestamp: String,
        level: &str,
        message: String,
        now: Option<Instant>,
    ) {
        let mut message = if message.len() > MAX_MESSAGE {
            let mut end = MAX_MESSAGE;
            while !message.is_char_boundary(end) {
                end -= 1;
            }
            let mut compact = String::with_capacity(end + '…'.len_utf8());
            compact.push_str(&message[..end]);
            compact.push('…');
            compact
        } else {
            message
        };
        let mut level = level.to_owned();
        timestamp.shrink_to_fit();
        level.shrink_to_fit();
        message.shrink_to_fit();
        let entry = LogEntry {
            timestamp,
            level,
            message,
        };
        let text_bytes = entry_text_bytes(&entry);
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let now = now.unwrap_or_else(Instant::now);
        prune_locked(&mut entries, now, self.ttl);
        if entries.rows.len() == entries.rows.capacity() && entries.rows.capacity() > 0 {
            let next_slots = entries.rows.capacity().saturating_mul(2);
            let grown = next_slots
                .saturating_mul(size_of::<StoredEntry>())
                .saturating_add(entries.text_bytes)
                .saturating_add(text_bytes);
            if grown > self.max_bytes
                && let Some(evicted) = entries.rows.pop_front()
            {
                entries.text_bytes -= evicted.text_bytes;
            }
        }
        entries.text_bytes += text_bytes;
        entries.rows.push_back(StoredEntry {
            entry,
            recorded_at: now,
            text_bytes,
        });
        while allocated_bytes(&entries) > self.max_bytes {
            let Some(evicted) = entries.rows.pop_front() else {
                break;
            };
            entries.text_bytes -= evicted.text_bytes;
        }
        shrink_queue(&mut entries.rows);
        bump_revision(&mut entries.revision);
        debug_assert!(allocated_bytes(&entries) <= self.max_bytes);
    }

    pub(crate) fn prune(&self, now: Instant) -> bool {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        prune_locked(&mut entries, now, self.ttl)
    }

    pub(crate) fn next_expiry(&self) -> Option<Instant> {
        let entries = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        entries
            .rows
            .front()
            .map(|front| front.recorded_at + self.ttl)
    }

    pub fn snapshot_since(&self, revision: u64, now: Instant) -> Option<(u64, Vec<LogEntry>)> {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        prune_locked(&mut entries, now, self.ttl);
        (entries.revision != revision).then(|| {
            (
                entries.revision,
                entries.rows.iter().map(|row| row.entry.clone()).collect(),
            )
        })
    }
}

fn entry_text_bytes(entry: &LogEntry) -> usize {
    entry.timestamp.capacity() + entry.level.capacity() + entry.message.capacity()
}

fn allocated_bytes(entries: &LogEntries) -> usize {
    entries.text_bytes + entries.rows.capacity() * size_of::<StoredEntry>()
}

fn shrink_queue(rows: &mut VecDeque<StoredEntry>) {
    if rows.capacity() > rows.len().saturating_mul(2).max(64) {
        rows.shrink_to_fit();
    }
}

fn bump_revision(revision: &mut u64) {
    let next = revision.wrapping_add(1);
    *revision = if next == 0 { 1 } else { next };
}

fn prune_locked(entries: &mut LogEntries, now: Instant, ttl: Duration) -> bool {
    let mut removed = false;
    while let Some(front) = entries.rows.front() {
        if now.saturating_duration_since(front.recorded_at) >= ttl {
            if let Some(evicted) = entries.rows.pop_front() {
                entries.text_bytes -= evicted.text_bytes;
                removed = true;
            }
        } else {
            break;
        }
    }
    shrink_queue(&mut entries.rows);
    if removed {
        bump_revision(&mut entries.revision);
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshots_follow_new_entries_and_evict_oldest_within_byte_budget() {
        let now = Instant::now();
        let reader = LogRing::default();
        let writer = reader.clone();
        assert!(reader.snapshot_since(0, now).is_none());
        let payload = "x".repeat(400);
        for i in 0..400 {
            writer.append_at("12:00:00".into(), "INFO", format!("{i:04} {payload}"), now);
        }
        let (revision, rows) = reader.snapshot_since(0, now).unwrap();
        assert!(rows.len() < 400);
        assert!(!rows.is_empty());
        assert!(rows.last().unwrap().message.starts_with("0399 "));
        assert!(!rows[0].message.starts_with("0000 "));
        {
            let locked = reader.entries.lock().unwrap();
            let text_bytes: usize = locked
                .rows
                .iter()
                .map(|row| entry_text_bytes(&row.entry))
                .sum();
            let real_bytes = text_bytes + locked.rows.capacity() * size_of::<StoredEntry>();
            assert_eq!(text_bytes, locked.text_bytes);
            assert_eq!(real_bytes, allocated_bytes(&locked));
            assert!(real_bytes <= MAX_TOTAL_BYTES);
        }
        assert!(reader.snapshot_since(revision, now).is_none());

        let mut oversized = String::with_capacity(1024 * 1024);
        oversized.push_str(&"界".repeat(MAX_MESSAGE));
        writer.append_at("12:00:01".into(), "ERROR", oversized, now);
        {
            let locked = reader.entries.lock().unwrap();
            let last = &locked.rows.back().unwrap().entry;
            assert!(last.message.ends_with('…'));
            assert!(last.message.len() <= MAX_MESSAGE + '…'.len_utf8());
            assert!(last.message.capacity() <= MAX_MESSAGE + 32);
            let real_bytes = locked.text_bytes + locked.rows.capacity() * size_of::<StoredEntry>();
            assert!(real_bytes <= MAX_TOTAL_BYTES);
        }
        let (next, rows) = reader.snapshot_since(revision, now).unwrap();
        assert!(rows.last().unwrap().message.ends_with('…'));
        assert!(reader.snapshot_since(next, now).is_none());

        let mut short_oversized = String::with_capacity(1024 * 1024);
        short_oversized.push_str("short");
        writer.append_at("12:00:02".into(), "INFO", short_oversized, now);
        {
            let locked = reader.entries.lock().unwrap();
            let last = &locked.rows.back().unwrap().entry;
            assert_eq!(last.message, "short");
            assert!(last.message.capacity() < 64);
        }

        let tiny_ring = LogRing::default();
        for i in 0..1500 {
            tiny_ring.append_at("12:00:00".into(), "INFO", format!("{i}"), now);
        }
        let locked = tiny_ring.entries.lock().unwrap();
        let real_bytes = locked.text_bytes + locked.rows.capacity() * size_of::<StoredEntry>();
        assert!(real_bytes <= MAX_TOTAL_BYTES);
        assert!(locked.rows.len() < 1500);
    }

    #[test]
    fn entries_expire_after_lifetime_and_track_next_deadline() {
        let start = Instant::now();
        let ttl = Duration::from_secs(60);
        let ring = LogRing::with_limits(MAX_TOTAL_BYTES, ttl);
        assert_eq!(ring.next_expiry(), None);

        ring.append_at("12:00:00".into(), "INFO", "first".into(), start);
        ring.append_at(
            "12:00:20".into(),
            "WARN",
            "second".into(),
            start + Duration::from_secs(20),
        );
        assert_eq!(ring.next_expiry(), Some(start + ttl));
        let (rev, rows) = ring
            .snapshot_since(0, start + Duration::from_secs(59))
            .unwrap();
        assert_eq!(rows.len(), 2);
        assert!(!ring.prune(start + Duration::from_secs(59)));

        let (rev, rows) = ring.snapshot_since(rev, start + ttl).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].message, "second");
        assert_eq!(
            ring.next_expiry(),
            Some(start + Duration::from_secs(20) + ttl)
        );
        assert!(ring.snapshot_since(rev, start + ttl).is_none());

        assert!(ring.prune(start + Duration::from_secs(80)));
        assert_eq!(ring.next_expiry(), None);
        let (_, rows) = ring
            .snapshot_since(rev, start + Duration::from_secs(80))
            .unwrap();
        assert!(rows.is_empty());
    }
}
