//! Ratatui interactive session: raw-mode terminal, streamed transcript,
//! conversation persistence, and Ctrl+C interruption.
//!
//! The event loop is single-threaded: streaming transports and shell-tool
//! waits emit [`AgentEvent::Tick`]s, and each tick pumps queued terminal
//! events so Ctrl+C stays responsive without a second thread.

use std::{
    cell::Cell,
    io::{self, IsTerminal, Write},
    path::Path,
    time::Duration,
};

use anyhow::Context;
use ratatui::{
    Terminal,
    backend::CrosstermBackend,
    crossterm::{
        event::{self, Event, KeyCode, KeyEvent, KeyModifiers},
        execute,
        terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
    },
    layout::{Constraint, Layout},
    widgets::{Block, Borders, Paragraph, Wrap},
};

use crate::{
    agent::{AgentCallbacks, AgentConfig, run_task_streaming},
    api::{AgentEvent, ClaudeApi},
    history::{HistoryEntry, append as history_append},
    tools::ToolSet,
};

type Backend = CrosstermBackend<io::Stdout>;
type AppTerminal = Terminal<Backend>;

/// What the event loop should do after a key press.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppAction {
    Continue,
    Submit(String),
    /// Ctrl+C while a response or tool is in flight.
    Interrupt,
    Quit,
}

/// TUI state independent of any real terminal, so tests can drive it with
/// synthetic keys and a ratatui `TestBackend`.
#[derive(Debug, Clone)]
pub struct TuiApp {
    pub input: String,
    pub messages: Vec<HistoryEntry>,
    pub streaming: bool,
    pub status: String,
    pub scroll: u16,
}

impl TuiApp {
    pub fn new() -> Self {
        Self {
            input: String::new(),
            messages: Vec::new(),
            streaming: false,
            status: "ready — Enter sends, Ctrl+C interrupts or quits".to_string(),
            scroll: 0,
        }
    }

    /// Translate one key press into an event-loop action.
    pub fn handle_key(&mut self, key: KeyEvent) -> AppAction {
        let ctrl_c = key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('C'));
        if ctrl_c {
            return if self.streaming {
                AppAction::Interrupt
            } else {
                AppAction::Quit
            };
        }

        match key.code {
            KeyCode::Enter => {
                let prompt = self.input.trim().to_string();
                if prompt.is_empty() {
                    return AppAction::Continue;
                }
                self.input.clear();
                self.messages.push(HistoryEntry::now("user", &prompt));
                AppAction::Submit(prompt)
            }
            KeyCode::Backspace => {
                self.input.pop();
                AppAction::Continue
            }
            KeyCode::Char(character) => {
                self.input.push(character);
                AppAction::Continue
            }
            KeyCode::PageDown => {
                self.scroll = self.scroll.saturating_add(5);
                AppAction::Continue
            }
            KeyCode::PageUp => {
                self.scroll = self.scroll.saturating_sub(5);
                AppAction::Continue
            }
            _ => AppAction::Continue,
        }
    }

    /// Start a new assistant message that streaming deltas will fill.
    pub fn begin_assistant(&mut self) {
        self.messages.push(HistoryEntry::now("assistant", ""));
        self.streaming = true;
    }

    /// Append a streamed text delta to the current assistant message.
    pub fn append_stream(&mut self, delta: &str) {
        match self.messages.last_mut() {
            Some(last) => last.text.push_str(delta),
            None => self.messages.push(HistoryEntry::now("assistant", delta)),
        }
    }

    /// Mark the in-flight response as finished.
    pub fn finish_assistant(&mut self) {
        self.streaming = false;
    }
}

impl Default for TuiApp {
    fn default() -> Self {
        Self::new()
    }
}

/// Render the transcript, input box, and status line into `frame`.
pub fn draw(frame: &mut ratatui::Frame<'_>, app: &TuiApp) {
    let area = frame.area();
    let chunks = Layout::vertical([
        Constraint::Min(3),
        Constraint::Length(3),
        Constraint::Length(1),
    ])
    .split(area);

    let transcript: String = app
        .messages
        .iter()
        .map(|entry| format!("[{}]\n{}\n\n", entry.role, entry.text))
        .collect();
    let title = if app.streaming {
        "Claude Code — streaming"
    } else {
        "Claude Code"
    };
    frame.render_widget(
        Paragraph::new(transcript)
            .block(Block::default().borders(Borders::ALL).title(title))
            .wrap(Wrap { trim: false })
            .scroll((app.scroll, 0)),
        chunks[0],
    );

    frame.render_widget(
        Paragraph::new(format!("> {}", app.input))
            .block(Block::default().borders(Borders::ALL).title("Prompt")),
        chunks[1],
    );
    frame.render_widget(Paragraph::new(app.status.clone()), chunks[2]);
}

/// Run the interactive session until the user quits.
pub fn run(api: &mut dyn ClaudeApi, tools: &ToolSet, history_path: &Path) -> anyhow::Result<()> {
    ensure_terminal()?;
    let mut terminal = setup_terminal()?;
    let previous_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore_terminal_io();
        previous_hook(info);
    }));

    let result = event_loop(&mut terminal, api, tools, history_path);

    let _ = disable_raw_mode();
    let _ = execute!(
        io::stdout(),
        LeaveAlternateScreen,
        ratatui::crossterm::cursor::Show
    );
    let _ = terminal.show_cursor();
    // The restore-on-panic hook stays installed for the rest of the process:
    // its cleanup is idempotent, and the previous hook cannot be re-taken
    // after it was moved into the closure above.
    result
}

fn ensure_terminal() -> anyhow::Result<()> {
    if io::stdin().is_terminal() && io::stdout().is_terminal() {
        return Ok(());
    }
    anyhow::bail!(
        "claude-code tui requires a terminal (stdin and stdout must be a TTY); use `claude-code \
         run` for non-interactive tasks"
    )
}

fn setup_terminal() -> anyhow::Result<AppTerminal> {
    enable_raw_mode().context("failed to enable terminal raw mode")?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen).context("failed to enter alternate screen")?;
    let _ = stdout.flush();
    Terminal::new(CrosstermBackend::new(io::stdout())).context("failed to create terminal")
}

fn restore_terminal_io() {
    let _ = disable_raw_mode();
    let _ = execute!(
        io::stdout(),
        LeaveAlternateScreen,
        ratatui::crossterm::cursor::Show
    );
}

fn event_loop(
    terminal: &mut AppTerminal,
    api: &mut dyn ClaudeApi,
    tools: &ToolSet,
    history_path: &Path,
) -> anyhow::Result<()> {
    let mut app = TuiApp::new();
    let cancelled = Cell::new(false);
    let config = AgentConfig::default();

    loop {
        terminal
            .draw(|frame| draw(frame, &app))
            .context("failed to draw frame")?;
        if !event::poll(Duration::from_millis(100)).context("failed to poll events")? {
            continue;
        }
        let event = event::read().context("failed to read terminal event")?;
        let Event::Key(key) = event else {
            continue;
        };

        match app.handle_key(key) {
            AppAction::Continue => {}
            AppAction::Quit => break,
            AppAction::Interrupt => {
                // Reached only when the loop itself sees Ctrl+C mid-flight;
                // inside a run the same effect comes from `pump_keys`.
                cancelled.set(true);
                tools.interrupt_active();
            }
            AppAction::Submit(prompt) => {
                cancelled.set(false);
                if let Some(entry) = app.messages.last() {
                    let _ = history_append(history_path, entry);
                }
                app.begin_assistant();

                let mut on_event = |event: AgentEvent| {
                    match event {
                        AgentEvent::Text(text) => app.append_stream(&text),
                        AgentEvent::Tick => pump_keys(&cancelled, tools),
                    }
                    let _ = terminal.draw(|frame| draw(frame, &app));
                };
                let mut callbacks = AgentCallbacks {
                    on_event: &mut on_event,
                    cancelled: &cancelled,
                };
                let outcome = run_task_streaming(api, tools, &config, &prompt, &mut callbacks);
                app.finish_assistant();

                match outcome {
                    Ok(outcome) => {
                        app.status = format!(
                            "done — {} turn(s), {} tool call(s)",
                            outcome.turns,
                            outcome.tool_log.len()
                        );
                    }
                    Err(error) if format!("{error:#}").contains("cancelled") => {
                        app.status = "interrupted".to_string();
                    }
                    Err(error) => {
                        app.status = format!("error: {error:#}");
                        app.append_stream(&format!("[error] {error:#}"));
                    }
                }
                if let Some(entry) = app.messages.last() {
                    let _ = history_append(history_path, entry);
                }
            }
        }
    }

    Ok(())
}

/// Drain queued terminal events while a task is in flight.
///
/// Only Ctrl+C acts during a run: it sets the shared cancel flag (aborting
/// the stream on its next tick) and sends `SIGTERM` to the active shell
/// job's process group (see [`ToolSet::interrupt_active`]).
fn pump_keys(cancelled: &Cell<bool>, tools: &ToolSet) {
    while event::poll(Duration::from_millis(0)).unwrap_or(false) {
        let Ok(Event::Key(key)) = event::read() else {
            continue;
        };
        let ctrl_c = key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('C'));
        if ctrl_c {
            cancelled.set(true);
            tools.interrupt_active();
        }
    }
}
