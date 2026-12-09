//! Two sockets on one page, each with its own protobuf schema, in a real browser. Both
//! schemas declare opcode 1002 for different messages, so a single shared decoder would get
//! one of them wrong. Needs Chrome or Edge and skips without one.

use std::time::Duration;

use wsi_core::EntryKind;
use wsi_e2e::{Harness, Options, process_alive};
use wsi_proto::registry::annotate_export;
use wsi_proto::{Binding, DecoderRegistry, Match};

const LOBBY: &str = r#"syntax = "proto3"; package lobby;
enum Op { OP_UNSPEC = 0;
  // opcode: 1002
  // request: Ping
  // response: Ping
  OP_PING = 1002; }
message Ping { string who = 1; }"#;
const GAME: &str = r#"syntax = "proto3"; package game;
enum Op { OP_UNSPEC = 0;
  // opcode: 1002
  // request: Join
  // response: Join
  OP_JOIN = 1002; }
message Join { int32 room = 1; }"#;

const WAIT: Duration = Duration::from_secs(15);

#[tokio::test]
async fn two_sockets_on_one_page_decode_with_their_own_schema() {
    let Some(mut h) = Harness::start(Options::default()).await else {
        return;
    };
    let port = h.echo.http.port();
    let page = h.open(&h.http_url("")).await;
    // The echo page opens its own /ws socket; the two below are the ones under test.
    let script = format!(
        "window.socks = ['lobby', 'game'].map(p => {{
           const s = new WebSocket('ws://localhost:{port}/' + p);
           s.binaryType = 'arraybuffer';
           return s;
         }});
         new Promise(done => {{
           const wait = () => window.socks.every(s => s.readyState === 1) ? done(true) : setTimeout(wait, 50);
           wait();
         }})"
    );
    assert_eq!(h.eval(&page, &script).await, true);
    // Opcode 1002 big-endian, then Ping {{ who: "a" }} on /lobby and Join {{ room: 5 }} on /game.
    h.eval(
        &page,
        "window.socks[0].send(new Uint8Array([0, 0, 3, 0xea, 0x0a, 0x01, 0x61]));
         window.socks[1].send(new Uint8Array([0, 0, 3, 0xea, 0x08, 0x05]));
         true",
    )
    .await;
    h.wait_store(WAIT, "two sent and two echoed binary frames", |s| {
        s.entries()
            .iter()
            .filter(|e| matches!(e.kind, EntryKind::Frame { opcode: 2, .. }))
            .count()
            >= 4
    })
    .await;

    let mut registry = DecoderRegistry::default();
    let lobby = registry.add_profile("Lobby");
    let game = registry.add_profile("Game");
    for (id, name, source) in [(lobby, "lobby.proto", LOBBY), (game, "game.proto", GAME)] {
        registry
            .profile_mut(id)
            .unwrap()
            .session
            .schemas
            .add_sources([(name, source)]);
    }
    registry.set_bindings(vec![
        Binding {
            matcher: Match::UrlContains("/lobby".into()),
            direction: None,
            profile: lobby,
        },
        Binding {
            matcher: Match::UrlContains("/game".into()),
            direction: None,
            profile: game,
        },
    ]);
    let mut doc = h.store.export();
    annotate_export(&mut doc, &mut registry);

    let urls: Vec<(u64, String)> = doc["connections"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| (c["id"].as_u64().unwrap(), c["url"].as_str().unwrap().to_string()))
        .collect();
    let mut seen = std::collections::HashMap::new();
    for entry in doc["entries"].as_array().unwrap() {
        let Some(protobuf) = entry.get("protobuf") else {
            continue;
        };
        let conn = entry["conn"].as_u64().unwrap();
        let url = &urls.iter().find(|(id, _)| *id == conn).unwrap().1;
        let (profile, ty, json) = if url.ends_with("/lobby") {
            ("Lobby", "lobby.Ping", serde_json::json!({"who": "a"}))
        } else if url.ends_with("/game") {
            ("Game", "game.Join", serde_json::json!({"room": 5}))
        } else {
            panic!("a frame from an unexpected socket: {url}");
        };
        assert_eq!(protobuf["profile"], profile, "{entry:#}");
        assert_eq!(protobuf["type"], ty, "{entry:#}");
        assert_eq!(protobuf["json"], json, "{entry:#}");
        *seen.entry(profile).or_insert(0) += 1;
    }
    // Each socket has one frame up and one echoed back.
    assert_eq!(seen.get("Lobby"), Some(&2), "{seen:?}");
    assert_eq!(seen.get("Game"), Some(&2), "{seen:?}");

    let (pid, _) = h.shutdown().await;
    assert!(!process_alive(pid), "browser pid {pid} still running");
}
