mod input;
mod io;
pub mod scheduler;
mod terminal;
mod worker;

use std::collections::VecDeque;
use std::io::{IsTerminal, Stdout};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::time::{Duration, Instant};

use crossterm::cursor::{Hide, Show};
use crossterm::event::{
    DisableBracketedPaste, EnableBracketedPaste, Event as TerminalEvent, KeyEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;

use crate::VERSION;
use crate::config::Config;
use crate::log::LogRing;
use crate::paths::LegacyCleanup;
use crate::slurm::{Client, CommandError, ExecRunner, HistoryJob, Runner};
use crate::store::{Dataset, Section, State, Store};
use crate::ui::{ActionResult, Effect, RuntimeStatus, Ui};
use crate::update;

use input::{Directive as InputDirective, Input};
use scheduler::{SECTIONS, Scheduler};
use worker::{Work, Workers};

const LOG_EXPIRY_MIN_WAIT: Duration = Duration::from_secs(60);
const ANIMATION_INTERVAL: Duration = Duration::from_millis(120);

#[derive(Default)]
struct LoadingAnimation {
    frame: usize,
    next_tick: Option<Instant>,
}

impl LoadingAnimation {
    fn sync(&mut self, now: Instant, active: bool) -> bool {
        if !active {
            self.frame = 0;
            self.next_tick = None;
            return false;
        }
        match self.next_tick {
            None => {
                self.frame = 0;
                self.next_tick = Some(now + ANIMATION_INTERVAL);
                false
            }
            Some(deadline) if now >= deadline => {
                let elapsed = now.saturating_duration_since(deadline);
                let steps = (elapsed.as_millis() / ANIMATION_INTERVAL.as_millis()) as usize + 1;
                self.frame = self.frame.wrapping_add(steps);
                self.next_tick = Some(now + ANIMATION_INTERVAL);
                true
            }
            Some(_) => false,
        }
    }

    fn next_deadline(&self) -> Option<Instant> {
        self.next_tick
    }

    fn frame(&self) -> usize {
        self.frame
    }
}

enum Event {
    Input(TerminalEvent),
    Data {
        section: Section,
        generation: u64,
        history_days: u32,
        result: Result<Dataset, String>,
    },
    Action(ActionResult),
    Completed(Result<Option<HistoryJob>, String>),
    Available(Result<(), String>),
    Latest(Result<String, String>),
    LegacyLogsCleaned(LegacyCleanup),
    Copy {
        text: String,
        result: Result<(), String>,
    },
    WorkerError(String),
    Quit,
}

fn send_event(events: &SyncSender<Event>, event: Event, stopped: &AtomicBool) -> bool {
    send_event_wait(events, event, stopped, || {
        std::thread::park_timeout(Duration::from_millis(10));
    })
}

fn send_event_wait(
    events: &SyncSender<Event>,
    mut event: Event,
    stopped: &AtomicBool,
    mut wait: impl FnMut(),
) -> bool {
    while !stopped.load(Ordering::Relaxed) {
        match events.try_send(event) {
            Ok(()) => return true,
            Err(TrySendError::Disconnected(_)) => return false,
            Err(TrySendError::Full(pending)) => event = pending,
        }
        wait();
    }
    false
}

struct LoggedRunner {
    inner: ExecRunner,
    logs: LogRing,
}

impl Runner for LoggedRunner {
    fn run(
        &self,
        name: &str,
        arguments: &[String],
        timeout: Duration,
    ) -> Result<String, CommandError> {
        let started = Instant::now();
        let result = self.inner.run(name, arguments, timeout);
        let command = std::iter::once(name.to_owned())
            .chain(arguments.iter().map(|argument| {
                if argument.chars().count() <= 40 {
                    argument.clone()
                } else {
                    format!("{}…", argument.chars().take(39).collect::<String>())
                }
            }))
            .collect::<Vec<_>>()
            .join(" ");
        match &result {
            Ok(output) => self.logs.append(
                "INFO",
                format!(
                    "{command} · {} bytes · {} ms",
                    output.len(),
                    started.elapsed().as_millis()
                ),
            ),
            Err(err) => self.logs.append(
                "ERROR",
                format!("{command} · {} ms · {err}", started.elapsed().as_millis()),
            ),
        }
        result
    }
}

struct Screen {
    terminal: Terminal<CrosstermBackend<Stdout>>,
    original: terminal::State,
    active: bool,
}

impl Screen {
    fn new() -> Result<Self, String> {
        if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
            return Err("an interactive terminal is required".into());
        }
        let original = terminal::State::capture().map_err(|err| err.to_string())?;
        let terminal = Terminal::new(CrosstermBackend::new(std::io::stdout()))
            .map_err(|err| err.to_string())?;
        let screen = Self {
            terminal,
            original,
            active: false,
        };
        let original = screen.original.clone();
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let _ = disable_raw_mode();
            let _ = original.restore();
            let _ = execute!(
                std::io::stdout(),
                DisableBracketedPaste,
                LeaveAlternateScreen,
                Show
            );
            previous(info);
        }));
        Ok(screen)
    }

    fn enter(&mut self) -> Result<(), String> {
        enable_raw_mode().map_err(|err| err.to_string())?;
        self.active = true;
        execute!(
            self.terminal.backend_mut(),
            EnterAlternateScreen,
            EnableBracketedPaste,
            Hide
        )
        .map_err(|err| err.to_string())?;
        self.terminal.clear().map_err(|err| err.to_string())
    }

    fn leave(&mut self) -> Result<(), String> {
        if !self.active {
            return self.original.restore().map_err(|err| err.to_string());
        }
        self.active = false;
        let raw = disable_raw_mode();
        let state = self.original.restore();
        let screen = execute!(
            self.terminal.backend_mut(),
            DisableBracketedPaste,
            LeaveAlternateScreen,
            Show
        );
        raw.and(state).and(screen).map_err(|err| err.to_string())
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        let _ = self.leave();
        let _ = self.original.restore();
        let _ = execute!(
            self.terminal.backend_mut(),
            DisableBracketedPaste,
            LeaveAlternateScreen,
            Show
        );
    }
}

struct ReleaseChecks {
    version: &'static str,
    next: Option<Instant>,
    available: Option<String>,
}

impl ReleaseChecks {
    fn new(version: &'static str, now: Instant) -> Self {
        Self {
            version,
            next: update::semver(version).map(|_| now),
            available: None,
        }
    }

    fn dispatch_due(&mut self, now: Instant, enqueue: impl FnOnce() -> bool) {
        if self.next.is_some_and(|deadline| deadline <= now) {
            self.next = if enqueue() {
                None
            } else {
                Some(now + Duration::from_secs(60))
            };
        }
    }

    fn finished(&mut self, now: Instant, result: Result<String, String>) -> bool {
        self.next = Some(now + Duration::from_secs(60 * 60));
        let Ok(tag) = result else { return false };
        let available = update::is_newer(self.version, &tag).then_some(tag);
        let changed = self.available != available;
        self.available = available;
        changed
    }
}

struct Runtime {
    ui: Ui,
    store: Store,
    scheduler: Scheduler,
    workers: Workers,
    events: Receiver<Event>,
    input: Input,
    logs: LogRing,
    screen: Screen,
    releases: ReleaseChecks,
    animation: LoadingAnimation,
    pending_legacy_cleanup: Option<PathBuf>,
    unavailable: Option<String>,
    dirty: bool,
    suspended: bool,
    quit: bool,
}

pub fn run(
    config: Config,
    config_path: PathBuf,
    journal_path: PathBuf,
    config_error: Option<String>,
) -> Result<(), String> {
    let logs = LogRing::default();
    logs.append(
        "INFO",
        format!("stoei {VERSION} · config {}", config_path.display()),
    );
    let shutdown = Arc::new(AtomicBool::new(false));
    let runner: Arc<dyn Runner> = Arc::new(LoggedRunner {
        inner: ExecRunner::new(shutdown.clone()),
        logs: logs.clone(),
    });
    let user = std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .map_err(|_| "cannot resolve username")?;
    let data_dir = journal_path.parent().map(Path::to_path_buf);
    let client = Arc::new(Client::new(runner, user.clone(), journal_path));
    let (events_tx, events) = mpsc::sync_channel(64);
    let mut screen = Screen::new()?;
    let input = Input::new(events_tx.clone(), shutdown.clone())?;
    screen.enter()?;
    let workers = Workers::new(client, config_path, events_tx, shutdown)?;
    let now = Instant::now();
    let scheduler = Scheduler::new(now, &config, u64::from(std::process::id()));
    let mut store = Store::default();
    store.user = user;
    let mut runtime = Runtime {
        ui: Ui::new(config),
        store,
        scheduler,
        workers,
        events,
        input,
        logs,
        screen,
        releases: ReleaseChecks::new(VERSION, now),
        animation: LoadingAnimation::default(),
        pending_legacy_cleanup: data_dir,
        unavailable: None,
        dirty: true,
        suspended: false,
        quit: false,
    };
    if let Some(err) = config_error {
        runtime.notify_with_level("WARN", format!("Config: {err}; using defaults"));
    }
    runtime.workers.enqueue(Work::Available)?;
    runtime.event_loop()
}

impl Runtime {
    fn notify(&mut self, message: String) {
        self.notify_with_level("INFO", message);
    }

    fn notify_error(&mut self, message: String) {
        self.notify_with_level("ERROR", message);
    }

    fn notify_with_level(&mut self, level: &str, message: String) {
        self.logs.append(level, message.clone());
        self.ui.notify(message);
        self.dirty = true;
    }

    fn event_loop(&mut self) -> Result<(), String> {
        while !self.quit && !self.input.stopped() {
            let now = Instant::now();
            self.dirty |= self.ui.expire(now);
            if self.ui.logs_visible() {
                self.dirty |= self.logs.prune(now);
            }
            self.dispatch_due(now);
            let loading =
                !self.suspended && self.ui.is_loading(&self.store, self.unavailable.is_some());
            self.dirty |= self.animation.sync(now, loading);
            if self.dirty && !self.suspended {
                self.draw()?;
            }
            let event = match self.next_deadline(Instant::now()) {
                Some(deadline) => match self
                    .events
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                {
                    Ok(event) => Some(event),
                    Err(mpsc::RecvTimeoutError::Timeout) => None,
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        return Err("event channel disconnected".into());
                    }
                },
                None => Some(
                    self.events
                        .recv()
                        .map_err(|_| "event channel disconnected")?,
                ),
            };
            if let Some(event) = event {
                self.process(event)?;
            }
        }
        self.screen.leave()
    }

    fn next_deadline(&self, now: Instant) -> Option<Instant> {
        compute_next_deadline(
            self.scheduler.next_deadline(
                self.ui.history_visible(),
                self.ui.needs_priority(),
                &self.store,
            ),
            self.ui.next_deadline(),
            self.ui.logs_visible(),
            self.logs.next_expiry(),
            self.releases.next,
            self.animation.next_deadline(),
            now,
        )
    }

    fn draw(&mut self) -> Result<(), String> {
        let status = RuntimeStatus {
            version: VERSION,
            update_available: self.releases.available.as_deref(),
            logs: &self.logs,
            today: chrono::Local::now().date_naive(),
            unavailable: self.unavailable.as_deref(),
            now: Instant::now(),
            animation_frame: self.animation.frame(),
        };
        self.screen
            .terminal
            .draw(|frame| self.ui.render(frame, &self.store, &status))
            .map_err(|err| err.to_string())?;
        self.dirty = false;
        Ok(())
    }

    fn dispatch_due(&mut self, now: Instant) {
        for section in self.scheduler.due(
            now,
            self.ui.history_visible(),
            self.ui.needs_priority(),
            &self.store,
        ) {
            self.dispatch(section, now, false);
        }
        self.releases
            .dispatch_due(now, || self.workers.enqueue(Work::Latest).is_ok());
        if (self.store.settled(Section::Nodes) || self.unavailable.is_some())
            && let Some(dir) = self.pending_legacy_cleanup.take()
            && self
                .workers
                .enqueue(Work::CleanupLegacyLogs(dir.clone()))
                .is_err()
        {
            self.pending_legacy_cleanup = Some(dir);
        }
    }

    fn dispatch(&mut self, section: Section, now: Instant, force: bool) -> bool {
        let force = force || self.scheduler.history_pending(section);
        let generation = self
            .store
            .generation(section)
            .checked_add(1)
            .expect("request generation exhausted");
        let work = Work::Fetch {
            section,
            generation,
            days: self.ui.config().job_history_days,
            force,
        };
        match self.workers.enqueue(work) {
            Ok(()) => {
                assert_eq!(self.store.begin(section), generation);
                self.scheduler.dispatched(section, now);
                self.dirty = true;
                true
            }
            Err(_) => {
                self.scheduler.deferred(section, now, force);
                false
            }
        }
    }

    fn process(&mut self, event: Event) -> Result<(), String> {
        match event {
            Event::Input(input) => self.process_input(input)?,
            Event::Data {
                section,
                generation,
                history_days,
                result,
            } => self.process_data(section, generation, history_days, result),
            Event::Action(result) => self.process_action(result)?,
            Event::Completed(Ok(Some(job))) => {
                match self.store.add_completed_job(job) {
                    Ok(true) => self.ui.dataset_changed(&self.store, Section::History),
                    Ok(false) => {}
                    Err(err) => self.notify_error(err),
                }
                self.dirty = true;
            }
            Event::Completed(Err(err)) => {
                self.logs
                    .append("ERROR", format!("completion lookup: {err}"));
                if self.ui.logs_visible() {
                    self.dirty = true;
                }
            }
            Event::Completed(Ok(None)) => self.request_history(true),
            Event::Available(result) => {
                if let Err(err) = &result {
                    self.logs.append("ERROR", err.clone());
                }
                self.unavailable = result.err();
                self.dirty = true;
            }
            Event::Latest(result) => {
                self.dirty |= self.releases.finished(Instant::now(), result);
            }
            Event::LegacyLogsCleaned(outcome) => {
                let mut logged = false;
                if let Some(summary) = outcome.summary() {
                    self.logs.append("INFO", summary);
                    logged = true;
                }
                for err in outcome.errors {
                    self.logs
                        .append("WARN", format!("legacy data cleanup: {err}"));
                    logged = true;
                }
                if logged && self.ui.logs_visible() {
                    self.dirty = true;
                }
            }
            Event::Copy { text, result } => self.notify(match result {
                Ok(()) => "Copied path".into(),
                Err(_) => text,
            }),
            Event::WorkerError(err) => {
                self.notify_error(err);
                self.quit = true;
                let _ = self.input.send(InputDirective::Stop);
            }
            Event::Quit => {
                self.quit = true;
                let _ = self.input.send(InputDirective::Stop);
            }
        }
        Ok(())
    }

    fn process_input(&mut self, input: TerminalEvent) -> Result<(), String> {
        let effects = match input {
            TerminalEvent::Key(key) if key.kind != KeyEventKind::Release => {
                self.ui.handle_key(key, &self.store)
            }
            TerminalEvent::Resize(_, _) => {
                self.dirty = true;
                Vec::new()
            }
            TerminalEvent::Paste(text) => {
                self.ui.handle_paste(&text, &self.store);
                Vec::new()
            }
            _ => Vec::new(),
        };
        self.effects(effects)?;
        let directive = if self.quit {
            Some(InputDirective::Stop)
        } else if self.suspended {
            None
        } else {
            Some(InputDirective::Read)
        };
        if let Some(directive) = directive {
            self.input
                .send(directive)
                .map_err(|_| "input reader stopped")?;
        }
        Ok(())
    }

    fn process_data(
        &mut self,
        section: Section,
        generation: u64,
        history_days: u32,
        result: Result<Dataset, String>,
    ) {
        if generation < self.store.generation(section) {
            return;
        }
        if let Ok(Dataset::History(history)) = &result
            && let Some(warning) = &history.warning
        {
            // Accounting reconciliation warnings apply to every history window.
            self.notify_with_level("WARN", warning.clone());
        }
        let now = Instant::now();
        if section == Section::History
            && !self
                .scheduler
                .accept_history(history_days, self.ui.config().job_history_days, now)
        {
            return;
        }
        let outcome = self.store.apply(section, generation, result, now);
        if !outcome.accepted {
            return;
        }
        let error = self.store.meta(section).err.clone();
        let completion = self.scheduler.finished(section, error.is_some(), now);
        if let Some(message) = outcome.notification {
            apply_section_notification(&mut self.ui, &self.logs, section, message, error);
            self.dirty = true;
        }
        match outcome.completed_ids.as_slice() {
            [] => {}
            [id] => {
                if let Err(err) = self.workers.enqueue(Work::Completed(id.clone())) {
                    self.logs.append("ERROR", err);
                    self.request_history(true);
                }
            }
            _ => self.request_history(true),
        }
        if let Some(changed) = outcome.changed {
            self.ui.dataset_changed(&self.store, changed);
        }
        if let Some(completion) = completion {
            self.notify_with_level(completion.log_level(), completion.message().into());
        }
        self.dirty = true;
    }

    fn process_action(&mut self, result: ActionResult) -> Result<(), String> {
        if let Some((level, message)) = action_feedback(&result) {
            self.logs.append(level, message);
        }
        let editor_done = matches!(&result, ActionResult::EditorDone(_));
        let saved = matches!(&result, ActionResult::ConfigSaved(Ok(())));
        if editor_done {
            self.screen.enter()?;
            self.suspended = false;
        }
        let effects = self.ui.receive(result);
        if saved {
            self.scheduler.configure(Instant::now(), self.ui.config());
        }
        self.effects(effects)?;
        if editor_done {
            self.input
                .send(InputDirective::Read)
                .map_err(|_| "input reader stopped")?;
        }
        self.dirty = true;
        Ok(())
    }

    fn request_history(&mut self, urgent: bool) {
        let now = Instant::now();
        if self
            .scheduler
            .request(Section::History, now, urgent, &self.store)
        {
            self.dispatch(Section::History, now, urgent);
        }
    }

    fn effects(&mut self, effects: Vec<Effect>) -> Result<(), String> {
        let mut pending = VecDeque::from(effects);
        for _ in 0..64 {
            let Some(effect) = pending.pop_front() else {
                self.dirty = true;
                return Ok(());
            };
            match effect {
                Effect::Quit => self.quit = true,
                Effect::Refresh => self.refresh(),
                Effect::TabChanged => self.enter_tab(),
                Effect::Editor(path) => {
                    self.screen.leave()?;
                    self.suspended = true;
                    self.input
                        .send(InputDirective::Editor(path))
                        .map_err(|_| "input reader stopped")?;
                }
                effect => {
                    if let Err(err) = self.workers.enqueue(Work::Action(effect.clone())) {
                        self.logs.append("ERROR", err.clone());
                        if let Some(result) = failed_action(effect, err.clone()) {
                            let followups = self.ui.receive(result);
                            if pending.len() + followups.len() > 64 {
                                return Err("too many chained UI actions".into());
                            }
                            pending.extend(followups);
                        } else {
                            self.notify_error(err);
                        }
                    }
                }
            }
        }
        self.dirty = true;
        if pending.is_empty() {
            Ok(())
        } else {
            Err("too many chained UI actions".into())
        }
    }

    fn refresh(&mut self) {
        let now = Instant::now();
        let mut requested = false;
        let mut dispatched = false;
        for section in SECTIONS {
            if matches!(
                section,
                Section::FairShare | Section::PendingPrio | Section::PriorityConfig
            ) && !self.ui.needs_priority()
            {
                continue;
            }
            if self.scheduler.request_manual(section, now, &self.store) {
                requested = true;
                dispatched |= self.dispatch(section, now, true);
            }
        }
        if dispatched && self.unavailable.is_some() {
            let _ = self.workers.enqueue(Work::Available);
        }
        self.logs.append(
            "INFO",
            if requested {
                "Refresh requested"
            } else {
                "Refresh already in progress"
            },
        );
    }

    fn enter_tab(&mut self) {
        let now = Instant::now();
        if self.ui.history_visible() {
            self.request_history(false);
        }
        if self.ui.needs_priority() {
            for section in [
                Section::FairShare,
                Section::PendingPrio,
                Section::PriorityConfig,
            ] {
                if section == Section::PriorityConfig
                    && self.store.meta(section).state == State::Loaded
                {
                    continue;
                }
                self.scheduler.request(section, now, false, &self.store);
            }
        }
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        self.input.stop();
    }
}

fn compute_next_deadline(
    scheduler: Option<Instant>,
    toasts: Option<Instant>,
    logs_visible: bool,
    log_expiry: Option<Instant>,
    releases: Option<Instant>,
    animation: Option<Instant>,
    now: Instant,
) -> Option<Instant> {
    let log_deadline = logs_visible
        .then(|| log_expiry.map(|expiry| expiry.max(now + LOG_EXPIRY_MIN_WAIT)))
        .flatten();
    [scheduler, toasts, log_deadline, releases, animation]
        .into_iter()
        .flatten()
        .min()
}

fn apply_section_notification(
    ui: &mut Ui,
    logs: &LogRing,
    section: Section,
    notification: String,
    error: Option<String>,
) {
    match error {
        Some(err) => {
            let message = format!("{notification}: {err}");
            logs.append("ERROR", message.clone());
            ui.notify_section(section.name(), message);
        }
        None => {
            ui.clear_storage_errors_for(section.name());
            logs.append("INFO", notification.clone());
            ui.notify(notification);
        }
    }
}

fn action_feedback(result: &ActionResult) -> Option<(&'static str, String)> {
    let (operation, result) = match result {
        ActionResult::Job { job_id, result, .. } => {
            return match result {
                Err(err) => Some(("ERROR", format!("job {job_id}: {err}"))),
                Ok(snapshot) => snapshot
                    .note
                    .as_ref()
                    .map(|note| ("WARN", format!("job {job_id}: {note}"))),
            };
        }
        ActionResult::Node { name, result, .. } => {
            return result
                .as_ref()
                .err()
                .map(|err| ("ERROR", format!("node {name}: {err}")));
        }
        ActionResult::Gpu { job_id, result, .. } => {
            return match result {
                Ok(snapshot) if !snapshot.warnings.is_empty() => Some((
                    "WARN",
                    format!("job {job_id} GPUs: {}", snapshot.warnings.join("; ")),
                )),
                Ok(_) => None,
                Err(error) => Some(("ERROR", format!("job {job_id} GPUs: {error}"))),
            };
        }
        ActionResult::Log { result, .. } => {
            return Some(match result {
                Ok(tail) => (
                    "INFO",
                    format!(
                        "opened log {} · {} lines",
                        tail.path.display(),
                        tail.lines.len()
                    ),
                ),
                Err(err) => ("ERROR", format!("log: {err}")),
            });
        }
        ActionResult::Cancel { job_id, result } => (format!("cancel job {job_id}"), result),
        ActionResult::Modify { job_id, result } => (format!("modify job {job_id}"), result),
        ActionResult::ConfigSaved(result) => ("save settings".into(), result),
        ActionResult::EditorDone(result) => ("editor".into(), result),
    };
    Some(match result {
        Ok(()) => ("INFO", format!("{operation}: done")),
        Err(err) => ("ERROR", format!("{operation}: {err}")),
    })
}

fn failed_action(effect: Effect, error: String) -> Option<ActionResult> {
    Some(match effect {
        Effect::FetchJob { token, job_id, .. } => ActionResult::Job {
            token,
            job_id,
            result: Err(error),
        },
        Effect::FetchNode { token, name } => ActionResult::Node {
            token,
            name,
            result: Err(error),
        },
        Effect::FetchGpu { token, job_id } => ActionResult::Gpu {
            token,
            job_id,
            result: Err(error),
        },
        Effect::FetchLog { token, .. } => ActionResult::Log {
            token,
            result: Err(error),
        },
        Effect::Cancel { job_id } => ActionResult::Cancel {
            job_id,
            result: Err(error),
        },
        Effect::Modify { job_id, .. } | Effect::Hold { job_id, .. } => ActionResult::Modify {
            job_id,
            result: Err(error),
        },
        Effect::SaveConfig(_) => ActionResult::ConfigSaved(Err(error)),
        _ => return None,
    })
}

#[cfg(test)]
mod event_tests {
    use super::*;

    #[test]
    fn release_checks_start_at_launch_and_wait_an_hour_after_each_result() {
        let start = Instant::now();
        let hour = Duration::from_secs(3600);
        let mut dev = ReleaseChecks::new("dev", start);
        dev.dispatch_due(start + hour, || panic!("dev build checked for updates"));

        let mut releases = ReleaseChecks::new("1.0.0", start);
        assert_eq!(releases.next, Some(start));
        releases.dispatch_due(start, || false);
        let retry = releases.next.unwrap();
        assert!(retry > start);
        releases.dispatch_due(start, || panic!("busy worker retried early"));
        releases.dispatch_due(retry, || true);
        assert_eq!(releases.next, None);
        releases.dispatch_due(retry + hour, || panic!("duplicate in-flight check"));

        let completed = retry + hour;
        assert!(!releases.finished(completed, Err("offline".into())));
        assert_eq!(releases.next, Some(completed + hour));
        releases.dispatch_due(completed + hour, || true);
        assert_eq!(releases.next, None);
    }

    #[test]
    fn release_notice_changes_only_when_a_different_upgrade_is_available() {
        let now = Instant::now();
        let mut releases = ReleaseChecks::new("1.2.3", now);
        assert!(!releases.finished(now, Ok("v1.2.2".into())));
        assert!(releases.finished(now, Ok("v1.2.4".into())));
        assert!(!releases.finished(now, Ok("v1.2.4".into())));
        assert!(!releases.finished(now, Err("offline".into())));
        assert_eq!(releases.available.as_deref(), Some("v1.2.4"));
        assert!(releases.finished(now, Ok("v1.2.5".into())));
        assert_eq!(releases.available.as_deref(), Some("v1.2.5"));
        assert!(releases.finished(now, Ok("v1.2.3".into())));
        assert_eq!(releases.available, None);
    }

    #[test]
    fn full_event_queue_does_not_trap_a_stopping_worker() {
        let (events, receiver) = mpsc::sync_channel(1);
        events.try_send(Event::Quit).unwrap();
        let stopped = AtomicBool::new(false);
        let mut waits = 0;
        assert!(!send_event_wait(&events, Event::Quit, &stopped, || {
            waits += 1;
            stopped.store(true, Ordering::Relaxed);
        }));
        assert_eq!(waits, 1);
        assert!(matches!(receiver.try_recv(), Ok(Event::Quit)));
        assert!(matches!(
            receiver.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
    }

    #[test]
    fn hidden_logs_add_no_expiry_wakeups_and_visible_logs_batch_expiries() {
        let now = Instant::now();
        let scheduler = Some(now + Duration::from_secs(120));
        let soon_expiry = Some(now + Duration::from_secs(5));
        let later_expiry = Some(now + Duration::from_secs(90));

        assert_eq!(
            compute_next_deadline(None, None, false, soon_expiry, None, None, now),
            None
        );
        assert_eq!(
            compute_next_deadline(scheduler, None, false, soon_expiry, None, None, now),
            scheduler
        );
        assert_eq!(
            compute_next_deadline(scheduler, None, true, soon_expiry, None, None, now),
            Some(now + LOG_EXPIRY_MIN_WAIT)
        );
        assert_eq!(
            compute_next_deadline(scheduler, None, true, later_expiry, None, None, now),
            later_expiry
        );
    }

    #[test]
    fn loading_animation_ticks_only_while_loading_and_stops_when_idle() {
        let start = Instant::now();
        let mut animation = LoadingAnimation::default();
        assert!(!animation.sync(start, false));
        assert_eq!(animation.next_deadline(), None);
        assert_eq!(animation.frame(), 0);

        assert!(!animation.sync(start, true));
        assert_eq!(animation.frame(), 0);
        let first_tick = start + ANIMATION_INTERVAL;
        assert_eq!(animation.next_deadline(), Some(first_tick));

        let scheduler = Some(start + Duration::from_secs(120));
        assert_eq!(
            compute_next_deadline(
                scheduler,
                None,
                false,
                None,
                None,
                animation.next_deadline(),
                start
            ),
            Some(first_tick)
        );

        assert!(!animation.sync(start + Duration::from_millis(50), true));
        assert_eq!(animation.frame(), 0);

        assert!(animation.sync(first_tick, true));
        assert_eq!(animation.frame(), 1);
        assert_eq!(
            animation.next_deadline(),
            Some(first_tick + ANIMATION_INTERVAL)
        );

        let jumped = first_tick + ANIMATION_INTERVAL * 3;
        assert!(animation.sync(jumped, true));
        assert_eq!(animation.frame(), 4);

        assert!(!animation.sync(jumped + Duration::from_millis(10), false));
        assert_eq!(animation.next_deadline(), None);
        assert_eq!(animation.frame(), 0);
        assert_eq!(
            compute_next_deadline(
                scheduler,
                None,
                false,
                None,
                None,
                animation.next_deadline(),
                jumped
            ),
            scheduler
        );
    }

    #[test]
    fn section_recovery_clears_storage_full_toast_and_logs_levels() {
        let mut ui = Ui::new(Config::default());
        let logs = LogRing::default();
        let now = Instant::now();

        apply_section_notification(
            &mut ui,
            &logs,
            Section::History,
            "history: data refresh failed".into(),
            Some("No space left on device (os error 28)".into()),
        );
        let (_, entries) = logs.snapshot_since(0, now).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].level, "ERROR");
        assert!(ui.next_deadline().is_some());

        apply_section_notification(
            &mut ui,
            &logs,
            Section::History,
            "history: data refresh recovered".into(),
            None,
        );
        let (_, entries) = logs.snapshot_since(0, now).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[1].level, "INFO");
        assert!(!ui.clear_storage_errors_for(Section::History.name()));
    }
}
