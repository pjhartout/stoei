use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, Padding, Paragraph, Wrap};

use crate::store::{self, Section, State, Store};

use super::format::{clean, efficiency_lines, field_lines, loading_gauge, spinner};
use super::gpu::gpu_lines;
use super::modals::{DetailView, LogView, Modal, ModifyView, SettingsView};
use super::theme::Theme;
use super::{RuntimeStatus, Ui, source_for};

impl Ui {
    pub(super) fn render_frame(
        &mut self,
        frame: &mut Frame<'_>,
        store: &Store,
        status: &RuntimeStatus<'_>,
    ) {
        let theme = Theme::by_name(&self.config.theme);
        frame.render_widget(Block::default().style(theme.text()), frame.area());
        self.sidebar.area = Rect::default();
        if frame.area().height < 5 || frame.area().width < 18 {
            frame.render_widget(
                Paragraph::new(format!(
                    "stoei {} · resize terminal · q quit",
                    version_label(status.version)
                ))
                .style(theme.text()),
                frame.area(),
            );
            return;
        }
        let max_toast_rows = usize::from(frame.area().height.saturating_sub(4)).min(4);
        let toasts = self.toast_lines(usize::from(frame.area().width), max_toast_rows, theme);
        let [tabs, rule, body, toast_area, footer] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(toasts.len() as u16),
            Constraint::Length(1),
        ])
        .areas(frame.area());
        self.render_tabs(frame, tabs, store, status, theme);
        frame.render_widget(
            Paragraph::new("─".repeat(usize::from(rule.width))).style(theme.subtle()),
            rule,
        );
        if let Some(error) = status.unavailable {
            render_unavailable(frame, body, error, theme);
        } else {
            self.sidebar.area = body;
            let width = self.sidebar.width();
            let main = if width > 0 {
                let [main, sidebar] =
                    Layout::horizontal([Constraint::Min(1), Constraint::Length(width)]).areas(body);
                super::cluster::render_sidebar(
                    frame,
                    sidebar,
                    store,
                    &mut self.sidebar,
                    theme,
                    status.animation_frame,
                );
                main
            } else {
                body
            };
            self.render_main(frame, main, store, theme, status.animation_frame);
        }
        frame.render_widget(Paragraph::new(toasts), toast_area);
        self.render_footer(frame, footer, store, status, theme);
        if let Some(modal) = self.modals.last_mut() {
            dim_outside(frame.buffer_mut(), toast_area, theme);
            render_modal(
                frame,
                modal,
                store,
                theme,
                &self.config.keybind_mode,
                status,
            );
        }
    }

    fn toast_lines(&self, width: usize, max_rows: usize, theme: Theme) -> Vec<Line<'static>> {
        if max_rows == 0 || self.toasts.is_empty() {
            return Vec::new();
        }
        let storage: Vec<_> = self
            .toasts
            .iter()
            .rev()
            .filter(|toast| toast.storage_full)
            .take(super::MAX_STORAGE_FULL_TOASTS)
            .collect();
        let normal_limit = 3usize.saturating_sub(storage.len());
        let normal: Vec<_> = self
            .toasts
            .iter()
            .rev()
            .filter(|toast| !toast.storage_full)
            .take(normal_limit)
            .collect();
        let normal_reserved = normal.len().min(max_rows);
        let storage_budget = max_rows.saturating_sub(normal_reserved);
        let content_width = width.saturating_sub(1).max(1);
        let mut lines = Vec::new();
        for (index, toast) in storage.iter().enumerate() {
            let remaining = storage_budget.saturating_sub(lines.len());
            if remaining == 0 {
                break;
            }
            let left = storage.len() - index - 1;
            let limit = remaining.saturating_sub(left).clamp(1, 2);
            for chunk in wrap_words(&toast.text, content_width, limit) {
                lines.push(Line::from(Span::styled(
                    format!(" {chunk}"),
                    theme.role("error"),
                )));
            }
        }
        for toast in normal
            .into_iter()
            .take(max_rows.saturating_sub(lines.len()))
        {
            lines.push(Line::from(Span::styled(
                format!(" {}", toast.text),
                theme.role("warning"),
            )));
        }
        lines
    }

    fn render_tabs(
        &self,
        frame: &mut Frame<'_>,
        area: Rect,
        store: &Store,
        status: &RuntimeStatus<'_>,
        theme: Theme,
    ) {
        let tag = Span::styled(format!(" {} ", version_label(status.version)), theme.bar());
        let show_labels = usize::from(area.width).saturating_sub(tag.width()) >= 60;
        let spin = spinner(status.animation_frame);
        let mut spans = vec![
            Span::styled(" stoei ", theme.selected()),
            tag,
            Span::raw(" "),
        ];
        for (index, label) in ["Jobs", "Nodes", "Users", "Priority", "Logs"]
            .iter()
            .enumerate()
        {
            let section = match index {
                0 => Some(Section::RunningJobs),
                1 => Some(Section::Nodes),
                2 => Some(Section::AllUsersJobs),
                3 => Some(Section::FairShare),
                _ => None,
            };
            let mark = section.map_or(String::new(), |section| match store.meta(section).state {
                State::Loading => format!(" {spin}"),
                State::Error => " !".into(),
                _ => String::new(),
            });
            let active = index == self.active;
            if active {
                let text = format!(" {} {label}{mark} ", index + 1);
                spans.push(Span::styled(text, theme.selected()));
            } else if show_labels {
                spans.push(Span::styled(format!(" {}", index + 1), theme.key()));
                spans.push(Span::styled(format!(" {label}{mark} "), theme.subtle()));
            } else {
                spans.push(Span::styled(format!(" {}", index + 1), theme.key()));
                spans.push(Span::styled(format!("{mark} "), theme.subtle()));
            }
        }
        let tabs = Line::from(spans);
        let summary = active_jobs_pill(store, theme);
        if !summary.spans.is_empty() && tabs.width() + summary.width() < usize::from(area.width) {
            let [left, right] = Layout::horizontal([
                Constraint::Min(0),
                Constraint::Length(summary.width() as u16),
            ])
            .areas(area);
            frame.render_widget(Paragraph::new(tabs), left);
            frame.render_widget(Paragraph::new(summary), right);
        } else {
            frame.render_widget(Paragraph::new(tabs), area);
        }
    }

    fn render_footer(
        &self,
        frame: &mut Frame<'_>,
        area: Rect,
        store: &Store,
        status: &RuntimeStatus<'_>,
        theme: Theme,
    ) {
        frame.render_widget(Block::default().style(theme.bar()), area);
        let brand = if area.width >= 72 {
            Span::styled(" stoei ", theme.selected())
        } else {
            Span::default()
        };
        let width = usize::from(area.width) - brand.width();
        let spark = Span::styled(" ✦ ", theme.chip(theme.success));
        let command = Span::styled(" stoei update ", theme.bar_key());
        let controls_width = if status.update_available.is_some() {
            width.saturating_sub(spark.width() + command.width())
        } else {
            width
        };
        let loading = store.any_loading();
        let color = if loading {
            theme.warning
        } else if store.meta(Section::RunningJobs).state == State::Error {
            theme.error
        } else {
            theme.accent_alt
        };
        let sync = Span::styled(
            format!(
                " {} ",
                sync_label(store, status.now, status.animation_frame)
            ),
            theme.chip(color),
        );
        let sync = if controls_width >= 40 || (loading && sync.width() <= controls_width) {
            sync
        } else {
            Span::default()
        };
        let mut controls = self.global_hints(controls_width - sync.width(), theme);
        controls.push_span(sync);

        let notice = if let Some(version) = status.update_available {
            let version = version_label(version);
            let badge_width = width - controls.width() - command.width();
            let badge = [format!(" ✦ {version} landed! "), format!(" ✦ {version} ")]
                .into_iter()
                .map(|text| Span::styled(text, spark.style))
                .find(|badge| badge.width() <= badge_width)
                .unwrap_or(spark);
            Line::from(vec![badge, command])
        } else {
            Line::default()
        };
        let [start, hints, update, end] = Layout::horizontal([
            Constraint::Length(brand.width() as u16),
            Constraint::Min(0),
            Constraint::Length(notice.width() as u16),
            Constraint::Length(controls.width() as u16),
        ])
        .areas(area);
        frame.render_widget(brand, start);
        frame.render_widget(self.footer_hints(hints.width.into(), theme), hints);
        frame.render_widget(notice, update);
        frame.render_widget(controls, end);
    }

    fn global_hints(&self, width: usize, theme: Theme) -> Line<'static> {
        let emacs = self.config.keybind_mode == "emacs";
        let mut hints = if emacs {
            vec![("C-h", "help"), ("C-r", "refresh"), ("C-q", "quit")]
        } else {
            vec![("?", "help"), ("r", "refresh"), ("q", "quit")]
        };
        if self.active == 2 && !emacs {
            hints.retain(|(_, label)| *label != "refresh");
        }
        let all = hint_line(&hints, usize::MAX, theme);
        if all.width() <= width {
            return all;
        }
        hints.retain(|(_, label)| *label != "refresh");
        hints.reverse();
        hint_line(&hints, width, theme)
    }

    fn footer_hints(&self, width: usize, theme: Theme) -> Line<'static> {
        let view = &self.tables[self.table_index()];
        if view.editing_filter {
            return hint_line(&[("Enter", "apply"), ("Esc", "clear")], width, theme);
        }
        let (filter, sort, settings) = if self.config.keybind_mode == "emacs" {
            ("C-s", "C-o", "C-,")
        } else {
            ("/", "o", "s")
        };
        let mut hints = match self.active {
            4 => vec![("b", "sidebar"), ("↑↓", "scroll"), (filter, "filter")],
            _ => vec![
                ("b", "sidebar"),
                ("Enter", "inspect"),
                (filter, "filter"),
                (sort, "sort"),
            ],
        };
        if !view.filter.is_empty() {
            hints.push(("Esc", "clear"));
        }
        if self.active == 0 {
            hints.extend([("c", "cancel"), ("i", "job ID")]);
        }
        hints.extend([(settings, "settings"), ("L", "load")]);
        hint_line(&hints, width, theme)
    }

    fn render_main(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        store: &Store,
        theme: Theme,
        anim: usize,
    ) {
        let index = self.table_index();
        let heading_height = u16::from(matches!(self.active, 0 | 2 | 3));
        let gap = u16::from(heading_height > 0 && area.height > 8);
        let [heading, _, filter, mut content] = Layout::vertical([
            Constraint::Length(heading_height),
            Constraint::Length(gap),
            Constraint::Length(u16::from(
                self.tables[index].editing_filter || !self.tables[index].filter.is_empty(),
            )),
            Constraint::Min(0),
        ])
        .areas(area);
        frame.render_widget(
            Paragraph::new(self.main_heading(store, heading.width, theme, anim)),
            heading,
        );
        if filter.height > 0 {
            let view = &self.tables[index];
            frame.render_widget(
                Paragraph::new(format!(
                    " /{}{}  · {} rows",
                    clean(&view.filter),
                    if view.editing_filter { "▏" } else { "" },
                    view.indices.len()
                ))
                .style(theme.title()),
                filter,
            );
        }
        if index == 8 {
            content = render_my_summary(frame, content, store, theme, anim);
        }
        if self.active == 3 && matches!(self.priority_pane, 1 | 2) {
            content = render_share_note(frame, content, store, self.priority_pane == 2, theme);
        }
        let source = source_for(index, store, &self.log_snapshot);
        if self.tables[index].indices.is_empty() {
            let lines = empty_lines(
                self.active,
                index,
                store,
                !self.tables[index].filter.is_empty(),
                usize::from(content.width),
                theme,
                anim,
            );
            frame.render_widget(Paragraph::new(lines).style(theme.subtle()), content);
        } else {
            self.tables[index].render(frame, content, &source, self.today, theme);
        }
    }

    fn main_heading(&self, store: &Store, width: u16, theme: Theme, anim: usize) -> Line<'static> {
        match self.active {
            0 => usage_banner(store, theme, anim),
            2 => subtab_line(
                "User Overview",
                &["r Running", "p Pending"],
                usize::from(self.users_pending),
                width,
                theme,
            ),
            3 => subtab_line(
                "Priority",
                &["m My Priority", "u Active Users", "a Accounts", "j Jobs"],
                self.priority_pane,
                width,
                theme,
            ),
            _ => Line::default(),
        }
    }
}

fn active_jobs_pill(store: &Store, theme: Theme) -> Line<'static> {
    if !store.has_data(Section::RunningJobs) {
        return Line::default();
    }
    let mut running = 0usize;
    let mut pending = 0usize;
    for job in &store.running_jobs {
        let state = job
            .state
            .split_whitespace()
            .next()
            .unwrap_or("")
            .to_ascii_uppercase();
        match state.as_str() {
            "RUNNING" | "R" | "COMPLETING" | "CG" => running += 1,
            "PENDING" | "PD" | "REQUEUED" | "RQ" | "CONFIGURING" | "CF" => pending += 1,
            _ => {}
        }
    }
    if running == 0 && pending == 0 {
        return Line::default();
    }
    let mut spans = vec![Span::raw(" ")];
    if running > 0 {
        spans.push(Span::styled(
            format!("● {running}"),
            theme.role("success").add_modifier(Modifier::BOLD),
        ));
    }
    if running > 0 && pending > 0 {
        spans.push(Span::styled(" · ", theme.subtle()));
    }
    if pending > 0 {
        spans.push(Span::styled(
            format!("◌ {pending}"),
            theme.role("warning").add_modifier(Modifier::BOLD),
        ));
    }
    spans.push(Span::raw(" "));
    Line::from(spans)
}

fn version_label(version: &str) -> String {
    let version = clean(version);
    if version == "dev" {
        version
    } else {
        format!("v{}", version.strip_prefix('v').unwrap_or(&version))
    }
}

fn render_unavailable(frame: &mut Frame<'_>, area: Rect, error: &str, theme: Theme) {
    frame.render_widget(
        Paragraph::new(vec![
            Line::from(Span::styled("Slurm is unavailable", theme.role("error"))),
            Line::default(),
            Line::from(clean(error)),
            Line::default(),
            Line::from("Run stoei on a login node with squeue and scontrol on PATH."),
            Line::from("Press r to retry, ? for help, s for settings, or q to quit."),
        ])
        .wrap(Wrap { trim: false })
        .style(theme.text()),
        area,
    );
}

fn hint_line(hints: &[(&str, &str)], mut width: usize, theme: Theme) -> Line<'static> {
    let mut line = Line::default();
    for (key, label) in hints {
        let key = Span::styled(format!(" {key}"), theme.bar_key());
        let label = Span::styled(format!(" {label} "), theme.bar());
        let needed = key.width() + label.width();
        if needed > width {
            break;
        }
        width -= needed;
        line.extend([key, label]);
    }
    line
}

fn sync_label(store: &Store, now: std::time::Instant, anim: usize) -> String {
    if store.any_loading() {
        return format!("{} Refreshing…", spinner(anim));
    }
    let meta = store.meta(Section::RunningJobs);
    let Some(updated) = meta.last_success else {
        return match meta.state {
            State::Error => "sync !",
            _ => "sync -",
        }
        .into();
    };
    let age = now.saturating_duration_since(updated).as_secs();
    if age < 60 {
        format!("sync {age}s")
    } else if age < 3600 {
        format!("sync {}m", age / 60)
    } else {
        format!("sync {}h", age / 3600)
    }
}

fn subtab_line(
    title: &str,
    labels: &[&str],
    active: usize,
    width: u16,
    theme: Theme,
) -> Line<'static> {
    let full_width = title.len() + 3 + labels.iter().map(|label| label.len() + 2).sum::<usize>();
    let compact = full_width > usize::from(width);
    if width < 28 {
        return Line::from(Span::styled(
            format!(" {} ", labels[active]),
            theme.selected(),
        ));
    }
    let mut spans = vec![Span::styled(format!(" {title}  "), theme.title())];
    spans.extend(labels.iter().enumerate().map(|(index, label)| {
        let label = if compact && index != active {
            label.split_whitespace().next().unwrap_or(label)
        } else {
            label
        };
        Span::styled(
            format!(" {label} "),
            if index == active {
                theme.selected()
            } else {
                theme.subtle()
            },
        )
    }));
    Line::from(spans)
}

fn usage_banner(store: &Store, theme: Theme, anim: usize) -> Line<'static> {
    let mut spans = vec![Span::styled(
        format!(" {} ", clean(&store.user)),
        theme.selected(),
    )];
    let usage = store.my_job_stats();
    if usage.job_count > 0 {
        let mut parts = vec![
            ("cpu", usage.total_cpus.to_string()),
            ("mem", super::cluster::compact_memory(usage.total_memory_gb)),
        ];
        if usage.total_gpus > 0 {
            let types = compact_gpu_types(&usage.gpu_types);
            parts.push((
                "gpu",
                if types.is_empty() {
                    usage.total_gpus.to_string()
                } else {
                    clean(&types)
                },
            ));
        }
        parts.extend([
            ("node", usage.total_nodes.to_string()),
            (
                "task",
                format!(
                    "{} ({}A·{}J)",
                    usage.job_count, usage.array_count, usage.plain_job_count
                ),
            ),
        ]);
        for (index, (label, value)) in parts.into_iter().enumerate() {
            if index > 0 {
                spans.push(Span::styled(" · ", theme.subtle()));
            } else {
                spans.push(Span::raw("  "));
            }
            let value_style = if label == "gpu" {
                theme.role("success").add_modifier(Modifier::BOLD)
            } else {
                theme.text().add_modifier(Modifier::BOLD)
            };
            spans.extend([
                Span::styled(format!("{label} "), theme.subtle()),
                Span::styled(value, value_style),
            ]);
        }
        if usage.generic_gpu_jobs > 0 {
            spans.push(Span::styled(
                format!("  {}j generic gpu", usage.generic_gpu_jobs),
                theme.subtle(),
            ));
        }
    } else if store.has_data(Section::RunningJobs) {
        spans.push(Span::styled(" no running jobs", theme.subtle()));
    } else if store.meta(Section::RunningJobs).state == State::Error {
        spans.push(Span::styled(" usage unavailable", theme.subtle()));
    } else {
        spans.push(Span::styled(
            format!(" {} ", spinner(anim)),
            theme.text().fg(theme.accent),
        ));
        spans.push(Span::styled("Loading usage…", theme.subtle()));
    }
    if store.meta(Section::RunningJobs).state == State::Error
        && store.has_data(Section::RunningJobs)
    {
        spans.push(Span::styled(
            "  refresh failed · last known jobs",
            theme.role("warning"),
        ));
    }
    Line::from(spans)
}

fn compact_gpu_types(types: &str) -> String {
    types
        .split(", ")
        .filter(|part| {
            !part
                .trim_start_matches(|ch: char| ch.is_ascii_digit() || ch == 'x' || ch == ' ')
                .eq_ignore_ascii_case("gpu")
        })
        .map(|part| part.replacen("x ", "×", 1))
        .collect::<Vec<_>>()
        .join(" ")
}

fn render_share_note(
    frame: &mut Frame<'_>,
    area: Rect,
    store: &Store,
    accounts: bool,
    theme: Theme,
) -> Rect {
    if !store.has_data(Section::FairShare) {
        return area;
    }
    let (total, shown, noun) = if accounts {
        (
            store
                .fair_share
                .iter()
                .filter(|entry| entry.is_account())
                .count(),
            store.ranked_accounts().len(),
            "accounts",
        )
    } else {
        (
            store
                .fair_share
                .iter()
                .filter(|entry| !entry.user.is_empty())
                .map(|entry| entry.user.as_str())
                .collect::<std::collections::BTreeSet<_>>()
                .len(),
            store.ranked_users().len(),
            "users",
        )
    };
    let [note, body] = Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(area);
    frame.render_widget(
        Paragraph::new(if total > shown {
            format!(
                " {shown} active {noun} · {} without recent usage hidden",
                total - shown
            )
        } else {
            format!(" {shown} active {noun}")
        })
        .style(theme.subtle()),
        note,
    );
    body
}

fn render_my_summary(
    frame: &mut Frame<'_>,
    area: Rect,
    store: &Store,
    theme: Theme,
    anim: usize,
) -> Rect {
    let lines = wrap_summary(
        my_summary_lines(store, theme, anim),
        usize::from(area.width),
        usize::from(area.height.saturating_sub(4)),
    );
    let height = (lines.len().min(usize::from(u16::MAX)) as u16).min(area.height.saturating_sub(4));
    let [summary, body] =
        Layout::vertical([Constraint::Length(height), Constraint::Min(0)]).areas(area);
    frame.render_widget(Paragraph::new(lines).style(theme.text()), summary);
    body
}

fn wrap_summary(lines: Vec<Line<'static>>, width: usize, max_rows: usize) -> Vec<Line<'static>> {
    let mut wrapped = Vec::new();
    if width == 0 {
        return wrapped;
    }
    for line in lines {
        if wrapped.len() >= max_rows {
            break;
        }
        if line.width() <= width {
            wrapped.push(line);
            continue;
        }
        let hanging = if line.spans.len() == 2 {
            line.spans[0].width()
        } else {
            1
        };
        let prefix_width = if hanging + 12 < width { hanging } else { 1 };
        let text = line
            .spans
            .iter()
            .skip(usize::from(line.spans.len() == 2))
            .map(|span| span.content.as_ref())
            .collect::<String>();
        let style = line.spans.last().map(|span| span.style).unwrap_or_default();
        let label = (line.spans.len() == 2).then(|| line.spans[0].clone());
        if prefix_width < hanging
            && let Some(label) = &label
        {
            wrapped.push(Line::from(label.clone()));
        }
        let chunks = wrap_words(
            &text,
            width.saturating_sub(prefix_width).max(1),
            max_rows.saturating_sub(wrapped.len()),
        );
        for (index, chunk) in chunks.into_iter().enumerate() {
            let prefix = if index == 0 && prefix_width == hanging {
                label.clone().unwrap_or_else(|| Span::raw(" "))
            } else {
                Span::raw(" ".repeat(prefix_width))
            };
            wrapped.push(Line::from(vec![prefix, Span::styled(chunk, style)]));
        }
    }
    wrapped
}

fn wrap_words(text: &str, width: usize, max_rows: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut line = String::new();
    let mut used = 0;
    for mut word in text.split_whitespace() {
        if lines.len() >= max_rows {
            return lines;
        }
        let mut word_width = Span::raw(word).width();
        if !line.is_empty() && used + 1 + word_width > width {
            lines.push(std::mem::take(&mut line));
            used = 0;
        }
        while word_width > width {
            if lines.len() >= max_rows {
                return lines;
            }
            let end = fitting_prefix(word, width);
            lines.push(word[..end].to_owned());
            word_width = word_width.saturating_sub(Span::raw(&word[..end]).width());
            word = &word[end..];
        }
        if !line.is_empty() {
            line.push(' ');
            used += 1;
        }
        line.push_str(word);
        used += word_width;
    }
    if !line.is_empty() && lines.len() < max_rows {
        lines.push(line);
    }
    lines
}

fn fitting_prefix(text: &str, width: usize) -> usize {
    let mut used = 0;
    let mut end = 0;
    for (index, ch) in text.char_indices() {
        let mut bytes = [0; 4];
        let char_width = Span::raw(&*ch.encode_utf8(&mut bytes)).width();
        if used + char_width > width && end > 0 {
            break;
        }
        used += char_width;
        end = index + ch.len_utf8();
    }
    end
}

fn my_summary_lines(store: &Store, theme: Theme, anim: usize) -> Vec<Line<'static>> {
    let rank = store::find_ranked_user(store.ranked_users(), &store.user);
    let association = rank.map(|rank| &rank.entry).or_else(|| {
        store
            .fair_share
            .iter()
            .find(|entry| entry.user == store.user)
    });
    let who = association
        .map(|entry| format!("{} · {}", clean(&store.user), clean(&entry.account)))
        .unwrap_or_else(|| clean(&store.user));
    let mut lines = vec![Line::from(vec![
        Span::styled(" Your Priority ", theme.title()),
        Span::styled(format!("— {who}"), theme.text()),
    ])];
    my_share_lines(store, association, rank, theme, anim, &mut lines);
    lines.push(Line::default());
    my_config_lines(store, theme, &mut lines);
    let heading = if store.has_data(Section::PendingPrio) {
        let count = store
            .ranked_pending()
            .iter()
            .filter(|row| row.entry.user == store.user)
            .count();
        format!(" Your pending jobs ({count})")
    } else if store.meta(Section::PendingPrio).state == State::Error {
        " Your pending jobs · unavailable".into()
    } else {
        format!(" Your pending jobs · {} Loading…", spinner(anim))
    };
    lines.push(Line::from(Span::styled(heading, theme.title())));
    lines
}

fn my_share_lines(
    store: &Store,
    association: Option<&store::FairShareEntry>,
    rank: Option<&store::RankedShare>,
    theme: Theme,
    anim: usize,
    lines: &mut Vec<Line<'static>>,
) {
    if !store.has_data(Section::FairShare) {
        if store.meta(Section::FairShare).state == State::Error {
            lines.push(Line::from(Span::styled(
                " Fair-share unavailable",
                theme.subtle(),
            )));
        } else {
            lines.push(Line::from(vec![
                Span::styled(
                    format!(" {} ", spinner(anim)),
                    theme.text().fg(theme.accent),
                ),
                Span::styled("Loading fair-share…", theme.subtle()),
            ]));
        }
        return;
    }
    let Some(entry) = association else {
        lines.push(Line::from(" No fair-share association found."));
        return;
    };
    let standing = rank
        .map(|rank| {
            format!(
                "{} · {}",
                store::format_rank(rank.rank, rank.total, "active users"),
                rank.band.label()
            )
        })
        .unwrap_or_else(|| "Unused · no recent usage".into());
    lines.push(summary_line(
        "Fair-share factor",
        format!("{}   {standing}", clean(&entry.fair_share)),
        theme,
    ));
    let ratio = store::usage_ratio(entry);
    lines.push(summary_line(
        "Usage vs share",
        format!(
            "{} · {} usage on a {} share",
            store::format_ratio(ratio.unwrap_or(0.0), ratio.is_some()),
            store::format_percent(&entry.effectv_usage),
            store::format_percent(&entry.norm_shares)
        ),
        theme,
    ));
    if store.has_data(Section::PriorityConfig)
        && let Some(recovery) = ratio
            .and_then(|ratio| store::recovery_time(ratio, store.priority_config.decay_half_life))
    {
        lines.push(summary_line(
            "Recovery",
            format!(
                "about {} without jobs to reach 1× your share",
                store::format_days(recovery)
            ),
            theme,
        ));
    }
}

fn my_config_lines(store: &Store, theme: Theme, lines: &mut Vec<Line<'static>>) {
    if !store.has_data(Section::PriorityConfig) {
        return;
    }
    let cfg = &store.priority_config;
    lines.push(Line::from(Span::styled(
        " How priority is computed here",
        theme.title(),
    )));
    if cfg.multifactor() {
        let weights = &cfg.weights;
        let parts = [
            ("FairShare", weights.fair_share),
            ("Age", weights.age),
            ("JobSize", weights.job_size),
            ("Partition", weights.partition),
            ("QOS", weights.qos),
            ("Assoc", weights.assoc),
        ]
        .into_iter()
        .filter(|(_, weight)| *weight > 0)
        .map(|(label, weight)| format!("{label} {weight}"))
        .collect::<Vec<_>>();
        lines.push(Line::from(format!(" {}", parts.join(" · "))));
        if !weights.tres.is_empty() {
            lines.push(Line::from(format!(" TRES {}", clean(&weights.tres))));
        }
    } else {
        lines.push(Line::from(format!(
            " {} · jobs start in submission order",
            clean(&cfg.priority_type)
        )));
    }
    lines.push(Line::default());
}

fn summary_line(label: &str, value: String, theme: Theme) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!(" {label:<19} "), theme.subtle()),
        Span::styled(value, theme.text()),
    ])
}

fn empty_lines(
    active: usize,
    index: usize,
    store: &Store,
    filtering: bool,
    width: usize,
    theme: Theme,
    anim: usize,
) -> Vec<Line<'static>> {
    if filtering {
        return vec![Line::from(" No rows match this filter.")];
    }
    let section = match active {
        0 => Some(Section::RunningJobs),
        1 => Some(Section::Nodes),
        2 => Some(Section::AllUsersJobs),
        3 => Some(if matches!(index, 6 | 8) {
            Section::PendingPrio
        } else {
            Section::FairShare
        }),
        _ => None,
    };
    if let Some(section) = section {
        let meta = store.meta(section);
        match meta.state {
            State::Idle | State::Loading => {
                let mut lines = vec![Line::from(vec![
                    Span::styled(
                        format!(" {} ", spinner(anim)),
                        theme.text().fg(theme.accent),
                    ),
                    Span::styled("Loading…", theme.subtle()),
                ])];
                let bar = loading_bar_line(width, anim, theme);
                if !bar.spans.is_empty() {
                    lines.push(bar);
                }
                lines
            }
            State::Error => vec![Line::from(format!(
                " {}",
                clean(meta.err.as_deref().unwrap_or("Data could not be loaded"))
            ))],
            State::Loaded => vec![Line::from(" No rows to display.")],
        }
    } else {
        vec![Line::from(" No log entries yet.")]
    }
}

fn render_modal(
    frame: &mut Frame<'_>,
    modal: &mut Modal,
    store: &Store,
    theme: Theme,
    key_mode: &str,
    status: &RuntimeStatus<'_>,
) {
    let area = modal_area(frame.area(), modal);
    frame.render_widget(Clear, area);
    let short_hint = keyed_line(
        &format!(" {} ", modal_short_hint(modal)),
        theme.subtle(),
        theme,
    );
    let hint = Some(keyed_line(
        &format!(" {} ", modal_hint(modal)),
        theme.subtle(),
        theme,
    ))
    .filter(|hint| hint.width() + 4 <= usize::from(area.width))
    .unwrap_or(short_hint);
    let horizontal = u16::from(area.width >= 28) * 2;
    let vertical = u16::from(area.height >= 7);
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(theme.text().fg(theme.accent))
        .title(Span::styled(modal_title(modal), theme.title()))
        .title_bottom(hint)
        .padding(Padding::new(horizontal, horizontal, vertical, vertical))
        .style(theme.text());
    let inner = block.inner(area);
    frame.render_widget(block, area);
    render_modal_content(frame, inner, modal, store, theme, key_mode, status);
}

/// Fades everything behind a modal except toasts, which may report the modal's own actions.
fn dim_outside(buffer: &mut Buffer, keep: Rect, theme: Theme) {
    let area = buffer.area;
    for y in (area.top()..area.bottom()).filter(|y| !(keep.top()..keep.bottom()).contains(y)) {
        for x in area.left()..area.right() {
            let cell = &mut buffer[(x, y)];
            cell.fg = theme.dimmed(cell.fg);
            cell.bg = theme.dimmed(cell.bg);
        }
    }
}

/// Styles the backtick-quoted keys in `text` and the rest with `style`.
pub(super) fn keyed_line(text: &str, style: ratatui::style::Style, theme: Theme) -> Line<'static> {
    Line::from(
        text.split('`')
            .enumerate()
            .filter(|(_, part)| !part.is_empty())
            .map(|(index, part)| {
                Span::styled(
                    part.to_owned(),
                    if index % 2 == 1 { theme.key() } else { style },
                )
            })
            .collect::<Vec<_>>(),
    )
}

fn modal_title(modal: &Modal) -> String {
    match modal {
        Modal::Job(view) => format!(" Job {} ", clean(&view.id)),
        Modal::Node(view) => format!(" Node {} ", clean(&view.name)),
        Modal::Gpu(view) => format!(" GPU snapshot · job {} ", clean(&view.id)),
        Modal::Info { name, account, .. } => format!(
            " {} {} ",
            if *account { "Account" } else { "User" },
            clean(name)
        ),
        Modal::Log(view) => format!(" {} · {} ", view.label, clean(&view.path.to_string_lossy())),
        Modal::Modify(view) => format!(" Modify job {} ", clean(&view.id)),
        Modal::Cancel { .. } => " Cancel job ".into(),
        Modal::Input { .. } => " Inspect job ".into(),
        Modal::Settings(_) => " Settings ".into(),
        Modal::Help { .. } => " Help ".into(),
        Modal::Load { .. } => " Cluster load ".into(),
    }
}

fn modal_hint(modal: &Modal) -> &'static str {
    match modal {
        Modal::Job(_) => "`Esc` close · `v` GPUs · `o`/`e` logs · `m` modify · `r` reload",
        Modal::Gpu(_) => "`Esc` back · `r` refresh · `↑↓` scroll · `←→` pan",
        Modal::Log(_) => "`Esc` close · `/` search · `n`/`N` match · `r` reload · `e` editor",
        Modal::Modify(view) if view.editing => "`Esc` back · `Enter` apply · `C-u` clear",
        Modal::Modify(_) => "`Esc` close · `↑↓` choose · `Enter` edit/apply",
        Modal::Cancel { .. } => "`Esc` abort · `←→`/`Tab` choose · `Enter` confirm",
        Modal::Input { .. } => "`Esc` close · `Enter` inspect",
        Modal::Settings(_) => "`Esc` cancel · `C-s` save · `↑↓` field · `←→` change",
        _ => "`Esc` close · `↑↓` scroll · `←→` pan",
    }
}

fn modal_short_hint(modal: &Modal) -> &'static str {
    match modal {
        Modal::Settings(_) => "`Esc` cancel · `C-s` save",
        Modal::Modify(view) if view.editing => "`Esc` back · `Enter` apply",
        Modal::Modify(_) => "`Esc` close · `Enter` edit",
        Modal::Cancel { .. } => "`Esc` abort · `Enter` confirm",
        Modal::Input { .. } => "`Esc` close · `Enter` inspect",
        Modal::Log(_) => "`Esc` close · `/` search",
        Modal::Gpu(_) => "`Esc` back · `r` refresh",
        Modal::Job(_) => "`Esc` close · `v` GPUs · `r` reload",
        _ => "`Esc` close · `↑↓` scroll",
    }
}

fn render_modal_content(
    frame: &mut Frame<'_>,
    area: Rect,
    modal: &mut Modal,
    store: &Store,
    theme: Theme,
    key_mode: &str,
    status: &RuntimeStatus<'_>,
) {
    let anim = status.animation_frame;
    match modal {
        Modal::Job(view) => render_scrolled(
            frame,
            area,
            detail_lines(view, usize::from(area.width), theme, anim),
            &mut view.scroll,
            &mut view.horizontal,
            theme,
        ),
        Modal::Gpu(view) => render_scrolled(
            frame,
            area,
            gpu_lines(view, usize::from(area.width), theme, anim),
            &mut view.scroll,
            &mut view.horizontal,
            theme,
        ),
        Modal::Node(view) => render_node(frame, area, view, store, theme, anim),
        Modal::Info {
            name,
            account,
            scroll,
            horizontal,
        } => render_scrolled(
            frame,
            area,
            priority_lines(store, name, *account, usize::from(area.width), theme, anim),
            scroll,
            horizontal,
            theme,
        ),
        Modal::Log(view) => render_log(frame, area, view, theme, anim),
        Modal::Modify(view) => render_modify(frame, area, view, theme, anim),
        Modal::Cancel { id, yes } => render_cancel(frame, area, id, *yes, theme),
        Modal::Input { text, error } => {
            render_job_input(frame, area, text, error.as_deref(), theme)
        }
        Modal::Settings(view) => render_settings(frame, area, view, theme, anim),
        Modal::Help { scroll, horizontal } => render_scrolled(
            frame,
            area,
            help_lines(key_mode, status.version, theme),
            scroll,
            horizontal,
            theme,
        ),
        Modal::Load { scroll, horizontal } => render_scrolled(
            frame,
            area,
            super::cluster::lines(store, theme, usize::from(area.width), anim),
            scroll,
            horizontal,
            theme,
        ),
    }
}

fn render_node(
    frame: &mut Frame<'_>,
    area: Rect,
    view: &mut super::modals::NodeView,
    store: &Store,
    theme: Theme,
    anim: usize,
) {
    let mut lines = loading_lines(view.loading, view.error.as_deref(), theme, anim);
    if view.loading && view.detail.is_none() {
        let bar = loading_bar_line(usize::from(area.width), anim, theme);
        if !bar.spans.is_empty() {
            lines.push(bar);
        }
    }
    if let Some(detail) = &view.detail {
        lines.extend(field_lines(&detail.fields, true, theme));
    }
    let jobs = store::jobs_on_node(&store.all_users_jobs, &view.name);
    if !jobs.is_empty() {
        lines.push(Line::from(Span::styled(" Jobs on node ", theme.title())));
        lines.push(Line::from(
            " User          JobID         Name                    CPUs  GPUs   Time",
        ));
        for job in jobs.iter().take(30) {
            lines.push(Line::from(format!(
                " {:<13} {:<13} {:<23} {:>4}  {:>4}   {}",
                clean(&job.user),
                clean(&job.id),
                clean(&job.name),
                job.cpus,
                job.gpus,
                clean(&job.time)
            )));
        }
        if jobs.len() > 30 {
            lines.push(Line::from(format!(" … and {} more jobs", jobs.len() - 30)));
        }
    }
    render_scrolled(
        frame,
        area,
        lines,
        &mut view.scroll,
        &mut view.horizontal,
        theme,
    );
}

fn render_cancel(frame: &mut Frame<'_>, area: Rect, id: &str, yes: bool, theme: Theme) {
    let buttons = Line::from(vec![
        Span::styled(
            "  Yes  ",
            if yes {
                theme.chip(theme.error)
            } else {
                theme.text()
            },
        ),
        Span::raw("   "),
        Span::styled("  No  ", if yes { theme.text() } else { theme.selected() }),
    ]);
    let question = if id.contains('_') {
        format!(" Cancel array tasks {id}?")
    } else {
        format!(" Cancel job {id} (all tasks if an array)?")
    };
    let lines = vec![Line::from(question), Line::default(), buttons];
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .style(theme.text()),
        area,
    );
}

fn render_job_input(
    frame: &mut Frame<'_>,
    area: Rect,
    text: &str,
    error: Option<&str>,
    theme: Theme,
) {
    let mut lines = vec![
        Line::from(" Job ID (for example 12345 or 12345_4)"),
        Line::default(),
        Line::from(Span::styled(format!(" › {}▏", clean(text)), theme.title())),
    ];
    if let Some(error) = error {
        lines.push(Line::from(Span::styled(clean(error), theme.role("error"))));
    }
    frame.render_widget(Paragraph::new(lines).style(theme.text()), area);
}

fn detail_lines(view: &DetailView, width: usize, theme: Theme, anim: usize) -> Vec<Line<'static>> {
    let mut lines = loading_lines(view.loading, view.error.as_deref(), theme, anim);
    if view.loading && view.snapshot.is_none() {
        let bar = loading_bar_line(width, anim, theme);
        if !bar.spans.is_empty() {
            lines.push(bar);
        }
    }
    if let Some(snapshot) = &view.snapshot {
        if snapshot.detail.source == "sacct" {
            lines.push(Line::from(Span::styled(
                " Controller no longer has this job — showing its accounting record.",
                theme.subtle(),
            )));
        }
        if snapshot.detail.source == "journal" {
            lines.push(Line::from(Span::styled(
                " Showing the recorded journal outcome.",
                theme.subtle(),
            )));
        }
        if let Some(usage) = &snapshot.usage {
            lines.extend(efficiency_lines(usage, &snapshot.detail.fields, theme));
        }
        if let Some(note) = &snapshot.note {
            lines.push(Line::from(Span::styled(
                format!(" {}", clean(note)),
                theme.subtle(),
            )));
            lines.push(Line::default());
        }
        lines.extend(field_lines(&snapshot.detail.fields, false, theme));
    }
    lines
}

pub(super) fn loading_lines(
    loading: bool,
    error: Option<&str>,
    theme: Theme,
    anim: usize,
) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    if loading {
        lines.push(Line::from(Span::styled(
            format!(" {} Loading…", spinner(anim)),
            theme.role("warning"),
        )));
    }
    if let Some(error) = error {
        lines.push(Line::from(Span::styled(clean(error), theme.role("error"))));
    }
    lines
}

pub(super) fn loading_bar_line(width: usize, anim: usize, theme: Theme) -> Line<'static> {
    let bar_width = width.saturating_sub(2).min(24);
    if bar_width < 4 {
        return Line::default();
    }
    let mut spans = vec![Span::raw(" ")];
    spans.extend(loading_gauge(
        bar_width,
        anim,
        theme.text().fg(theme.accent),
        theme.text().fg(theme.track()),
    ));
    Line::from(spans)
}

fn render_log(frame: &mut Frame<'_>, area: Rect, view: &mut LogView, theme: Theme, anim: usize) {
    let show_feedback = view.tail.is_some() && (view.loading || view.error.is_some());
    let feedback_height = u16::from(show_feedback);
    let [body, feedback, status] = Layout::vertical([
        Constraint::Min(0),
        Constraint::Length(feedback_height),
        Constraint::Length(1),
    ])
    .areas(area);
    view.height = usize::from(body.height).max(1);
    view.offset = view.offset.min(view.max_offset());
    let mut lines = if view.tail.is_none() {
        let mut lines = loading_lines(view.loading, view.error.as_deref(), theme, anim);
        if view.loading {
            let bar = loading_bar_line(usize::from(body.width), anim, theme);
            if !bar.spans.is_empty() {
                lines.push(bar);
            }
        }
        lines
    } else {
        Vec::new()
    };
    if let Some(tail) = &view.tail {
        lines = tail
            .lines
            .iter()
            .enumerate()
            .skip(view.offset)
            .take(view.height)
            .map(|(index, line)| {
                let mut spans = Vec::new();
                if view.show_lines {
                    spans.push(Span::styled(
                        format!("{:>7} │ ", tail.first_line.saturating_add(index as u64)),
                        theme.subtle(),
                    ));
                }
                let highlighted = view.matches.binary_search(&index).is_ok();
                spans.push(Span::styled(
                    clean(line),
                    if highlighted {
                        theme.text().fg(theme.warning).add_modifier(Modifier::BOLD)
                    } else {
                        theme.text()
                    },
                ));
                Line::from(spans)
            })
            .collect();
        if tail.lines.is_empty() {
            lines.push(Line::from(" (empty file)"));
        }
    }
    let has_scrollbar = view
        .tail
        .as_ref()
        .is_some_and(|tail| tail.lines.len() > view.height)
        && body.width >= 4;
    let body_content = if has_scrollbar {
        Rect {
            width: body.width - 1,
            ..body
        }
    } else {
        body
    };
    frame.render_widget(
        Paragraph::new(lines)
            .scroll((0, view.horizontal))
            .style(theme.text()),
        body_content,
    );
    if has_scrollbar && let Some(tail) = &view.tail {
        render_scrollbar(
            frame,
            body,
            tail.lines.len(),
            view.height,
            view.offset,
            theme,
        );
    }
    if show_feedback {
        frame.render_widget(
            Paragraph::new(loading_lines(
                view.loading,
                view.error.as_deref(),
                theme,
                anim,
            )),
            feedback,
        );
    }
    frame.render_widget(
        Paragraph::new(log_status(view)).style(theme.subtle()),
        status,
    );
}

fn log_status(view: &LogView) -> String {
    if view.searching {
        format!(" /{}▏  Enter search · Esc finish", clean(&view.search))
    } else if !view.search.is_empty() {
        format!(" /{} · {} matches", clean(&view.search), view.matches.len())
    } else if let Some(tail) = &view.tail {
        format!(
            " Lines {}–{} of {} · {} retained",
            tail.first_line.saturating_add(view.offset as u64),
            tail.first_line.saturating_add(
                (view.offset + view.height)
                    .min(tail.lines.len())
                    .saturating_sub(1) as u64
            ),
            tail.total_lines,
            tail.lines.len()
        )
    } else {
        String::new()
    }
}

fn render_modify(frame: &mut Frame<'_>, area: Rect, view: &ModifyView, theme: Theme, anim: usize) {
    let mut lines = Vec::new();
    if view.pending_id.is_some() {
        lines.push(Line::from(Span::styled(
            format!(" {} Applying…", spinner(anim)),
            theme.role("warning"),
        )));
    }
    if view.editing {
        let row = &view.rows[view.selected];
        lines.push(Line::from(format!(" {} · job {}", row.key, row.target)));
        if row.key.eq_ignore_ascii_case("partition") {
            lines.push(Line::from(Span::styled(
                " Only pending jobs or array tasks will change partition.",
                theme.subtle(),
            )));
        }
        lines.push(Line::default());
        lines.push(Line::from(Span::styled(
            format!(" › {}▏", clean(&view.input)),
            theme.title(),
        )));
    } else {
        for (index, row) in view.rows.iter().enumerate() {
            let marker = if index == view.selected { "›" } else { " " };
            lines.push(Line::from(Span::styled(
                format!(" {marker} {:<20} {}", row.key, clean(&row.value)),
                if index == view.selected {
                    theme.selected()
                } else {
                    theme.text()
                },
            )));
        }
    }
    if let Some(error) = &view.error {
        lines.push(Line::default());
        lines.push(Line::from(Span::styled(clean(error), theme.role("error"))));
    }
    frame.render_widget(
        Paragraph::new(lines)
            .style(theme.text())
            .wrap(Wrap { trim: false }),
        area,
    );
}

fn render_settings(
    frame: &mut Frame<'_>,
    area: Rect,
    view: &SettingsView,
    theme: Theme,
    anim: usize,
) {
    let [fields, note] = Layout::vertical([
        Constraint::Min(0),
        Constraint::Length(u16::from(area.height > 1)),
    ])
    .areas(area);
    let labels = if fields.width >= 48 {
        [
            "Theme",
            "Refresh interval",
            "History window",
            "Log viewer lines",
            "Keybindings",
        ]
    } else {
        ["Theme", "Refresh", "History", "Log lines", "Keys"]
    };
    let label_width = if fields.width >= 48 {
        18
    } else if fields.width >= 28 {
        12
    } else {
        8
    };
    let first = view
        .field
        .saturating_sub(usize::from(fields.height).saturating_sub(1));
    let lines: Vec<_> = labels
        .iter()
        .zip(view.values.iter())
        .enumerate()
        .skip(first)
        .take(usize::from(fields.height))
        .map(|(index, (label, value))| {
            settings_field(index, label, value, view.field, label_width, theme)
        })
        .collect();
    frame.render_widget(Paragraph::new(lines).style(theme.text()), fields);
    let (text, style) = if let Some(error) = &view.error {
        (clean(error), theme.role("error"))
    } else if view.saving {
        (format!("{} Saving…", spinner(anim)), theme.role("warning"))
    } else {
        (
            match view.field {
                1 => "Refresh interval: 120–300 seconds",
                2 => "History window: 1–90 days",
                3 => "Log viewer: 500–100000 lines",
                _ => "Use ←/→ to cycle options",
            }
            .into(),
            theme.subtle(),
        )
    };
    frame.render_widget(Paragraph::new(text).style(style), note);
}

fn settings_field(
    index: usize,
    label: &str,
    value: &str,
    field: usize,
    label_width: usize,
    theme: Theme,
) -> Line<'static> {
    let selected = index == field;
    let value = if index == 0 || index == 4 {
        format!("‹ {} ›", clean(value))
    } else {
        format!("{}{}", clean(value), if selected { "▏" } else { "" })
    };
    let (label_style, value_style) = if selected {
        (theme.title(), theme.title())
    } else {
        (theme.subtle(), theme.text())
    };
    Line::from(vec![
        Span::styled(
            format!(
                "{} {label:<label_width$} ",
                if selected { "›" } else { " " }
            ),
            label_style,
        ),
        Span::styled(value, value_style),
    ])
}

fn priority_lines(
    store: &Store,
    name: &str,
    account: bool,
    width: usize,
    theme: Theme,
    anim: usize,
) -> Vec<Line<'static>> {
    let dependencies = [
        Section::FairShare,
        Section::PendingPrio,
        Section::PriorityConfig,
        Section::AllUsersJobs,
    ];
    let waiting: Vec<_> = dependencies
        .iter()
        .filter(|section| !store.settled(**section))
        .map(|section| section.name())
        .collect();
    if !waiting.is_empty() {
        let mut lines = vec![Line::from(vec![
            Span::styled(
                format!(" {} ", spinner(anim)),
                theme.text().fg(theme.accent),
            ),
            Span::styled(format!("Loading {}…", waiting.join(", ")), theme.subtle()),
        ])];
        let bar = loading_bar_line(width, anim, theme);
        if !bar.spans.is_empty() {
            lines.push(bar);
        }
        return lines;
    }
    let mut lines = Vec::new();
    for section in dependencies {
        if let Some(error) = &store.meta(section).err {
            lines.push(Line::from(Span::styled(
                format!(" {}: {}", section.name(), clean(error)),
                theme.role("error"),
            )));
        }
    }
    lines.extend(fair_share_lines(store, name, account, theme));
    if !account
        && let Some(usage) = store
            .running_user_stats()
            .iter()
            .find(|usage| usage.username == name)
    {
        lines.push(Line::from(Span::styled(" Live resources ", theme.title())));
        lines.push(Line::from(format!(
            " {} jobs · {} CPUs · {:.1} GiB · {} GPUs · {} nodes",
            usage.job_count,
            usage.total_cpus,
            usage.total_memory_gb,
            usage.total_gpus,
            usage.total_nodes
        )));
        lines.push(Line::default());
    }
    lines.extend(priority_config_lines(&store.priority_config, theme));
    lines.extend(pending_lines(store, name, account, theme));
    lines
}

fn fair_share_lines(store: &Store, name: &str, account: bool, theme: Theme) -> Vec<Line<'static>> {
    let associations: Vec<_> = store
        .fair_share
        .iter()
        .filter(|entry| {
            if account {
                entry.is_account() && entry.account == name
            } else {
                entry.user == name
            }
        })
        .collect();
    let rank = if account {
        store::find_ranked_account(store.ranked_accounts(), name)
    } else {
        store::find_ranked_user(store.ranked_users(), name)
    };
    let mut lines = vec![Line::from(Span::styled(" Fair share ", theme.title()))];
    if associations.is_empty() {
        lines.push(Line::from(" No fair-share record is available."));
    }
    for entry in associations {
        lines.extend(share_lines(
            entry,
            rank,
            account,
            store.priority_config.decay_half_life,
            theme,
        ));
    }
    lines
}

fn share_lines(
    entry: &store::FairShareEntry,
    rank: Option<&store::RankedShare>,
    account: bool,
    half_life: std::time::Duration,
    theme: Theme,
) -> Vec<Line<'static>> {
    let ratio = store::usage_ratio(entry);
    let mut lines = vec![Line::from(format!(
        " Account: {} · fair-share factor {}",
        clean(&entry.account),
        clean(&entry.fair_share)
    ))];
    if let Some(rank) = rank {
        lines.push(Line::from(format!(
            " {}",
            store::format_rank(
                rank.rank,
                rank.total,
                if account {
                    "active accounts"
                } else {
                    "active users"
                }
            )
        )));
    }
    let band = store::classify_usage(ratio.unwrap_or(0.0), ratio.is_some());
    lines.push(Line::from(Span::styled(
        format!(
            " Usage vs share: {} · {}",
            store::format_ratio(ratio.unwrap_or(0.0), ratio.is_some()),
            band.label()
        ),
        theme.role(band.role()),
    )));
    lines.push(Line::from(format!(
        " Cluster share {} · effective usage {}",
        store::format_percent(&entry.norm_shares),
        store::format_percent(&entry.effectv_usage)
    )));
    if let Some(recovery) = ratio.and_then(|ratio| store::recovery_time(ratio, half_life)) {
        lines.push(Line::from(format!(
            " With no new usage: about {} to return to 1× your share",
            store::format_days(recovery)
        )));
    }
    lines.push(Line::default());
    lines
}

fn priority_config_lines(config: &store::PriorityConfig, theme: Theme) -> Vec<Line<'static>> {
    let mut lines = vec![
        Line::from(Span::styled(
            " How priority is computed here ",
            theme.title(),
        )),
        Line::from(format!(" {}", clean(&config.priority_type))),
    ];
    if config.multifactor() {
        let weights = &config.weights;
        lines.push(Line::from(format!(
            " FairShare {} · Age {} · JobSize {} · Partition {} · QOS {} · Assoc {}",
            weights.fair_share,
            weights.age,
            weights.job_size,
            weights.partition,
            weights.qos,
            weights.assoc
        )));
        if !weights.tres.is_empty() {
            lines.push(Line::from(format!(" TRES {}", clean(&weights.tres))));
        }
        lines.push(Line::from(format!(
            " Usage half-life {} · age reaches full weight after {}",
            store::format_days(config.decay_half_life),
            store::format_days(config.max_age)
        )));
    }
    lines.push(Line::default());
    lines
}

fn pending_lines(store: &Store, name: &str, account: bool, theme: Theme) -> Vec<Line<'static>> {
    let pending: Vec<_> = store
        .ranked_pending()
        .iter()
        .filter(|row| {
            if account {
                row.entry.account == name
            } else {
                row.entry.user == name
            }
        })
        .cloned()
        .collect();
    let mut lines = Vec::new();
    let (factors, total) = store::sum_factors(&pending);
    if total > 0 {
        lines.push(Line::from(" Your pending jobs' weighted contribution:"));
        for factor in factors.contributions() {
            lines.push(Line::from(format!(
                " {}: {} ({:.1}%)",
                factor.name,
                factor.value,
                100.0 * factor.value as f64 / total as f64
            )));
        }
        lines.push(Line::default());
    }
    lines.push(Line::from(Span::styled(
        " Pending jobs by partition ",
        theme.title(),
    )));
    if pending.is_empty() {
        lines.push(Line::from(" No pending jobs."));
    }
    for standing in store::partition_standings(&pending) {
        lines.push(Line::from(Span::styled(
            format!(
                " {} — {}",
                clean(&standing.partition),
                store::format_standing(&standing)
            ),
            theme.title(),
        )));
        for row in pending
            .iter()
            .filter(|row| row.entry.partition == standing.partition)
        {
            lines.push(Line::from(format!(
                " {}  job {}  priority {}  {}",
                store::format_queue(row.pos.partition, row.pos.partition_total),
                clean(&row.entry.job_id),
                row.entry.priority,
                store::format_breakdown(&row.entry.factors)
            )));
        }
        lines.push(Line::default());
    }
    lines
}

fn help_lines(mode: &str, version: &str, theme: Theme) -> Vec<Line<'static>> {
    let globals = if mode == "emacs" {
        "`C-s` filter · `C-o` sort · `C-r` refresh · `C-,` settings · `C-h` help · `C-q` quit"
    } else {
        "`/` filter · `o` sort · `r` refresh · `s` settings · `?` help · `q` quit"
    };
    let sections: [(&str, &[&str]); 12] = [
        (
            "Navigation",
            &[
                "`1–5` tabs · `Tab`/`Shift+Tab` next/previous · `↑↓` rows · `PgUp`/`PgDn` pages",
                "`g`/`G` first/last · `←→` horizontal scrolling · `Enter` inspect",
                globals,
            ],
        ),
        (
            "Jobs",
            &[
                "`i` enter a job ID · `c` cancel active job (confirmation defaults to No)",
                "Completed jobs appear alongside your live jobs.",
            ],
        ),
        (
            "Users",
            &["`r` Running · `p` Pending · `Enter` user summary"],
        ),
        (
            "Priority",
            &[
                "`m` My Priority · `u` Active Users · `a` Accounts · `j` Pending Jobs",
                "Fair-share rank is among users with recent usage.",
                "Queue positions are per partition; multi-partition jobs appear in each queue.",
            ],
        ),
        (
            "Filtering and sorting",
            &[
                "Filter text matches a case-insensitive literal substring.",
                "Combine column:value constraints (state:RUNNING name:train) with free text.",
                "`Enter` keeps the filter; `Esc` clears it. Sort cycles ascending, descending, then next column.",
            ],
        ),
        (
            "Job detail",
            &[
                "`v` current GPU snapshot · `o` stdout · `e` stderr · `m` modify · `r` refresh detail",
                "GPU snapshots run only on request; `r` resamples and `Esc` returns to details.",
                "Live usage is visible only for your own running jobs.",
                "CPU efficiency uses all allocated CPUs; MIG GPU utilization is unavailable.",
            ],
        ),
        (
            "Job modification",
            &[
                "Array throttle · Partition · TimeLimit · QOS · Nice · JobName",
                "Hold/Release · Other raw Key=Value · `Enter` apply · `Esc` back",
            ],
        ),
        (
            "Log viewer",
            &[
                "`/` literal search · `n`/`N` next/previous match · `r` reload",
                "`c` copy path · `e` external editor ($VISUAL/$EDITOR, otherwise vi)",
                "`l` toggle original line numbers · `g`/`G` top/bottom · `←→` horizontal scroll",
            ],
        ),
        (
            "Settings",
            &[
                "`↑↓`/`Tab` choose field · `←→` cycle theme/keybindings · edit numeric values",
                "`C-s` save · `Enter` advance/save last field · `Esc` cancel",
            ],
        ),
        (
            "Cluster load",
            &["`L` opens a scrollable summary; wide terminals also show the sidebar."],
        ),
        (
            "Cluster sidebar",
            &[
                "`b` collapse/restore · `[` / `]` narrow/widen · `=` automatic width",
                "`Alt+↑/↓` vertical scroll",
            ],
        ),
        (
            "Exit",
            &["`q` closes a modal or quits the dashboard; `C-c` quits."],
        ),
    ];
    let mut lines = vec![Line::from(Span::styled(
        if version == "dev" {
            "stoei · local development build".into()
        } else {
            format!("stoei · {}", clean(version))
        },
        theme.title(),
    ))];
    for (heading, entries) in sections {
        lines.extend([
            Line::default(),
            Line::from(Span::styled(heading.to_owned(), theme.title())),
        ]);
        lines.extend(
            entries
                .iter()
                .map(|entry| keyed_line(&format!("  {entry}"), theme.text(), theme)),
        );
    }
    lines
}

fn modal_area(area: Rect, modal: &Modal) -> Rect {
    let width = (u32::from(area.width) * 85 / 100) as u16;
    let height = (u32::from(area.height) * 85 / 100) as u16;
    let (width, height) = match modal {
        Modal::Settings(_) => (width.min(66), height.min(11)),
        Modal::Cancel { .. } => (width.min(54), height.min(9)),
        Modal::Input { .. } => (width.min(62), height.min(8)),
        Modal::Modify(_) => (width.min(80), height),
        _ => (width, height),
    };
    let width = if width < 20 { area.width } else { width };
    let height = if height < 6 { area.height } else { height };
    Rect::new(
        area.x + area.width.saturating_sub(width) / 2,
        area.y + area.height.saturating_sub(height) / 2,
        width,
        height,
    )
}

fn render_scrolled(
    frame: &mut Frame<'_>,
    area: Rect,
    lines: Vec<Line<'static>>,
    scroll: &mut u16,
    horizontal: &mut u16,
    theme: Theme,
) {
    let total = lines.len();
    let visible = usize::from(area.height);
    let has_scrollbar = total > visible && area.width >= 4;
    let content_area = if has_scrollbar {
        Rect {
            width: area.width - 1,
            ..area
        }
    } else {
        area
    };
    let width = lines
        .iter()
        .map(Line::width)
        .max()
        .unwrap_or(0)
        .min(usize::from(u16::MAX)) as u16;
    *horizontal = (*horizontal).min(width.saturating_sub(content_area.width));
    *scroll = (*scroll).min(total.saturating_sub(visible).min(usize::from(u16::MAX)) as u16);
    frame.render_widget(
        Paragraph::new(lines)
            .style(theme.text())
            .scroll((*scroll, *horizontal)),
        content_area,
    );
    if has_scrollbar {
        render_scrollbar(frame, area, total, visible, usize::from(*scroll), theme);
    }
}

/// Draws a 1-column scrollbar on the right edge of `area` when content overflows vertically.
pub(super) fn render_scrollbar(
    frame: &mut Frame<'_>,
    area: Rect,
    total: usize,
    visible: usize,
    offset: usize,
    theme: Theme,
) {
    let height = usize::from(area.height);
    if area.width == 0 || height < 2 || total <= visible || visible == 0 {
        return;
    }
    let thumb = (height * visible / total).clamp(1, height);
    let max_offset = total.saturating_sub(visible).max(1);
    let track_travel = height.saturating_sub(thumb);
    let start = (offset.min(max_offset) * track_travel + max_offset / 2) / max_offset;
    let end = start + thumb;
    let x = area.right() - 1;
    let buffer = frame.buffer_mut();
    for row in 0..height {
        let y = area.top() + row as u16;
        let cell = &mut buffer[(x, y)];
        if (start..end).contains(&row) {
            cell.set_symbol("┃")
                .set_fg(theme.accent)
                .set_bg(theme.background);
        } else {
            cell.set_symbol("│")
                .set_fg(theme.track())
                .set_bg(theme.background);
        }
    }
}
