use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Padding, Paragraph};

use crate::store::{self, Section, State, Store};

use super::Ui;
use super::format::{clean, gauge, loading_gauge, spinner};
use super::render::{keyed_line, render_scrollbar};
use super::theme::Theme;

const GAUGE_MAX_WIDTH: usize = 40;

#[derive(Default)]
pub(super) struct Sidebar {
    pub area: Rect,
    collapsed: bool,
    preferred_width: Option<u16>,
    scroll: u16,
}

impl Sidebar {
    pub fn width(&self) -> u16 {
        if self.collapsed || self.area.width < 100 || self.area.height < 6 {
            return 0;
        }
        self.preferred_width
            .unwrap_or((self.area.width / 3).min(44))
            .clamp(24, self.area.width - 60)
    }
}

impl Ui {
    pub(super) fn handle_sidebar_key(&mut self, key: KeyEvent) -> bool {
        let sidebar = &mut self.sidebar;
        if key.modifiers == KeyModifiers::ALT {
            match key.code {
                KeyCode::Up | KeyCode::Down if sidebar.width() == 0 => {}
                KeyCode::Up => sidebar.scroll = sidebar.scroll.saturating_sub(1),
                KeyCode::Down => sidebar.scroll = sidebar.scroll.saturating_add(1),
                _ => return false,
            }
            return true;
        }
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return false;
        }
        match key.code {
            KeyCode::Char('b') => sidebar.collapsed = sidebar.width() > 0,
            KeyCode::Char('[' | ']') => {
                let width = sidebar.width();
                if width == 0 {
                    return true;
                }
                let preferred = if key.code == KeyCode::Char('[') {
                    width.saturating_sub(4)
                } else {
                    width.saturating_add(4)
                };
                sidebar.preferred_width = Some(preferred.clamp(24, sidebar.area.width - 60));
            }
            KeyCode::Char('=') => sidebar.preferred_width = None,
            _ => return false,
        }
        if key.code == KeyCode::Char('b') && !sidebar.collapsed && sidebar.width() == 0 {
            self.notify("Sidebar does not fit; press L for cluster load".into());
        }
        true
    }
}

pub(super) fn render_sidebar(
    frame: &mut Frame<'_>,
    area: Rect,
    store: &Store,
    state: &mut Sidebar,
    theme: Theme,
    anim: usize,
) {
    let mut block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(theme.text().fg(theme.accent))
        .title(Span::styled(" Cluster Load ", theme.title()))
        .padding(Padding::horizontal(1))
        .style(theme.text());
    let hint = keyed_line(" `Alt+↑/↓` scroll ", theme.subtle(), theme);
    if hint.width() + 2 <= usize::from(area.width) {
        block = block.title_bottom(hint);
    }
    let inner = block.inner(area);
    let visible = usize::from(inner.height);
    let mut content = lines(store, theme, usize::from(inner.width), anim);
    let overflowing = content.len() > visible && inner.width >= 5;
    let content_area = if overflowing {
        content = lines(
            store,
            theme,
            usize::from(inner.width.saturating_sub(2)),
            anim,
        );
        Rect {
            width: inner.width - 1,
            ..inner
        }
    } else {
        inner
    };
    let total = content.len();
    state.scroll = state
        .scroll
        .min(total.saturating_sub(visible).min(usize::from(u16::MAX)) as u16);
    if overflowing && visible > 0 {
        let first = usize::from(state.scroll) + 1;
        let last = (usize::from(state.scroll) + visible).min(total);
        let counter = format!(" {first}–{last}/{total} ");
        if " Cluster Load ".len() + counter.len() + 2 <= usize::from(area.width) {
            block =
                block.title_top(Line::from(Span::styled(counter, theme.subtle())).right_aligned());
        }
    }
    frame.render_widget(block, area);
    frame.render_widget(
        Paragraph::new(content)
            .style(theme.text())
            .scroll((state.scroll, 0)),
        content_area,
    );
    if overflowing {
        render_scrollbar(
            frame,
            inner,
            total,
            visible,
            usize::from(state.scroll),
            theme,
        );
    }
}

pub(super) fn lines(store: &Store, theme: Theme, width: usize, anim: usize) -> Vec<Line<'static>> {
    let bar_width = width.min(GAUGE_MAX_WIDTH);
    let mut lines = Vec::new();
    if store.has_data(Section::Nodes) {
        node_lines(store, theme, bar_width, anim, &mut lines);
    } else {
        lines.push(section_status(
            store,
            Section::Nodes,
            "cluster",
            theme,
            anim,
        ));
        lines.push(loading_spacer(
            store,
            Section::Nodes,
            bar_width,
            theme,
            anim,
        ));
    }
    if store.has_data(Section::AllUsersJobs) {
        pending_lines(store, theme, anim, &mut lines);
    } else {
        lines.push(heading("Pending:", theme));
        lines.push(section_status(
            store,
            Section::AllUsersJobs,
            "queue",
            theme,
            anim,
        ));
        if store.meta(Section::AllUsersJobs).state != State::Error && bar_width > 0 {
            lines.push(loading_spacer(
                store,
                Section::AllUsersJobs,
                bar_width,
                theme,
                anim,
            ));
        }
    }
    lines
}

fn section_status(
    store: &Store,
    section: Section,
    name: &str,
    theme: Theme,
    anim: usize,
) -> Line<'static> {
    let meta = store.meta(section);
    if meta.state == State::Error {
        Line::from(Span::styled(
            format!("{name} unavailable · r retry"),
            theme.role("error"),
        ))
    } else {
        Line::from(vec![
            Span::styled(format!("{} ", spinner(anim)), theme.text().fg(theme.accent)),
            Span::styled(format!("Loading {name}…"), theme.subtle()),
        ])
    }
}

fn loading_spacer(
    store: &Store,
    section: Section,
    width: usize,
    theme: Theme,
    anim: usize,
) -> Line<'static> {
    if store.meta(section).state == State::Error || width == 0 {
        return Line::default();
    }
    Line::from(loading_gauge(
        width,
        anim,
        theme.text().fg(theme.accent),
        theme.text().fg(theme.track()),
    ))
}

fn node_lines(
    store: &Store,
    theme: Theme,
    width: usize,
    anim: usize,
    lines: &mut Vec<Line<'static>>,
) {
    let stats = store.cluster_stats();
    match store.meta(Section::Nodes).state {
        State::Loading => lines.push(Line::from(vec![
            Span::styled(format!("{} ", spinner(anim)), theme.role("warning")),
            Span::styled("Refreshing cluster…", theme.subtle()),
        ])),
        State::Error => lines.push(Line::from(Span::styled(
            "Last known cluster · refresh failed",
            theme.role("warning"),
        ))),
        _ => {}
    }
    lines.push(heading("Nodes:", theme));
    let mut nodes = free_line(stats.free_nodes, stats.total_nodes, theme);
    if stats.draining_nodes > 0 {
        nodes.spans.push(Span::styled(
            format!(" · {} drain", stats.draining_nodes),
            theme.subtle(),
        ));
    }
    if stats.offline_nodes > 0 {
        nodes.spans.push(Span::styled(
            format!(" · {} down", stats.offline_nodes),
            theme.subtle(),
        ));
    }
    let free_cpus = stats.total_cpus.saturating_sub(stats.allocated_cpus);
    lines.extend([
        nodes,
        gauge_or_spacer(
            stats.free_nodes as f64,
            stats.total_nodes as f64,
            width,
            theme,
        ),
        heading("CPUs:", theme),
        free_line(free_cpus, stats.total_cpus, theme),
        gauge_or_spacer(free_cpus as f64, stats.total_cpus as f64, width, theme),
        heading("Memory:", theme),
    ]);
    let free = (stats.total_memory_gb - stats.allocated_memory_gb).max(0.0);
    let pair = if stats.total_memory_gb >= 1024.0 {
        format!(
            "{:.1}/{:.1} TB free (",
            free / 1024.0,
            stats.total_memory_gb / 1024.0
        )
    } else {
        format!("{free:.0}/{:.0} GB free (", stats.total_memory_gb)
    };
    lines.extend([
        free_percent_line(pair, free, stats.total_memory_gb, theme),
        gauge_or_spacer(free, stats.total_memory_gb, width, theme),
    ]);
    gpu_lines(store, theme, width, lines);
}

fn heading(text: &str, theme: Theme) -> Line<'static> {
    Line::from(Span::styled(
        text.to_owned(),
        theme.text().add_modifier(Modifier::BOLD),
    ))
}

fn free_line(free: u64, total: u64, theme: Theme) -> Line<'static> {
    free_percent_line(
        format!("{free}/{total} free ("),
        free as f64,
        total as f64,
        theme,
    )
}

fn free_percent_line(prefix: String, free: f64, total: f64, theme: Theme) -> Line<'static> {
    let percent = free_percent(free, total);
    Line::from(vec![
        Span::styled(prefix, theme.text()),
        Span::styled(
            percent.map_or_else(|| "n/a".into(), |percent| format!("{percent:.1}%")),
            theme.role(free_role(percent)),
        ),
        Span::styled(")", theme.text()),
    ])
}

fn free_percent(free: f64, total: f64) -> Option<f64> {
    (total.is_finite() && total > 0.0 && free.is_finite())
        .then(|| (free / total * 100.0).clamp(0.0, 100.0))
}

fn free_role(percent: Option<f64>) -> &'static str {
    match percent {
        None => "muted",
        Some(percent) if percent >= 50.0 => "success",
        Some(percent) if percent >= 25.0 => "warning",
        Some(_) => "error",
    }
}

/// Fills the allocated share in the colour of the free percentage shown above it. The bar also
/// separates sections, so a stat without one gets a blank line instead.
fn gauge_or_spacer(free: f64, total: f64, width: usize, theme: Theme) -> Line<'static> {
    free_percent(free, total)
        .filter(|_| width > 0)
        .map_or_else(Line::default, |percent| {
            Line::from(
                gauge(
                    1.0 - percent / 100.0,
                    width,
                    theme.role(free_role(Some(percent))),
                    theme.text().fg(theme.track()),
                )
                .to_vec(),
            )
        })
}

fn gpu_lines(store: &Store, theme: Theme, width: usize, lines: &mut Vec<Line<'static>>) {
    let stats = store.cluster_stats();
    if stats.gpus.total == 0 {
        return;
    }
    lines.push(heading("GPUs:", theme));
    for (name, counts) in &stats.gpus_by_type {
        let name = if name.eq_ignore_ascii_case("gpu") {
            "generic".into()
        } else if store::is_mig_type(name) {
            format!(" mig {}", clean(&store::short_gpu_label(name)))
        } else {
            clean(name)
        };
        let free = counts.known_free();
        let mut line = if counts.unknown == 0 {
            free_line(free, counts.total, theme)
        } else {
            Line::styled(
                format!(
                    "{free}–{}/{} free · {} unknown",
                    free + counts.unknown,
                    counts.total,
                    counts.unknown
                ),
                theme.text(),
            )
        };
        line.spans
            .insert(0, Span::styled(format!("{name} "), theme.text()));
        if counts.unavailable > 0 {
            line.spans.push(Span::styled(
                format!(" · {} unavail", counts.unavailable),
                theme.subtle(),
            ));
        }
        lines.push(line);
        if counts.unknown == 0 {
            lines.push(gauge_or_spacer(
                free as f64,
                counts.total as f64,
                width,
                theme,
            ));
        }
    }
    if stats
        .gpus_by_type
        .values()
        .last()
        .is_some_and(|counts| counts.unknown > 0)
    {
        lines.push(Line::default());
    }
}

fn pending_lines(store: &Store, theme: Theme, anim: usize, lines: &mut Vec<Line<'static>>) {
    let queue = &store.pending_by_partition;
    let state = store.meta(Section::AllUsersJobs).state;
    if queue.is_empty() && !matches!(state, State::Loading | State::Error) {
        return;
    }
    lines.push(heading("Pending:", theme));
    if state == State::Loading {
        lines.push(Line::from(vec![
            Span::styled(format!("{} ", spinner(anim)), theme.role("warning")),
            Span::styled("Refreshing queue…", theme.subtle()),
        ]));
    } else if state == State::Error {
        lines.push(Line::from(Span::styled(
            "Last known queue · refresh failed",
            theme.role("warning"),
        )));
    }
    if queue.is_empty() {
        lines.push(Line::from("No pending jobs."));
    }
    for (partition, pending) in queue {
        let mut parts = vec![format!("{}j", pending.jobs_count)];
        if pending.cpus > 0 {
            parts.push(format!("{}c", pending.cpus));
        }
        if pending.memory_gb > 0.0 {
            parts.push(compact_memory(pending.memory_gb));
        }
        for (name, count) in &pending.gpus_by_type {
            parts.push(format!("{count}×{}", clean(&store::short_gpu_label(name))));
        }
        let name = clean(partition);
        lines.push(Line::from(format!("{name} {}", parts.join("·"))));
    }
}

pub(super) fn compact_memory(gb: f64) -> String {
    if gb >= 1024.0 {
        format!("{:.1}T", gb / 1024.0)
    } else {
        format!("{gb:.0}G")
    }
}
