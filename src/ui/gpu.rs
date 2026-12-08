use crossterm::event::{KeyCode, KeyEvent};
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};

use crate::store::{GpuDevice, GpuSnapshot};

use super::format::{bytes, clean, gauge};
use super::modals::{Modal, Response, scroll_key};
use super::render::{loading_bar_line, loading_lines};
use super::theme::Theme;
use super::{Effect, ReadToken, Ui, ViewRead};

pub(super) struct GpuView {
    pub read: ViewRead,
    pub id: String,
    pub snapshot: Option<GpuSnapshot>,
    pub loading: bool,
    pub error: Option<String>,
    pub scroll: u16,
    pub horizontal: u16,
}

impl Ui {
    pub(super) fn gpu_response(&mut self, id: &str) -> Response {
        let read = ViewRead::default();
        debug_assert!(self.modals.len() < 3);
        (
            true,
            vec![Effect::FetchGpu {
                token: read.token(),
                job_id: id.into(),
            }],
            Some(Modal::Gpu(GpuView {
                read,
                id: id.into(),
                snapshot: None,
                loading: true,
                error: None,
                scroll: 0,
                horizontal: 0,
            })),
        )
    }

    pub(super) fn handle_gpu(&mut self, key: KeyEvent, view: &mut GpuView) -> Response {
        if key.code == KeyCode::Char('r') && !view.loading {
            view.loading = true;
            view.error = None;
            return (
                true,
                vec![Effect::FetchGpu {
                    token: view.read.renew(),
                    job_id: view.id.clone(),
                }],
                None,
            );
        }
        let keep = scroll_key(key, &mut view.scroll, &mut view.horizontal);
        (keep, Vec::new(), None)
    }

    pub(super) fn receive_gpu(
        &mut self,
        token: ReadToken,
        job_id: String,
        result: Result<GpuSnapshot, String>,
    ) {
        let Some(Modal::Gpu(view)) = self.modals.iter_mut().find(
            |modal| matches!(modal, Modal::Gpu(view) if view.read.matches(&token) && view.id == job_id),
        ) else {
            return;
        };
        view.loading = false;
        match result {
            Ok(snapshot) => {
                view.snapshot = Some(snapshot);
                view.error = None;
            }
            Err(error) => view.error = Some(error),
        }
    }
}

pub(super) fn gpu_lines(
    view: &GpuView,
    width: usize,
    theme: Theme,
    anim: usize,
) -> Vec<Line<'static>> {
    let mut lines = loading_lines(view.loading, view.error.as_deref(), theme, anim);
    if view.loading && view.snapshot.is_none() {
        let bar = loading_bar_line(width, anim, theme);
        if !bar.spans.is_empty() {
            lines.push(bar);
        }
    }
    if let Some(snapshot) = &view.snapshot {
        if view.loading || view.error.is_some() {
            lines.push(Line::from(Span::styled(
                " Showing the previous snapshot.",
                theme.subtle(),
            )));
        }
        lines.push(Line::from(Span::styled(
            " GPU readings include other processes if the device is shared.",
            theme.subtle(),
        )));
        for warning in &snapshot.warnings {
            lines.push(Line::from(Span::styled(
                format!(" {}", clean(warning)),
                theme.role("warning"),
            )));
        }
        if snapshot.devices.is_empty() {
            lines.push(Line::from(" No GPU readings available."));
        }
        for device in &snapshot.devices {
            lines.extend(device_lines(device, theme));
        }
    }
    lines
}

fn device_lines(device: &GpuDevice, theme: Theme) -> [Line<'static>; 4] {
    let empty = theme.text().fg(theme.track());
    let mut util_spans = vec![Span::styled("  GPU utilization......... ", theme.subtle())];
    match device.utilization_percent {
        Some(percent) => {
            let role = if percent >= 70.0 {
                "success"
            } else if percent >= 30.0 {
                "warning"
            } else {
                "error"
            };
            let style = theme.role(role).add_modifier(Modifier::BOLD);
            util_spans.push(Span::styled(format!("{percent:.0}%"), style));
            util_spans.push(Span::raw("  "));
            util_spans.extend(gauge(percent / 100.0, 8, theme.role(role), empty));
        }
        None => util_spans.push(Span::styled("n/a", theme.subtle())),
    }

    let memory = |value: Option<u64>| value.map_or_else(|| "n/a".into(), bytes);
    let mut vram_spans = vec![Span::styled("  VRAM used / total........ ", theme.subtle())];
    match (device.memory_used_bytes, device.memory_total_bytes) {
        (Some(used), Some(total)) if total > 0 => {
            let fraction = (used as f64 / total as f64).clamp(0.0, 1.0);
            let percent = fraction * 100.0;
            let role = if percent >= 90.0 {
                "error"
            } else if percent >= 70.0 {
                "warning"
            } else {
                "success"
            };
            vram_spans.push(Span::styled(
                format!("{} / {}", bytes(used), bytes(total)),
                theme.text().add_modifier(Modifier::BOLD),
            ));
            vram_spans.push(Span::raw("  "));
            vram_spans.extend(gauge(fraction, 8, theme.role(role), empty));
            vram_spans.push(Span::styled(format!(" ({percent:.0}%)"), theme.subtle()));
        }
        _ => vram_spans.push(Span::styled(
            format!(
                "{} / {}",
                memory(device.memory_used_bytes),
                memory(device.memory_total_bytes),
            ),
            theme.text(),
        )),
    }

    [
        Line::default(),
        Line::from(Span::styled(
            format!(
                " {} · GPU {} · {}",
                clean(&device.node),
                device.index,
                clean(&device.name),
            ),
            theme.title(),
        )),
        Line::from(util_spans),
        Line::from(vram_spans),
    ]
}
