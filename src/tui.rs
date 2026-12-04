//! `gmux ui`: a live dashboard of every session.
//!
//! All state changes go through the regular CLI (the binary runs itself with
//! explicit arguments), so the dashboard can never behave differently from
//! the commands it wraps. Rendering and key handling are pure functions over
//! [`App`] and are unit-tested without a terminal.

use crate::session::{self, Env};
use crate::store::{Session, Status};
use anyhow::Result;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Direction, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Cell, Paragraph, Row, Table, TableState, Wrap};
use ratatui::Frame;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Log,
    Diff,
    Info,
}

impl Tab {
    fn next(self) -> Tab {
        match self {
            Tab::Log => Tab::Diff,
            Tab::Diff => Tab::Info,
            Tab::Info => Tab::Log,
        }
    }
    fn title(self) -> &'static str {
        match self {
            Tab::Log => "Log",
            Tab::Diff => "Diff",
            Tab::Info => "Info",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pending {
    Merge(String),
    Discard(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cmd {
    None,
    Quit,
    /// Run `gmux <args>` and show the outcome.
    Run(Vec<String>),
    /// Leave the dashboard and jump to the session's window.
    Attach(String),
}

pub struct Row_ {
    pub s: Session,
    pub commits: usize,
    pub dirty: bool,
}

pub struct App {
    pub rows: Vec<Row_>,
    pub selected: usize,
    pub tab: Tab,
    pub preview: String,
    pub message: String,
    pub pending: Option<Pending>,
    /// Text being typed for `ask`.
    pub input: Option<String>,
}

impl App {
    pub fn new() -> App {
        App {
            rows: Vec::new(),
            selected: 0,
            tab: Tab::Log,
            preview: String::new(),
            message: String::new(),
            pending: None,
            input: None,
        }
    }

    pub fn current(&self) -> Option<&Session> {
        self.rows.get(self.selected).map(|r| &r.s)
    }

    fn clamp(&mut self) {
        if self.rows.is_empty() {
            self.selected = 0;
        } else if self.selected >= self.rows.len() {
            self.selected = self.rows.len() - 1;
        }
    }

    /// Pure key handling; side effects are returned as a [`Cmd`].
    pub fn on_key(&mut self, code: KeyCode, ctrl: bool) -> Cmd {
        if let Some(buf) = self.input.as_mut() {
            match code {
                KeyCode::Esc => self.input = None,
                KeyCode::Enter => {
                    let text = self.input.take().unwrap_or_default();
                    if let (false, Some(s)) = (text.trim().is_empty(), self.current()) {
                        return Cmd::Run(vec!["ask".into(), s.id.clone(), "--".into(), text]);
                    }
                }
                KeyCode::Backspace => {
                    buf.pop();
                }
                KeyCode::Char(c) if !ctrl => buf.push(c),
                _ => {}
            }
            return Cmd::None;
        }
        if let Some(p) = self.pending.take() {
            return match (code, p) {
                (KeyCode::Char('y'), Pending::Merge(id)) => {
                    Cmd::Run(vec!["finish".into(), id, "--merge".into(), "--yes".into()])
                }
                (KeyCode::Char('y'), Pending::Discard(id)) => Cmd::Run(vec![
                    "finish".into(),
                    id,
                    "--discard".into(),
                    "--yes".into(),
                ]),
                _ => {
                    self.message = "cancelled".into();
                    Cmd::None
                }
            };
        }
        match code {
            KeyCode::Char('q') | KeyCode::Esc => Cmd::Quit,
            KeyCode::Char('c') if ctrl => Cmd::Quit,
            KeyCode::Down | KeyCode::Char('j') => {
                if self.selected + 1 < self.rows.len() {
                    self.selected += 1;
                }
                Cmd::None
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.selected = self.selected.saturating_sub(1);
                Cmd::None
            }
            KeyCode::Tab | KeyCode::Char('l') => {
                self.tab = self.tab.next();
                Cmd::None
            }
            KeyCode::Enter => self
                .current()
                .map(|s| Cmd::Attach(s.id.clone()))
                .unwrap_or(Cmd::None),
            KeyCode::Char('m') => {
                if let Some((id, base)) = self
                    .current()
                    .map(|s| (s.id.clone(), s.base_branch.clone()))
                {
                    self.message = format!("merge {id} into {base}? (y/n)");
                    self.pending = Some(Pending::Merge(id));
                }
                Cmd::None
            }
            KeyCode::Char('x') => {
                if let Some(id) = self.current().map(|s| s.id.clone()) {
                    self.message = format!("DISCARD {id} and its work? (y/n)");
                    self.pending = Some(Pending::Discard(id));
                }
                Cmd::None
            }
            KeyCode::Char('r') => self
                .current()
                .map(|s| Cmd::Run(vec!["resume".into(), s.id.clone()]))
                .unwrap_or(Cmd::None),
            KeyCode::Char('a') => {
                if self.current().is_some() {
                    self.input = Some(String::new());
                }
                Cmd::None
            }
            _ => Cmd::None,
        }
    }
}

impl Default for App {
    fn default() -> Self {
        App::new()
    }
}

fn status_style(s: &Session) -> Style {
    let c = match s.status {
        Status::Running if s.waiting => Color::Yellow,
        Status::Running => Color::Green,
        Status::Done => Color::Blue,
        Status::Failed => Color::Red,
        Status::Lost => Color::Yellow,
        Status::Queued => Color::DarkGray,
    };
    Style::default().fg(c)
}

fn status_text(s: &Session) -> String {
    match (s.status, s.waiting) {
        (Status::Running, true) => "waiting".into(),
        (Status::Failed, _) => match &s.reason {
            Some(r) => r.clone(),
            None => "failed".into(),
        },
        (st, _) => st.label().into(),
    }
}

pub fn draw(f: &mut Frame, app: &App) {
    let outer = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(3),
            Constraint::Length(1),
        ])
        .split(f.area());
    let counts = |st: Status| app.rows.iter().filter(|r| r.s.status == st).count();
    f.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(
                " gmux ",
                Style::default().add_modifier(Modifier::BOLD | Modifier::REVERSED),
            ),
            Span::raw(format!(
                "  {} running · {} done · {} failed · {} queued",
                counts(Status::Running),
                counts(Status::Done),
                counts(Status::Failed) + counts(Status::Lost),
                counts(Status::Queued)
            )),
        ])),
        outer[0],
    );

    let main = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(42), Constraint::Percentage(58)])
        .split(outer[1]);

    let rows: Vec<Row> = app
        .rows
        .iter()
        .map(|r| {
            let work = match (r.commits, r.dirty) {
                (0, false) => "-".to_string(),
                (c, d) => format!("{c}{}", if d { "+" } else { "" }),
            };
            Row::new(vec![
                Cell::from(r.s.id.clone()),
                Cell::from(status_text(&r.s)).style(status_style(&r.s)),
                Cell::from(crate::commands::sessions::agent_label(&r.s.agent)),
                Cell::from(work),
            ])
        })
        .collect();
    let table = Table::new(
        rows,
        [
            Constraint::Percentage(46),
            Constraint::Length(9),
            Constraint::Length(8),
            Constraint::Length(5),
        ],
    )
    .header(
        Row::new(["ID", "STATUS", "AGENT", "WORK"])
            .style(Style::default().add_modifier(Modifier::DIM)),
    )
    .block(Block::default().borders(Borders::ALL).title(" sessions "))
    .row_highlight_style(Style::default().add_modifier(Modifier::REVERSED));
    let mut state = TableState::default();
    if !app.rows.is_empty() {
        state.select(Some(app.selected));
    }
    f.render_stateful_widget(table, main[0], &mut state);

    let titles: Vec<String> = [Tab::Log, Tab::Diff, Tab::Info]
        .iter()
        .map(|t| {
            if *t == app.tab {
                format!("[{}]", t.title())
            } else {
                t.title().to_string()
            }
        })
        .collect();
    let preview = Paragraph::new(app.preview.clone())
        .wrap(Wrap { trim: false })
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(format!(" {} ", titles.join(" "))),
        );
    f.render_widget(preview, main[1]);

    let bottom = if let Some(text) = &app.input {
        format!(" ask › {text}█")
    } else if !app.message.is_empty() {
        format!(" {}", app.message)
    } else {
        " j/k move · enter attach · tab view · m merge · x discard · r resume · a ask · q quit"
            .into()
    };
    f.render_widget(
        Paragraph::new(bottom).style(Style::default().add_modifier(Modifier::DIM)),
        outer[2],
    );
}

fn info_text(s: &Session, commits: usize, dirty: bool) -> String {
    let mut t = format!(
        "id        {}\nstatus    {}\nagent     {}\nbranch    {} (from {})\nworktree  {}\nwork      {} commit(s){}\nstarted   {} ago\n",
        s.id,
        status_text(s),
        s.agent,
        s.branch,
        s.base_branch,
        s.worktree.display(),
        commits,
        if dirty { ", uncommitted changes" } else { "" },
        crate::ui::ago(s.created_at)
    );
    if let Some(c) = s.cost_usd {
        t.push_str(&format!("cost      ${c:.2}\n"));
    }
    if let Some(v) = s.verified {
        t.push_str(&format!(
            "verify    {}\n",
            if v { "passed" } else { "FAILED" }
        ));
    }
    t.push_str(&format!("\nprompt\n{}\n", s.prompt));
    t
}

fn refresh(env: &Env, app: &mut App) -> Result<()> {
    let _ = session::refresh_liveness(env);
    app.rows = env
        .store
        .sessions()?
        .into_iter()
        .map(|s| {
            let sum = session::summarize(&s);
            Row_ {
                s,
                commits: sum.commits,
                dirty: sum.dirty,
            }
        })
        .collect();
    app.clamp();
    app.preview = match app.rows.get(app.selected) {
        None => "No sessions. Start one with: gmux <name> \"<prompt>\" -A <agent>".into(),
        Some(r) => match app.tab {
            Tab::Log => {
                if env.tmux.pane_exists(&r.s.pane_id) {
                    let t = env.tmux.capture_pane(&r.s.pane_id, 200).unwrap_or_default();
                    let lines: Vec<&str> = t.trim_end().lines().collect();
                    lines[lines.len().saturating_sub(60)..].join("\n")
                } else {
                    let p = env.store.log_dir().join(format!("{}.log", r.s.id));
                    std::fs::read_to_string(p)
                        .map(|t| {
                            let clean = crate::commands::sessions::strip_ansi(&t);
                            let l: Vec<&str> = clean.lines().collect();
                            l[l.len().saturating_sub(60)..].join("\n")
                        })
                        .unwrap_or_else(|_| "(no output recorded)".into())
                }
            }
            Tab::Diff => crate::git::try_out(&r.s.worktree, &["diff", "--stat", &r.s.base_commit])
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| "(no changes)".into()),
            Tab::Info => info_text(&r.s, r.commits, r.dirty),
        },
    };
    Ok(())
}

fn run_gmux(args: &[String]) -> String {
    let Ok(exe) = std::env::current_exe() else {
        return "cannot locate gmux".into();
    };
    match std::process::Command::new(exe)
        .args(args)
        .env("NO_COLOR", "1")
        .stdin(std::process::Stdio::null())
        .output()
    {
        Ok(o) => {
            let mut text = String::from_utf8_lossy(&o.stdout).into_owned();
            text.push_str(&String::from_utf8_lossy(&o.stderr));
            let last = text
                .trim()
                .lines()
                .last()
                .unwrap_or("done")
                .trim()
                .to_string();
            if o.status.success() {
                last
            } else {
                format!("failed: {last}")
            }
        }
        Err(e) => format!("cannot run gmux: {e}"),
    }
}

pub fn run() -> Result<()> {
    if !crate::ui::is_interactive() {
        anyhow::bail!("`gmux ui` needs a terminal");
    }
    let env = Env::load()?;
    let mut app = App::new();
    let mut terminal = ratatui::init();
    let result = (|| -> Result<()> {
        let mut last = Instant::now() - Duration::from_secs(10);
        loop {
            if last.elapsed() >= Duration::from_secs(2) {
                refresh(&env, &mut app)?;
                last = Instant::now();
            }
            terminal.draw(|f| draw(f, &app))?;
            if !event::poll(Duration::from_millis(250))? {
                continue;
            }
            let Event::Key(k) = event::read()? else {
                continue;
            };
            if k.kind != KeyEventKind::Press {
                continue;
            }
            let was_pending = app.pending.is_some();
            let cmd = app.on_key(k.code, k.modifiers.contains(KeyModifiers::CONTROL));
            if was_pending && app.pending.is_none() && cmd == Cmd::None {
                // cancelled; message already set
            }
            match cmd {
                Cmd::None => {}
                Cmd::Quit => return Ok(()),
                Cmd::Run(args) => {
                    app.message = run_gmux(&args);
                    refresh(&env, &mut app)?;
                    last = Instant::now();
                }
                Cmd::Attach(id) => {
                    ratatui::restore();
                    let _ = std::process::Command::new(std::env::current_exe()?)
                        .args(["jump", &id])
                        .status();
                    terminal = ratatui::init();
                    refresh(&env, &mut app)?;
                }
            }
            if app.pending.is_none()
                && app.input.is_none()
                && matches!(
                    k.code,
                    KeyCode::Tab | KeyCode::Char('j' | 'k' | 'l') | KeyCode::Up | KeyCode::Down
                )
            {
                refresh(&env, &mut app)?;
                last = Instant::now();
            }
        }
    })();
    ratatui::restore();
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::sample;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn app_with(ids: &[&str]) -> App {
        let mut a = App::new();
        for id in ids {
            a.rows.push(Row_ {
                s: sample(id, id),
                commits: 2,
                dirty: false,
            });
        }
        a
    }

    fn render(app: &App) -> String {
        let mut t = Terminal::new(TestBackend::new(100, 20)).unwrap();
        t.draw(|f| draw(f, app)).unwrap();
        let buf = t.backend().buffer().clone();
        (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol().to_string())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn renders_sessions_tabs_and_help() {
        let mut app = app_with(&["alpha-1", "beta-2"]);
        app.preview = "hello from the agent".into();
        let s = render(&app);
        assert!(s.contains("alpha-1") && s.contains("beta-2"), "{s}");
        assert!(
            s.contains("[Log]") && s.contains("hello from the agent"),
            "{s}"
        );
        assert!(s.contains("2 running"), "{s}");
        assert!(s.contains("q quit"));
    }

    #[test]
    fn navigation_and_commands() {
        let mut app = app_with(&["a-1", "b-2"]);
        assert_eq!(app.on_key(KeyCode::Char('j'), false), Cmd::None);
        assert_eq!(app.selected, 1);
        app.on_key(KeyCode::Char('j'), false);
        assert_eq!(app.selected, 1, "does not run past the end");
        assert_eq!(app.on_key(KeyCode::Enter, false), Cmd::Attach("b-2".into()));
        assert_eq!(
            app.on_key(KeyCode::Char('r'), false),
            Cmd::Run(vec!["resume".into(), "b-2".into()])
        );
        app.on_key(KeyCode::Tab, false);
        assert_eq!(app.tab, Tab::Diff);
        assert_eq!(app.on_key(KeyCode::Char('q'), false), Cmd::Quit);
    }

    #[test]
    fn destructive_actions_need_confirmation() {
        let mut app = app_with(&["a-1"]);
        assert_eq!(app.on_key(KeyCode::Char('x'), false), Cmd::None);
        assert!(app.message.contains("DISCARD"));
        assert_eq!(app.on_key(KeyCode::Char('n'), false), Cmd::None);
        assert!(app.pending.is_none(), "any other key cancels");
        app.on_key(KeyCode::Char('x'), false);
        assert_eq!(
            app.on_key(KeyCode::Char('y'), false),
            Cmd::Run(vec![
                "finish".into(),
                "a-1".into(),
                "--discard".into(),
                "--yes".into()
            ])
        );
        app.on_key(KeyCode::Char('m'), false);
        assert_eq!(
            app.on_key(KeyCode::Char('y'), false),
            Cmd::Run(vec![
                "finish".into(),
                "a-1".into(),
                "--merge".into(),
                "--yes".into()
            ])
        );
    }

    #[test]
    fn ask_collects_text_without_triggering_shortcuts() {
        let mut app = app_with(&["a-1"]);
        app.on_key(KeyCode::Char('a'), false);
        for c in "quit now".chars() {
            assert_eq!(
                app.on_key(KeyCode::Char(c), false),
                Cmd::None,
                "'q' while typing must not quit"
            );
        }
        app.on_key(KeyCode::Backspace, false);
        let cmd = app.on_key(KeyCode::Enter, false);
        assert_eq!(
            cmd,
            Cmd::Run(vec![
                "ask".into(),
                "a-1".into(),
                "--".into(),
                "quit no".into()
            ])
        );
        assert!(app.input.is_none());
        app.on_key(KeyCode::Char('a'), false);
        app.on_key(KeyCode::Esc, false);
        assert!(app.input.is_none());
    }

    #[test]
    fn empty_state_is_safe() {
        let mut app = App::new();
        assert_eq!(app.on_key(KeyCode::Enter, false), Cmd::None);
        assert_eq!(app.on_key(KeyCode::Char('x'), false), Cmd::None);
        assert!(render(&app).contains("sessions"));
    }
}
