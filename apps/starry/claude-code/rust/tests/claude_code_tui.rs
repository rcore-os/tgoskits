//! TUI state machine and rendering, exercised headlessly.
//!
//! These tests drive the app with synthetic key events and a ratatui
//! `TestBackend`, so the same assertions run on Linux and inside StarryOS
//! without needing an interactive terminal.

use claude_code::{
    history::HistoryEntry,
    tui::{AppAction, TuiApp, draw},
};
use ratatui::{
    Terminal,
    backend::TestBackend,
    crossterm::event::{KeyCode, KeyEvent, KeyModifiers},
};

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn ctrl_key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::CONTROL)
}

fn render(app: &TuiApp, width: u16, height: u16) -> String {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("test terminal");
    terminal
        .draw(|frame| draw(frame, app))
        .expect("draw should not fail");
    let buffer = terminal.backend().buffer();
    let area = buffer.area();
    let mut text = String::new();
    for y in area.top()..area.bottom() {
        for x in area.left()..area.right() {
            text.push_str(buffer[(x, y)].symbol());
        }
        text.push('\n');
    }
    text
}

#[test]
fn tui_enter_submits_input_as_user_message() {
    let mut app = TuiApp::new();
    for character in "hello starry".chars() {
        let action = app.handle_key(key(KeyCode::Char(character)));
        assert_eq!(action, AppAction::Continue);
    }
    assert_eq!(app.input, "hello starry");

    let action = app.handle_key(key(KeyCode::Enter));
    assert_eq!(action, AppAction::Submit("hello starry".to_string()));
    assert_eq!(app.input, "", "submit must clear the input box");
    assert_eq!(app.messages.len(), 1);
    assert_eq!(app.messages[0].role, "user");
    assert_eq!(app.messages[0].text, "hello starry");
}

#[test]
fn tui_empty_input_enter_does_not_submit() {
    let mut app = TuiApp::new();
    assert_eq!(app.handle_key(key(KeyCode::Enter)), AppAction::Continue);
    assert!(app.messages.is_empty());
}

#[test]
fn tui_backspace_edits_the_input() {
    let mut app = TuiApp::new();
    app.handle_key(key(KeyCode::Char('a')));
    app.handle_key(key(KeyCode::Char('b')));
    app.handle_key(key(KeyCode::Char('c')));
    app.handle_key(key(KeyCode::Backspace));
    assert_eq!(app.input, "ab");
}

#[test]
fn tui_ctrl_c_quits_when_idle_and_interrupts_when_busy() {
    let mut app = TuiApp::new();
    assert_eq!(
        app.handle_key(ctrl_key(KeyCode::Char('c'))),
        AppAction::Quit
    );

    app.begin_assistant();
    assert!(app.streaming);
    assert_eq!(
        app.handle_key(ctrl_key(KeyCode::Char('c'))),
        AppAction::Interrupt,
        "Ctrl+C during an in-flight response must interrupt, not quit"
    );
}

#[test]
fn tui_stream_deltas_accumulate_into_the_assistant_message() {
    let mut app = TuiApp::new();
    app.begin_assistant();
    app.append_stream("part-");
    app.append_stream("one");

    let last = app.messages.last().expect("assistant message");
    assert_eq!(last.role, "assistant");
    assert_eq!(last.text, "part-one");
    assert!(app.streaming);

    app.finish_assistant();
    assert!(!app.streaming);
    assert_eq!(app.messages.last().unwrap().text, "part-one");
}

#[test]
fn tui_submit_then_assistant_flow_keeps_ordered_transcript() {
    let mut app = TuiApp::new();
    app.handle_key(key(KeyCode::Char('h')));
    let AppAction::Submit(prompt) = app.handle_key(key(KeyCode::Enter)) else {
        panic!("expected submit");
    };
    assert_eq!(prompt, "h");

    app.begin_assistant();
    app.append_stream("answer");
    app.finish_assistant();

    let roles: Vec<&str> = app
        .messages
        .iter()
        .map(|entry| entry.role.as_str())
        .collect();
    assert_eq!(roles, vec!["user", "assistant"]);
}

#[test]
fn tui_page_keys_scroll_the_transcript_without_underflow() {
    let mut app = TuiApp::new();
    app.handle_key(key(KeyCode::PageUp));
    assert_eq!(app.scroll, 0, "scroll never underflows");

    app.handle_key(key(KeyCode::PageDown));
    assert!(app.scroll > 0, "page down advances the viewport");

    // Scrolling far past the end stays a valid u16 for the renderer.
    for _ in 0..100 {
        app.handle_key(key(KeyCode::PageDown));
    }
    let _ = render(&app, 40, 10);
}

#[test]
fn tui_draw_renders_transcript_input_and_status() {
    let mut app = TuiApp::new();
    app.messages.push(HistoryEntry {
        role: "user".into(),
        text: "visible-prompt".into(),
        ts_unix_ms: 1,
    });
    app.messages.push(HistoryEntry {
        role: "assistant".into(),
        text: "visible-answer".into(),
        ts_unix_ms: 2,
    });
    app.input = "typed-input".to_string();
    app.status = "ready".to_string();

    let text = render(&app, 60, 12);
    assert!(text.contains("visible-prompt"), "transcript: {text}");
    assert!(text.contains("visible-answer"), "transcript: {text}");
    assert!(text.contains("typed-input"), "input box: {text}");
    assert!(text.contains("ready"), "status line: {text}");
}

#[test]
fn tui_draw_survives_tiny_terminals_and_long_lines() {
    let mut app = TuiApp::new();
    app.messages.push(HistoryEntry {
        role: "assistant".into(),
        text: "x".repeat(500),
        ts_unix_ms: 1,
    });
    app.input = "y".repeat(80).to_string();
    app.status = "busy".to_string();

    // Must not panic on a cramped viewport; wrapping is the renderer's job.
    let text = render(&app, 20, 5);
    assert!(!text.is_empty());
}

#[test]
fn tui_draw_shows_streaming_assistant_text_live() {
    let mut app = TuiApp::new();
    app.begin_assistant();
    app.append_stream("live-delta");

    let text = render(&app, 50, 10);
    assert!(text.contains("live-delta"), "streaming text: {text}");

    app.finish_assistant();
    let text = render(&app, 50, 10);
    assert!(text.contains("live-delta"), "final text stays: {text}");
}

#[test]
fn tui_new_app_starts_idle_and_clean() {
    let app = TuiApp::new();
    assert!(app.messages.is_empty());
    assert!(app.input.is_empty());
    assert!(!app.streaming);
    assert_eq!(app.scroll, 0);
    assert!(
        !app.status.is_empty(),
        "status should describe the initial state"
    );
}
