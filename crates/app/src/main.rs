use std::path::PathBuf;
use std::time::Duration;

use anyhow::Result;
use clap::Parser;
use ratatui::DefaultTerminal;
use ratatui::crossterm::event;
use tokio::sync::mpsc;
use ws_inspector::{App, Channels, ui};
use wsi_browser::{LaunchOptions, default_profile_dir};
use wsi_netsim::{NetControl, Proxy};

/// Capture WebSocket traffic and simulate a bad network in a dedicated Chrome or Edge window.
#[derive(Parser)]
struct Args {
    /// Path to chrome.exe or msedge.exe (found automatically if omitted)
    #[arg(long)]
    browser: Option<PathBuf>,
    /// Profile directory for the dedicated browser
    #[arg(long)]
    profile: Option<PathBuf>,
    /// URL for the first tab
    #[arg(long, default_value = "about:blank")]
    url: String,
    /// Open the browser at startup
    #[arg(long)]
    open: bool,
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    let net = NetControl::new();
    let mut proxy = Proxy::start(net.clone()).await?;

    let mut opts = LaunchOptions::new(args.profile.unwrap_or_else(default_profile_dir));
    opts.executable = args.browser;
    opts.proxy = Some(proxy.addr());
    opts.start_url = args.url;
    let (mut app, channels) = App::new(net, proxy.addr(), opts, std::env::current_dir()?);
    if args.open {
        app.on_key(event::KeyEvent::from(event::KeyCode::Char('o')));
    }

    let mut terminal = ratatui::init();
    let result = run(&mut terminal, &mut app, channels).await;
    ratatui::restore();

    println!("Closing the browser and the proxy…");
    app.shutdown().await;
    proxy.shutdown().await;
    result
}

async fn run(terminal: &mut DefaultTerminal, app: &mut App, mut channels: Channels) -> Result<()> {
    let (input_tx, mut input) = mpsc::channel(64);
    // crossterm's blocking reader; the thread ends with the process.
    std::thread::spawn(move || {
        loop {
            let read = event::read();
            let failed = read.is_err();
            if input_tx.blocking_send(read).is_err() || failed {
                break;
            }
        }
    });

    let mut tick = tokio::time::interval(Duration::from_millis(250));
    while !app.quit {
        terminal.draw(|f| ui::draw(f, app))?;
        tokio::select! {
            Some(read) = input.recv() => app.on_terminal_event(read?),
            Some(event) = channels.events.recv() => {
                app.on_event(event);
                while let Ok(event) = channels.events.try_recv() {
                    app.on_event(event);
                }
            }
            Some(launched) = channels.launched.recv() => app.on_launched(launched),
            _ = tick.tick() => app.on_tick(),
        }
    }
    Ok(())
}
