//! Steps 7 and 9 of PLAN.md for the desktop window: the network and rule scenarios by
//! clicking only, export, then shutdown releases the browser and the proxy port.

use std::net::TcpListener;
use std::time::{Duration, Instant};

use eframe::egui;
use egui::accesskit::Role;
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use serde_json::Value;
use tokio::runtime::Runtime;
use wsi_browser::Cdp;
use wsi_e2e::{
    Page, browser_available, driver, headless_options, num, open_page, page_stats, process_alive,
};
use wsi_echo::EchoServer;
use wsi_gui::Gui;

const WAIT: Duration = Duration::from_secs(15);

struct Ui<'a> {
    rt: &'a Runtime,
    h: Harness<'static, Gui>,
}

impl Ui<'_> {
    fn click(&mut self, label: &str) {
        self.h.get_by_label(label).click();
        self.h.run();
    }

    fn slider(&mut self, label: &str, value: f64) {
        self.h
            .get_by_role_and_label(Role::Slider, label)
            .set_value_accesskit(value);
        self.h.run();
    }

    fn run_for(&mut self, duration: Duration) {
        let deadline = Instant::now() + duration;
        while Instant::now() < deadline {
            self.h.run();
            std::thread::sleep(Duration::from_millis(100));
        }
        self.h.run();
    }

    fn stats(&self, cdp: &Cdp, page: &Page) -> Value {
        self.rt.block_on(page_stats(cdp, page))
    }

    fn wait_stats(&mut self, cdp: &Cdp, page: &Page, done: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + WAIT;
        loop {
            self.run_for(Duration::from_millis(100));
            let stats = self.stats(cdp, page);
            if done(&stats) {
                return stats;
            }
            assert!(
                Instant::now() < deadline,
                "timed out; last stats: {stats:#}"
            );
        }
    }
}

#[test]
fn gui_scenarios_then_clean_exit() {
    if !browser_available() {
        return;
    }
    let rt = Runtime::new().unwrap();
    let echo = rt.block_on(EchoServer::start(0, None)).unwrap();
    let profile = tempfile::tempdir().unwrap();
    let export_dir = tempfile::tempdir().unwrap();
    let opts = headless_options(profile.path(), None, false);
    let gui = Gui::new(rt.handle().clone(), opts, export_dir.path().to_path_buf()).unwrap();
    let proxy_addr = gui.proxy_addr();
    let h = Harness::builder()
        .with_size(egui::vec2(1360.0, 820.0))
        .build_ui_state(|ui, gui: &mut Gui| gui.show(ui), gui);
    let mut ui = Ui { rt: &rt, h };

    ui.click("Open browser");
    let deadline = Instant::now() + Duration::from_secs(30);
    while ui.h.state().browser().is_none() {
        assert!(
            Instant::now() < deadline,
            "browser did not start: {}",
            ui.h.state().status()
        );
        ui.run_for(Duration::from_millis(100));
    }
    let browser = ui.h.state().browser().unwrap();
    let pid = browser.pid();
    let cdp = rt.block_on(driver(browser.debugger_url()));
    let ws_url = format!("ws://localhost:{}/ws", echo.http.port());
    let page = rt.block_on(open_page(
        &cdp,
        &format!("http://localhost:{}/?interval=200", echo.http.port()),
    ));
    let base = ui.wait_stats(&cdp, &page, |s| num(s, "received") >= 10.0);
    assert!(ui.h.query_all_by_label(&ws_url).next().is_some(), "socket not listed");

    // Step 4 scenario: 100 ms up and 150 ms down add about 250 ms of RTT.
    ui.click("Network");
    ui.slider("Up delay (ms)", 100.0);
    ui.slider("Down delay (ms)", 150.0);
    ui.click("Impairment on (delay, jitter, bandwidth, loss)");
    ui.run_for(Duration::from_secs(4));
    let rtt = num(&ui.stats(&cdp, &page), "avgRtt");
    let added = rtt - num(&base, "avgRtt");
    assert!((230.0..340.0).contains(&added), "RTT went up by {added} ms");

    // Step 5 scenario: a jitter-and-loss preset keeps order; stall and cut work.
    ui.click("Flaky Wi-Fi");
    let before = ui.stats(&cdp, &page);
    ui.run_for(Duration::from_secs(5));
    let after = ui.stats(&cdp, &page);
    assert!(
        num(&after, "received") > num(&before, "received") + 10.0,
        "{after:#}"
    );
    assert_eq!(num(&after, "outOfOrder"), 0.0, "{after:#}");
    assert_eq!(num(&after, "lost"), 0.0, "{after:#}");

    ui.click("Reset parameters");
    ui.slider("Stall length (s)", 2.0);
    ui.click("Stall now");
    ui.run_for(Duration::from_secs(3));
    assert!(num(&ui.stats(&cdp, &page), "maxRtt") >= 1500.0);

    ui.click("Cut connections");
    ui.wait_stats(&cdp, &page, |s| {
        num(s, "opens") >= 2.0 && s["state"] == "open"
    });

    // Step 6 scenario: an upload drop rule stops traffic; switching it off restores it.
    ui.click("Message rules");
    ui.click("Add rule");
    ui.h.get_by_role_and_label(Role::ComboBox, "Direction")
        .click();
    ui.h.run();
    ui.click("Upload only");
    ui.click("Save rule");
    ui.run_for(Duration::from_secs(1));
    let server_before = echo.received();
    ui.run_for(Duration::from_secs(2));
    assert_eq!(
        echo.received(),
        server_before,
        "dropped messages reached the server"
    );
    ui.click("Rule enabled");
    ui.click("Save rule");
    ui.run_for(Duration::from_secs(2));
    assert!(echo.received() >= server_before + 5);

    ui.click("Traffic");
    ui.click("Export JSON");
    let exported = std::fs::read_dir(export_dir.path())
        .unwrap()
        .next()
        .expect("no export file")
        .unwrap()
        .path();
    let json: Value = serde_json::from_reader(std::fs::File::open(&exported).unwrap()).unwrap();
    assert!(json["entries"].as_array().unwrap().len() > 20);
    assert!(
        json["entries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["type"] == "fault" && e["action"] == "drop")
    );

    // Step 9: closing the window shuts the browser (with its children) and frees the port.
    drop(cdp);
    ui.h.state_mut().shutdown();
    assert!(!process_alive(pid), "browser pid {pid} still running");
    TcpListener::bind(proxy_addr).expect("proxy port still in use");
    #[cfg(windows)]
    {
        let deadline = Instant::now() + Duration::from_secs(10);
        while wsi_e2e::browser_processes_using(profile.path()) > 0 {
            assert!(
                Instant::now() < deadline,
                "browser child processes outlived shutdown"
            );
            std::thread::sleep(Duration::from_millis(250));
        }
    }
}
