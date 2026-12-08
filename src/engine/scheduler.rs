use std::time::{Duration, Instant};

use crate::config::Config;
use crate::store::{Section, State, Store};

pub const SECTIONS: [Section; 7] = [
    Section::RunningJobs,
    Section::History,
    Section::AllUsersJobs,
    Section::Nodes,
    Section::FairShare,
    Section::PendingPrio,
    Section::PriorityConfig,
];

#[derive(Clone, Copy)]
struct Schedule {
    next: Instant,
    dispatched: Option<Instant>,
    failures: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefreshCompletion {
    Ok,
    WithErrors,
}

impl RefreshCompletion {
    pub fn message(self) -> &'static str {
        match self {
            Self::Ok => "Refresh completed",
            Self::WithErrors => "Refresh completed with errors",
        }
    }

    pub fn log_level(self) -> &'static str {
        match self {
            Self::Ok => "INFO",
            Self::WithErrors => "WARN",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ManualRefresh {
    Idle,
    Pending,
    Failed,
}

pub struct Scheduler {
    schedules: [Schedule; 7],
    manual: [ManualRefresh; SECTIONS.len()],
    fast: Duration,
    seed: u64,
    history_pending: bool,
}

fn index(section: Section) -> usize {
    SECTIONS
        .iter()
        .position(|candidate| *candidate == section)
        .expect("known section")
}

fn cooldown(section: Section) -> Duration {
    match section {
        Section::RunningJobs => Duration::from_secs(10),
        Section::History | Section::AllUsersJobs => Duration::from_secs(120),
        _ => Duration::from_secs(300),
    }
}

impl Scheduler {
    pub fn new(now: Instant, config: &Config, seed: u64) -> Self {
        let mut schedules = [Schedule {
            next: now,
            dispatched: None,
            failures: 0,
        }; 7];
        for (section, offset) in [
            (Section::History, 250),
            (Section::AllUsersJobs, 750),
            (Section::Nodes, 1500),
        ] {
            schedules[index(section)].next += Duration::from_millis(offset);
        }
        Self {
            schedules,
            manual: [ManualRefresh::Idle; SECTIONS.len()],
            fast: Duration::from_secs_f64(config.clone().clamped().refresh_interval),
            seed: seed.max(1),
            history_pending: false,
        }
    }

    pub fn configure(&mut self, now: Instant, config: &Config) {
        self.fast = Duration::from_secs_f64(config.clone().clamped().refresh_interval);
        for section in SECTIONS {
            if self.history_pending(section)
                || self.manual[index(section)] == ManualRefresh::Pending
            {
                continue;
            }
            let period = self.period(section);
            self.schedules[index(section)].next = now + period;
        }
    }

    pub(super) fn history_pending(&self, section: Section) -> bool {
        section == Section::History && self.history_pending
    }

    pub(super) fn accept_history(
        &mut self,
        fetched_days: u32,
        requested_days: u32,
        now: Instant,
    ) -> bool {
        if fetched_days == requested_days {
            return true;
        }
        self.history_pending = true;
        self.schedules[index(Section::History)].next = now;
        false
    }

    fn period(&self, section: Section) -> Duration {
        self.fast
            * match section {
                Section::RunningJobs => 1,
                Section::Nodes => 8,
                Section::FairShare | Section::PendingPrio | Section::PriorityConfig => 12,
                _ => 4,
            }
    }

    fn eligible(&self, section: Section, history: bool, priority: bool, store: &Store) -> bool {
        if self.history_pending(section) {
            return true;
        }
        let state = store.meta(section).state;
        if state == State::Loading {
            return false;
        }
        if self.manual[index(section)] == ManualRefresh::Pending {
            return true;
        }
        match section {
            Section::History => history,
            Section::FairShare | Section::PendingPrio => priority,
            Section::PriorityConfig => priority && state != State::Loaded,
            _ => true,
        }
    }

    pub fn due(&self, now: Instant, history: bool, priority: bool, store: &Store) -> Vec<Section> {
        SECTIONS
            .into_iter()
            .filter(|section| {
                self.eligible(*section, history, priority, store)
                    && self.schedules[index(*section)].next <= now
            })
            .collect()
    }

    pub fn next_deadline(&self, history: bool, priority: bool, store: &Store) -> Option<Instant> {
        SECTIONS
            .into_iter()
            .filter(|section| self.eligible(*section, history, priority, store))
            .map(|section| self.schedules[index(section)].next)
            .min()
    }

    pub(super) fn request_manual(&mut self, section: Section, now: Instant, store: &Store) -> bool {
        self.manual[index(section)] = ManualRefresh::Pending;
        self.request(section, now, true, store)
    }

    pub fn request(&mut self, section: Section, now: Instant, force: bool, store: &Store) -> bool {
        if store.meta(section).state == State::Loading {
            return false;
        }
        let schedule = &mut self.schedules[index(section)];
        if !force
            && (schedule
                .dispatched
                .is_some_and(|last| now.saturating_duration_since(last) < cooldown(section))
                || (schedule.failures > 0 && schedule.next > now))
        {
            return false;
        }
        schedule.next = now;
        true
    }

    pub fn dispatched(&mut self, section: Section, now: Instant) {
        if section == Section::History {
            self.history_pending = false;
        }
        let period = self.jitter(self.period(section));
        let schedule = &mut self.schedules[index(section)];
        schedule.dispatched = Some(now);
        schedule.next = now + period;
    }

    pub fn deferred(&mut self, section: Section, now: Instant, force: bool) {
        if section == Section::History && force {
            self.history_pending = true;
        }
        self.schedules[index(section)].next = now + Duration::from_secs(1);
    }

    pub fn finished(
        &mut self,
        section: Section,
        failed: bool,
        now: Instant,
    ) -> Option<RefreshCompletion> {
        let slot = index(section);
        if failed {
            self.schedules[slot].failures = self.schedules[slot].failures.saturating_add(1).min(16);
            let multiplier = 1_u32 << self.schedules[slot].failures;
            let base = self.period(section);
            let limit = Duration::from_secs(900).max(base * 2);
            let period = (base * multiplier).min(limit);
            self.schedules[slot].next = now + self.jitter(period).min(limit);
        } else {
            self.schedules[slot].failures = 0;
            let period = self.jitter(self.period(section));
            self.schedules[slot].next = now + period;
        }

        if self.manual[slot] != ManualRefresh::Pending {
            return None;
        }
        self.manual[slot] = if failed {
            ManualRefresh::Failed
        } else {
            ManualRefresh::Idle
        };
        if self.manual.contains(&ManualRefresh::Pending) {
            return None;
        }
        let errors = self.manual.contains(&ManualRefresh::Failed);
        self.manual.fill(ManualRefresh::Idle);
        Some(if errors {
            RefreshCompletion::WithErrors
        } else {
            RefreshCompletion::Ok
        })
    }

    fn jitter(&mut self, base: Duration) -> Duration {
        self.seed ^= self.seed << 13;
        self.seed ^= self.seed >> 7;
        self.seed ^= self.seed << 17;
        let jittered = base.mul_f64((90 + self.seed % 21) as f64 / 100.0);
        jittered.max(Duration::from_secs(120))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_deadline_is_the_refresh_not_a_frame_timer() {
        let now = Instant::now();
        let mut store = Store::default();
        let mut scheduler = Scheduler::new(now, &Config::default(), 1);
        for section in [
            Section::RunningJobs,
            Section::History,
            Section::AllUsersJobs,
            Section::Nodes,
        ] {
            scheduler.dispatched(section, now);
        }
        assert!(
            scheduler.next_deadline(true, false, &store).unwrap() >= now + Duration::from_secs(120)
        );
        assert!(
            scheduler
                .due(now + Duration::from_secs(1), true, false, &store)
                .is_empty()
        );
        store.begin(Section::RunningJobs);
        assert!(
            !scheduler
                .due(now + Duration::from_secs(3600), true, false, &store)
                .contains(&Section::RunningJobs)
        );
    }

    #[test]
    fn hidden_data_does_not_create_overdue_wakeups() {
        let now = Instant::now();
        let store = Store::default();
        let mut scheduler = Scheduler::new(now, &Config::default(), 2);
        for section in [Section::RunningJobs, Section::AllUsersJobs, Section::Nodes] {
            scheduler.dispatched(section, now);
        }
        assert!(
            scheduler.next_deadline(false, false, &store).unwrap()
                >= now + Duration::from_secs(120)
        );
        assert!(
            scheduler
                .due(now, true, true, &store)
                .contains(&Section::PriorityConfig)
        );
        assert!(
            !scheduler
                .due(now, false, false, &store)
                .contains(&Section::History)
        );
    }

    #[test]
    fn forced_requests_bypass_cooldowns_and_failure_backoff() {
        let now = Instant::now();
        let store = Store::new();
        for section in SECTIONS {
            let mut scheduler = Scheduler::new(now, &Config::default(), 3);
            for failed in [false, true] {
                scheduler.dispatched(section, now);
                scheduler.finished(section, failed, now);
                assert!(!scheduler.request(section, now + Duration::from_secs(1), false, &store));
                assert!(scheduler.request(section, now + Duration::from_secs(1), true, &store));
                scheduler.dispatched(section, now + Duration::from_secs(1));
                scheduler.finished(section, failed, now + Duration::from_secs(1));
                assert!(scheduler.request(section, now + Duration::from_secs(2), true, &store));
            }
        }
    }

    #[test]
    fn forced_requests_share_fetches_in_flight() {
        let now = Instant::now();
        let mut scheduler = Scheduler::new(now, &Config::default(), 4);
        let mut store = Store::new();
        for section in SECTIONS {
            scheduler.dispatched(section, now);
            store.begin(section);
            assert!(!scheduler.request(section, now + Duration::from_secs(1), true, &store));
        }
        assert!(
            scheduler
                .due(now + Duration::from_secs(1), true, true, &store)
                .is_empty()
        );
        store.apply(
            Section::RunningJobs,
            store.generation(Section::RunningJobs),
            Ok(crate::store::Dataset::RunningJobs(Vec::new())),
            now + Duration::from_secs(1),
        );
        assert!(scheduler.request(
            Section::RunningJobs,
            now + Duration::from_secs(1),
            true,
            &store
        ));
        assert_eq!(
            scheduler.due(now + Duration::from_secs(1), true, true, &store),
            [Section::RunningJobs]
        );
    }

    #[test]
    fn manual_refresh_reports_once_after_shared_and_requested_fetches_finish() {
        let now = Instant::now();
        let mut scheduler = Scheduler::new(now, &Config::default(), 4);
        let mut store = Store::new();
        let jobs = Section::RunningJobs;
        let nodes = Section::Nodes;
        let background = Section::FairShare;

        store.begin(jobs);
        assert!(!scheduler.request_manual(jobs, now, &store));
        assert!(scheduler.request_manual(nodes, now, &store));
        store.begin(nodes);
        assert!(!scheduler.request_manual(nodes, now, &store));
        assert_eq!(scheduler.finished(background, true, now), None);
        assert_eq!(scheduler.finished(nodes, false, now), None);
        assert_eq!(
            scheduler.finished(jobs, false, now),
            Some(RefreshCompletion::Ok)
        );
        assert_eq!(scheduler.finished(background, false, now), None);
    }

    #[test]
    fn manual_refresh_waits_for_hidden_deferred_sections_and_reports_errors() {
        let now = Instant::now();
        let config = Config::default();
        let mut scheduler = Scheduler::new(now, &config, 4);
        let mut store = Store::new();
        let priority = Section::PriorityConfig;
        let generation = store.begin(priority);
        store.apply(
            priority,
            generation,
            Ok(crate::store::Dataset::PriorityConfig(Default::default())),
            now,
        );
        assert!(scheduler.request_manual(priority, now, &store));
        scheduler.deferred(priority, now, true);
        scheduler.configure(now, &config);

        let jobs = Section::RunningJobs;
        assert!(scheduler.request_manual(jobs, now, &store));
        assert_eq!(scheduler.finished(jobs, true, now), None);
        let retry = now + Duration::from_secs(1);
        assert!(
            scheduler
                .due(retry, false, false, &store)
                .contains(&priority)
        );
        scheduler.dispatched(priority, retry);
        assert_eq!(
            scheduler.finished(priority, false, retry),
            Some(RefreshCompletion::WithErrors)
        );

        assert!(scheduler.request_manual(jobs, retry, &store));
        assert_eq!(
            scheduler.finished(jobs, false, retry),
            Some(RefreshCompletion::Ok)
        );
    }

    #[test]
    fn history_window_changes_coalesce_across_inflight_and_deferred_fetches() {
        let now = Instant::now();
        let mut config = Config::default();
        let mut scheduler = Scheduler::new(now, &config, 1);
        let mut store = Store::new();
        let section = Section::History;
        let initial_window = config.job_history_days;
        store.begin(section);
        scheduler.dispatched(section, now);

        for days in [30, 14] {
            config.job_history_days = days;
            scheduler.configure(now, &config);
            assert!(!scheduler.request(section, now, true, &store));
            assert!(!scheduler.due(now, true, false, &store).contains(&section));
        }
        assert!(!scheduler.accept_history(initial_window, config.job_history_days, now));
        assert_eq!(scheduler.due(now, false, false, &store), [section]);

        scheduler.deferred(section, now, true);
        config.job_history_days = 90;
        scheduler.configure(now, &config);
        let retry = now + Duration::from_secs(1);
        assert_eq!(scheduler.next_deadline(false, false, &store), Some(retry));
        assert_eq!(scheduler.due(retry, false, false, &store), [section]);
        assert!(scheduler.history_pending(section));

        let latest_window = config.job_history_days;
        let generation = store.begin(section);
        scheduler.dispatched(section, retry);
        for days in [14, latest_window, latest_window] {
            config.job_history_days = days;
            scheduler.configure(retry, &config);
            assert!(!scheduler.request(section, retry, true, &store));
        }
        assert!(scheduler.accept_history(latest_window, config.job_history_days, retry));
        assert!(!scheduler.history_pending(section));
        store.apply(
            section,
            generation,
            Err("controller unavailable".into()),
            retry,
        );
        scheduler.finished(section, true, retry);
        assert!(scheduler.due(retry, true, false, &store).is_empty());
        assert!(!scheduler.request(section, retry, false, &store));
        assert!(scheduler.request(section, retry, true, &store));
        scheduler.deferred(section, retry, true);
        assert_eq!(
            scheduler.due(retry + Duration::from_secs(1), false, false, &store),
            [section]
        );
    }

    #[test]
    fn failures_never_accelerate_background_refreshes() {
        let now = Instant::now();
        let store = Store::new();
        for interval in [120.0, 300.0] {
            let config = Config {
                refresh_interval: interval,
                ..Default::default()
            };
            for section in SECTIONS {
                let mut scheduler = Scheduler::new(now, &config, 5);
                scheduler.finished(section, false, now);
                let healthy = scheduler.schedules[index(section)].next;
                for _ in 0..20 {
                    scheduler.finished(section, true, now);
                    let retry = scheduler.schedules[index(section)].next;
                    assert!(retry > healthy, "failed {section:?} retried sooner");
                    assert!(!scheduler.request(section, healthy, false, &store));
                }
            }
        }
    }
}
