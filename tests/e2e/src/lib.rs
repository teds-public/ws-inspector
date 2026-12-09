//! Helpers for end-to-end tests that drive a real headless Chrome or Edge.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::time::Instant;
use wsi_browser::{Browser, Cdp, LaunchOptions, find_browser};
use wsi_core::{Event, Rule, Store};
use wsi_echo::EchoServer;
use wsi_netsim::{NetControl, Proxy};

#[derive(Default)]
pub struct Options {
    pub proxy: bool,
    pub tls: bool,
}

pub struct Harness {
    pub browser: Option<Browser>,
    pub store: Store,
    pub echo: EchoServer,
    pub net: Arc<NetControl>,
    pub proxy: Option<Proxy>,
    events: mpsc::UnboundedReceiver<Event>,
    driver: Arc<Cdp>,
    _profile: tempfile::TempDir,
}

/// A tab opened by the test, attached on the test's own CDP connection so that
/// evaluating in it does not touch the capture connection.
pub struct Page {
    pub session: String,
    pub target_id: String,
}

pub fn browser_available() -> bool {
    let found = find_browser().is_some();
    if !found {
        eprintln!("skipping: Chrome or Edge is not installed");
    }
    found
}

pub fn headless_options(
    profile: &std::path::Path,
    proxy: Option<SocketAddr>,
    tls: bool,
) -> LaunchOptions {
    let mut opts = LaunchOptions::new(profile.to_path_buf());
    opts.headless = true;
    opts.proxy = proxy;
    if tls {
        // Only for the self-signed test certificate, in a throwaway profile.
        opts.extra_args.push("--ignore-certificate-errors".into());
    }
    opts
}

impl Harness {
    pub async fn start(options: Options) -> Option<Harness> {
        if !browser_available() {
            return None;
        }
        let echo = EchoServer::start(0, options.tls.then_some(0))
            .await
            .unwrap();
        let net = NetControl::new();
        let proxy = match options.proxy {
            true => Some(Proxy::start(net.clone()).await.unwrap()),
            false => None,
        };
        let profile = tempfile::tempdir().unwrap();
        let opts = headless_options(profile.path(), proxy.as_ref().map(Proxy::addr), options.tls);
        let (tx, events) = mpsc::unbounded_channel();
        let browser = Browser::launch(&opts, tx, Vec::new()).await.unwrap();
        let driver = driver(browser.debugger_url()).await;
        Some(Harness {
            browser: Some(browser),
            store: Store::default(),
            echo,
            net,
            proxy,
            events,
            driver,
            _profile: profile,
        })
    }

    pub fn browser(&self) -> &Browser {
        self.browser.as_ref().expect("browser already shut down")
    }

    pub fn http_url(&self, query: &str) -> String {
        format!("http://localhost:{}/{query}", self.echo.http.port())
    }

    pub fn https_url(&self, host: &str, query: &str) -> String {
        format!(
            "https://{host}:{}/{query}",
            self.echo.https.expect("TLS not enabled").port()
        )
    }

    pub fn ws_url(&self) -> String {
        format!("ws://localhost:{}/ws", self.echo.http.port())
    }

    pub fn set_rules(&self, rules: Vec<Rule>) {
        self.browser().set_rules(rules);
    }

    pub fn pump(&mut self) {
        while let Ok(event) = self.events.try_recv() {
            self.store.apply(event);
        }
    }

    pub async fn open(&self, url: &str) -> Page {
        open_page(&self.driver, url).await
    }

    pub async fn eval(&self, page: &Page, expression: &str) -> Value {
        eval(&self.driver, page, expression).await
    }

    pub async fn stats(&self, page: &Page) -> Value {
        page_stats(&self.driver, page).await
    }

    pub async fn reload(&self, page: &Page) {
        self.driver
            .call("Page.reload", json!({}), Some(&page.session))
            .await
            .unwrap();
    }

    pub async fn close(&self, page: &Page) {
        self.driver
            .call("Target.closeTarget", json!({ "targetId": page.target_id }), None)
            .await
            .unwrap();
    }

    /// Polls the page's `window.stats` until `done` holds; panics with the last stats on timeout.
    pub async fn wait_stats(
        &mut self,
        page: &Page,
        timeout: Duration,
        done: impl Fn(&Value) -> bool,
    ) -> Value {
        let deadline = Instant::now() + timeout;
        loop {
            self.pump();
            let stats = self.stats(page).await;
            if done(&stats) {
                return stats;
            }
            assert!(
                Instant::now() < deadline,
                "timed out; last stats: {stats:#}"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    pub async fn wait_store(
        &mut self,
        timeout: Duration,
        what: &str,
        done: impl Fn(&Store) -> bool,
    ) {
        let deadline = Instant::now() + timeout;
        loop {
            self.pump();
            if done(&self.store) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}; connections: {:#?}",
                self.store.connections()
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Lets time pass while keeping the event channel drained.
    pub async fn settle(&mut self, duration: Duration) {
        let deadline = Instant::now() + duration;
        while Instant::now() < deadline {
            self.pump();
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        self.pump();
    }

    /// Closes the browser and the proxy; returns the browser PID and proxy address.
    pub async fn shutdown(mut self) -> (u32, Option<SocketAddr>) {
        let browser = self.browser.take().expect("browser already shut down");
        let pid = browser.pid();
        browser.shutdown().await;
        let addr = self.proxy.as_ref().map(Proxy::addr);
        if let Some(proxy) = &mut self.proxy {
            proxy.shutdown().await;
        }
        (pid, addr)
    }
}

pub async fn driver(debugger_url: &str) -> Arc<Cdp> {
    // Events on this connection are not needed; dropping the receiver discards them.
    let (cdp, _events) = Cdp::connect(debugger_url).await.unwrap();
    cdp
}

/// Opens a blank tab and then navigates it, as a user typing a URL would. Creating the
/// target with the URL directly makes Chrome skip `webSocketCreated` and the handshake
/// events for the first page load.
pub async fn open_page(driver: &Cdp, url: &str) -> Page {
    let created = driver
        .call("Target.createTarget", json!({ "url": "about:blank" }), None)
        .await
        .unwrap();
    let target_id = created["targetId"].as_str().unwrap().to_string();
    let attached = driver
        .call(
            "Target.attachToTarget",
            json!({ "targetId": target_id, "flatten": true }),
            None,
        )
        .await
        .unwrap();
    let page = Page {
        session: attached["sessionId"].as_str().unwrap().to_string(),
        target_id,
    };
    driver
        .call("Page.navigate", json!({ "url": url }), Some(&page.session))
        .await
        .unwrap();
    page
}

pub async fn eval(driver: &Cdp, page: &Page, expression: &str) -> Value {
    let result = driver
        .call(
            "Runtime.evaluate",
            json!({ "expression": expression, "returnByValue": true, "awaitPromise": true, "userGesture": true }),
            Some(&page.session),
        )
        .await
        .unwrap();
    result["result"]["value"].clone()
}

pub async fn page_stats(driver: &Cdp, page: &Page) -> Value {
    let text = eval(driver, page, "JSON.stringify(window.stats || null)").await;
    text.as_str()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or(Value::Null)
}

pub fn num(stats: &Value, key: &str) -> f64 {
    stats.get(key).and_then(Value::as_f64).unwrap_or(0.0)
}

/// Minimal HTTP/1.1 GET; returns the body. Reads by Content-Length because Chrome's
/// DevTools HTTP server keeps the connection open.
pub async fn http_get(addr: SocketAddr, path: &str) -> String {
    let mut s = TcpStream::connect(addr).await.unwrap();
    s.write_all(format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let read = async {
        let mut raw = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let n = s.read(&mut chunk).await.unwrap();
            raw.extend_from_slice(&chunk[..n]);
            let text = String::from_utf8_lossy(&raw).into_owned();
            if let Some((head, body)) = text.split_once("\r\n\r\n") {
                let length = head
                    .lines()
                    .filter_map(|l| l.split_once(':'))
                    .find(|(k, _)| k.trim().eq_ignore_ascii_case("content-length"))
                    .and_then(|(_, v)| v.trim().parse::<usize>().ok());
                if n == 0 || length.is_some_and(|len| body.len() >= len) {
                    return body.to_string();
                }
            }
            assert!(n > 0, "connection closed before the response head");
        }
    };
    tokio::time::timeout(Duration::from_secs(5), read)
        .await
        .expect("HTTP GET timed out")
}

/// Counts Chrome or Edge processes, children included, whose command line names `profile`.
#[cfg(windows)]
pub fn browser_processes_using(profile: &std::path::Path) -> usize {
    let filter = format!(
        "Get-CimInstance Win32_Process -Filter \"Name='chrome.exe' or Name='msedge.exe'\" | \
         Where-Object {{ $_.CommandLine -like '*{}*' }} | Measure-Object | ForEach-Object Count",
        profile.display()
    );
    let out = std::process::Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &filter])
        .output()
        .expect("running powershell");
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse()
        .expect("process count")
}

#[cfg(windows)]
pub fn process_alive(pid: u32) -> bool {
    let out = std::process::Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
        .output()
        .expect("running tasklist");
    String::from_utf8_lossy(&out.stdout).contains(&format!("\"{pid}\""))
}

#[cfg(not(windows))]
pub fn process_alive(pid: u32) -> bool {
    std::path::Path::new(&format!("/proc/{pid}")).exists()
}
