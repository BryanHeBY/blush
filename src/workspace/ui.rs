//! Reduces hosted editor, shell, and PTY events into a single-column Ratatui
//! workspace. The outer terminal has one input owner at any given time.

use std::{
    collections::BTreeMap,
    io::{self, IsTerminal as _, Stdout},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    time::Duration,
};

use brush_core::{jobs::ObservedJobState, processes::ExecutionId};
use brush_interactive::session::{
    CommandResult, HostedEditorFrame, RecordedSessionEvent, SessionEvent, SessionEventSubscription,
    SessionExtensions,
};
use crossterm::{
    event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    execute, terminal,
};
use ratatui::{
    Frame, Terminal as Screen,
    backend::CrosstermBackend,
    layout::{Position, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::Paragraph,
};
use tokio::sync::watch;

use super::{
    RECORDING_CAPACITY,
    launcher::{Launcher, Terminal},
    pty::{Pty, Size},
};

type EditorFrames = watch::Receiver<Option<Arc<HostedEditorFrame>>>;
type TerminalInbox = mpsc::Receiver<(ExecutionId, Arc<Terminal>)>;

pub(super) struct Renderer {
    extensions: SessionExtensions,
    recording: SessionEventSubscription,
    frames: EditorFrames,
    terminals: TerminalInbox,
    diagnostics: Pty,
    launcher: Launcher,
    shutdown: watch::Receiver<bool>,
    cards: BTreeMap<u64, Card>,
    last_sequence: u64,
    recording_error: Option<String>,
    editor: Option<Arc<HostedEditorFrame>>,
    running: Option<ExecutionId>,
    scroll: usize,
}

#[derive(Default)]
struct Card {
    text: Option<String>,
    transient_prompt: Option<String>,
    terminal: Option<Arc<Terminal>>,
    jobs: BTreeMap<u64, JobProgress>,
    status: Option<CardStatus>,
}

struct JobProgress {
    registered: bool,
    state: ObservedJobState,
}

enum CardStatus {
    Running,
    Skipped,
    Returned {
        result: CommandResult,
        elapsed: Duration,
    },
}

impl Renderer {
    pub(super) fn new(
        extensions: SessionExtensions,
        recording: SessionEventSubscription,
        frames: EditorFrames,
        terminals: TerminalInbox,
        diagnostics: Pty,
        launcher: Launcher,
        shutdown: watch::Receiver<bool>,
    ) -> Self {
        Self {
            extensions,
            recording,
            frames,
            terminals,
            diagnostics,
            launcher,
            shutdown,
            cards: BTreeMap::new(),
            last_sequence: 0,
            recording_error: None,
            editor: None,
            running: None,
            scroll: 0,
        }
    }

    pub(super) fn run(
        mut self,
        keys: mpsc::SyncSender<Event>,
        dimensions: watch::Sender<Size>,
        pty_revision: Arc<AtomicU64>,
    ) -> io::Result<()> {
        let mut screen = OuterTerminal::enter()?;
        let mut previous = None;
        loop {
            self.collect();
            let active = self.input_terminal();
            let revisions = (
                self.editor.as_ref().map(|frame| frame.revision),
                self.last_sequence,
                pty_revision.load(Ordering::Relaxed),
                self.cards.len(),
                active.as_ref().map(|(id, _)| *id),
                self.scroll,
            );
            if previous != Some(revisions) {
                screen
                    .screen
                    .draw(|frame| self.draw(frame, active.as_ref()))?;
                previous = Some(revisions);
            }
            if *self.shutdown.borrow() {
                break;
            }
            if !event::poll(Duration::from_millis(24))? {
                continue;
            }
            let event = event::read()?;
            if let Event::Resize(cols, rows) = event {
                previous = None;
                let size = Size::new(cols, rows.saturating_sub(1));
                dimensions.send_replace(size);
                self.diagnostics.size.send_replace(size);
                for card in self.cards.values() {
                    if let Some(terminal) = &card.terminal {
                        terminal.pty.size.send_replace(size);
                    }
                }
                // The editor also needs the resize after a foreground program finishes.
                let _ = keys.try_send(Event::Resize(cols, rows));
                continue;
            }
            // Check focus again after polling. A launch or a stop can happen while waiting.
            if let Some((_, terminal)) = self.input_terminal() {
                let mut output = terminal.pty.output.lock().unwrap();
                let screen = output.parser.screen_mut();
                if let Some(bytes) = pty_input(event, screen) {
                    let _ = terminal.pty.input.try_send(bytes);
                }
            } else if let Event::Key(key) = event
                && key.kind != KeyEventKind::Release
                && key.modifiers == KeyModifiers::SHIFT
                && matches!(key.code, KeyCode::PageUp | KeyCode::PageDown)
            {
                let page = usize::from(dimensions.borrow().rows.get())
                    .saturating_sub(2)
                    .max(1);
                if key.code == KeyCode::PageUp {
                    self.scroll = self.scroll.saturating_add(page);
                } else {
                    self.scroll = self.scroll.saturating_sub(page);
                }
            } else {
                self.scroll = 0;
                let _ = keys.try_send(event);
            }
        }
        Ok(())
    }

    fn input_terminal(&self) -> Option<(ExecutionId, Arc<Terminal>)> {
        self.launcher.foreground().or_else(|| {
            // A shell builtin such as read can use the slave without launching a process.
            let id = self.running?;
            Some((id, self.cards.get(&id.command)?.terminal.clone()?))
        })
    }

    fn collect(&mut self) {
        self.editor = self.frames.borrow_and_update().clone();
        while let Ok(record) = self.recording.try_recv() {
            if record.sequence != self.last_sequence + 1 && self.replay() {
                continue;
            }
            self.apply(record);
        }
        // A dropped tail also needs replay even if no later event arrives.
        if self.recording.dropped_events() != 0 {
            self.replay();
        }
        while let Ok((id, terminal)) = self.terminals.try_recv() {
            self.cards.entry(id.command).or_default().terminal = Some(terminal);
        }
        // Retire old, drained cards without dropping live or stopped jobs.
        if self.cards.len() > 256 {
            let remove: Vec<_> = self
                .cards
                .iter()
                .filter(|(_, card)| {
                    card.terminal
                        .as_ref()
                        .is_none_or(|term| term.pty.output.lock().unwrap().closed)
                })
                .take(self.cards.len() - 256)
                .map(|(id, _)| *id)
                .collect();
            for id in remove {
                self.cards.remove(&id);
            }
        }
    }

    fn replay(&mut self) -> bool {
        match self
            .extensions
            .resume_recording(self.last_sequence, RECORDING_CAPACITY)
        {
            Ok(mut subscription) => {
                while let Ok(record) = subscription.try_recv() {
                    self.apply(record);
                }
                self.recording = subscription;
                true
            }
            Err(error) => {
                self.recording_error = Some(error.to_string());
                false
            }
        }
    }

    fn apply(&mut self, record: RecordedSessionEvent) {
        self.last_sequence = record.sequence;
        match record.event.as_ref() {
            SessionEvent::SubmissionResolved(submission) => {
                if let Some(id) = submission.command {
                    let text = &submission.submission.text;
                    let card = self.cards.entry(id.get()).or_default();
                    card.text = Some(text.clone());
                    card.transient_prompt = submission.transient_prompt.clone();
                }
            }
            SessionEvent::CommandStarted(start) => {
                self.running = Some(ExecutionId {
                    session: start.before.session.get(),
                    command: start.command.get(),
                });
                let card = self.cards.entry(start.command.get()).or_default();
                card.text = Some(start.text.clone());
                card.status = Some(CardStatus::Running);
            }
            SessionEvent::CommandReturned(returned) => {
                self.running = None;
                let card = self.cards.entry(returned.command.get()).or_default();
                card.status = Some(CardStatus::Returned {
                    result: returned.result,
                    elapsed: returned.elapsed,
                });
            }
            SessionEvent::CommandSkipped(_, id) => {
                self.cards.entry(id.get()).or_default().status = Some(CardStatus::Skipped);
            }
            SessionEvent::JobChanged(job) => {
                if let Some(id) = job.execution {
                    let jobs = &mut self.cards.entry(id.command).or_default().jobs;
                    let progress = jobs.entry(job.job.get()).or_insert(JobProgress {
                        state: job.state,
                        registered: false,
                    });
                    if matches!(job.state, ObservedJobState::Registered) || job.shell_job.is_some()
                    {
                        progress.registered = true;
                    }
                    // A foreground job can stop before BrushX registers its %job number.
                    if !matches!(job.state, ObservedJobState::Registered) {
                        progress.state = job.state;
                    }
                }
            }
            _ => {}
        }
    }

    fn draw(&self, frame: &mut Frame<'_>, active: Option<&(ExecutionId, Arc<Terminal>)>) {
        let area = frame.area();
        if area.is_empty() {
            return;
        }
        let width = area.width;
        let height = usize::from(area.height);
        let mut bottom = Vec::new();
        let mut cursor = None;
        let active_id = active.map(|(id, _)| id.command);

        if let Some((id, terminal)) = active {
            let output = terminal.pty.output.lock().unwrap();
            let screen = output.parser.screen();
            if screen.alternate_screen() && height > 1 {
                frame.render_widget(
                    Paragraph::new(Line::styled(
                        format!("[{}] foreground", id.command),
                        Style::new().fg(Color::Cyan),
                    )),
                    Rect::new(0, 0, width, 1),
                );
                frame.render_widget(
                    Paragraph::new(screen_rows(screen, false)),
                    Rect::new(0, 1, width, area.height - 1),
                );
                let (row, col) = screen.cursor_position();
                if !screen.hide_cursor() && row + 1 < area.height && col < width {
                    frame.set_cursor_position(Position::new(col, row + 1));
                }
                return;
            }
            bottom.push(Line::styled(
                format!("PTY #{} · foreground", id.command),
                Style::new().fg(Color::Cyan),
            ));
        } else if let Some(editor) = &self.editor {
            (bottom, cursor) = editor_rows(editor, width, area.height);
        }

        let bottom_start = height.saturating_sub(bottom.len().min(height));
        let mut history = Vec::new();
        let mut needed = bottom_start.saturating_add(self.scroll);
        // Build only as many cards as the current viewport can show, newest first.
        let selected = active_id.and_then(|id| self.cards.get_key_value(&id));
        for (&id, card) in selected.into_iter().chain(
            self.cards
                .iter()
                .rev()
                .filter(|(id, _)| Some(**id) != active_id),
        ) {
            if needed == 0 {
                break;
            }
            let lines = card_rows(id, card, Some(id) == active_id, width, needed);
            needed = needed.saturating_sub(lines.len());
            history.push(lines);
        }
        if needed > 0 {
            let mut diagnostics = output_rows(&self.diagnostics, needed);
            if let Some(error) = &self.recording_error {
                diagnostics.push(Line::styled(error.clone(), Style::new().fg(Color::Red)));
            }
            history.push(diagnostics);
        }
        let history: Vec<_> = history.into_iter().rev().flatten().collect();
        let end = history
            .len()
            .saturating_sub(self.scroll.min(history.len().saturating_sub(bottom_start)));
        let start = end.saturating_sub(bottom_start);
        let lines = history
            .into_iter()
            .skip(start)
            .take(end - start)
            .collect::<Vec<_>>();
        frame.render_widget(
            Paragraph::new(lines),
            Rect::new(0, 0, width, bottom_start as u16),
        );
        if bottom_start < height {
            let skip = bottom.len().saturating_sub(height);
            frame.render_widget(
                Paragraph::new(bottom.into_iter().skip(skip).collect::<Vec<_>>()),
                Rect::new(
                    0,
                    bottom_start as u16,
                    width,
                    (height - bottom_start) as u16,
                ),
            );
            if let Some((row, col)) = cursor
                && row >= skip
                && bottom_start + row - skip < height
                && col < width
            {
                frame.set_cursor_position(Position::new(col, (bottom_start + row - skip) as u16));
            }
        }
    }
}

fn card_rows(
    id: u64,
    card: &Card,
    foreground: bool,
    width: u16,
    limit: usize,
) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let text = card
        .text
        .as_deref()
        .unwrap_or("")
        .replace(['\n', '\r'], " ");
    let bold = Style::new().add_modifier(Modifier::BOLD);
    let mut title = Line::from(Span::styled(format!("[{id}] "), bold));
    if let Some(prompt) = &card.transient_prompt {
        let size = Size::new(width, 1);
        let mut parser = vt100::Parser::new(size.rows, size.cols, 0);
        parser.process(prompt.trim_end().as_bytes());
        let marker = screen_row(parser.screen(), 0);
        let has_separator = marker
            .spans
            .last()
            .is_some_and(|span| span.content.ends_with(char::is_whitespace));
        title.spans.extend(marker.spans);
        if !prompt.is_empty() && !has_separator {
            title.spans.push(Span::raw(" "));
        }
    }
    title.spans.push(Span::styled(text, bold));
    title.alignment = Some(ratatui::layout::Alignment::Left);
    lines.push(title);

    let jobs = || card.jobs.values().filter(|job| job.registered);
    let stopped = jobs().any(|job| matches!(job.state, ObservedJobState::Stopped(_)));
    let live = jobs().any(|job| {
        matches!(
            job.state,
            ObservedJobState::Registered | ObservedJobState::Continued | ObservedJobState::Started
        )
    });
    let stream_open = card
        .terminal
        .as_ref()
        .is_some_and(|term| !term.pty.output.lock().unwrap().closed);
    let mut status = Vec::new();
    if foreground {
        status.push("foreground".into());
    } else if stopped {
        status.push("stopped".into());
    } else if live && stream_open && matches!(card.status, Some(CardStatus::Returned { .. })) {
        status.push("background".into());
    }
    for job in jobs() {
        match job.state {
            ObservedJobState::Exited(code) => status.push(format!("job exit {code}")),
            ObservedJobState::Failed => status.push("job failed".into()),
            _ => {}
        }
    }
    match &card.status {
        Some(CardStatus::Running) => status.push("running".into()),
        Some(CardStatus::Skipped) => status.push("skipped".into()),
        Some(CardStatus::Returned { result, elapsed }) => {
            let state = match result {
                CommandResult::Returned { exit_code, .. } if jobs().next().is_some() => {
                    format!("shell exit {exit_code}")
                }
                CommandResult::Returned { exit_code, .. } => format!("exit {exit_code}"),
                _ => "failed".into(),
            };
            status.push(format!("{state} · {} ms", elapsed.as_millis()));
        }
        None => {}
    }
    if !status.is_empty() {
        lines.push(Line::styled(
            status.join(" · "),
            Style::new().fg(Color::DarkGray),
        ));
    }
    if let Some(terminal) = &card.terminal {
        lines.extend(output_rows(
            &terminal.pty,
            limit.saturating_sub(lines.len()).max(1),
        ));
    }
    if lines.len() > limit && limit > 1 {
        lines.drain(1..1 + lines.len() - limit);
    }
    if width < 4 {
        lines.truncate(1);
    }
    lines.truncate(limit);
    lines
}

fn output_rows(pty: &Pty, limit: usize) -> Vec<Line<'static>> {
    let mut output = pty.output.lock().unwrap();
    if output.offset == 0 && output.error.is_none() {
        return Vec::new();
    }
    let screen = output.parser.screen_mut();
    let rows = usize::from(screen.size().0.get());
    let scrollback = screen.scrollback_len();
    screen.set_scrollback(0);
    let current = screen_rows(screen, true);
    let mut take = scrollback.min(limit.saturating_sub(current.len()));
    let mut previous = Vec::new();
    while take > 0 {
        screen.set_scrollback(take);
        let count = rows.min(take);
        previous.extend((0..count).map(|row| screen_row(screen, row as u16)));
        take -= count;
    }
    screen.set_scrollback(0);
    previous.extend(current);
    if let Some(error) = &output.error {
        previous.push(Line::styled(error.clone(), Style::new().fg(Color::Red)));
    }
    let excess = previous.len().saturating_sub(limit);
    previous.drain(..excess);
    previous
}

fn screen_rows(screen: &vt100::Screen, trim: bool) -> Vec<Line<'static>> {
    let count = screen.size().0.get();
    let mut lines: Vec<_> = (0..count).map(|row| screen_row(screen, row)).collect();
    if trim {
        while lines.last().is_some_and(|line| line.spans.is_empty()) {
            lines.pop();
        }
    }
    lines
}

fn screen_row(screen: &vt100::Screen, row: u16) -> Line<'static> {
    screen_row_prefix(screen, row, screen.size().1.get())
}

fn screen_row_prefix(screen: &vt100::Screen, row: u16, columns: u16) -> Line<'static> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut empty = String::new();
    for col in 0..columns {
        let Some(cell) = screen.cell(row, col) else {
            break;
        };
        if cell.is_wide_continuation() {
            continue;
        }
        let style = cell_style(cell);
        if !cell.has_contents() && style == Style::new() {
            empty.push(' ');
            continue;
        }
        if !empty.is_empty() {
            spans.push(Span::raw(std::mem::take(&mut empty)));
        }
        let content = if cell.has_contents() {
            cell.contents()
        } else {
            " "
        };
        if let Some(span) = spans.last_mut().filter(|span| span.style == style) {
            span.content.to_mut().push_str(content);
        } else {
            spans.push(Span::styled(content.to_owned(), style));
        }
    }
    Line::from(spans)
}

fn cell_style(cell: &vt100::Cell) -> Style {
    use vt100::Color as VtColor;
    fn color(value: VtColor) -> Option<Color> {
        match value {
            VtColor::Default => None,
            VtColor::Idx(index) => Some(Color::Indexed(index)),
            VtColor::Rgb(r, g, b) => Some(Color::Rgb(r, g, b)),
        }
    }
    let mut style = Style::new();
    style.fg = color(cell.fgcolor());
    style.bg = color(cell.bgcolor());
    style.add_modifier.set(Modifier::BOLD, cell.bold());
    style.add_modifier.set(Modifier::DIM, cell.dim());
    style.add_modifier.set(Modifier::ITALIC, cell.italic());
    style
        .add_modifier
        .set(Modifier::UNDERLINED, cell.underline());
    style.add_modifier.set(Modifier::REVERSED, cell.inverse());
    style
}

fn editor_rows(
    editor: &HostedEditorFrame,
    width: u16,
    height: u16,
) -> (Vec<Line<'static>>, Option<(usize, u16)>) {
    let display = &editor.display;
    let size = Size::new(width, height);
    let mut parser = vt100::Parser::new(size.rows, size.cols, 0);
    for piece in [&display.prompt, &display.indicator, &display.before_cursor] {
        parser.process(piece.replace('\n', "\r\n").as_bytes());
    }
    let (row, col) = parser.screen().cursor_position();
    for piece in [&display.after_cursor, &display.hint] {
        parser.process(piece.replace('\n', "\r\n").as_bytes());
    }
    let end = parser.screen().cursor_position().0.max(row);
    let mut lines: Vec<_> = (0..=end)
        .map(|row| screen_row(parser.screen(), row))
        .collect();
    if !display.right_prompt.is_empty() {
        let mut right = vt100::Parser::new(Size::new(width, 1).rows, size.cols, 0);
        right.process(display.right_prompt.as_bytes());
        let right = screen_row(right.screen(), 0);
        let screen = parser.screen();
        // A background fill can occupy the whole row without occupying text columns.
        let left_end = (0..width)
            .rfind(|&col| {
                screen
                    .cell(0, col)
                    .is_some_and(|cell| cell.has_contents() || cell.is_wide_continuation())
            })
            .map_or(0, |col| col + 1);
        let right_start = usize::from(width).saturating_sub(right.width());
        if usize::from(left_end) < right_start {
            let mut left = screen_row_prefix(screen, 0, right_start as u16);
            let gap = right_start.saturating_sub(left.width());
            if gap > 0 {
                left.spans.push(Span::raw(" ".repeat(gap)));
            }
            left.spans.extend(right.spans);
            lines[0] = left;
        }
    }
    for piece in [&display.status, &display.footer] {
        if !piece.is_empty() {
            let mut foot = vt100::Parser::new(Size::new(width, 1).rows, size.cols, 0);
            foot.process(piece.as_bytes());
            lines.push(screen_row(foot.screen(), 0));
        }
    }
    if display.completion_visible
        && let Some(completions) = &editor.completions
    {
        let limit = (usize::from(height) / 3).max(1);
        let selected = display.selected_completion.unwrap_or(0);
        let offset = selected.saturating_add(1).saturating_sub(limit);
        for (index, (_, candidate)) in completions
            .candidates
            .iter()
            .enumerate()
            .skip(offset)
            .take(limit)
        {
            let style = if index == selected {
                Style::new().add_modifier(Modifier::REVERSED)
            } else {
                Style::new()
            };
            lines.push(Line::styled(format!("  {}", candidate.text), style));
        }
    }
    (
        lines,
        Some((usize::from(row), col.min(width.saturating_sub(1)))),
    )
}

fn pty_input(event: Event, screen: &vt100::Screen) -> Option<Vec<u8>> {
    match event {
        Event::Key(key) if key.kind != KeyEventKind::Release => {
            key_bytes(key, screen.application_cursor())
        }
        Event::Paste(text) if screen.bracketed_paste() => {
            Some(format!("\x1b[200~{text}\x1b[201~").into_bytes())
        }
        Event::Paste(text) => Some(text.into_bytes()),
        _ => None,
    }
}

fn key_bytes(key: KeyEvent, application_cursor: bool) -> Option<Vec<u8>> {
    let mut buf = [0; 4];
    let bytes = match key.code {
        KeyCode::Char(c) if key.modifiers.contains(KeyModifiers::CONTROL) => {
            let code = match c {
                'a'..='z' => c.to_ascii_uppercase() as u8 & 0x1f,
                '@'..='_' => c as u8 & 0x1f,
                ' ' => 0,
                '?' => 0x7f,
                _ => return None,
            };
            return Some(if key.modifiers.contains(KeyModifiers::ALT) {
                vec![27, code]
            } else {
                vec![code]
            });
        }
        KeyCode::Char(c) => c.encode_utf8(&mut buf).as_bytes(),
        KeyCode::Enter => b"\r",
        KeyCode::Backspace => b"\x7f",
        KeyCode::Tab => b"\t",
        KeyCode::BackTab => b"\x1b[Z",
        KeyCode::Esc => b"\x1b",
        KeyCode::Up => {
            if application_cursor {
                b"\x1bOA"
            } else {
                b"\x1b[A"
            }
        }
        KeyCode::Down => {
            if application_cursor {
                b"\x1bOB"
            } else {
                b"\x1b[B"
            }
        }
        KeyCode::Right => {
            if application_cursor {
                b"\x1bOC"
            } else {
                b"\x1b[C"
            }
        }
        KeyCode::Left => {
            if application_cursor {
                b"\x1bOD"
            } else {
                b"\x1b[D"
            }
        }
        KeyCode::Home => b"\x1b[H",
        KeyCode::End => b"\x1b[F",
        KeyCode::Insert => b"\x1b[2~",
        KeyCode::Delete => b"\x1b[3~",
        KeyCode::PageUp => b"\x1b[5~",
        KeyCode::PageDown => b"\x1b[6~",
        _ => return None,
    };
    let mut result = Vec::with_capacity(bytes.len() + 1);
    if key.modifiers.contains(KeyModifiers::ALT) {
        result.push(27);
    }
    result.extend_from_slice(bytes);
    Some(result)
}

struct OuterTerminal {
    screen: Screen<CrosstermBackend<Stdout>>,
}

impl OuterTerminal {
    fn enter() -> io::Result<Self> {
        if !io::stdout().is_terminal() {
            return Err(io::Error::other("--workspace requires terminal stdout"));
        }
        let screen = Screen::new(CrosstermBackend::new(io::stdout()))?;
        terminal::enable_raw_mode()?;
        let mut guard = Self { screen };
        execute!(
            guard.screen.backend_mut(),
            terminal::EnterAlternateScreen,
            event::EnableBracketedPaste,
            terminal::Clear(terminal::ClearType::All)
        )?;
        Ok(guard)
    }
}

impl Drop for OuterTerminal {
    fn drop(&mut self) {
        let _ = execute!(
            self.screen.backend_mut(),
            event::DisableBracketedPaste,
            terminal::LeaveAlternateScreen,
            crossterm::cursor::Show
        );
        let _ = terminal::disable_raw_mode();
    }
}
