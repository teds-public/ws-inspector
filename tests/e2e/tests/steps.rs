//! One test per verification step in PLAN.md. Each needs Chrome or Edge and skips without one.
//! Run them one at a time so timing checks are not skewed: `cargo test -p wsi-e2e -- --test-threads=1`.

use std::time::Duration;

use serde_json::Value;
use wsi_core::{Action, ConnState, Direction, EntryKind, Pattern, Rule, Store};
use wsi_e2e::{Harness, Options, num, process_alive};
use wsi_netsim::{DirParams, NetConfig};

const WAIT: Duration = Duration::from_secs(15);

fn frames(store: &Store, url: &str, dir: Direction) -> usize {
    let ids: Vec<usize> = store
        .connections()
        .iter()
        .filter(|c| c.url == url)
        .map(|c| c.id)
        .collect();
    store
        .entries()
        .iter()
        .filter(|e| e.conn.is_some_and(|c| ids.contains(&c)))
        .filter(|e| matches!(e.kind, EntryKind::Frame { dir: d, .. } if d == dir))
        .count()
}

fn conns_with_url(store: &Store, url: &str) -> usize {
    store.connections().iter().filter(|c| c.url == url).count()
}

fn faults(store: &Store, action: &str) -> usize {
    store
        .entries()
        .iter()
        .filter(|e| matches!(&e.kind, EntryKind::Fault { action: a, .. } if a == action))
        .count()
}

fn impair(up: DirParams, down: DirParams) -> NetConfig {
    NetConfig {
        enabled: true,
        up,
        down,
        hosts: Vec::new(),
    }
}

fn delay(ms: u64) -> DirParams {
    DirParams {
        delay_ms: ms,
        ..Default::default()
    }
}

#[tokio::test]
async fn step1_launch_lists_a_page_and_shutdown_ends_the_pid() {
    let Some(h) = Harness::start(Options::default()).await else {
        return;
    };
    let url = h.browser().debugger_url().to_string();
    let port: u16 = url
        .trim_start_matches("ws://127.0.0.1:")
        .split('/')
        .next()
        .unwrap()
        .parse()
        .unwrap();
    let body = wsi_e2e::http_get(([127, 0, 0, 1], port).into(), "/json").await;
    let targets: Value = serde_json::from_str(&body).unwrap();
    assert!(
        targets
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["type"] == "page"),
        "{targets:#}"
    );

    let (pid, _) = h.shutdown().await;
    assert!(!process_alive(pid), "browser pid {pid} still running");
}

#[tokio::test]
async fn step2_captures_local_ws_frames() {
    let Some(mut h) = Harness::start(Options::default()).await else {
        return;
    };
    let page = h.open(&h.http_url("?interval=200")).await;
    let ws = h.ws_url();
    h.wait_store(WAIT, "3 frames each way", |s| {
        frames(s, &ws, Direction::Up) >= 3 && frames(s, &ws, Direction::Down) >= 3
    })
    .await;

    let conn = h.store.connections().iter().find(|c| c.url == ws).unwrap();
    assert_eq!(conn.state, ConnState::Open);
    assert_eq!(conn.status, Some(101));
    assert!(
        conn.request_headers
            .keys()
            .any(|k| k.eq_ignore_ascii_case("sec-websocket-key"))
    );
    let first_up = h
        .store
        .entries()
        .iter()
        .find(|e| e.dir() == Some(Direction::Up))
        .unwrap();
    assert!(
        first_up.text().contains(r#""seq":1,"#),
        "{}",
        first_up.text()
    );

    let stats = h.stats(&page).await;
    assert!(num(&stats, "sent") >= frames(&h.store, &ws, Direction::Up) as f64);
    h.shutdown().await;
}

#[tokio::test]
async fn step3_captures_wss_iframe_new_tab_and_reload() {
    let Some(mut h) = Harness::start(Options {
        tls: true,
        ..Default::default()
    })
    .await
    else {
        return;
    };
    let tls_port = h.echo.https.unwrap().port();
    let main_ws = format!("wss://localhost:{tls_port}/ws");
    let frame_ws = format!("wss://127.0.0.1:{tls_port}/ws");
    let iframe = h.https_url("127.0.0.1", "?interval=200&label=iframe");
    let query = format!(
        "?interval=200&iframe={}",
        iframe.replace('?', "%3F").replace('&', "%26")
    );
    let page = h.open(&h.https_url("localhost", &query)).await;

    h.wait_store(WAIT, "wss frames from the page and its iframe", |s| {
        frames(s, &main_ws, Direction::Down) >= 2 && frames(s, &frame_ws, Direction::Down) >= 2
    })
    .await;

    let _tab = h
        .open(&h.https_url("localhost", "?interval=200&label=tab2"))
        .await;
    h.wait_store(WAIT, "a second wss connection from the new tab", |s| {
        conns_with_url(s, &main_ws) >= 2
    })
    .await;

    h.eval(&page, "window.open(location.href + '&label=popup'); 1")
        .await;
    h.wait_store(WAIT, "a wss connection with headers from the popup", |s| {
        s.connections()
            .iter()
            .filter(|c| c.url == main_ws && c.status == Some(101))
            .count()
            >= 3
    })
    .await;

    let before = conns_with_url(&h.store, &main_ws);
    h.reload(&page).await;
    h.wait_store(WAIT, "a new connection after reload", |s| {
        conns_with_url(s, &main_ws) > before
    })
    .await;
    let newest = h
        .store
        .connections()
        .iter()
        .rfind(|c| c.url == main_ws)
        .unwrap()
        .id;
    h.wait_store(WAIT, "frames on the reloaded page's connection", |s| {
        s.entries()
            .iter()
            .filter(|e| e.conn == Some(newest))
            .count()
            >= 2
    })
    .await;
    h.shutdown().await;
}

#[tokio::test]
async fn step4_proxy_delay_raises_rtt_by_up_plus_down() {
    let Some(mut h) = Harness::start(Options {
        proxy: true,
        ..Default::default()
    })
    .await
    else {
        return;
    };
    let page = h.open(&h.http_url("?interval=200")).await;
    let base = h
        .wait_stats(&page, WAIT, |s| num(s, "received") >= 10.0)
        .await;
    let base_rtt = num(&base, "avgRtt");
    assert!(
        h.net
            .tunnels()
            .iter()
            .any(|t| t.target.ends_with(&h.echo.http.port().to_string())),
        "WebSocket did not go through the proxy"
    );

    h.net.set_config(impair(delay(100), delay(150)));
    h.settle(Duration::from_secs(4)).await;
    let rtt = num(&h.stats(&page).await, "avgRtt");
    let added = rtt - base_rtt;
    assert!(
        (230.0..340.0).contains(&added),
        "baseline {base_rtt} ms, now {rtt} ms"
    );
    assert!(frames(&h.store, &h.ws_url(), Direction::Down) > 10);
    h.shutdown().await;
}

#[tokio::test]
async fn step5_jitter_and_loss_keep_order() {
    let Some(mut h) = Harness::start(Options {
        proxy: true,
        ..Default::default()
    })
    .await
    else {
        return;
    };
    let page = h.open(&h.http_url("?interval=100")).await;
    h.wait_stats(&page, WAIT, |s| num(s, "received") >= 3.0)
        .await;
    let p = DirParams {
        delay_ms: 20,
        jitter_ms: 80,
        loss_pct: 10.0,
        ..Default::default()
    };
    h.net.set_config(impair(p, p));
    h.settle(Duration::from_secs(8)).await;
    let s = h.stats(&page).await;
    assert!(num(&s, "received") >= 40.0, "{s:#}");
    assert_eq!(num(&s, "outOfOrder"), 0.0, "{s:#}");
    assert_eq!(num(&s, "duplicates"), 0.0, "{s:#}");
    assert_eq!(num(&s, "lost"), 0.0, "{s:#}");
    assert!(
        num(&s, "maxRtt") >= 200.0,
        "no retransmit-sized stall seen: {s:#}"
    );
    h.shutdown().await;
}

#[tokio::test]
async fn step5_bandwidth_limit_slows_large_messages() {
    let Some(mut h) = Harness::start(Options {
        proxy: true,
        ..Default::default()
    })
    .await
    else {
        return;
    };
    let page = h.open(&h.http_url("?interval=2500&pad=4000")).await;
    h.wait_stats(&page, WAIT, |s| num(s, "received") >= 1.0)
        .await;
    let rate = DirParams {
        rate_kbit: 64,
        ..Default::default()
    };
    h.net.set_config(impair(rate, rate));
    let received = num(&h.stats(&page).await, "received");
    let s = h
        .wait_stats(&page, WAIT, |s| num(s, "received") >= received + 2.0)
        .await;
    // About 4 KB each way at 8 KB/s: about 0.5 s per direction.
    assert!(num(&s, "lastRtt") >= 850.0, "{s:#}");
    h.shutdown().await;
}

#[tokio::test]
async fn step5_stall_and_cut() {
    let Some(mut h) = Harness::start(Options {
        proxy: true,
        ..Default::default()
    })
    .await
    else {
        return;
    };
    let page = h.open(&h.http_url("?interval=200")).await;
    h.wait_stats(&page, WAIT, |s| num(s, "received") >= 3.0)
        .await;

    h.net.stall_for(Duration::from_secs(2));
    h.settle(Duration::from_secs(3)).await;
    let s = h.stats(&page).await;
    assert!(num(&s, "maxRtt") >= 1500.0, "{s:#}");
    assert_eq!(num(&s, "outOfOrder"), 0.0, "{s:#}");

    h.net.cut();
    let s = h
        .wait_stats(&page, WAIT, |s| {
            num(s, "opens") >= 2.0 && s["state"] == "open"
        })
        .await;
    assert!(num(&s, "closes") >= 1.0, "{s:#}");
    let before = num(&s, "received");
    h.wait_stats(&page, WAIT, |s| num(s, "received") >= before + 3.0)
        .await;
    h.shutdown().await;
}

fn rule(id: u64, dir: Option<Direction>, action: Action) -> Rule {
    Rule {
        direction: dir,
        action,
        ..Rule::new(id)
    }
}

#[tokio::test]
async fn step6_injected_rules_drop_delay_duplicate_and_replace() {
    let Some(mut h) = Harness::start(Options::default()).await else {
        return;
    };
    let page = h.open(&h.http_url("?interval=200")).await;
    let ws = h.ws_url();
    h.wait_stats(&page, WAIT, |s| num(s, "received") >= 3.0)
        .await;

    // Drop upstream: the page keeps calling send() but nothing reaches the server.
    let drop_up = rule(1, Some(Direction::Up), Action::Drop);
    h.set_rules(vec![drop_up.clone()]);
    h.settle(Duration::from_secs(1)).await;
    let server_before = h.echo.received();
    let sent_before = num(&h.stats(&page).await, "sent");
    let frames_before = frames(&h.store, &ws, Direction::Up);
    h.settle(Duration::from_secs(2)).await;
    assert_eq!(
        h.echo.received(),
        server_before,
        "dropped messages reached the server"
    );
    assert!(num(&h.stats(&page).await, "sent") >= sent_before + 5.0);
    assert_eq!(frames(&h.store, &ws, Direction::Up), frames_before);
    assert!(faults(&h.store, "drop") >= 5);

    // Live change: disabling the rule lets traffic through again without a reload.
    h.set_rules(vec![Rule {
        enabled: false,
        ..drop_up
    }]);
    h.settle(Duration::from_secs(2)).await;
    assert!(h.echo.received() >= server_before + 5);

    h.set_rules(vec![rule(2, Some(Direction::Down), Action::Duplicate)]);
    let dup = num(&h.stats(&page).await, "duplicates");
    h.wait_stats(&page, WAIT, |s| num(s, "duplicates") >= dup + 3.0)
        .await;

    h.set_rules(vec![rule(
        3,
        Some(Direction::Up),
        Action::Delay { ms: 500 },
    )]);
    h.settle(Duration::from_secs(3)).await;
    let s = h.stats(&page).await;
    assert!(num(&s, "avgRtt") >= 480.0, "{s:#}");
    assert!(faults(&h.store, "delay 500ms") >= 5);

    let replace = Rule {
        pattern: Some(Pattern::Substring("ping".into())),
        ..rule(
            4,
            Some(Direction::Down),
            Action::Replace {
                with: "HACKED".into(),
            },
        )
    };
    h.set_rules(vec![replace]);
    h.wait_stats(&page, WAIT, |s| s["lastTag"] == "HACKED")
        .await;

    let bad = Rule {
        pattern: Some(Pattern::Regex("(".into())),
        ..rule(5, None, Action::Drop)
    };
    h.set_rules(vec![bad]);
    h.wait_store(WAIT, "a rule error entry", |s| {
        s.entries().iter().any(
            |e| matches!(&e.kind, EntryKind::Error { message } if message.starts_with("rule #5")),
        )
    })
    .await;
    h.shutdown().await;
}

#[tokio::test]
async fn step6_rules_apply_to_new_documents_before_page_scripts() {
    let Some(mut h) = Harness::start(Options::default()).await else {
        return;
    };
    h.set_rules(vec![rule(1, Some(Direction::Up), Action::Drop)]);
    h.settle(Duration::from_millis(300)).await;
    let page = h.open(&h.http_url("?interval=200")).await;
    let s = h.wait_stats(&page, WAIT, |s| num(s, "sent") >= 5.0).await;
    assert_eq!(num(&s, "received"), 0.0, "{s:#}");
    assert_eq!(h.echo.received(), 0);
    h.shutdown().await;
}

#[tokio::test]
async fn connections_close_when_their_tab_reloads_or_closes() {
    let Some(mut h) = Harness::start(Options::default()).await else {
        return;
    };
    let ws = h.ws_url();
    let open = |s: &Store| s.connections().iter().filter(|c| c.state == ConnState::Open).count();
    let page = h.open(&h.http_url("?interval=200")).await;
    h.wait_store(WAIT, "the first connection", |s| open(s) == 1).await;

    h.reload(&page).await;
    h.wait_store(WAIT, "only the reloaded page's connection open", |s| {
        conns_with_url(s, &ws) == 2 && open(s) == 1
    })
    .await;

    h.close(&page).await;
    h.wait_store(WAIT, "no open connection after the tab closed", |s| open(s) == 0)
        .await;
    h.shutdown().await;
}

#[tokio::test]
async fn start_url_socket_stays_listed_as_open() {
    if !wsi_e2e::browser_available() {
        return;
    }
    let echo = wsi_echo::EchoServer::start(0, None).await.unwrap();
    let profile = tempfile::tempdir().unwrap();
    let mut opts = wsi_e2e::headless_options(profile.path(), None, false);
    opts.start_url = format!("http://localhost:{}/?interval=200", echo.http.port());
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let browser = wsi_browser::Browser::launch(&opts, tx, Vec::new()).await.unwrap();
    let mut store = Store::default();
    let deadline = std::time::Instant::now() + WAIT;
    loop {
        while let Ok(e) = rx.try_recv() {
            store.apply(e);
        }
        let frames = store.entries().len();
        if frames >= 20 {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "no traffic: {:#?}", store.connections());
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let states: Vec<_> = store.connections().iter().map(|c| (c.url.clone(), c.state)).collect();
    browser.shutdown().await;
    assert!(
        store.connections().iter().all(|c| c.state == ConnState::Open),
        "{states:?}"
    );
}
