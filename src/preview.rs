use std::io::{self, IsTerminal, Write};
use std::time::Instant;

use ratatui::Terminal;
use ratatui::backend::{IntoCrossterm, TestBackend};
use ratatui::buffer::Buffer;

use stoei::log::LogRing;
use stoei::store::{Dataset, RunningJob, Section, Store};
use stoei::ui::{RuntimeStatus, Ui};
use stoei::{config, paths};

pub(super) fn update_notice() -> Result<(), String> {
    let mut ui = Ui::new(config::load_file(&paths::config()?)?);
    let mut store = Store::new();
    store.user = "demo".into();
    let jobs = Dataset::RunningJobs(vec![RunningJob {
        id: "123".into(),
        name: "example-job".into(),
        state: "RUNNING".into(),
        time: "00:05:00".into(),
        nodes: "1".into(),
        node_list: "node01".into(),
        tres: "cpu=4,mem=8G".into(),
        ..Default::default()
    }]);
    let now = Instant::now();
    let generation = store.begin(Section::RunningJobs);
    store.apply(Section::RunningJobs, generation, Ok(jobs), now);
    let status = RuntimeStatus {
        version: "1.2.3",
        update_available: Some("v1.2.4"),
        unavailable: None,
        logs: &LogRing::default(),
        today: chrono::Local::now().date_naive(),
        now,
        animation_frame: 0,
    };
    let mut stdout = io::stdout().lock();
    let color = stdout.is_terminal();
    let width = if color {
        crossterm::terminal::size().map_or(100, |(width, _)| width.max(1))
    } else {
        100
    };
    let mut terminal = Terminal::new(TestBackend::new(width, 8)).unwrap();
    let frame = terminal
        .draw(|frame| ui.render(frame, &store, &status))
        .unwrap();
    write_preview(&mut stdout, frame.buffer, color).map_err(|err| err.to_string())
}

fn write_preview(out: &mut impl Write, buffer: &Buffer, color: bool) -> io::Result<()> {
    writeln!(out, "Update notice preview (sample data)")?;
    for row in buffer.content.chunks(usize::from(buffer.area.width)) {
        for run in row.chunk_by(|a, b| a.style() == b.style()) {
            let text: String = run.iter().map(|cell| cell.symbol()).collect();
            if color {
                write!(out, "{}", run[0].style().into_crossterm().apply(text))?;
            } else {
                write!(out, "{text}")?;
            }
        }
        writeln!(out)?;
    }
    Ok(())
}
