#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::path::PathBuf;

use anyhow::{Result, anyhow};
use clap::Parser;
use eframe::egui;
use wsi_browser::{LaunchOptions, default_profile_dir};
use wsi_gui::Gui;
use wsi_proto::session::default_config_path as default_proto_config;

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
    /// .proto file or folder to load for decoding binary frames, as `PATH` (the selected
    /// profile) or `NAME=PATH` (the profile called NAME, created if missing); repeatable.
    /// Loaded schemas are remembered for the next start.
    #[arg(long)]
    proto: Vec<String>,
}

/// `NAME=PATH` names a profile. A leading part with a path separator or a drive colon is
/// part of the path, so `C:\protos=b` is a plain path.
fn split_proto_arg(arg: &str) -> (Option<&str>, PathBuf) {
    match arg.split_once('=') {
        Some((name, path))
            if !name.trim().is_empty()
                && !path.is_empty()
                && !name.contains(['\\', '/', ':']) =>
        {
            (Some(name), PathBuf::from(path))
        }
        _ => (None, PathBuf::from(arg)),
    }
}

fn main() -> Result<()> {
    let args = Args::parse();
    let runtime = tokio::runtime::Runtime::new()?;
    let mut opts = LaunchOptions::new(args.profile.unwrap_or_else(default_profile_dir));
    opts.executable = args.browser;
    opts.start_url = args.url;
    let mut gui = Gui::new(runtime.handle().clone(), opts, std::env::current_dir()?)?;
    gui.load_proto_config(default_proto_config());
    for arg in &args.proto {
        match split_proto_arg(arg) {
            (Some(name), path) => gui.load_proto_path_into(name, &path),
            (None, path) => gui.load_proto_path(&path),
        }
    }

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proto_args_name_a_profile_only_when_the_prefix_is_a_plain_name() {
        let named = split_proto_arg("lobby=schemas/lobby");
        assert_eq!(named, (Some("lobby"), PathBuf::from("schemas/lobby")));
        assert_eq!(split_proto_arg("a.proto"), (None, PathBuf::from("a.proto")));
        assert_eq!(
            split_proto_arg(r"C:\protos\a=b"),
            (None, PathBuf::from(r"C:\protos\a=b"))
        );
        assert_eq!(split_proto_arg("=x"), (None, PathBuf::from("=x")));
        assert_eq!(split_proto_arg("n="), (None, PathBuf::from("n=")));
    }
}
