//! rphone — a console SIP softphone built on rvoip, PulseAudio and ratatui.

mod audio;
mod config;
mod history;
mod logfile;
mod recorder;
mod sip;
mod ui;

use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::Parser;
use tokio::sync::mpsc;

use crate::config::Config;

#[derive(Parser, Debug)]
#[command(name = "rphone", version, about = "Console SIP softphone")]
struct Cli {
    /// Config file (default: $XDG_CONFIG_HOME/rphone/config.toml).
    #[arg(short, long)]
    config: Option<PathBuf>,
    /// Account to register at startup (name); defaults to the first.
    #[arg(short, long)]
    account: Option<String>,
    /// List PulseAudio devices for capture-dev / playback-dev and exit.
    #[arg(long)]
    list_devices: bool,
    /// Write rvoip debug logs to this file (filter via RUST_LOG).
    #[arg(long)]
    log_file: Option<PathBuf>,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    if cli.list_devices {
        return audio::print_devices();
    }

    let path = match cli.config {
        Some(p) => p,
        None => Config::default_path()?,
    };
    let config = Config::load(&path)?;
    let history = history::History::load(history::History::default_path()?)?;
    let initial = match cli.account.as_deref() {
        Some(name) => config
            .accounts
            .iter()
            .position(|a| a.name == name)
            .with_context(|| format!("no account named '{name}' in {}", path.display()))?,
        // Reconnect to the account that last registered; fall back to the first.
        None => history
            .last_account
            .as_deref()
            .and_then(|name| config.accounts.iter().position(|a| a.name == name))
            .unwrap_or(0),
    };

    // Logs must never go to the terminal the TUI is drawing on.
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("rvoip_sip=info,warn"));
    if let Some(log) = cli.log_file.as_ref() {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log)
            .with_context(|| format!("opening {}", log.display()))?;
        tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_ansi(false)
            .with_writer(std::sync::Mutex::new(file))
            .init();
    } else {
        tracing_subscriber::fmt().with_writer(std::io::sink).init();
    }

    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    let app = ui::App::new(&config, initial, history);
    let _ = ev_tx.send(sip::AppEvent::Log(format!("config: {}", path.display())));
    let controller = tokio::spawn(sip::run(config, cmd_rx, ev_tx));
    let _ = cmd_tx.send(sip::Command::SelectAccount(initial));

    let mut terminal = ratatui::init();
    let _ = crossterm::execute!(std::io::stdout(), crossterm::event::EnableMouseCapture);
    let result = ui::run(&mut terminal, app, cmd_tx, ev_rx).await;
    let _ = crossterm::execute!(std::io::stdout(), crossterm::event::DisableMouseCapture);
    ratatui::restore();
    controller.abort();
    match result? {
        ui::Exit::Graceful => Ok(()),
        // Skip runtime shutdown so nothing else (e.g. rvoip cleanup) goes on the wire.
        ui::Exit::Aborted => std::process::exit(130),
    }
}
