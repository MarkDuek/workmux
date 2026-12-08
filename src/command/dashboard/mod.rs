//! Dashboard TUI for monitoring and managing workmux agents.
//!
//! This module provides an interactive terminal UI that displays:
//! - All running agent panes across tmux sessions
//! - Git status for each worktree
//! - Agent status (working/waiting/done) with elapsed time
//! - Live preview of selected agent's terminal output
//!
//! # Module Structure
//!
//! - `app`: Application state and business logic
//! - `actions`: Action enum and dispatcher for all dashboard actions
//! - `agent`: Pure helper functions for agent data extraction
//! - `ansi`: ANSI escape sequence parsing and stripping
//! - `diff`: Diff domain types and helper functions
//! - `keymap`: Key-to-action mapping per context with help text
//! - `settings`: Tmux-persisted dashboard settings
//! - `sort`: Sort mode enum and tmux persistence
//! - `spinner`: Spinner animation constants
//! - `ui/`: TUI rendering modules
//!   - `dashboard`: Table, preview, and footer
//!   - `diff`: Normal diff, patch mode, file list
//!   - `format`: Git status formatting
//!   - `help`: Help overlay

mod actions;
pub mod agent;
mod ansi;
mod app;
pub(crate) mod diff;
mod diff_ops;
mod keymap;
mod layout;
mod mouse;
mod path_completion;
mod scope;
mod settings;
mod sort;
pub mod spinner;
pub mod ui;
pub use app::DashboardTab;

use anyhow::Result;
use crossterm::{
    cursor::Show,
    event::{
        self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
        Event, KeyEventKind,
    },
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use ratatui::backend::CrosstermBackend;
use std::io;
use std::sync::mpsc;
use std::time::Duration;

use crate::git;
use crate::github;
use crate::multiplexer::{create_backend, detect_backend};

use self::actions::apply_action;
use self::app::{App, AppEvent, ViewMode};
use self::diff_ops::DiffOps;
use self::keymap::{Context, action_for_key};
use self::mouse::handle_mouse_event;
use self::spinner::SPINNER_FRAME_COUNT;
use self::ui::ui;

/// Determine the current keymap context based on app state.
fn get_context(app: &App) -> Context {
    app.keymap_context()
}

fn copy_project_id(
    projects: &[crate::projects::Project],
    selected: usize,
    copy: impl FnOnce(&str) -> Result<()>,
) -> Result<String> {
    let project = projects
        .get(selected)
        .ok_or_else(|| anyhow::anyhow!("Select a project first"))?;
    copy(&project.id)?;
    Ok(format!("Copied project ID: {}", project.id))
}

fn copy_to_clipboard(text: &str) -> Result<()> {
    use std::io::Write;
    use std::process::{Command, Stdio};

    #[cfg(target_os = "macos")]
    let commands: &[(&str, &[&str])] = &[("pbcopy", &[])];
    #[cfg(not(target_os = "macos"))]
    let commands: &[(&str, &[&str])] = &[("wl-copy", &[]), ("xclip", &["-selection", "clipboard"])];

    for (program, args) in commands {
        if let Ok(mut child) = Command::new(program)
            .args(*args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            let written = child
                .stdin
                .take()
                .is_some_and(|mut stdin| stdin.write_all(text.as_bytes()).is_ok());
            if child.wait().is_ok_and(|status| status.success()) && written {
                return Ok(());
            }
        }
    }
    anyhow::bail!("Could not copy project ID: clipboard command unavailable or failed")
}

fn refresh_workspaces(app: &mut App) {
    let Some(view) = &mut app.workspace_view else {
        return;
    };
    if view.loading {
        return;
    }
    view.loading = true;
    let id = view.project.id.clone();
    let tx = app.event_tx.clone();
    std::thread::spawn(move || {
        let result = crate::projects::root()
            .and_then(|projects| {
                crate::workspaces::root()
                    .and_then(|root| crate::workspaces::discover(&projects, &root, &id))
            })
            .map_err(|error| format!("{error:#}"));
        let _ = tx.send(AppEvent::Workspaces(id, result));
    });
}

fn enter_terminal(mut writer: impl io::Write) -> io::Result<()> {
    execute!(
        writer,
        EnterAlternateScreen,
        EnableMouseCapture,
        EnableBracketedPaste
    )
}

fn leave_terminal(mut writer: impl io::Write) -> io::Result<()> {
    execute!(
        writer,
        DisableBracketedPaste,
        DisableMouseCapture,
        LeaveAlternateScreen,
        Show
    )
}

fn review_memory_in_editor(proposal: &crate::memory::Proposal) -> Result<bool> {
    let editor = std::env::var("VISUAL")
        .or_else(|_| std::env::var("EDITOR"))
        .unwrap_or_else(|_| "vi".into());
    let parts = shlex::split(&editor).ok_or_else(|| anyhow::anyhow!("Invalid editor command"))?;
    let (command, args) = parts
        .split_first()
        .ok_or_else(|| anyhow::anyhow!("Editor command is empty"))?;
    let name = std::path::Path::new(command)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    anyhow::ensure!(
        matches!(name, "nvim" | "vim" | "vi"),
        "Memory diff review requires Vim or Neovim; set VISUAL or EDITOR accordingly"
    );
    let dir = tempfile::tempdir()?;
    let before = dir.path().join("before.md");
    let after = dir.path().join("proposed.md");
    let marker = dir.path().join("approved");
    std::fs::write(&before, proposal.before.as_deref().unwrap_or(""))?;
    let original = proposal
        .after
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("Proposal has no content"))?;
    std::fs::write(&after, original)?;
    let marker = marker
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("Invalid temporary path"))?
        .replace('\'', "''");
    let setup = format!(
        "wincmd h | setlocal readonly nomodifiable | wincmd l | command! LodgeApprove wall <bar> call writefile(['approved'], '{marker}') <bar> qall!"
    );
    let result = (|| -> Result<bool> {
        let status = std::process::Command::new(command)
            .args(args)
            .arg("-d")
            .arg(&before)
            .arg(&after)
            .arg("-c")
            .arg(&setup)
            .arg("-c")
            .arg("echo 'Review the right side; :LodgeApprove saves and approves, :qa! cancels'")
            .status()?;
        anyhow::ensure!(
            status.success(),
            "Editor exited with {status}; proposal was not approved"
        );
        if !dir.path().join("approved").exists() {
            return Ok(false);
        }
        let revised = std::fs::read_to_string(&after)?;
        crate::daemon::memory_approve_reviewed(&proposal.id, original.to_owned(), revised)?;
        Ok(true)
    })();
    finish_memory_review(dir, result)
}

fn finish_memory_review(dir: tempfile::TempDir, result: Result<bool>) -> Result<bool> {
    match result {
        Ok(result) => Ok(result),
        Err(error) => {
            let saved = dir.keep().join("proposed.md");
            Err(error.context(format!(
                "Review was not completed. Saved revision: {}",
                saved.display()
            )))
        }
    }
}

struct TerminalSession {
    active: bool,
}

impl TerminalSession {
    fn start() -> Result<Self> {
        enable_raw_mode()?;
        let stdout = io::stdout();
        if let Err(error) = enter_terminal(stdout) {
            let _ = disable_raw_mode();
            let _ = leave_terminal(io::stdout());
            return Err(error.into());
        }
        Ok(Self { active: true })
    }

    fn restore(&mut self) -> Result<()> {
        if !self.active {
            return Ok(());
        }
        let raw_result = disable_raw_mode();
        let screen_result = leave_terminal(io::stdout());
        self.active = raw_result.is_err() || screen_result.is_err();
        raw_result?;
        screen_result?;
        Ok(())
    }
}

impl Drop for TerminalSession {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

/// Time until the next enabled timer deadline.
fn next_timeout(
    tick_rate: Duration,
    since_tick: Duration,
    preview_interval: Option<Duration>,
    since_preview: Duration,
) -> Duration {
    let time_until_tick = tick_rate.saturating_sub(since_tick);
    match preview_interval {
        Some(interval) => time_until_tick.min(interval.saturating_sub(since_preview)),
        None => time_until_tick,
    }
}

pub fn run(
    cli_preview_size: Option<u8>,
    open_diff: bool,
    session_filter: bool,
    mut tab: Option<DashboardTab>,
) -> Result<()> {
    let mut open_diff = open_diff;
    let mut review_error = None;
    loop {
        match run_once(
            cli_preview_size,
            open_diff,
            session_filter,
            tab,
            review_error.take(),
        )? {
            Some((previous_tab, error)) => {
                tab = Some(previous_tab);
                review_error = error;
                open_diff = false;
            }
            None => return Ok(()),
        }
    }
}

fn run_once(
    cli_preview_size: Option<u8>,
    open_diff: bool,
    session_filter: bool,
    tab: Option<DashboardTab>,
    review_error: Option<String>,
) -> Result<Option<(DashboardTab, Option<String>)>> {
    let mux = create_backend(detect_backend());

    // Check if multiplexer is running
    if !mux.is_running().unwrap_or(false) {
        println!("No {} server running.", mux.name());
        return Ok(None);
    }

    // Setup terminal
    let mut terminal_session = TerminalSession::start()?;
    let stdout = io::stdout();
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = ratatui::Terminal::new(backend)?;

    // Unified event channel: all background threads and the input thread send here
    let (event_tx, event_rx) = mpsc::channel::<AppEvent>();

    // Create app state before spawning the input thread to avoid a race condition
    // where stray terminal events (e.g. the Enter key used to launch the command)
    // get queued and processed before the app is ready.
    let mut app = App::new(mux, session_filter, event_tx.clone())?;
    if let Some(error) = review_error {
        app.memory_review = Some(app::MemoryReview {
            proposals: crate::daemon::memory_list().unwrap_or_default(),
            selected: 0,
            error: Some(error),
        });
    }

    // CLI preview size overrides config and saved preference if provided
    if let Some(size) = cli_preview_size {
        app.preview_size = size;
    }

    // CLI tab override: set initial active tab if specified
    if let Some(initial_tab) = tab {
        app.active_tab = initial_tab;
    }

    // Open diff view for current worktree if requested
    if open_diff && let Some(ref current_path) = app.current_worktree {
        // Find the agent matching the current worktree path
        if let Some(idx) = app.agents.iter().position(|a| &a.path == current_path) {
            app.table_state.select(Some(idx));
            app.load_diff(false); // WIP diff (uncommitted changes)
        }
    }

    // Discard any terminal events buffered during startup (e.g. the Enter used to
    // launch the command from the shell). Intentionally discards typeahead.
    while crossterm::event::poll(Duration::ZERO).unwrap_or(false) {
        if crossterm::event::read().is_err() {
            break;
        }
    }

    // Dedicated input thread: reads crossterm events and forwards them.
    // Spawned after init + drain so stray keypresses can't trigger actions.
    let input_tx = event_tx;
    let input_running = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let input_flag = input_running.clone();
    let input_thread = std::thread::spawn(move || {
        while input_flag.load(std::sync::atomic::Ordering::Relaxed) {
            if event::poll(Duration::from_millis(100)).unwrap_or(false)
                && let Ok(ev) = event::read()
                && input_tx.send(AppEvent::Terminal(ev)).is_err()
            {
                break;
            }
        }
    });

    // Main loop
    let tick_rate = Duration::from_millis(250);
    let mut last_tick = std::time::Instant::now();
    let refresh_interval = Duration::from_secs(2);
    let mut last_refresh = std::time::Instant::now();
    // Preview refreshes more frequently than the agent list
    // Use a faster refresh rate when in input mode for responsive typing feedback
    let preview_refresh_interval_normal = Duration::from_millis(500);
    let preview_refresh_interval_input = Duration::from_millis(100);
    let mut last_preview_refresh = std::time::Instant::now();

    loop {
        terminal.draw(|f| ui(f, &mut app))?;

        // Calculate timeout: wake for the earliest timer deadline
        let current_preview_interval = app.mux.supports_preview().then_some(if app.input_mode {
            preview_refresh_interval_input
        } else {
            preview_refresh_interval_normal
        });
        let timeout = next_timeout(
            tick_rate,
            last_tick.elapsed(),
            current_preview_interval,
            last_preview_refresh.elapsed(),
        );

        // Block until an event arrives OR the timeout fires
        match event_rx.recv_timeout(timeout) {
            Ok(event) => {
                handle_event(&mut app, event, &mut last_preview_refresh);

                // Drain any other pending events to coalesce bursts
                while let Ok(event) = event_rx.try_recv() {
                    handle_event(&mut app, event, &mut last_preview_refresh);
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }

        if last_tick.elapsed() >= tick_rate {
            last_tick = std::time::Instant::now();
            // Advance spinner animation frame (wrap at frame count to avoid skip artifact)
            app.spinner_frame = (app.spinner_frame + 1) % SPINNER_FRAME_COUNT;
        }

        // Auto-refresh agent list every 2 seconds
        if last_refresh.elapsed() >= refresh_interval {
            app.refresh();
            last_refresh = std::time::Instant::now();
        }

        // Auto-refresh preview more frequently for live updates
        // Uses faster refresh rate in input mode (set at top of loop)
        if let Some(interval) = current_preview_interval
            && last_preview_refresh.elapsed() >= interval
        {
            app.refresh_preview();
            last_preview_refresh = std::time::Instant::now();
        }

        if app.should_quit || app.should_jump {
            break;
        }
    }

    // Save git status cache before exiting
    git::save_status_cache(&app.git_statuses);

    // Save GitHub status caches before exiting
    github::save_pr_cache(app.pr_statuses());
    github::save_check_cache(app.check_statuses());

    input_running.store(false, std::sync::atomic::Ordering::Relaxed);
    let _ = input_thread.join();
    terminal_session.restore()?;
    if let Some(proposal) = &app.memory_editor {
        let error = review_memory_in_editor(proposal)
            .err()
            .map(|error| format!("{error:#}"));
        return Ok(Some((app.active_tab, error)));
    }
    if let Some(path) = &app.editor_path {
        let editor = std::env::var("VISUAL")
            .or_else(|_| std::env::var("EDITOR"))
            .unwrap_or_else(|_| "vi".into());
        let parts =
            shlex::split(&editor).ok_or_else(|| anyhow::anyhow!("Invalid editor command"))?;
        let (command, args) = parts
            .split_first()
            .ok_or_else(|| anyhow::anyhow!("Editor command is empty"))?;
        let status = std::process::Command::new(command)
            .args(args)
            .arg(path)
            .status()?;
        anyhow::ensure!(status.success(), "Editor exited with {status}");
        return Ok(Some((app.active_tab, None)));
    }

    Ok(None)
}

/// Handle a single AppEvent, dispatching terminal input or applying background data.
fn handle_event(app: &mut App, event: AppEvent, last_preview_refresh: &mut std::time::Instant) {
    match event {
        AppEvent::Terminal(terminal_event) => {
            handle_terminal_event(app, terminal_event, last_preview_refresh);
        }
        bg_event => app.apply_event(bg_event),
    }
}

/// Handle a crossterm terminal event (key press, mouse scroll, etc.)
fn handle_terminal_event(
    app: &mut App,
    event: Event,
    last_preview_refresh: &mut std::time::Instant,
) {
    if let Some(review) = &mut app.memory_review {
        use crossterm::event::KeyCode;
        if let Event::Key(key) = event
            && key.kind == KeyEventKind::Press
        {
            match key.code {
                KeyCode::Esc | KeyCode::Char('q') => app.memory_review = None,
                KeyCode::Char('j') | KeyCode::Down => {
                    review.selected =
                        (review.selected + 1).min(review.proposals.len().saturating_sub(1));
                }
                KeyCode::Char('k') | KeyCode::Up => {
                    review.selected = review.selected.saturating_sub(1)
                }
                KeyCode::Enter => {
                    if let Some(p) = review.proposals.get(review.selected) {
                        if p.status == "pending" {
                            app.memory_editor = Some(p.clone());
                            app.should_quit = true;
                        } else {
                            app.status_message = Some(("Approval outcome is uncertain; inspect the memory file before rejecting".into(), std::time::Instant::now()));
                        }
                    }
                }
                KeyCode::Char('d') => {
                    if let Some(p) = review.proposals.get(review.selected) {
                        match crate::daemon::memory_update(&p.id, "reject", None)
                            .and_then(|()| crate::daemon::memory_list())
                        {
                            Ok(proposals) => {
                                review.proposals = proposals;
                                review.selected = review
                                    .selected
                                    .min(review.proposals.len().saturating_sub(1));
                                app.status_message =
                                    Some(("Proposal rejected".into(), std::time::Instant::now()));
                            }
                            Err(error) => {
                                app.status_message =
                                    Some((format!("{error:#}"), std::time::Instant::now()))
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        return;
    }
    // Sweep in progress - block all input except Ctrl+C until complete
    if app.sweep_progress.is_some() {
        if let Event::Key(key) = &event
            && key.kind == KeyEventKind::Press
            && key.code == crossterm::event::KeyCode::Char('c')
            && key
                .modifiers
                .contains(crossterm::event::KeyModifiers::CONTROL)
        {
            app.should_quit = true;
        }
        return;
    }

    if app.pending_agent_picker.is_some() {
        if let Event::Key(key) = event
            && key.kind == KeyEventKind::Press
        {
            use crossterm::event::KeyCode;
            match key.code {
                KeyCode::Down => app.agent_picker_down(),
                KeyCode::Up => app.agent_picker_up(),
                KeyCode::Char('j')
                    if !key
                        .modifiers
                        .contains(crossterm::event::KeyModifiers::CONTROL)
                        && app
                            .pending_agent_picker
                            .as_ref()
                            .is_some_and(|p| p.filter.is_empty()) =>
                {
                    app.agent_picker_down()
                }
                KeyCode::Char('k')
                    if !key
                        .modifiers
                        .contains(crossterm::event::KeyModifiers::CONTROL)
                        && app
                            .pending_agent_picker
                            .as_ref()
                            .is_some_and(|p| p.filter.is_empty()) =>
                {
                    app.agent_picker_up()
                }
                KeyCode::Char('n')
                    if key
                        .modifiers
                        .contains(crossterm::event::KeyModifiers::CONTROL) =>
                {
                    app.agent_picker_down()
                }
                KeyCode::Char('p')
                    if key
                        .modifiers
                        .contains(crossterm::event::KeyModifiers::CONTROL) =>
                {
                    app.agent_picker_up()
                }
                KeyCode::Enter => app.confirm_agent_picker(),
                KeyCode::Backspace => app.agent_picker_filter_delete(),
                KeyCode::Esc => app.pending_agent_picker = None,
                KeyCode::Char(c)
                    if key.modifiers.is_empty()
                        || key.modifiers == crossterm::event::KeyModifiers::SHIFT =>
                {
                    app.agent_picker_filter_append(c)
                }
                _ => {}
            }
        }
        return;
    }

    if app.workspace_view.is_some() {
        if let Event::Paste(text) = &event {
            if let Some(view) = &mut app.workspace_view
                && let Some(input) = &mut view.path_input
            {
                input.push_str(text);
                view.path_prefix = None;
            }
            return;
        }
        if let Event::Mouse(mouse) = event {
            if app
                .workspace_view
                .as_ref()
                .is_some_and(|view| view.path_input.is_none() && view.pending_remove.is_none())
            {
                handle_mouse_event(app, mouse);
            }
            return;
        }
        if let Event::Key(key) = event
            && key.kind == KeyEventKind::Press
        {
            use crossterm::event::KeyCode;
            let view = app.workspace_view.as_mut().unwrap();
            if let Some(id) = view.pending_remove.take() {
                if key.code == KeyCode::Char('y') {
                    let result = crate::projects::root().and_then(|projects| {
                        crate::workspaces::root().and_then(|root| {
                            crate::workspaces::remove(&projects, &root, &view.project.id, &id)
                        })
                    });
                    match result {
                        Ok(()) => {
                            if view.project.default_workspace.as_deref() == Some(&id) {
                                view.project.default_workspace = None;
                            }
                            view.entries.retain(|entry| entry.id != id);
                            view.selected = view.selected.min(view.entries.len().saturating_sub(1));
                            app.status_message = Some((
                                "Workspace unregistered; files were not deleted".into(),
                                std::time::Instant::now(),
                            ));
                        }
                        Err(error) => {
                            app.status_message =
                                Some((format!("{error:#}"), std::time::Instant::now()))
                        }
                    }
                }
            } else if let Some(input) = &mut view.path_input {
                match key.code {
                    KeyCode::Esc => view.path_input = None,
                    KeyCode::Backspace => {
                        input.pop();
                        view.path_prefix = None;
                    }
                    KeyCode::Tab => path_completion::complete(input, &mut view.path_prefix),
                    KeyCode::Char(c)
                        if key.modifiers.is_empty()
                            || key.modifiers == crossterm::event::KeyModifiers::SHIFT =>
                    {
                        input.push(c);
                        view.path_prefix = None;
                    }
                    KeyCode::Enter => {
                        let result = crate::projects::root().and_then(|projects| {
                            crate::workspaces::root().and_then(|root| {
                                crate::workspaces::add(
                                    &projects,
                                    &root,
                                    &view.project.id,
                                    std::path::Path::new(input),
                                )
                            })
                        });
                        match result {
                            Ok(_) => {
                                view.path_input = None;
                                match crate::projects::root().and_then(|projects| {
                                    crate::workspaces::root().and_then(|root| {
                                        crate::workspaces::list(&projects, &root, &view.project.id)
                                    })
                                }) {
                                    Ok(entries) => view.entries = entries,
                                    Err(error) => {
                                        app.status_message =
                                            Some((format!("{error:#}"), std::time::Instant::now()))
                                    }
                                }
                            }
                            Err(error) => {
                                app.status_message =
                                    Some((format!("{error:#}"), std::time::Instant::now()))
                            }
                        }
                    }
                    _ => {}
                }
            } else {
                match key.code {
                    KeyCode::Esc | KeyCode::Char('q') => {
                        app.workspace_view = None;
                        *app.saved_agent_table_state.offset_mut() = 0;
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        view.selected =
                            (view.selected + 1).min(view.entries.len().saturating_sub(1))
                    }
                    KeyCode::Up | KeyCode::Char('k') => {
                        view.selected = view.selected.saturating_sub(1)
                    }
                    KeyCode::Char('n') if !view.loading => {
                        view.path_input = Some(String::new());
                        view.path_prefix = None;
                    }
                    KeyCode::Char('d') if !view.loading => {
                        view.pending_remove = view
                            .entries
                            .get(view.selected)
                            .map(|entry| entry.id.clone())
                    }
                    KeyCode::Char('l') if !view.loading => {
                        if let Some(entry) = view.entries.get(view.selected) {
                            let project_id = Some(view.project.id.clone());
                            let workspace_id = Some(entry.id.clone());
                            app.open_agent_picker_for_launch(project_id, workspace_id, None);
                        }
                    }
                    KeyCode::Enter if !view.loading => {
                        if let Some(entry) = view.entries.get(view.selected) {
                            let result = crate::projects::root().and_then(|projects| {
                                crate::workspaces::root().and_then(|root| {
                                    crate::workspaces::set_default(
                                        &projects,
                                        &root,
                                        &view.project.id,
                                        &entry.id,
                                    )
                                })
                            });
                            match result {
                                Ok(()) => view.project.default_workspace = Some(entry.id.clone()),
                                Err(error) => {
                                    app.status_message =
                                        Some((format!("{error:#}"), std::time::Instant::now()))
                                }
                            }
                        }
                    }
                    KeyCode::Char('r') => refresh_workspaces(app),
                    _ => {}
                }
            }
        }
        return;
    }

    if let Some(id) = &app.project_remove {
        if let Event::Key(key) = event
            && key.kind == KeyEventKind::Press
        {
            if key.code == crossterm::event::KeyCode::Char('y') {
                let result =
                    crate::projects::root().and_then(|root| crate::projects::remove(&root, id));
                app.status_message = Some((
                    match result {
                        Ok(()) => "Project unregistered; files were not deleted".into(),
                        Err(error) => format!("{error:#}"),
                    },
                    std::time::Instant::now(),
                ));
            }
            app.project_remove = None;
        }
        return;
    }

    if let Some(form) = &mut app.project_form {
        if let Event::Paste(text) = &event {
            if form.step == 0 {
                form.name.push_str(text);
            } else {
                form.path.push_str(text);
                form.path_prefix = None;
            }
            form.error = None;
            return;
        }
        if let Event::Key(key) = event
            && key.kind == KeyEventKind::Press
        {
            use crossterm::event::KeyCode;
            match key.code {
                KeyCode::Esc => app.project_form = None,
                KeyCode::Enter if form.step == 0 => form.step = 1,
                KeyCode::Enter => {
                    let result = crate::projects::root().and_then(|root| {
                        let path = std::path::Path::new(&form.path);
                        if let Some(id) = &form.id {
                            crate::projects::edit(&root, id, &form.name, path)
                        } else {
                            crate::projects::add(&root, &form.name, path)
                        }
                    });
                    match result {
                        Ok(_) => {
                            app.project_form = None;
                            app.status_message =
                                Some(("Project saved".into(), std::time::Instant::now()));
                        }
                        Err(error) => form.error = Some(format!("{error:#}")),
                    }
                }
                KeyCode::Backspace => {
                    if form.step == 0 {
                        form.name.pop();
                    } else {
                        form.path.pop();
                        form.path_prefix = None;
                    }
                    form.error = None;
                }
                KeyCode::BackTab => form.step = 0,
                KeyCode::Tab if form.step == 1 => {
                    path_completion::complete(&mut form.path, &mut form.path_prefix);
                    form.error = None;
                }
                KeyCode::Char(c)
                    if key.modifiers.is_empty()
                        || key.modifiers == crossterm::event::KeyModifiers::SHIFT =>
                {
                    if form.step == 0 {
                        form.name.push(c);
                    } else {
                        form.path.push(c);
                        form.path_prefix = None;
                    }
                    form.error = None;
                }
                _ => {}
            }
        }
        return;
    }

    if let Some(form) = &mut app.new_skill {
        if let Event::Key(key) = event
            && key.kind == KeyEventKind::Press
        {
            use crossterm::event::KeyCode;
            match key.code {
                KeyCode::Esc => app.new_skill = None,
                KeyCode::Enter if form.step == 0 => form.step = 1,
                KeyCode::Enter => match crate::agent_homes::root().and_then(|root| {
                    crate::agent_homes::create_skill(&root, &form.name, &form.description)
                }) {
                    Ok(path) => {
                        app.new_skill = None;
                        app.editor_path = Some(path);
                        app.should_quit = true;
                    }
                    Err(error) => {
                        form.error = Some(format!("{error:#}"));
                        form.step = 0;
                    }
                },
                KeyCode::Backspace => {
                    if form.step == 0 {
                        form.name.pop();
                    } else {
                        form.description.pop();
                    }
                    form.error = None;
                }
                KeyCode::Char(c)
                    if key.modifiers.is_empty()
                        || key.modifiers == crossterm::event::KeyModifiers::SHIFT =>
                {
                    if form.step == 0 {
                        form.name.push(c);
                    } else {
                        form.description.push(c);
                    }
                    form.error = None;
                }
                _ => {}
            }
        }
        return;
    }

    if let Some(form) = &mut app.new_agent {
        if let Event::Key(key) = event
            && key.kind == KeyEventKind::Press
        {
            use crossterm::event::KeyCode;
            match key.code {
                KeyCode::Esc => app.new_agent = None,
                KeyCode::Enter if form.step < 2 => {
                    form.step += 1;
                }
                KeyCode::Enter => {
                    match crate::agent_homes::root().and_then(|root| {
                        crate::agent_homes::create_with_skills(
                            &root,
                            &form.name,
                            &form.role,
                            &form.selected,
                        )
                    }) {
                        Ok(_) => {
                            app.new_agent = None;
                        }
                        Err(error) => {
                            form.error = Some(format!("{error:#}"));
                            form.step = 0;
                        }
                    }
                }
                KeyCode::Up if form.step == 2 => form.cursor = form.cursor.saturating_sub(1),
                KeyCode::Down if form.step == 2 => {
                    form.cursor = (form.cursor + 1).min(form.skills.len().saturating_sub(1))
                }
                KeyCode::Char(' ') if form.step == 2 => {
                    if let Some(skill) = form.skills.get(form.cursor) {
                        if form.selected.contains(skill) {
                            form.selected.retain(|s| s != skill);
                        } else {
                            form.selected.push(skill.clone());
                        }
                    }
                }
                KeyCode::Backspace if form.step < 2 => {
                    if form.step == 0 {
                        form.name.pop();
                    } else {
                        form.role.pop();
                    }
                    form.error = None;
                }
                KeyCode::Char(c)
                    if form.step < 2
                        && (key.modifiers.is_empty()
                            || key.modifiers == crossterm::event::KeyModifiers::SHIFT) =>
                {
                    if form.step == 0 {
                        form.name.push(c);
                    } else {
                        form.role.push(c);
                    }
                    form.error = None;
                }
                _ => {}
            }
        }
        return;
    }

    // Mouse input is routed against the most recently rendered frame.
    if let Event::Mouse(mouse) = event {
        if handle_mouse_event(app, mouse) {
            *last_preview_refresh = std::time::Instant::now();
        }
        return;
    }

    if let Event::Paste(text) = &event {
        if get_context(app) == Context::DashboardInput {
            app.paste_text_to_selected(text);
            app.refresh_preview();
            *last_preview_refresh = std::time::Instant::now();
        }
        return;
    }

    // Handle key events
    let Event::Key(key) = event else { return };
    if key.kind != KeyEventKind::Press {
        return;
    }

    if app.active_tab == app::DashboardTab::Projects && key.modifiers.is_empty() {
        use crossterm::event::KeyCode;
        match key.code {
            KeyCode::Char('n') => {
                app.project_form = Some(app::ProjectForm {
                    id: None,
                    name: String::new(),
                    path: String::new(),
                    step: 0,
                    error: None,
                    path_prefix: None,
                });
                return;
            }
            KeyCode::Char('w') => {
                match crate::projects::root().and_then(|root| crate::projects::list(&root)) {
                    Ok(projects) => {
                        if let Some(project) = projects.get(app.saved_agent_index) {
                            app.workspace_view = Some(app::WorkspaceView {
                                project: project.clone(),
                                entries: Vec::new(),
                                selected: 0,
                                loading: false,
                                path_input: None,
                                pending_remove: None,
                                path_prefix: None,
                            });
                            *app.saved_agent_table_state.offset_mut() = 0;
                            refresh_workspaces(app);
                        }
                    }
                    Err(error) => {
                        app.status_message = Some((format!("{error:#}"), std::time::Instant::now()))
                    }
                }
                return;
            }
            KeyCode::Char('l') => {
                match crate::projects::root().and_then(|root| crate::projects::list(&root)) {
                    Ok(projects) => {
                        if let Some(project) = projects.get(app.saved_agent_index) {
                            app.open_agent_picker_for_launch(Some(project.id.clone()), None, None);
                        } else {
                            app.status_message =
                                Some(("Select a project first".into(), std::time::Instant::now()));
                        }
                    }
                    Err(error) => {
                        app.status_message =
                            Some((format!("{error:#}"), std::time::Instant::now()));
                    }
                }
                return;
            }
            KeyCode::Char('y') => {
                let result = crate::projects::root()
                    .and_then(|root| crate::projects::list(&root))
                    .and_then(|projects| {
                        copy_project_id(&projects, app.saved_agent_index, copy_to_clipboard)
                    });
                app.status_message = Some((
                    result.unwrap_or_else(|error| format!("{error:#}")),
                    std::time::Instant::now(),
                ));
                return;
            }
            KeyCode::Char('j')
            | KeyCode::Down
            | KeyCode::Char('k')
            | KeyCode::Up
            | KeyCode::Char('e')
            | KeyCode::Enter
            | KeyCode::Char('d') => {
                match crate::projects::root().and_then(|root| crate::projects::list(&root)) {
                    Ok(projects) => match key.code {
                        KeyCode::Char('j') | KeyCode::Down => {
                            app.saved_agent_index =
                                (app.saved_agent_index + 1).min(projects.len().saturating_sub(1));
                        }
                        KeyCode::Char('k') | KeyCode::Up => {
                            app.saved_agent_index = app.saved_agent_index.saturating_sub(1);
                        }
                        KeyCode::Char('e') | KeyCode::Enter => {
                            if let Some(project) = projects.get(app.saved_agent_index) {
                                app.project_form = Some(app::ProjectForm {
                                    id: Some(project.id.clone()),
                                    name: project.name.clone(),
                                    path: project.root.display().to_string(),
                                    step: 0,
                                    error: None,
                                    path_prefix: None,
                                });
                            }
                        }
                        KeyCode::Char('d') => {
                            app.project_remove = projects
                                .get(app.saved_agent_index)
                                .map(|project| project.id.clone());
                        }
                        _ => {}
                    },
                    Err(error) => {
                        app.status_message = Some((format!("{error:#}"), std::time::Instant::now()))
                    }
                }
                return;
            }
            _ => {}
        }
    }

    if matches!(
        app.active_tab,
        app::DashboardTab::SavedAgents | app::DashboardTab::SavedSkills
    ) && key.modifiers.is_empty()
    {
        use crossterm::event::KeyCode;
        let skills_tab = app.active_tab == app::DashboardTab::SavedSkills;
        match key.code {
            KeyCode::Char('m') if !skills_tab => {
                let result = crate::agent_homes::root()
                    .and_then(|root| crate::agent_homes::list(&root))
                    .and_then(|agents| {
                        let name = agents
                            .get(app.saved_agent_index)
                            .ok_or_else(|| anyhow::anyhow!("Select an agent first"))?;
                        Ok(crate::daemon::memory_list()?
                            .into_iter()
                            .filter(|proposal| &proposal.agent == name)
                            .collect())
                    });
                match result {
                    Ok(proposals) => {
                        app.status_message = None;
                        app.memory_review = Some(app::MemoryReview {
                            proposals,
                            selected: 0,
                            error: None,
                        });
                    }
                    Err(error) => {
                        app.status_message = Some((format!("{error:#}"), std::time::Instant::now()))
                    }
                }
                return;
            }
            KeyCode::Char('n') if skills_tab => {
                app.new_skill = Some(app::NewSkill::default());
                return;
            }
            KeyCode::Char('n') => {
                match crate::agent_homes::root().and_then(|root| crate::agent_homes::skills(&root))
                {
                    Ok(skills) => {
                        app.new_agent = Some(app::NewAgent {
                            name: String::new(),
                            role: String::new(),
                            step: 0,
                            skills,
                            selected: Vec::new(),
                            cursor: 0,
                            error: None,
                        })
                    }
                    Err(error) => {
                        app.status_message = Some((format!("{error:#}"), std::time::Instant::now()))
                    }
                }
                return;
            }
            KeyCode::Char('j') | KeyCode::Down => {
                let count = crate::agent_homes::root()
                    .and_then(|root| {
                        if skills_tab {
                            crate::agent_homes::skills(&root)
                        } else {
                            crate::agent_homes::list(&root)
                        }
                    })
                    .map_or(0, |v| v.len());
                app.saved_agent_index = (app.saved_agent_index + 1).min(count.saturating_sub(1));
                return;
            }
            KeyCode::Char('k') | KeyCode::Up => {
                app.saved_agent_index = app.saved_agent_index.saturating_sub(1);
                return;
            }
            KeyCode::Enter => {
                if let Ok(root) = crate::agent_homes::root()
                    && let Ok(names) = if skills_tab {
                        crate::agent_homes::skills(&root)
                    } else {
                        crate::agent_homes::list(&root)
                    }
                    && let Some(name) = names.get(app.saved_agent_index)
                {
                    app.editor_path = Some(if skills_tab {
                        root.join("skills").join(name).join("SKILL.md")
                    } else {
                        root.join(name)
                    });
                    app.should_quit = true;
                }
                return;
            }
            _ => {}
        }
    }

    // Help overlay handling - close on any key if open
    if app.show_help {
        app.show_help = false;
        return;
    }

    if app.pending_row_context.is_some() {
        let action = match key.code {
            crossterm::event::KeyCode::Esc | crossterm::event::KeyCode::Char('q') => {
                app.pending_row_context = None;
                return;
            }
            crossterm::event::KeyCode::Down | crossterm::event::KeyCode::Char('j') => {
                if let Some(menu) = &mut app.pending_row_context {
                    menu.move_next();
                }
                return;
            }
            crossterm::event::KeyCode::Up | crossterm::event::KeyCode::Char('k') => {
                if let Some(menu) = &mut app.pending_row_context {
                    menu.move_previous();
                }
                return;
            }
            crossterm::event::KeyCode::Enter => app
                .pending_row_context
                .as_ref()
                .and_then(|menu| menu.selected_action()),
            crossterm::event::KeyCode::Char(character) => app
                .pending_row_context
                .as_ref()
                .and_then(|menu| menu.action_for_hint(&character.to_string())),
            _ => None,
        };
        if let Some(action) = action {
            app.pending_row_context = None;
            if apply_action(app, action) {
                *last_preview_refresh = std::time::Instant::now();
            }
        }
        return;
    }

    // Kill confirmation popup - y confirms, anything else cancels
    if app.pending_kill_pane_id.is_some() {
        if key.code == crossterm::event::KeyCode::Char('y') {
            app.confirm_kill();
        } else {
            app.pending_kill_pane_id = None;
        }
        return;
    }

    // Remove worktree confirmation modal
    if app.pending_remove.is_some() {
        match key.code {
            crossterm::event::KeyCode::Char('y') => app.confirm_remove(),
            crossterm::event::KeyCode::Char('k') => app.toggle_remove_keep_branch(),
            crossterm::event::KeyCode::Char('f') => app.arm_remove_force(),
            _ => app.pending_remove = None, // n, Esc, or any other key cancels
        }
        return;
    }

    // Base branch picker modal
    if app.pending_base_picker.is_some() {
        match key.code {
            crossterm::event::KeyCode::Char('j') | crossterm::event::KeyCode::Down => {
                app.base_picker_down()
            }
            crossterm::event::KeyCode::Char('k') | crossterm::event::KeyCode::Up => {
                app.base_picker_up()
            }
            crossterm::event::KeyCode::Enter => app.confirm_base_picker(),
            crossterm::event::KeyCode::Backspace => app.base_picker_filter_delete(),
            crossterm::event::KeyCode::Esc => app.pending_base_picker = None,
            crossterm::event::KeyCode::Char(c) => app.base_picker_filter_append(c),
            _ => {}
        }
        return;
    }

    // Project picker modal
    if app.pending_project_picker.is_some() {
        match key.code {
            crossterm::event::KeyCode::Char('j') | crossterm::event::KeyCode::Down => {
                app.project_picker_down()
            }
            crossterm::event::KeyCode::Char('k') | crossterm::event::KeyCode::Up => {
                app.project_picker_up()
            }
            crossterm::event::KeyCode::Enter => app.confirm_project_picker(),
            crossterm::event::KeyCode::Backspace => app.project_picker_filter_delete(),
            crossterm::event::KeyCode::Esc => app.pending_project_picker = None,
            crossterm::event::KeyCode::Char(c) => app.project_picker_filter_append(c),
            _ => {}
        }
        return;
    }

    // Command palette modal
    if app.pending_command_palette.is_some() {
        match key.code {
            crossterm::event::KeyCode::Esc => app.pending_command_palette = None,
            crossterm::event::KeyCode::Enter => {
                if let Some(palette) = app.pending_command_palette.take()
                    && let Some(action) = palette.selected_action()
                {
                    let refreshed = apply_action(app, action);
                    if refreshed {
                        *last_preview_refresh = std::time::Instant::now();
                    }
                }
            }
            crossterm::event::KeyCode::Down | crossterm::event::KeyCode::Char('j')
                if !key
                    .modifiers
                    .contains(crossterm::event::KeyModifiers::CONTROL) =>
            {
                if let Some(ref mut palette) = app.pending_command_palette {
                    palette.move_next();
                }
            }
            crossterm::event::KeyCode::Up | crossterm::event::KeyCode::Char('k')
                if !key
                    .modifiers
                    .contains(crossterm::event::KeyModifiers::CONTROL) =>
            {
                if let Some(ref mut palette) = app.pending_command_palette {
                    palette.move_previous();
                }
            }
            crossterm::event::KeyCode::Char('n')
                if key
                    .modifiers
                    .contains(crossterm::event::KeyModifiers::CONTROL) =>
            {
                if let Some(ref mut palette) = app.pending_command_palette {
                    palette.move_next();
                }
            }
            crossterm::event::KeyCode::Char('p')
                if key
                    .modifiers
                    .contains(crossterm::event::KeyModifiers::CONTROL) =>
            {
                if let Some(ref mut palette) = app.pending_command_palette {
                    palette.move_previous();
                }
            }
            crossterm::event::KeyCode::Backspace => {
                if let Some(ref mut palette) = app.pending_command_palette {
                    palette.delete_char();
                }
            }
            crossterm::event::KeyCode::Char('w')
                if key
                    .modifiers
                    .contains(crossterm::event::KeyModifiers::CONTROL) =>
            {
                if let Some(ref mut palette) = app.pending_command_palette {
                    palette.delete_word();
                }
            }
            crossterm::event::KeyCode::Char('u')
                if key
                    .modifiers
                    .contains(crossterm::event::KeyModifiers::CONTROL) =>
            {
                if let Some(ref mut palette) = app.pending_command_palette {
                    palette.clear_filter();
                }
            }
            crossterm::event::KeyCode::Char(c) => {
                if let Some(ref mut palette) = app.pending_command_palette {
                    palette.push_filter_char(c);
                }
            }
            _ => {}
        }
        return;
    }

    // Add worktree modal
    if let Some(ref state) = app.pending_add_worktree {
        if state.editing_base {
            // Base branch editing mode
            match key.code {
                crossterm::event::KeyCode::Tab => app.add_worktree_base_tab_complete(),
                crossterm::event::KeyCode::Enter => app.add_worktree_toggle_base(),
                crossterm::event::KeyCode::Backspace => app.add_worktree_base_delete(),
                crossterm::event::KeyCode::Esc => app.add_worktree_toggle_base(),
                crossterm::event::KeyCode::Char('w')
                    if key
                        .modifiers
                        .contains(crossterm::event::KeyModifiers::CONTROL) =>
                {
                    app.add_worktree_base_delete_word()
                }
                crossterm::event::KeyCode::Char('u')
                    if key
                        .modifiers
                        .contains(crossterm::event::KeyModifiers::CONTROL) =>
                {
                    app.add_worktree_base_clear()
                }
                crossterm::event::KeyCode::Char('b')
                    if key
                        .modifiers
                        .contains(crossterm::event::KeyModifiers::CONTROL) =>
                {
                    app.add_worktree_toggle_base()
                }
                crossterm::event::KeyCode::Char(c) => app.add_worktree_base_append(c),
                _ => {}
            }
        } else {
            // Main picker mode
            match key.code {
                crossterm::event::KeyCode::Down => app.add_worktree_down(),
                crossterm::event::KeyCode::Up => app.add_worktree_up(),
                crossterm::event::KeyCode::Tab => app.add_worktree_tab_complete(),
                crossterm::event::KeyCode::Enter => app.add_worktree_confirm_selection(),
                crossterm::event::KeyCode::Backspace => app.add_worktree_delete(),
                crossterm::event::KeyCode::Esc => app.pending_add_worktree = None,
                crossterm::event::KeyCode::Char('w')
                    if key
                        .modifiers
                        .contains(crossterm::event::KeyModifiers::CONTROL) =>
                {
                    app.add_worktree_delete_word()
                }
                crossterm::event::KeyCode::Char('u')
                    if key
                        .modifiers
                        .contains(crossterm::event::KeyModifiers::CONTROL) =>
                {
                    app.add_worktree_clear()
                }
                crossterm::event::KeyCode::Char('b')
                    if key
                        .modifiers
                        .contains(crossterm::event::KeyModifiers::CONTROL) =>
                {
                    app.add_worktree_toggle_base()
                }
                crossterm::event::KeyCode::Char('p')
                    if key
                        .modifiers
                        .contains(crossterm::event::KeyModifiers::CONTROL) =>
                {
                    app.add_worktree_toggle_pr_mode()
                }
                crossterm::event::KeyCode::Char(c) => app.add_worktree_append(c),
                _ => {}
            }
        }
        return;
    }

    // Sweep modal
    if app.pending_sweep.is_some() {
        match key.code {
            crossterm::event::KeyCode::Char(' ') => app.sweep_toggle(),
            crossterm::event::KeyCode::Char('j') | crossterm::event::KeyCode::Down => {
                app.sweep_down()
            }
            crossterm::event::KeyCode::Char('k') | crossterm::event::KeyCode::Up => app.sweep_up(),
            crossterm::event::KeyCode::Enter => app.confirm_sweep(),
            _ => app.pending_sweep = None, // Esc or any other key cancels
        }
        return;
    }

    // Get current context and map key to action
    let ctx = get_context(app);

    // Special case: EnterPatchMode only works in WIP diff view (not branch diff)
    if ctx == Context::DiffNormal
        && let ViewMode::Diff(ref diff) = app.view_mode
        && diff.is_branch_diff
        && let Some(actions::Action::EnterPatchMode) =
            action_for_key(ctx, key, app.config.dashboard.input_exit_key())
    {
        return;
    }

    if let Some(action) = action_for_key(ctx, key, app.config.dashboard.input_exit_key()) {
        let refreshed_preview = apply_action(app, action);
        if refreshed_preview {
            *last_preview_refresh = std::time::Instant::now();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{enter_terminal, leave_terminal, next_timeout};
    use std::time::Duration;

    #[test]
    fn failed_memory_review_keeps_saved_revision() {
        let parent = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir_in(parent.path()).unwrap();
        let saved = dir.path().join("proposed.md");
        std::fs::write(&saved, "edited content").unwrap();
        let error = super::finish_memory_review(dir, Err(anyhow::anyhow!("daemon unavailable")))
            .unwrap_err();
        assert!(format!("{error:#}").contains(&saved.display().to_string()));
        assert_eq!(std::fs::read_to_string(saved).unwrap(), "edited content");
    }

    #[test]
    fn copies_only_the_selected_project_id() {
        let projects = vec![crate::projects::Project {
            id: "0123456789abcdef".into(),
            name: "Example".into(),
            root: "/example".into(),
            default_workspace: None,
        }];
        let message = super::copy_project_id(&projects, 0, |id| {
            assert_eq!(id, "0123456789abcdef");
            Ok(())
        })
        .unwrap();
        assert!(message.contains("0123456789abcdef"));
        assert!(super::copy_project_id(&projects, 1, |_| unreachable!()).is_err());
        assert!(super::copy_project_id(&projects, 0, |_| anyhow::bail!("copy failed")).is_err());
    }

    #[test]
    fn disabled_preview_deadline_does_not_shorten_tick_wait() {
        let tick = Duration::from_millis(250);
        for preview_elapsed in [Duration::ZERO, Duration::from_secs(10)] {
            for tick_elapsed_ms in [0, 50, 249, 250, 300] {
                let elapsed = Duration::from_millis(tick_elapsed_ms);
                assert_eq!(
                    next_timeout(tick, elapsed, None, preview_elapsed),
                    tick.saturating_sub(elapsed),
                );
            }
        }
    }

    #[test]
    fn enabled_preview_deadline_preserves_normal_and_input_cadence() {
        let tick = Duration::from_millis(250);
        for (interval_ms, elapsed_ms, expected_ms) in [
            (500, 0, 200),
            (500, 450, 50),
            (100, 80, 20),
            (500, 500, 0),
            (500, 600, 0),
            (100, 100, 0),
            (100, 150, 0),
        ] {
            assert_eq!(
                next_timeout(
                    tick,
                    Duration::from_millis(50),
                    Some(Duration::from_millis(interval_ms)),
                    Duration::from_millis(elapsed_ms),
                ),
                Duration::from_millis(expected_ms),
                "preview interval {interval_ms}ms, elapsed {elapsed_ms}ms",
            );
        }
    }

    #[test]
    fn due_tick_wakes_even_when_preview_is_not_due() {
        for elapsed_ms in [250, 300] {
            assert_eq!(
                next_timeout(
                    Duration::from_millis(250),
                    Duration::from_millis(elapsed_ms),
                    Some(Duration::from_millis(500)),
                    Duration::ZERO,
                ),
                Duration::ZERO,
            );
        }
    }

    #[test]
    fn terminal_control_sequences_enable_and_disable_mouse_capture() {
        let mut enter = Vec::new();
        enter_terminal(&mut enter).unwrap();
        let mut leave = Vec::new();
        leave_terminal(&mut leave).unwrap();

        let enter = String::from_utf8(enter).unwrap();
        let leave = String::from_utf8(leave).unwrap();
        assert!(enter.contains("\u{1b}[?1049h"));
        assert!(enter.contains("\u{1b}[?1000h"));
        assert!(enter.contains("\u{1b}[?2004h"));
        assert!(leave.contains("\u{1b}[?2004l"));
        assert!(leave.contains("\u{1b}[?1000l"));
        assert!(leave.contains("\u{1b}[?1049l"));
    }
}
