mod capture;
mod cdp;
mod inject;
mod launch;

use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use serde_json::json;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use wsi_core::{Event, Rule};

pub use cdp::{Cdp, CdpEvent};
pub use launch::{LaunchOptions, default_profile_dir, find_browser};

/// A Chromium process started by the tool, with WebSocket capture and rule injection running.
pub struct Browser {
    process: launch::Process,
    cdp: Arc<Cdp>,
    rules: watch::Sender<Vec<Rule>>,
    capture: JoinHandle<()>,
}

impl Browser {
    pub async fn launch(
        opts: &LaunchOptions,
        events: mpsc::UnboundedSender<Event>,
        rules: Vec<Rule>,
    ) -> Result<Browser> {
        let mut process = launch::spawn(opts).await?;
        match attach(&process.ws_url, events, rules).await {
            Ok((cdp, rules, capture)) => Ok(Browser {
                process,
                cdp,
                rules,
                capture,
            }),
            Err(e) => {
                process.kill().await;
                Err(e)
            }
        }
    }

    pub fn pid(&self) -> u32 {
        self.process.pid
    }

    pub fn debugger_url(&self) -> &str {
        &self.process.ws_url
    }

    pub fn cdp(&self) -> &Arc<Cdp> {
        &self.cdp
    }

    /// Applies to open pages immediately and to every document loaded later.
    pub fn set_rules(&self, rules: Vec<Rule>) {
        self.rules.send_replace(rules);
    }

    /// True once the user has closed the browser.
    pub fn has_exited(&mut self) -> bool {
        self.process.has_exited()
    }

    /// Asks the browser to close, then kills its PID if it is still running.
    pub async fn shutdown(mut self) {
        self.capture.abort();
        let close = self.cdp.call("Browser.close", json!({}), None);
        if let Ok(Err(e)) = tokio::time::timeout(Duration::from_secs(2), close).await {
            tracing::debug!(%e, "Browser.close failed; killing the process");
        }
        self.process.wait_or_kill(Duration::from_secs(5)).await;
    }
}

async fn attach(
    ws_url: &str,
    events: mpsc::UnboundedSender<Event>,
    rules: Vec<Rule>,
) -> Result<(Arc<Cdp>, watch::Sender<Vec<Rule>>, JoinHandle<()>)> {
    let (cdp, cdp_events) = Cdp::connect(ws_url).await?;
    cdp.call(
        "Target.setDiscoverTargets",
        json!({ "discover": true }),
        None,
    )
    .await?;
    // Paused targets let the rule script install before any page script runs;
    // the capture loop resumes each one after setting it up.
    cdp.call("Target.setAutoAttach", capture::auto_attach_params(), None)
        .await?;
    let (rules_tx, rules_rx) = watch::channel(rules);
    let capture = tokio::spawn(capture::run(cdp.clone(), cdp_events, events, rules_rx));
    Ok((cdp, rules_tx, capture))
}
