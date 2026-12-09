#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::path::PathBuf;

use anyhow::{Result, anyhow};
use clap::Parser;
use eframe::egui;
use wsi_browser::{LaunchOptions, default_profile_dir};
use wsi_gui::Gui;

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

fn main() -> Result<()> {
    let args = Args::parse();
    let runtime = tokio::runtime::Runtime::new()?;
    let mut opts = LaunchOptions::new(args.profile.unwrap_or_else(default_profile_dir));
    opts.executable = args.browser;
    opts.start_url = args.url;
    let mut gui = Gui::new(runtime.handle().clone(), opts, std::env::current_dir()?)?;

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("WS Inspector")
            .with_inner_size([1360.0, 820.0])
            .with_min_inner_size([900.0, 500.0]),
        ..Default::default()
    };
    let open = args.open;
    eframe::run_native(
        "WS Inspector",
        options,
        Box::new(move |cc| {
            if open {
                gui.open_browser(&cc.egui_ctx);
            }
            Ok(Box::new(gui))
        }),
    )
    .map_err(|e| anyhow!("window failed: {e}"))
}
