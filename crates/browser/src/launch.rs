use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::process::{Child, Command};
use tokio::time::Instant;

const PORT_FILE: &str = "DevToolsActivePort";
const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone)]
pub struct LaunchOptions {
    /// `chrome.exe` or `msedge.exe`; found automatically when `None`.
    pub executable: Option<PathBuf>,
    /// Must not be the default profile: Chrome 136+ ignores remote debugging there.
    pub user_data_dir: PathBuf,
    pub proxy: Option<SocketAddr>,
    pub headless: bool,
    pub start_url: String,
    pub extra_args: Vec<String>,
}

impl LaunchOptions {
    pub fn new(user_data_dir: PathBuf) -> Self {
        LaunchOptions {
            executable: None,
            user_data_dir,
            proxy: None,
            headless: false,
            start_url: "about:blank".into(),
            extra_args: Vec::new(),
        }
    }
}

pub fn default_profile_dir() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("ws-inspector")
        .join("profile")
}

/// Looks in the standard install locations, Chrome before Edge.
pub fn find_browser() -> Option<PathBuf> {
    let bases: Vec<PathBuf> = ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"]
        .iter()
        .filter_map(std::env::var_os)
        .map(PathBuf::from)
        .collect();
    let relative = [
        r"Google\Chrome\Application\chrome.exe",
        r"Microsoft\Edge\Application\msedge.exe",
    ];
    relative
        .iter()
        .flat_map(|rel| bases.iter().map(move |base| base.join(rel)))
        .find(|p| p.is_file())
}

pub(crate) struct Process {
    child: Child,
    pub pid: u32,
    pub ws_url: String,
}

impl Process {
    pub fn has_exited(&mut self) -> bool {
        !matches!(self.child.try_wait(), Ok(None))
    }

    pub async fn kill(&mut self) {
        if let Err(e) = self.child.kill().await {
            tracing::warn!(%e, pid = self.pid, "failed to kill browser");
        }
    }

    pub async fn wait_or_kill(&mut self, grace: Duration) {
        if tokio::time::timeout(grace, self.child.wait())
            .await
            .is_err()
        {
            self.kill().await;
        }
    }
}

pub(crate) async fn spawn(opts: &LaunchOptions) -> Result<Process> {
    let exe = match &opts.executable {
        Some(path) => path.clone(),
        None => find_browser().context("Chrome or Edge not found; pass the browser path")?,
    };
    let profile = &opts.user_data_dir;
    std::fs::create_dir_all(profile)
        .with_context(|| format!("creating profile directory {}", profile.display()))?;
    let port_file = profile.join(PORT_FILE);
    match std::fs::remove_file(&port_file) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("removing {}", port_file.display())),
    }

    let mut cmd = Command::new(&exe);
    cmd.arg("--remote-debugging-port=0")
        .arg(format!("--user-data-dir={}", profile.display()))
        .args(["--no-first-run", "--no-default-browser-check"]);
    if let Some(proxy) = opts.proxy {
        // Chrome sends loopback traffic direct unless "<-loopback>" removes that bypass.
        cmd.arg(format!("--proxy-server=http://{proxy}"))
            .arg("--proxy-bypass-list=<-loopback>");
    }
    if opts.headless {
        cmd.arg("--headless=new");
    }
    cmd.args(&opts.extra_args)
        .arg(&opts.start_url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);

    let mut child = cmd
        .spawn()
        .with_context(|| format!("starting {}", exe.display()))?;
    let pid = child.id().context("browser exited immediately")?;
    let deadline = Instant::now() + STARTUP_TIMEOUT;
    loop {
        if let Some(status) = child.try_wait()? {
            bail!(
                "browser exited ({status}) before opening its debugging port; \
                 is another instance using {}?",
                profile.display()
            );
        }
        if let Some(ws_url) = read_port_file(&port_file) {
            return Ok(Process { child, pid, ws_url });
        }
        if Instant::now() > deadline {
            child.kill().await.ok();
            bail!("timed out waiting for {}", port_file.display());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Chrome writes the chosen port and the browser target path once it is listening.
fn read_port_file(path: &std::path::Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut lines = text.lines();
    let port: u16 = lines.next()?.trim().parse().ok()?;
    let target = lines.next()?.trim();
    target
        .starts_with("/devtools/browser/")
        .then(|| format!("ws://127.0.0.1:{port}{target}"))
}
