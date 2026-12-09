//! Steps 7 and 9 of PLAN.md: redo the network and rule scenarios through the app's key
//! handling only, export the log, then quit and check that everything was released.

use std::time::Duration;

use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde_json::Value;
use tokio::net::TcpListener;
use tokio::time::Instant;
use ws_inspector::app::BrowserState;
use ws_inspector::{App, Channels, ui};
use wsi_e2e::{
    Page, browser_available, driver, headless_options, num, open_page, page_stats, process_alive,
};
use wsi_echo::EchoServer;
use wsi_netsim::{NetControl, Proxy};

const WAIT: Duration = Duration::from_secs(15);

struct Ui {
    app: App,
    channels: Channels,
    terminal: Terminal<TestBackend>,
}

impl Ui {
    fn key(&mut self, code: KeyCode) {
        self.app.on_key(KeyEvent::new(code, KeyModifiers::NONE));
    }

    fn keys(&mut self, code: KeyCode, times: usize) {
        for _ in 0..times {
            self.key(code);
        }
    }

    fn type_text(&mut self, text: &str) {
        for c in text.chars() {
            self.key(KeyCode::Char(c));
        }
    }

    /// What the main loop does: apply capture events, tick, redraw.
    async fn run_for(&mut self, duration: Duration) {
        let deadline = Instant::now() + duration;
        loop {
            while let Ok(event) = self.channels.events.try_recv() {
                self.app.on_event(event);
            }
            self.app.on_tick();
            self.terminal.draw(|f| ui::draw(f, &mut self.app)).unwrap();
            if Instant::now() >= deadline {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    fn screen(&self) -> String {
        let buffer = self.terminal.backend().buffer();
        buffer
            .content()
            .chunks(buffer.area.width as usize)
            .map(|row| row.iter().map(|c| c.symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }
}

async fn wait_stats(
    ui: &mut Ui,
    cdp: &wsi_browser::Cdp,
    page: &Page,
    done: impl Fn(&Value) -> bool,
) -> Value {
    let deadline = Instant::now() + WAIT;
    loop {
        ui.run_for(Duration::from_millis(100)).await;
        let stats = page_stats(cdp, page).await;
        if done(&stats) {
            return stats;
        }
        assert!(
            Instant::now() < deadline,
            "timed out; last stats: {stats:#}"
        );
    }
}

#[tokio::test]
async fn step7_and_9_ui_scenarios_then_clean_exit() {
    if !browser_available() {
        return;
    }
    let echo = EchoServer::start(0, None).await.unwrap();
    let net = NetControl::new();
    let mut proxy = Proxy::start(net.clone()).await.unwrap();
    let profile = tempfile::tempdir().unwrap();
    let export_dir = tempfile::tempdir().unwrap();
    let opts = headless_options(profile.path(), Some(proxy.addr()), false);
    let (app, channels) = App::new(
        net.clone(),
        proxy.addr(),
        opts,
        export_dir.path().to_path_buf(),
    );
    let mut ui = Ui {
        app,
        channels,
        terminal: Terminal::new(TestBackend::new(170, 45)).unwrap(),
    };

    // Open the browser with the "o" key.
    ui.key(KeyCode::Char('o'));
    let launched = tokio::time::timeout(Duration::from_secs(30), ui.channels.launched.recv())
        .await
        .expect("browser launch timed out")
        .expect("launch channel closed");
    ui.app.on_launched(launched);
    let BrowserState::Running(browser) = &ui.app.browser else {
        panic!("browser not running: {}", ui.app.status);
    };
    let pid = browser.pid();
    let cdp = driver(browser.debugger_url()).await;
    let ws_url = format!("ws://localhost:{}/ws", echo.http.port());
    let page = open_page(
        &cdp,
        &format!("http://localhost:{}/?interval=200", echo.http.port()),
    )
    .await;
    let base = wait_stats(&mut ui, &cdp, &page, |s| num(s, "received") >= 10.0).await;
    assert!(
        ui.screen().contains(&ws_url),
        "connection not listed:\n{}",
        ui.screen()
    );

    // Step 4 scenario via the Network tab: 100 ms up, 150 ms down, impairment on.
    ui.key(KeyCode::Char('2'));
    ui.key(KeyCode::Down);
    ui.keys(KeyCode::Right, 10);
    ui.keys(KeyCode::Down, 4);
    ui.keys(KeyCode::Right, 15);
    ui.key(KeyCode::Char(' '));
    ui.run_for(Duration::from_secs(4)).await;
    let rtt = num(&page_stats(&cdp, &page).await, "avgRtt");
    let added = rtt - num(&base, "avgRtt");
    assert!((230.0..340.0).contains(&added), "RTT went up by {added} ms");
    assert!(ui.screen().contains("ON ↑100ms ↓150ms"), "{}", ui.screen());

    // Step 5 scenario: a preset with jitter and loss keeps order; stall and cut work.
    ui.key(KeyCode::Char('r'));
    ui.key(KeyCode::Char('p'));
    let before = page_stats(&cdp, &page).await;
    ui.run_for(Duration::from_secs(5)).await;
    let after = page_stats(&cdp, &page).await;
    assert!(
        num(&after, "received") > num(&before, "received") + 10.0,
        "{after:#}"
    );
    assert_eq!(num(&after, "outOfOrder"), 0.0, "{after:#}");
    assert_eq!(num(&after, "lost"), 0.0, "{after:#}");

    ui.key(KeyCode::Char('r'));
    ui.keys(KeyCode::Down, 10);
    ui.keys(KeyCode::Left, 3);
    assert_eq!(ui.app.network.stall_secs, 2);
    ui.key(KeyCode::Char('s'));
    ui.run_for(Duration::from_secs(3)).await;
    assert!(num(&page_stats(&cdp, &page).await, "maxRtt") >= 1500.0);

    ui.key(KeyCode::Char('x'));
    wait_stats(&mut ui, &cdp, &page, |s| {
        num(s, "opens") >= 2.0 && s["state"] == "open"
    })
    .await;

    // Step 6 scenario via the Rules tab: drop upstream, then switch the rule off live.
    ui.key(KeyCode::Char('3'));
    ui.key(KeyCode::Char('a'));
    ui.key(KeyCode::Down);
    ui.key(KeyCode::Right);
    ui.key(KeyCode::Char('s'));
    ui.run_for(Duration::from_secs(1)).await;
    let server_before = echo.received();
    ui.run_for(Duration::from_secs(2)).await;
    assert_eq!(
        echo.received(),
        server_before,
        "dropped messages reached the server"
    );
    ui.key(KeyCode::Char(' '));
    ui.run_for(Duration::from_secs(2)).await;
    assert!(echo.received() >= server_before + 5);

    // Filter and export from the Traffic tab.
    ui.key(KeyCode::Char('1'));
    ui.key(KeyCode::Char('/'));
    ui.type_text("drop");
    ui.key(KeyCode::Enter);
    assert!(!ui.app.visible_entries().is_empty());
    ui.key(KeyCode::Char('E'));
    let exported = std::fs::read_dir(export_dir.path())
        .unwrap()
        .next()
        .expect("no export file")
        .unwrap()
        .path();
    let json: Value = serde_json::from_reader(std::fs::File::open(&exported).unwrap()).unwrap();
    assert!(json["entries"].as_array().unwrap().len() > 20);
    assert!(
        json["connections"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["url"] == ws_url.as_str())
    );

    // Step 9: quitting stops the browser (and its children) and frees the proxy port.
    ui.key(KeyCode::Char('q'));
    assert!(ui.app.quit);
    drop(cdp);
    ui.app.shutdown().await;
    let proxy_addr = proxy.addr();
    proxy.shutdown().await;
    assert!(!process_alive(pid), "browser pid {pid} still running");
    TcpListener::bind(proxy_addr)
        .await
        .expect("proxy port still in use");
    #[cfg(windows)]
    {
        let deadline = Instant::now() + Duration::from_secs(10);
        while wsi_e2e::browser_processes_using(profile.path()) > 0 {
            assert!(
                Instant::now() < deadline,
                "browser child processes outlived shutdown"
            );
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }
}
