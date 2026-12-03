//! Terminal UI: application state, key handling and rendering.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use crossterm::event::{
    Event, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent,
    MouseEventKind,
};
use futures::StreamExt;
use ratatui::DefaultTerminal;
use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, BorderType, Borders, List, ListItem, ListState, Paragraph};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

use crate::config::Config;
use crate::audio::WireStats;
use crate::history::History;
use crate::logfile::LogFiles;
use crate::sip::{AppEvent, CallView, Command, RegState, SipMessage};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Focus {
    Accounts,
    Dialpad,
    Recent,
    Sip,
    Events,
}

impl Focus {
    fn next(self) -> Self {
        match self {
            Self::Accounts => Self::Dialpad,
            Self::Dialpad => Self::Recent,
            Self::Recent => Self::Sip,
            Self::Sip => Self::Events,
            Self::Events => Self::Accounts,
        }
    }
    fn prev(self) -> Self {
        match self {
            Self::Accounts => Self::Events,
            Self::Events => Self::Sip,
            Self::Dialpad => Self::Accounts,
            Self::Recent => Self::Dialpad,
            Self::Sip => Self::Recent,
        }
    }
}

struct AccountRow {
    name: String,
    detail: String,
}

struct LogLine {
    time: String,
    error: bool,
    text: String,
}

pub struct App {
    accounts: Vec<AccountRow>,
    account_cursor: usize,
    active: Option<usize>,
    reg: RegState,
    reg_text: String,
    call: CallView,
    number: String,
    dtmf: String,
    muted: bool,
    focus: Focus,
    flash: Option<(char, Instant)>,
    /// In-call link animation state.
    wire: Wire,
    /// Animation clock for spinners and the in-call link.
    started: Instant,
    log: VecDeque<LogLine>,

    // SIP message trace, pre-rendered into lines for cheap scrolling.
    sip_capacity: usize,
    sip_msg_lines: VecDeque<usize>,
    sip_lines: VecDeque<Line<'static>>,
    sip_count: u64,
    /// Lines scrolled up from the bottom; 0 follows new messages.
    sip_offset: usize,
    sip_hscroll: u16,
    sip_page: usize,
    sip_area: Rect,
    /// Wrapped lines scrolled up from the bottom of the events panel; 0 follows.
    log_offset: usize,
    log_page: usize,
    log_total: usize,
    log_area: Rect,
    logs: LogFiles,
    history: History,
    recent_cursor: usize,
    /// Mouse targets recorded during the last draw.
    hits: Vec<(Rect, Click)>,

    quit: bool,
    /// Ctrl-C: exit immediately, skipping hang-up and deregistration.
    abort: bool,
    shutdown_complete: bool,
}

const KEYPAD: [[(char, &str); 3]; 4] = [
    [('1', ""), ('2', "ABC"), ('3', "DEF")],
    [('4', "GHI"), ('5', "JKL"), ('6', "MNO")],
    [('7', "PQRS"), ('8', "TUV"), ('9', "WXYZ")],
    [('*', ""), ('0', "+"), ('#', "")],
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Click {
    Focus(Focus),
    Account(usize),
    Recent(usize),
    Key(char),
    Button(Button),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Button {
    CallAnswer,
    Hangup,
    Mute,
    Clear,
    Redial,
}

impl App {
    pub fn new(config: &Config, initial: usize, history: History) -> Self {
        let (logs, log_errors) = if config.general.log_files {
            LogFiles::open()
        } else {
            (LogFiles::disabled(), Vec::new())
        };
        let mut app = Self::build(config, initial, history, logs);
        for e in log_errors {
            app.push_log(true, e);
        }
        app
    }

    fn build(config: &Config, initial: usize, history: History, logs: LogFiles) -> Self {
        let accounts = config
            .accounts
            .iter()
            .map(|a| AccountRow {
                name: a.name.clone(),
                detail: format!(
                    "{} {}",
                    a.transport().map(|t| t.as_str()).unwrap_or("?"),
                    crate::config::split_scheme(&a.id).1
                ),
            })
            .collect();
        Self {
            accounts,
            account_cursor: initial,
            active: None,
            reg: RegState::Unregistered,
            reg_text: "not registered".into(),
            call: CallView::Idle,
            number: String::new(),
            dtmf: String::new(),
            muted: false,
            focus: Focus::Dialpad,
            flash: None,
            wire: Wire::default(),
            started: Instant::now(),
            log: VecDeque::new(),
            sip_capacity: config.general.sip_trace_capacity.max(1),
            sip_msg_lines: VecDeque::new(),
            sip_lines: VecDeque::new(),
            sip_count: 0,
            sip_offset: 0,
            sip_hscroll: 0,
            sip_page: 10,
            sip_area: Rect::default(),
            log_offset: 0,
            log_page: 5,
            log_total: 0,
            log_area: Rect::default(),
            logs,
            history,
            recent_cursor: 0,
            hits: Vec::new(),
            quit: false,
            abort: false,
            shutdown_complete: false,
        }
    }

    fn registered(&self) -> bool {
        self.reg == RegState::Registered
    }

    fn push_log(&mut self, error: bool, text: String) {
        let time = chrono::Local::now().format("%H:%M:%S").to_string();
        // Multi-line errors (anyhow chains) are flattened to keep one row each.
        let text = text.replace('\n', " ");
        self.logs.event(error, &text);
        self.log.push_back(LogLine { time, error, text });
        while self.log.len() > 5000 {
            self.log.pop_front();
        }
    }

    /// Current frame of the braille spinner shown while waiting on the network.
    fn spinner(&self) -> char {
        SPINNER[self.frame() % SPINNER.len()]
    }

    fn frame(&self) -> usize {
        (self.started.elapsed().as_millis() / FRAME.as_millis()) as usize
    }

    /// Advance animations that follow real media; called every [`FRAME`].
    fn tick(&mut self) {
        self.wire.tick();
    }

    /// `☎️ ████▌···|·····▐█ 🏢`: two level meters meeting in the middle.
    /// Green grows rightward from the phone with our voice level, cyan
    /// leftward from the building with the far end's; both at full volume
    /// make one solid bar. A half whose audio has stopped arriving shows red
    /// dots (one-way audio). Sent DTMF digits fly across in amber.
    fn call_link(&self) -> Line<'static> {
        let n = LINK_DOTS;
        let half = n / 2;
        let w = &self.wire;
        let dots = |flow: &Flow| {
            let color = if w.stats.is_some() && !flow.flowing() { Color::Red } else { Color::DarkGray };
            ('·', Style::new().fg(color))
        };
        let mut cells: Vec<(char, Style)> = Vec::with_capacity(n);
        // Each cell holds two half-cell steps of the meter.
        let tx_steps = if self.muted { 0 } else { w.tx.steps(half) };
        let rx_steps = w.rx.steps(half);
        for i in 0..half {
            let units = tx_steps.saturating_sub(2 * i).min(2);
            cells.push(match units {
                2 => ('█', Style::new().fg(Color::LightGreen)),
                1 => ('▌', Style::new().fg(Color::LightGreen)),
                _ => dots(&w.tx),
            });
        }
        for j in (0..half).rev() {
            let units = rx_steps.saturating_sub(2 * j).min(2);
            cells.push(match units {
                2 => ('█', Style::new().fg(Color::LightCyan)),
                1 => ('▐', Style::new().fg(Color::LightCyan)),
                _ => dots(&w.rx),
            });
        }
        for (digit, sent) in &w.digits {
            let at = (sent.elapsed().as_millis() / DTMF_CELL_MS) as usize;
            if at < n {
                cells[at] = (*digit, Style::new().fg(Color::Rgb(255, 176, 0)).bold());
            }
        }
        let mut spans = vec![Span::raw("☎️ ")];
        spans.extend(cells.into_iter().map(|(c, st)| Span::styled(c.to_string(), st)));
        spans.push(Span::raw(" 🏢"));
        Line::from(spans)
    }

    /// Persist the registered account so the next start reconnects to it.
    fn remember_account(&mut self) {
        let Some(name) = self.active.and_then(|i| self.accounts.get(i)).map(|a| a.name.clone()) else { return };
        if let Err(e) = self.history.set_last_account(&name) {
            self.push_log(true, format!("saving last account: {e:#}"));
        }
    }

    pub fn apply(&mut self, ev: AppEvent) {
        match ev {
            AppEvent::Media(stats) => self.wire = Wire { stats: Some(stats), ..Wire::default() },
            AppEvent::DtmfSent(digit) => {
                self.wire.digits.retain(|(_, t)| t.elapsed().as_millis() < DTMF_CELL_MS * LINK_DOTS as u128);
                self.wire.digits.push((digit, Instant::now()));
            }
            AppEvent::AccountActive(idx) => {
                self.active = Some(idx);
                self.account_cursor = idx;
                let name = self.accounts.get(idx).map(|a| a.name.clone()).unwrap_or_default();
                self.push_log(false, format!("account {name} selected"));
            }
            AppEvent::Registration(state, text) => {
                if state == RegState::Registered && self.reg != RegState::Registered {
                    self.remember_account();
                }
                if state != self.reg || text != self.reg_text {
                    self.push_log(state == RegState::Failed, format!("registration: {text}"));
                }
                self.reg = state;
                self.reg_text = text;
            }
            AppEvent::Call(view) => {
                match (&self.call, &view) {
                    (CallView::Idle, CallView::Incoming { .. }) => self.focus = Focus::Dialpad,
                    (_, CallView::Active { .. }) if !matches!(self.call, CallView::Active { .. }) => {
                        self.dtmf.clear();
                    }
                    (_, CallView::Idle) if !matches!(self.call, CallView::Idle) => {
                        self.number.clear();
                        self.wire = Wire::default();
                    }
                    _ => {}
                }
                self.call = view;
            }
            AppEvent::Muted(m) => self.muted = m,
            AppEvent::Sip(msg) => self.push_sip(msg),
            AppEvent::Log(text) => self.push_log(false, text),
            AppEvent::Error(text) => self.push_log(true, text),
            AppEvent::ShutdownComplete => self.shutdown_complete = true,
        }
    }

    fn push_sip(&mut self, msg: SipMessage) {
        self.logs.sip(&msg);
        self.sip_count += 1;
        let time = chrono::DateTime::from_timestamp_millis(msg.timestamp_millis as i64)
            .map(|t| t.with_timezone(&chrono::Local).format("%H:%M:%S%.3f").to_string())
            .unwrap_or_default();
        let (arrow, color, from, to) = if msg.outbound {
            ("──▶ TX", Color::Cyan, &msg.local, &msg.remote)
        } else {
            ("◀── RX", Color::Yellow, &msg.remote, &msg.local)
        };
        let mut lines: Vec<Line<'static>> = vec![Line::from(vec![
            Span::styled(format!("#{} ", self.sip_count), Style::new().fg(Color::DarkGray)),
            Span::styled(format!("{time} "), Style::new().fg(Color::Gray)),
            Span::styled(format!("{arrow} {} ", msg.transport), Style::new().fg(color).bold()),
            Span::styled(format!("{from} → {to}"), Style::new().fg(Color::Gray)),
        ])];
        let mut in_body = false;
        for (i, raw) in msg.text.lines().enumerate() {
            let style = if i == 0 {
                Style::new().fg(color).bold()
            } else if raw.is_empty() {
                in_body = true;
                Style::new()
            } else if in_body {
                Style::new().fg(Color::Green)
            } else {
                Style::new()
            };
            if !in_body && i > 0 {
                if let Some((name, value)) = raw.split_once(':') {
                    lines.push(Line::from(vec![
                        Span::styled(name.to_string(), Style::new().fg(Color::LightBlue)),
                        Span::raw(format!(":{value}")),
                    ]));
                    continue;
                }
            }
            lines.push(Line::styled(raw.to_string(), style));
        }
        lines.push(Line::raw(""));

        let added = lines.len();
        self.sip_msg_lines.push_back(added);
        self.sip_lines.extend(lines);
        if self.sip_offset > 0 {
            self.sip_offset += added; // keep the view still while reading scrollback
        }
        while self.sip_msg_lines.len() > self.sip_capacity {
            let n = self.sip_msg_lines.pop_front().unwrap_or(0);
            self.sip_lines.drain(..n.min(self.sip_lines.len()));
        }
        self.clamp_sip_offset();
    }

    fn clamp_sip_offset(&mut self) {
        let max = self.sip_lines.len().saturating_sub(self.sip_page);
        self.sip_offset = self.sip_offset.min(max);
    }

    // ----- input ----------------------------------------------------------

    fn mouse(&mut self, ev: MouseEvent, tx: &UnboundedSender<Command>) {
        let pos = Position::new(ev.column, ev.row);
        match ev.kind {
            MouseEventKind::ScrollUp if self.sip_area.contains(pos) => {
                self.sip_offset += 3;
                self.clamp_sip_offset();
            }
            MouseEventKind::ScrollDown if self.sip_area.contains(pos) => {
                self.sip_offset = self.sip_offset.saturating_sub(3);
            }
            MouseEventKind::ScrollUp if self.log_area.contains(pos) => self.log_offset += 3,
            MouseEventKind::ScrollDown if self.log_area.contains(pos) => {
                self.log_offset = self.log_offset.saturating_sub(3);
            }
            MouseEventKind::Down(MouseButton::Left) => {
                // Later entries are drawn on top, so search from the end.
                let Some(click) = self.hits.iter().rev().find(|(r, _)| r.contains(pos)).map(|(_, c)| *c) else {
                    return;
                };
                match click {
                    Click::Focus(focus) => self.focus = focus,
                    Click::Account(i) => {
                        self.focus = Focus::Accounts;
                        self.account_cursor = i;
                    }
                    Click::Recent(i) => self.load_recent(i),
                    Click::Key(c) => {
                        self.focus = Focus::Dialpad;
                        self.key_dialpad(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE), tx);
                    }
                    Click::Button(b) => self.press(b, tx),
                }
            }
            _ => {}
        }
    }

    /// Label, shortcut and enabled state of a control button in the current state.
    fn button(&self, b: Button) -> (&'static str, &'static str, bool) {
        let idle = matches!(self.call, CallView::Idle);
        match b {
            Button::CallAnswer => match self.call {
                CallView::Incoming { .. } => ("Answer", "F3", true),
                _ => ("Call", "F3", idle && self.registered() && !self.number.trim().is_empty()),
            },
            Button::Hangup => match self.call {
                CallView::Incoming { .. } => ("Reject", "F4", true),
                CallView::Outgoing { .. } => ("Cancel", "F4", true),
                CallView::Active { .. } => ("Hang up", "F4", true),
                CallView::Idle => ("Hang up", "F4", false),
            },
            Button::Mute => (
                if self.muted { "Unmute" } else { "Mute" },
                "F9",
                matches!(self.call, CallView::Active { .. }),
            ),
            Button::Clear => ("Clear", "Esc", idle && !self.number.is_empty()),
            Button::Redial => ("Redial", "F5", idle && self.registered() && !self.history.entries.is_empty()),
        }
    }

    fn press(&mut self, b: Button, tx: &UnboundedSender<Command>) {
        if !self.button(b).2 {
            return;
        }
        match b {
            Button::CallAnswer => self.answer_or_dial(tx),
            Button::Hangup => self.hangup(tx),
            Button::Mute => self.toggle_mute(tx),
            Button::Clear => self.number.clear(),
            Button::Redial => {
                let number = self.history.entries[0].number.clone();
                self.number = number.clone();
                self.dial(number, tx);
            }
        }
    }

    fn key(&mut self, key: KeyEvent, tx: &UnboundedSender<Command>) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Char('c') if ctrl => return self.abort("Ctrl-C"),
            KeyCode::Char('q') if ctrl => return self.quit = true,
            KeyCode::F(10) => return self.quit = true,
            KeyCode::Tab => return self.focus = self.focus.next(),
            KeyCode::BackTab => return self.focus = self.focus.prev(),
            KeyCode::F(3) => return self.answer_or_dial(tx),
            KeyCode::F(4) => return self.hangup(tx),
            KeyCode::F(9) => return self.toggle_mute(tx),
            KeyCode::F(5) => return self.press(Button::Redial, tx),
            _ => {}
        }
        match self.focus {
            Focus::Accounts => self.key_accounts(key, tx),
            Focus::Dialpad => self.key_dialpad(key, tx),
            Focus::Recent => self.key_recent(key, tx),
            Focus::Sip => self.key_sip(key),
            Focus::Events => self.key_events(key),
        }
    }

    fn key_accounts(&mut self, key: KeyEvent, tx: &UnboundedSender<Command>) {
        let n = self.accounts.len();
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => self.account_cursor = (self.account_cursor + n - 1) % n,
            KeyCode::Down | KeyCode::Char('j') => self.account_cursor = (self.account_cursor + 1) % n,
            KeyCode::Enter | KeyCode::Char(' ') => {
                if !matches!(self.call, CallView::Idle) {
                    self.push_log(true, "hang up before switching accounts".into());
                    return;
                }
                let _ = tx.send(Command::SelectAccount(self.account_cursor));
                self.focus = Focus::Dialpad;
            }
            KeyCode::Char('q') => self.quit = true,
            _ => {}
        }
    }

    fn answer_or_dial(&mut self, tx: &UnboundedSender<Command>) {
        match self.call {
            CallView::Incoming { .. } => {
                let _ = tx.send(Command::Answer);
            }
            CallView::Idle if self.registered() && !self.number.trim().is_empty() => {
                let number = self.number.trim().to_string();
                self.dial(number, tx);
            }
            CallView::Idle if !self.registered() => {
                self.push_log(true, "not registered: select an account first".into());
            }
            _ => {}
        }
    }

    fn dial(&mut self, number: String, tx: &UnboundedSender<Command>) {
        let account = self.active.and_then(|i| self.accounts.get(i)).map(|a| a.name.clone());
        match self.history.add(&number, account.as_deref()) {
            Ok(true) => self.recent_cursor = 0,
            Ok(false) => {}
            Err(e) => self.push_log(true, format!("recent calls: {e:#}")),
        }
        let _ = tx.send(Command::Dial(number));
    }

    fn key_recent(&mut self, key: KeyEvent, tx: &UnboundedSender<Command>) {
        let n = self.history.entries.len();
        if n == 0 {
            return;
        }
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => self.recent_cursor = self.recent_cursor.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => self.recent_cursor = (self.recent_cursor + 1).min(n - 1),
            KeyCode::Home => self.recent_cursor = 0,
            KeyCode::End => self.recent_cursor = n - 1,
            KeyCode::Enter => {
                if !matches!(self.call, CallView::Idle) {
                    return;
                }
                if !self.registered() {
                    return self.push_log(true, "not registered: select an account first".into());
                }
                let number = self.history.entries[self.recent_cursor].number.clone();
                self.number = number.clone();
                self.dial(number, tx);
                self.focus = Focus::Dialpad;
            }
            KeyCode::Char(' ' | 'e') => self.load_recent(self.recent_cursor),
            KeyCode::Delete | KeyCode::Char('d') => {
                if let Err(e) = self.history.remove(self.recent_cursor) {
                    self.push_log(true, format!("recent calls: {e:#}"));
                }
                self.recent_cursor = self.recent_cursor.min(self.history.entries.len().saturating_sub(1));
            }
            KeyCode::Char('q') => self.quit = true,
            _ => {}
        }
    }

    /// Copy a recent number into the dialpad for editing / calling.
    fn load_recent(&mut self, index: usize) {
        if let Some(entry) = self.history.entries.get(index)
            && matches!(self.call, CallView::Idle)
        {
            self.number = entry.number.clone();
            self.recent_cursor = index;
            self.focus = Focus::Dialpad;
        }
    }

    fn hangup(&mut self, tx: &UnboundedSender<Command>) {
        if !matches!(self.call, CallView::Idle) {
            let _ = tx.send(Command::Hangup);
        }
    }

    fn toggle_mute(&mut self, tx: &UnboundedSender<Command>) {
        if matches!(self.call, CallView::Active { .. }) {
            let _ = tx.send(Command::ToggleMute);
        }
    }

    fn key_dialpad(&mut self, key: KeyEvent, tx: &UnboundedSender<Command>) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match &self.call {
            CallView::Idle => {
                if !self.registered() {
                    if matches!(key.code, KeyCode::Char(_) | KeyCode::Enter) {
                        self.push_log(true, "dialpad disabled until registered".into());
                    }
                    return;
                }
                match key.code {
                    KeyCode::Enter => self.answer_or_dial(tx),
                    KeyCode::Esc => self.number.clear(),
                    KeyCode::Backspace => {
                        self.number.pop();
                    }
                    KeyCode::Char('u') if ctrl => self.number.clear(),
                    KeyCode::Char(c) if !ctrl && is_dial_char(c) => {
                        self.number.push(c);
                        self.flash = Some((c, Instant::now()));
                    }
                    _ => {}
                }
            }
            CallView::Incoming { .. } => match key.code {
                KeyCode::Enter => {
                    let _ = tx.send(Command::Answer);
                }
                KeyCode::Esc | KeyCode::Backspace => {
                    let _ = tx.send(Command::Hangup);
                }
                _ => {}
            },
            CallView::Outgoing { .. } => {
                if matches!(key.code, KeyCode::Esc) {
                    let _ = tx.send(Command::Hangup);
                }
            }
            CallView::Active { .. } => match key.code {
                KeyCode::Esc => {
                    let _ = tx.send(Command::Hangup);
                }
                KeyCode::Char('m') if !ctrl => {
                    let _ = tx.send(Command::ToggleMute);
                }
                KeyCode::Char(c) if !ctrl && is_dtmf_char(c) => {
                    let c = c.to_ascii_uppercase();
                    self.dtmf.push(c);
                    self.flash = Some((c, Instant::now()));
                    let _ = tx.send(Command::Dtmf(c));
                }
                _ => {}
            },
        }
    }

    fn abort(&mut self, why: &str) {
        self.push_log(false, format!("{why}: exiting immediately without deregistering"));
        self.abort = true;
    }

    fn quit_signal(&mut self, name: &str) {
        if !self.quit {
            self.push_log(false, format!("received {name}"));
        }
        self.quit = true;
    }

    fn key_events(&mut self, key: KeyEvent) {
        let page = self.log_page.max(1);
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => self.log_offset += 1,
            KeyCode::Down | KeyCode::Char('j') => self.log_offset = self.log_offset.saturating_sub(1),
            KeyCode::PageUp | KeyCode::Char('b') => self.log_offset += page,
            KeyCode::PageDown | KeyCode::Char(' ') => self.log_offset = self.log_offset.saturating_sub(page),
            KeyCode::Home | KeyCode::Char('g') => self.log_offset = usize::MAX,
            KeyCode::End | KeyCode::Char('G') => self.log_offset = 0,
            KeyCode::Char('c') => {
                self.log.clear();
                self.log_offset = 0;
            }
            KeyCode::Char('q') => self.quit = true,
            _ => {}
        }
    }

    fn key_sip(&mut self, key: KeyEvent) {
        let page = self.sip_page.max(1);
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => self.sip_offset += 1,
            KeyCode::Down | KeyCode::Char('j') => self.sip_offset = self.sip_offset.saturating_sub(1),
            KeyCode::PageUp | KeyCode::Char('b') => self.sip_offset += page,
            KeyCode::PageDown | KeyCode::Char(' ') => self.sip_offset = self.sip_offset.saturating_sub(page),
            KeyCode::Home | KeyCode::Char('g') => self.sip_offset = usize::MAX,
            KeyCode::End | KeyCode::Char('G') => self.sip_offset = 0,
            KeyCode::Left | KeyCode::Char('h') => self.sip_hscroll = self.sip_hscroll.saturating_sub(8),
            KeyCode::Right | KeyCode::Char('l') => self.sip_hscroll = self.sip_hscroll.saturating_add(8),
            KeyCode::Char('n') => self.jump_message(true),
            KeyCode::Char('p') => self.jump_message(false),
            KeyCode::Char('c') => {
                self.sip_lines.clear();
                self.sip_msg_lines.clear();
                self.sip_offset = 0;
            }
            KeyCode::Char('q') => self.quit = true,
            _ => {}
        }
        self.clamp_sip_offset();
    }

    /// Scroll so the next/previous message header is at the top of the view.
    fn jump_message(&mut self, forward: bool) {
        let total = self.sip_lines.len();
        let top = total.saturating_sub(self.sip_offset + self.sip_page);
        let mut start = 0;
        let mut starts = Vec::with_capacity(self.sip_msg_lines.len());
        for n in &self.sip_msg_lines {
            starts.push(start);
            start += n;
        }
        let target = if forward {
            starts.iter().copied().find(|&s| s > top)
        } else {
            starts.iter().rev().copied().find(|&s| s < top)
        };
        if let Some(t) = target {
            self.sip_offset = total.saturating_sub(t + self.sip_page);
        }
    }
}

fn is_dial_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || "*#+@.:_-;=".contains(c)
}

fn is_dtmf_char(c: char) -> bool {
    c.is_ascii_digit() || "*#ABCDabcd".contains(c)
}

// ----- main loop ----------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    /// Calls were hung up and the account deregistered (or it timed out trying).
    Graceful,
    /// Ctrl-C / SIGINT: leave immediately.
    Aborted,
}

pub async fn run(
    terminal: &mut DefaultTerminal,
    mut app: App,
    tx: UnboundedSender<Command>,
    mut rx: UnboundedReceiver<AppEvent>,
) -> anyhow::Result<Exit> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut sigterm = signal(SignalKind::terminate())?;
    let mut sighup = signal(SignalKind::hangup())?;
    let mut sigint = signal(SignalKind::interrupt())?;
    let mut input = EventStream::new();
    let mut input_open = true;
    let mut tick = tokio::time::interval(FRAME);
    let mut shutdown_deadline: Option<Instant> = None;
    let mut terminal_ok = true;
    loop {
        // If the terminal has gone away (e.g. SIGHUP) keep running headless
        // until the controller has deregistered.
        if terminal_ok && terminal.draw(|f| draw(f, &mut app)).is_err() {
            terminal_ok = false;
            app.quit = true;
        }
        tokio::select! {
            ev = input.next(), if input_open => match ev {
                Some(Ok(Event::Key(key))) if key.kind != KeyEventKind::Release => app.key(key, &tx),
                Some(Ok(Event::Mouse(m))) => app.mouse(m, &tx),
                Some(Ok(_)) => {}
                Some(Err(_)) | None => {
                    input_open = false;
                    app.quit = true;
                }
            },
            ev = rx.recv() => {
                match ev {
                    Some(ev) => app.apply(ev),
                    None => app.shutdown_complete = true,
                }
                while let Ok(ev) = rx.try_recv() {
                    app.apply(ev);
                }
            }
            _ = sigterm.recv() => app.quit_signal("SIGTERM"),
            _ = sighup.recv() => app.quit_signal("SIGHUP"),
            _ = sigint.recv() => app.abort("SIGINT"),
            _ = tick.tick() => app.tick(),
        }
        if app.abort {
            return Ok(Exit::Aborted);
        }
        if app.quit && shutdown_deadline.is_none() {
            app.push_log(false, "shutting down: hanging up and deregistering…".into());
            let _ = tx.send(Command::Shutdown);
            shutdown_deadline = Some(Instant::now() + Duration::from_secs(15));
        }
        if app.shutdown_complete {
            app.push_log(false, "shutdown complete".into());
            if terminal_ok {
                let _ = terminal.draw(|f| draw(f, &mut app));
            }
            return Ok(Exit::Graceful);
        }
        if shutdown_deadline.is_some_and(|d| Instant::now() > d) {
            app.push_log(true, "shutdown timed out; exiting without confirmed deregistration".into());
            return Ok(Exit::Graceful);
        }
    }
}

// ----- rendering ----------------------------------------------------------

/// ratatui lays out emoji with VS16 (e.g. `☎️`) as two columns, but its diff
/// treats them as one and redraws the trailing cell, shifting the rest of the
/// row by one column in terminals like kitty (which clobbered the `🏢`).
/// Marking the trailing cell as skipped keeps the diff from touching it.
fn skip_vs16_tails(buf: &mut ratatui::buffer::Buffer, area: Rect) {
    for y in area.top()..area.bottom() {
        for x in area.left()..area.right().saturating_sub(1) {
            if buf[(x, y)].symbol().contains('\u{FE0F}') {
                buf[(x + 1, y)].set_diff_option(ratatui::buffer::CellDiffOption::Skip);
            }
        }
    }
}

/// Redraw/animation interval.
const FRAME: Duration = Duration::from_millis(100);
const SPINNER: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
/// Cells between the phone and the building in the in-call link; each
/// participant's level meter gets half.
const LINK_DOTS: usize = 16;
/// How long a sent DTMF digit takes to cross one cell of the wire.
const DTMF_CELL_MS: u128 = 50;
/// A direction counts as stalled if no frame arrived for this long.
const STALL: Duration = Duration::from_millis(400);

/// One direction of the in-call link.
#[derive(Default)]
struct Flow {
    /// Frame counter at the previous tick.
    seen: u64,
    last_frame: Option<Instant>,
    /// Smoothed voice level, 0.0 (silence) ..= 1.0 (loud).
    level: f32,
}

impl Flow {
    fn update(&mut self, frames: u64, peak_rms: u32) {
        if frames != self.seen {
            self.seen = frames;
            self.last_frame = Some(Instant::now());
        }
        // Instant attack, gentle release so the meter doesn't flicker.
        self.level = if self.flowing() { level_from_rms(peak_rms).max(self.level * 0.7) } else { 0.0 };
    }

    fn flowing(&self) -> bool {
        self.last_frame.is_some_and(|t| t.elapsed() < STALL)
    }

    /// Meter length in half-cell steps for a meter `cells` long.
    fn steps(&self, cells: usize) -> usize {
        (self.level * (cells * 2) as f32).round() as usize
    }
}

/// RMS (i16 scale) to 0..=1 over -50..-10 dBFS.
fn level_from_rms(rms: u32) -> f32 {
    if rms == 0 {
        return 0.0;
    }
    let dbfs = 20.0 * (rms as f32 / 32768.0).log10();
    ((dbfs + 50.0) / 40.0).clamp(0.0, 1.0)
}

/// State behind the in-call `☎️ ··· 🏢` link.
#[derive(Default)]
struct Wire {
    stats: Option<Arc<WireStats>>,
    tx: Flow,
    rx: Flow,
    /// DTMF digits in flight and when they were sent.
    digits: Vec<(char, Instant)>,
}

impl Wire {
    fn tick(&mut self) {
        if let Some(stats) = self.stats.as_ref() {
            self.tx.update(stats.tx_frames.load(Ordering::Relaxed), stats.take_tx_peak());
            self.rx.update(stats.rx_frames.load(Ordering::Relaxed), stats.take_rx_peak());
        }
        self.digits.retain(|(_, t)| t.elapsed().as_millis() < DTMF_CELL_MS * LINK_DOTS as u128);
    }
}

fn panel<'a>(title: &'a str, focused: bool) -> Block<'a> {
    let style = if focused {
        Style::new().fg(Color::LightGreen)
    } else {
        Style::new().fg(Color::DarkGray)
    };
    Block::new()
        .borders(Borders::ALL)
        .border_type(if focused { BorderType::Thick } else { BorderType::Rounded })
        .border_style(style)
        .title(Span::styled(format!(" {title} "), style.add_modifier(Modifier::BOLD)))
}

fn reg_style(reg: RegState) -> Style {
    match reg {
        RegState::Registered => Style::new().fg(Color::Green).bold(),
        RegState::Registering | RegState::Unregistering => Style::new().fg(Color::Yellow),
        RegState::Failed => Style::new().fg(Color::Red).bold(),
        RegState::Unregistered => Style::new().fg(Color::DarkGray),
    }
}

fn draw(f: &mut Frame, app: &mut App) {
    let [header, body, footer] =
        Layout::vertical([Constraint::Length(1), Constraint::Min(10), Constraint::Length(1)]).areas(f.area());
    let [left, right] = Layout::horizontal([Constraint::Length(40), Constraint::Min(30)]).areas(body);
    let acc_height = (app.accounts.len() as u16 + 2).clamp(3, 10);
    let [acc_area, pad_area, ctl_area, recent_area] = Layout::vertical([
        Constraint::Length(acc_height),
        Constraint::Length(22),
        Constraint::Length(8),
        Constraint::Min(3),
    ])
    .areas(left);
    let [sip_area, log_area] =
        Layout::vertical([Constraint::Min(8), Constraint::Percentage(25)]).areas(right);

    app.hits.clear();
    app.hits.push((acc_area, Click::Focus(Focus::Accounts)));
    app.hits.push((pad_area, Click::Focus(Focus::Dialpad)));
    app.hits.push((sip_area, Click::Focus(Focus::Sip)));
    app.hits.push((recent_area, Click::Focus(Focus::Recent)));
    app.hits.push((log_area, Click::Focus(Focus::Events)));
    draw_header(f, app, header);
    draw_accounts(f, app, acc_area);
    draw_dialpad(f, app, pad_area);
    draw_controls(f, app, ctl_area);
    draw_recent(f, app, recent_area);
    draw_log(f, app, log_area);
    draw_sip(f, app, sip_area);
    draw_footer(f, app, footer);
}

fn draw_header(f: &mut Frame, app: &App, area: Rect) {
    let account = app
        .active
        .and_then(|i| app.accounts.get(i))
        .map(|a| a.name.as_str())
        .unwrap_or("no account");
    let call = match &app.call {
        CallView::Idle => Span::styled("idle", Style::new().fg(Color::DarkGray)),
        CallView::Outgoing { target, status } => Span::styled(
            format!("{} calling {target} ({status})", app.spinner()),
            Style::new().fg(Color::Yellow),
        ),
        CallView::Incoming { from } => Span::styled(
            format!("☎ INCOMING CALL from {from}"),
            Style::new().fg(Color::Black).bg(Color::Yellow).bold().add_modifier(Modifier::SLOW_BLINK),
        ),
        CallView::Active { peer, since } => Span::styled(
            format!("in call with {peer} {}", fmt_duration(since.elapsed())),
            Style::new().fg(Color::Green).bold(),
        ),
    };
    let line = Line::from(vec![
        Span::styled(" rphone ", Style::new().fg(Color::Black).bg(Color::LightGreen).bold()),
        Span::raw(" "),
        Span::styled(account.to_string(), Style::new().bold()),
        Span::raw(" • "),
        Span::styled(
            match app.reg {
                RegState::Registering | RegState::Unregistering => format!("{} {}", app.spinner(), app.reg_text),
                _ => app.reg_text.clone(),
            },
            reg_style(app.reg),
        ),
        Span::raw(" • "),
        call,
    ]);
    f.render_widget(Paragraph::new(line), area);
}

fn draw_accounts(f: &mut Frame, app: &mut App, area: Rect) {
    for i in 0..app.accounts.len() {
        let y = area.y + 1 + i as u16;
        if y + 1 < area.bottom() {
            app.hits.push((Rect::new(area.x + 1, y, area.width.saturating_sub(2), 1), Click::Account(i)));
        }
    }
    let focused = app.focus == Focus::Accounts;
    let items: Vec<ListItem> = app
        .accounts
        .iter()
        .enumerate()
        .map(|(i, a)| {
            let (marker, style) = if Some(i) == app.active {
                ("●", reg_style(app.reg))
            } else {
                ("○", Style::new().fg(Color::DarkGray))
            };
            ListItem::new(Line::from(vec![
                Span::styled(format!("{marker} "), style),
                Span::styled(a.name.clone(), Style::new().bold()),
                Span::styled(format!("  {}", a.detail), Style::new().fg(Color::DarkGray)),
            ]))
        })
        .collect();
    let list = List::new(items)
        .block(panel("Accounts", focused))
        .highlight_style(if focused {
            Style::new().bg(Color::DarkGray)
        } else {
            Style::new()
        });
    let mut state = ListState::default().with_selected(Some(app.account_cursor));
    f.render_stateful_widget(list, area, &mut state);
}

fn draw_dialpad(f: &mut Frame, app: &mut App, area: Rect) {
    let focused = app.focus == Focus::Dialpad;
    let block = panel("Dialpad", focused);
    let inner = block.inner(area);
    f.render_widget(block, area);

    let enabled = app.registered();
    let [num_area, status_area, redial_area, keys_area] = Layout::vertical([
        Constraint::Length(3),
        Constraint::Length(2),
        Constraint::Length(3),
        Constraint::Min(12),
    ])
    .areas(inner);

    // Redial button: shows the number it will call.
    let (_, shortcut, redial_enabled) = app.button(Button::Redial);
    let last = app.history.entries.first().map(|e| e.number.clone());
    let (label_style, border) = if redial_enabled {
        (Style::new().fg(Color::Green).bold(), Style::new().fg(Color::Green))
    } else {
        (Style::new().fg(Color::DarkGray), Style::new().fg(Color::DarkGray))
    };
    let redial = Paragraph::new(Line::from(vec![
        Span::styled("Redial ", label_style),
        Span::styled(
            last.unwrap_or_else(|| "(no calls yet)".into()),
            if redial_enabled { Style::new().bold() } else { Style::new().fg(Color::DarkGray) },
        ),
        Span::styled(format!(" [{shortcut}]"), Style::new().fg(Color::DarkGray)),
    ]))
    .alignment(Alignment::Center)
    .block(Block::bordered().border_type(BorderType::Rounded).border_style(border));
    f.render_widget(redial, redial_area);
    app.hits.push((redial_area, Click::Button(Button::Redial)));

    // Number / DTMF display.
    let (label, value) = match &app.call {
        CallView::Active { .. } => ("DTMF", app.dtmf.as_str()),
        CallView::Incoming { from } => ("From", from.as_str()),
        CallView::Outgoing { target, .. } => ("To", target.as_str()),
        CallView::Idle => ("Number", app.number.as_str()),
    };
    let cursor = if focused && matches!(app.call, CallView::Idle) && enabled { "▏" } else { "" };
    let num_style = if enabled { Style::new().bold() } else { Style::new().fg(Color::DarkGray) };
    let display = Paragraph::new(Line::from(vec![
        Span::styled(format!("{label}: "), Style::new().fg(Color::DarkGray)),
        Span::styled(format!("{value}{cursor}"), num_style),
    ]))
    .block(Block::bordered().border_type(BorderType::Rounded).border_style(Style::new().fg(Color::DarkGray)));
    f.render_widget(display, num_area);

    // Context status / hint.
    let status: Text = match &app.call {
        CallView::Idle if matches!(app.reg, RegState::Registering | RegState::Unregistering) => Line::styled(
            format!("{} {}", app.spinner(), app.reg_text),
            Style::new().fg(Color::Yellow),
        )
        .into(),
        CallView::Idle if !enabled => Line::styled("Disabled: not registered", Style::new().fg(Color::Red)).into(),
        CallView::Idle => {
            Line::styled("Enter call · Esc clear · ⌫ delete", Style::new().fg(Color::DarkGray)).into()
        }
        CallView::Outgoing { status, .. } => Line::from(vec![
            Span::styled(format!("{} {status}  ", app.spinner()), Style::new().fg(Color::Yellow)),
            Span::styled("Esc cancel", Style::new().fg(Color::DarkGray)),
        ])
        .into(),
        CallView::Incoming { .. } => Line::from(vec![
            Span::styled("Ringing!  ", Style::new().fg(Color::Yellow).bold()),
            Span::styled("Enter answer · Esc reject", Style::new().fg(Color::DarkGray)),
        ])
        .into(),
        CallView::Active { since, .. } => Text::from(vec![
            app.call_link(),
            Line::from(vec![
                Span::styled(format!("{}  ", fmt_duration(since.elapsed())), Style::new().fg(Color::Green).bold()),
                if app.muted {
                    Span::styled("MUTED  ", Style::new().fg(Color::Red).bold())
                } else {
                    Span::raw("")
                },
                Span::styled("Esc hang up · m mute", Style::new().fg(Color::DarkGray)),
            ]),
        ]),
    };
    f.render_widget(Paragraph::new(status).alignment(Alignment::Center), status_area);
    skip_vs16_tails(f.buffer_mut(), status_area);

    // Keypad grid.
    let keys_enabled = enabled && matches!(app.call, CallView::Idle | CallView::Active { .. });
    let flash = app.flash.filter(|(_, t)| t.elapsed() < Duration::from_millis(200)).map(|(c, _)| c);
    let rows = Layout::vertical([Constraint::Length(3); 4]).split(keys_area);
    for (r, row) in KEYPAD.iter().enumerate() {
        let cols = Layout::horizontal([Constraint::Ratio(1, 3); 3]).split(rows[r]);
        for (c, (digit, letters)) in row.iter().enumerate() {
            let lit = flash == Some(*digit);
            let style = if lit {
                Style::new().fg(Color::Black).bg(Color::LightGreen).bold()
            } else if keys_enabled {
                Style::new().fg(Color::White).bold()
            } else {
                Style::new().fg(Color::DarkGray)
            };
            let key = Paragraph::new(Line::from(vec![
                Span::styled(digit.to_string(), style),
                Span::styled(
                    if letters.is_empty() { String::new() } else { format!(" {letters}") },
                    if lit { style } else { Style::new().fg(Color::DarkGray) },
                ),
            ]))
            .alignment(Alignment::Center)
            .style(if lit { style } else { Style::new() })
            .block(
                Block::bordered()
                    .border_type(BorderType::Rounded)
                    .border_style(if keys_enabled { Style::new().fg(Color::Gray) } else { Style::new().fg(Color::DarkGray) }),
            );
            f.render_widget(key, cols[c]);
            app.hits.push((cols[c], Click::Key(*digit)));
        }
    }
}

fn draw_controls(f: &mut Frame, app: &mut App, area: Rect) {
    let block = panel("Controls", false);
    let inner = block.inner(area);
    f.render_widget(block, area);
    let rows = Layout::vertical([Constraint::Length(3); 2]).split(inner);
    let grid = [[Button::CallAnswer, Button::Hangup], [Button::Mute, Button::Clear]];
    for (r, row) in grid.iter().enumerate() {
        let cols = Layout::horizontal([Constraint::Ratio(1, 2); 2]).split(rows[r]);
        for (c, b) in row.iter().enumerate() {
            let (label, shortcut, enabled) = app.button(*b);
            let accent = match b {
                Button::CallAnswer => Color::Green,
                Button::Hangup => Color::Red,
                Button::Mute if app.muted => Color::Yellow,
                _ => Color::Gray,
            };
            let ringing = matches!(app.call, CallView::Incoming { .. }) && *b == Button::CallAnswer;
            let (label_style, border) = if !enabled {
                (Style::new().fg(Color::DarkGray), Style::new().fg(Color::DarkGray))
            } else if ringing {
                (Style::new().fg(Color::Black).bg(Color::Green).bold(), Style::new().fg(Color::Green))
            } else {
                (Style::new().fg(accent).bold(), Style::new().fg(accent))
            };
            let widget = Paragraph::new(Line::from(vec![
                Span::styled(format!("{label} "), label_style),
                Span::styled(format!("[{shortcut}]"), Style::new().fg(Color::DarkGray)),
            ]))
            .alignment(Alignment::Center)
            .style(if ringing { label_style } else { Style::new() })
            .block(Block::bordered().border_type(BorderType::Rounded).border_style(border));
            f.render_widget(widget, cols[c]);
            app.hits.push((cols[c], Click::Button(*b)));
        }
    }
}

fn draw_recent(f: &mut Frame, app: &mut App, area: Rect) {
    let focused = app.focus == Focus::Recent;
    let block = panel("Recent", focused);
    let inner = block.inner(area);
    if app.history.entries.is_empty() {
        let empty = Paragraph::new(Line::styled("No calls yet", Style::new().fg(Color::DarkGray)));
        return f.render_widget(empty.block(block), area);
    }
    let items: Vec<ListItem> = app
        .history
        .entries
        .iter()
        .map(|e| {
            ListItem::new(Line::from(vec![
                Span::styled(format!("{:>6}  ", e.short_time()), Style::new().fg(Color::DarkGray)),
                Span::styled(e.number.clone(), Style::new().bold()),
            ]))
        })
        .collect();
    let list = List::new(items).block(block).highlight_style(if focused {
        Style::new().bg(Color::DarkGray)
    } else {
        Style::new()
    });
    let mut state = ListState::default().with_selected(Some(app.recent_cursor));
    f.render_stateful_widget(list, area, &mut state);
    // Map visible rows to entries for mouse clicks.
    let first = state.offset();
    for row in 0..inner.height {
        let index = first + row as usize;
        if index >= app.history.entries.len() {
            break;
        }
        app.hits.push((Rect::new(inner.x, inner.y + row, inner.width, 1), Click::Recent(index)));
    }
}

fn draw_log(f: &mut Frame, app: &mut App, area: Rect) {
    let inner = Block::new().borders(Borders::ALL).inner(area);
    let height = inner.height as usize;
    let width = (inner.width as usize).saturating_sub(9).max(10); // after "HH:MM:SS "
    // Wrap every entry by hand so scroll offsets are in screen lines.
    let mut lines: Vec<Line> = Vec::new();
    for l in &app.log {
        let chars: Vec<char> = l.text.chars().collect();
        let style = if l.error { Style::new().fg(Color::Red) } else { Style::new() };
        for (i, chunk) in chars.chunks(width).enumerate() {
            let prefix = if i == 0 { format!("{} ", l.time) } else { " ".repeat(9) };
            lines.push(Line::from(vec![
                Span::styled(prefix, Style::new().fg(Color::DarkGray)),
                Span::styled(chunk.iter().collect::<String>(), style),
            ]));
        }
    }
    let total = lines.len();
    // Keep the view still while scrolled back and new events arrive.
    if app.log_offset > 0 && total > app.log_total {
        app.log_offset += total - app.log_total;
    }
    app.log_total = total;
    app.log_page = height;
    app.log_area = area;
    app.log_offset = app.log_offset.min(total.saturating_sub(height));

    let end = total - app.log_offset;
    let start = end.saturating_sub(height);
    let title = if app.log_offset == 0 {
        "Events".to_string()
    } else {
        format!("Events — scrolled ↑{} lines, End to follow", app.log_offset)
    };
    let block = panel(&title, app.focus == Focus::Events);
    let visible: Vec<Line> = lines.drain(start..end).collect();
    f.render_widget(Paragraph::new(visible).block(block), area);
}

fn draw_sip(f: &mut Frame, app: &mut App, area: Rect) {
    let focused = app.focus == Focus::Sip;
    let title = if app.sip_offset == 0 {
        format!("SIP messages ({})", app.sip_msg_lines.len())
    } else {
        format!("SIP messages ({}) — scrolled ↑{} lines, End to follow", app.sip_msg_lines.len(), app.sip_offset)
    };
    let block = panel(&title, focused);
    let inner = block.inner(area);
    app.sip_area = area;
    app.sip_page = inner.height as usize;
    app.clamp_sip_offset();

    let total = app.sip_lines.len();
    let end = total.saturating_sub(app.sip_offset);
    let start = end.saturating_sub(inner.height as usize);
    let lines: Vec<Line> = app.sip_lines.range(start..end).cloned().collect();
    let para = if lines.is_empty() {
        Paragraph::new(Line::styled("No SIP messages yet", Style::new().fg(Color::DarkGray)))
    } else {
        Paragraph::new(lines).scroll((0, app.sip_hscroll))
    };
    f.render_widget(para.block(block), area);
}

fn draw_footer(f: &mut Frame, app: &App, area: Rect) {
    let key = |k: &str| Span::styled(format!(" {k} "), Style::new().fg(Color::Black).bg(Color::Gray));
    let txt = |t: &str| Span::styled(format!(" {t}  "), Style::new().fg(Color::Gray));
    let mut spans = vec![key("Tab"), txt("focus"), key("F3"), txt("answer/call"), key("F4"), txt("hang up"), key("F5"), txt("redial"), key("F9"), txt("mute")];
    match app.focus {
        Focus::Accounts => spans.extend([key("↑↓"), txt("select"), key("Enter"), txt("register")]),
        Focus::Recent => spans.extend([
            key("↑↓"),
            txt("select"),
            key("Enter"),
            txt("call"),
            key("Space"),
            txt("edit"),
            key("Del"),
            txt("remove"),
        ]),
        Focus::Sip => spans.extend([
            key("↑↓ PgUp PgDn"),
            txt("scroll"),
            key("n/p"),
            txt("next/prev msg"),
            key("←→"),
            txt("pan"),
            key("Home/End"),
            txt("top/follow"),
            key("c"),
            txt("clear"),
        ]),
        Focus::Events => spans.extend([
            key("↑↓ PgUp PgDn"),
            txt("scroll"),
            key("Home/End"),
            txt("top/follow"),
            key("c"),
            txt("clear"),
        ]),
        Focus::Dialpad => {}
    }
    spans.extend([key("Ctrl-Q"), txt("quit")]);
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn fmt_duration(d: Duration) -> String {
    let s = d.as_secs();
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, (s / 60) % 60, s % 60)
    } else {
        format!("{:02}:{:02}", s / 60, s % 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};

    fn app() -> App {
        let history = History::load(std::env::temp_dir().join("rphone-ui-test-none.toml")).unwrap();
        App::new(&Config::default(), 0, history)
    }

    fn link_text(app: &App) -> String {
        app.call_link().spans.iter().map(|s| s.content.as_ref()).collect()
    }

    /// The wire's middle cells (between `☎️ ` and ` 🏢`).
    fn cells(app: &App) -> Vec<char> {
        let text = link_text(app);
        assert!(text.starts_with("☎️ ") && text.ends_with(" 🏢"), "{text}");
        let cells: Vec<char> = text.chars().skip(3).take(LINK_DOTS).collect();
        assert_eq!(text.chars().count(), LINK_DOTS + 5); // ☎️ is U+260E U+FE0F
        cells
    }

    fn tone(amplitude: i16) -> Vec<i16> {
        (0..320).map(|i| if i % 2 == 0 { amplitude } else { -amplitude }).collect()
    }

    /// One 100 ms UI tick with `tx`/`rx` frames of the given amplitude
    /// (None = nothing arrived in that direction).
    fn tick(app: &mut App, stats: &WireStats, tx: Option<i16>, rx: Option<i16>) {
        for _ in 0..5 {
            if let Some(a) = tx {
                stats.record_tx(&tone(a));
            }
            if let Some(a) = rx {
                stats.record_rx(&tone(a));
            }
        }
        app.tick();
    }

    fn in_call() -> (App, Arc<WireStats>) {
        let mut app = app();
        app.call = CallView::Active { peer: "0412".into(), since: Instant::now() };
        let stats = Arc::new(WireStats::default());
        app.apply(AppEvent::Media(stats.clone()));
        (app, stats)
    }

    fn render(c: &[char]) -> String {
        c.iter().collect()
    }

    #[test]
    fn meters_grow_from_each_end_and_meet_in_the_middle() {
        let (mut app, stats) = in_call();
        let half = LINK_DOTS / 2;
        // Silence: all dots.
        tick(&mut app, &stats, Some(0), Some(0));
        assert!(cells(&app).iter().all(|&c| c == '·'), "{}", render(&cells(&app)));

        // Loud on both sides: one solid bar.
        tick(&mut app, &stats, Some(32_000), Some(32_000));
        let c = cells(&app);
        assert!(c.iter().all(|&c| c == '█'), "{}", render(&c));
        let link = app.call_link();
        assert_eq!(link.spans[1].style.fg, Some(Color::LightGreen));
        assert_eq!(link.spans[LINK_DOTS].style.fg, Some(Color::LightCyan));

        // Quiet us, louder them: short green from the left, longer cyan from the right.
        let mut app2 = in_call();
        tick(&mut app2.0, &app2.1, Some(1_000), Some(3_000));
        let c = cells(&app2.0);
        let tx = c[..half].iter().take_while(|&&ch| ch == '█' || ch == '▌').count();
        let rx = c[half..].iter().rev().take_while(|&&ch| ch == '█' || ch == '▐').count();
        assert!(tx > 0 && rx > tx && tx < half && rx < half, "{}", render(&c));
        assert!(c[half - 1] == '·' && c[half] == '·', "gap in the middle: {}", render(&c));

        // Muted: our half empties.
        app.muted = true;
        tick(&mut app, &stats, Some(0), Some(32_000));
        let c = cells(&app);
        assert!(c[..half].iter().all(|&c| c == '·') && c[half..].iter().all(|&c| c == '█'), "{}", render(&c));
    }

    #[test]
    fn stalled_direction_shows_red_dots() {
        let (mut app, stats) = in_call();
        tick(&mut app, &stats, Some(0), Some(0));
        std::thread::sleep(STALL + Duration::from_millis(50));
        tick(&mut app, &stats, Some(0), None);
        let link = app.call_link();
        let half = LINK_DOTS / 2;
        assert_eq!(link.spans[1].style.fg, Some(Color::DarkGray), "ours still flowing");
        assert_eq!(link.spans[half + 1].style.fg, Some(Color::Red), "theirs stalled");
        assert_eq!(link.spans[LINK_DOTS].style.fg, Some(Color::Red));
    }

    #[test]
    fn sent_dtmf_digit_crosses_the_wire() {
        let (mut app, stats) = in_call();
        app.apply(AppEvent::DtmfSent('5'));
        tick(&mut app, &stats, Some(0), Some(0));
        let first = cells(&app).iter().position(|&c| c == '5').expect("digit shown");
        std::thread::sleep(Duration::from_millis(DTMF_CELL_MS as u64 * 3));
        let later = cells(&app).iter().position(|&c| c == '5').expect("digit still shown");
        assert!(later > first, "{first} -> {later}");
        std::thread::sleep(Duration::from_millis(DTMF_CELL_MS as u64 * LINK_DOTS as u64));
        tick(&mut app, &stats, Some(0), Some(0));
        assert!(!cells(&app).contains(&'5'));
    }

    #[test]
    fn renders_in_call_dialpad() {
        let mut app = app();
        app.reg = RegState::Registered;
        app.call = CallView::Active { peer: "0412".into(), since: Instant::now() };
        let mut term = Terminal::new(TestBackend::new(40, 22)).unwrap();
        term.draw(|f| draw_dialpad(f, &mut app, f.area())).unwrap();
        let buf = term.backend().buffer();
        let rows: Vec<String> = (0..9)
            .map(|y| (0..40).map(|x| buf[(x, y)].symbol()).collect::<String>())
            .collect();
        println!("{}", rows.join("\n"));
        assert!(rows.iter().any(|r| r.contains("☎️") && r.contains("🏢")));
    }
}
