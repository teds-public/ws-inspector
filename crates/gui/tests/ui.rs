//! Drives the window through egui's accessibility tree. kittest also fails on any glyph
//! the bundled fonts cannot draw.

use eframe::egui;
use egui::accesskit::Role;
use egui_kittest::Harness;
use egui_kittest::Node;
use egui_kittest::kittest::{NodeT, Queryable};
use tokio::runtime::Runtime;
use wsi_browser::LaunchOptions;
use wsi_core::{Action, Direction, Event};
use wsi_gui::{Gui, Tab};
use wsi_netsim::PRESETS;

fn harness(rt: &Runtime) -> Harness<'static, Gui> {
    let gui = Gui::new(
        rt.handle().clone(),
        LaunchOptions::new(std::env::temp_dir()),
        std::env::temp_dir(),
    )
    .unwrap();
    Harness::builder()
        .with_size(egui::vec2(1360.0, 820.0))
        .build_ui_state(|ui, gui: &mut Gui| gui.show(ui), gui)
}

fn slider<'h>(h: &'h Harness<'static, Gui>, label: &'h str) -> Node<'h> {
    h.get_by_role_and_label(Role::Slider, label)
}

fn feed(gui: &mut Gui) {
    gui.apply(Event::Created {
        request_id: "1".into(),
        url: "ws://h/ws".into(),
    });
    gui.apply(Event::HandshakeResponse {
        request_id: "1".into(),
        status: 101,
        headers: Default::default(),
    });
    gui.apply(Event::Frame {
        request_id: "1".into(),
        dir: Direction::Up,
        opcode: 1,
        payload: "hello\nworld".into(),
    });
    gui.apply(Event::Frame {
        request_id: "1".into(),
        dir: Direction::Down,
        opcode: 2,
        payload: "AAECAwQ=".into(),
    });
    gui.apply(Event::Fault {
        url: "ws://h/ws".into(),
        dir: Direction::Up,
        rule: 1,
        action: "delay 500ms".into(),
        size: 5,
        preview: "hello".into(),
    });
    gui.apply(Event::RuleError {
        rule: 2,
        message: "SyntaxError".into(),
    });
}

#[test]
fn every_tab_renders() {
    let rt = Runtime::new().unwrap();
    let mut h = harness(&rt);
    feed(h.state_mut());
    h.run();
    h.get_by_label("ws://h/ws");
    h.get_by_label_contains("All traffic (4 messages)");

    h.get_by_label("ws://h/ws").click();
    h.run();
    h.get_by_label("Network").click();
    h.run();
    slider(&h, "Up delay (ms)");
    h.get_by_label("Message rules").click();
    h.run();
    h.get_by_label("Add rule").click();
    h.run();
    h.get_by_label("Save rule");
    h.state_mut().shutdown();
}

#[test]
fn message_detail_splits_the_id_from_a_json_body() {
    let rt = Runtime::new().unwrap();
    let mut h = harness(&rt);
    open_socket(h.state_mut(), "1", "ws://h/ws");
    h.state_mut().apply(Event::Frame {
        request_id: "1".into(),
        dir: Direction::Down,
        opcode: 1,
        payload: r#"6.{"code":0,"timeZone":"+0800"}"#.into(),
    });
    h.run();
    h.get_by_label_contains("message id 6");
    h.get_by_value(
        "{
  \"code\": 0,
  \"timeZone\": \"+0800\"
}",
    );
    h.state_mut().shutdown();
}

#[test]
fn network_controls_change_the_live_config() {
    let rt = Runtime::new().unwrap();
    let mut h = harness(&rt);
    h.get_by_label("Network").click();
    h.run();

    slider(&h, "Up delay (ms)").set_value_accesskit(100.0);
    slider(&h, "Down delay (ms)").set_value_accesskit(150.0);
    slider(&h, "Up bandwidth").set_value_accesskit(1.0);
    slider(&h, "Down loss (%)").set_value_accesskit(2.5);
    h.get_by_label("Impairment on (delay, jitter, bandwidth, loss)")
        .click();
    h.run();
    let cfg = h.state().net().config();
    assert!(cfg.enabled);
    assert_eq!((cfg.up.delay_ms, cfg.down.delay_ms), (100, 150));
    assert_eq!(cfg.up.rate_kbit, 64);
    assert_eq!(cfg.down.loss_pct, 2.5);

    h.get_by_label("3G").click();
    h.run();
    let cfg = h.state().net().config();
    assert_eq!((cfg.up, cfg.down), (PRESETS[2].up, PRESETS[2].down));

    h.get_by_label("Reset parameters").click();
    h.run();
    assert_eq!(h.state().net().config().up, Default::default());

    h.get_by_role_and_label(Role::TextInput, "Hosts").focus();
    h.run();
    h.get_by_role_and_label(Role::TextInput, "Hosts")
        .type_text("example.com, localhost:8080");
    h.run();
    assert_eq!(
        h.state().net().config().hosts,
        ["example.com", "localhost:8080"]
    );

    slider(&h, "Stall length (s)").set_value_accesskit(2.0);
    h.get_by_label("Stall now").click();
    h.run();
    let left = h.state().net().stall_remaining().expect("not stalled");
    assert!(left.as_secs_f64() > 1.5);
    h.state_mut().shutdown();
}

#[test]
fn rule_editor_adds_edits_and_deletes() {
    let rt = Runtime::new().unwrap();
    let mut h = harness(&rt);
    h.get_by_label("Message rules").click();
    h.run();
    h.get_by_label("Add rule").click();
    h.run();

    h.get_by_role_and_label(Role::ComboBox, "Direction").click();
    h.run();
    h.get_by_label("Upload only").click();
    h.run();
    h.get_by_role_and_label(Role::ComboBox, "Action").click();
    h.run();
    h.get_by_label("Delay").click();
    h.run();
    slider(&h, "Probability (%)").set_value_accesskit(25.0);
    h.get_by_label("Save rule").click();
    h.run();

    let rule = &h.state().rules()[0];
    assert_eq!(rule.direction, Some(Direction::Up));
    assert_eq!(rule.action, Action::Delay { ms: 500 });
    assert!((rule.probability - 0.25).abs() < 1e-9);
    assert!(rule.enabled);

    h.get_by_label("Rule enabled").click();
    h.get_by_label("Save rule").click();
    h.run();
    assert!(!h.state().rules()[0].enabled);

    h.get_by_label("Delete rule").click();
    h.run();
    assert!(h.state().rules().is_empty());
    h.state_mut().shutdown();
}

fn open_socket(gui: &mut Gui, id: &str, url: &str) {
    gui.apply(Event::Created {
        request_id: id.into(),
        url: url.into(),
    });
    gui.apply(Event::HandshakeResponse {
        request_id: id.into(),
        status: 101,
        headers: Default::default(),
    });
}

#[test]
fn closed_sockets_leave_the_list_and_selection_follows_the_reload() {
    let rt = Runtime::new().unwrap();
    let mut h = harness(&rt);
    open_socket(h.state_mut(), "1", "ws://h/ws");
    open_socket(h.state_mut(), "2", "ws://other/ws");
    h.run();
    h.get_by_label("ws://h/ws").click();
    h.run();
    assert_eq!(h.state().selected_connection(), Some(0));

    // Reload: the old socket closes and a new one to the same URL opens.
    h.state_mut().apply(Event::Closed {
        request_id: "1".into(),
    });
    open_socket(h.state_mut(), "3", "ws://h/ws");
    h.run();
    assert_eq!(h.state().selected_connection(), Some(2));
    assert_eq!(h.query_all_by_label("ws://h/ws").count(), 1);

    // A closed socket that is not selected disappears from the list.
    h.state_mut().apply(Event::Closed {
        request_id: "2".into(),
    });
    h.run();
    assert!(h.query_by_label("ws://other/ws").is_none());
    h.get_by_label_contains("Live sockets (1)");
    h.state_mut().shutdown();
}

#[test]
fn keep_disconnected_sockets_holds_closed_ones_in_the_list() {
    let rt = Runtime::new().unwrap();
    let mut h = harness(&rt);
    open_socket(h.state_mut(), "1", "ws://h/ws");
    h.run();
    h.get_by_label("Keep disconnected sockets").click();
    h.run();

    h.state_mut().apply(Event::Closed {
        request_id: "1".into(),
    });
    open_socket(h.state_mut(), "2", "ws://h/ws");
    h.run();
    assert_eq!(h.query_all_by_label("ws://h/ws").count(), 2);
    h.get_by_label_contains("Live sockets (1)");

    // A closed socket stays selectable instead of jumping to its replacement.
    h.query_all_by_label("ws://h/ws").next().unwrap().click();
    h.run();
    h.run();
    assert_eq!(h.state().selected_connection(), Some(0));

    h.get_by_label("Keep disconnected sockets").click();
    h.run();
    h.run();
    assert_eq!(h.query_all_by_label("ws://h/ws").count(), 1);
    assert_eq!(h.state().selected_connection(), Some(1));
    h.state_mut().shutdown();
}

#[test]
fn clear_disconnected_removes_closed_sockets_from_the_list() {
    let rt = Runtime::new().unwrap();
    let mut h = harness(&rt);
    open_socket(h.state_mut(), "1", "ws://h/ws");
    open_socket(h.state_mut(), "2", "ws://other/ws");
    h.state_mut().apply(Event::Frame {
        request_id: "1".into(),
        dir: Direction::Up,
        opcode: 1,
        payload: "hi".into(),
    });
    h.run();
    h.get_by_label("Keep disconnected sockets").click();
    h.run();
    assert!(
        h.get_by_label("Clear disconnected")
            .accesskit_node()
            .is_disabled()
    );

    h.state_mut().apply(Event::Closed {
        request_id: "1".into(),
    });
    h.run();
    h.query_all_by_label("ws://h/ws").next().unwrap().click();
    h.run();
    assert_eq!(h.state().selected_connection(), Some(0));
    assert!(
        h.query_by_role_and_label(Role::Button, "ws://h/ws")
            .is_some()
    );

    h.get_by_label("Clear disconnected").click();
    h.run();
    h.run();
    assert!(
        h.query_by_role_and_label(Role::Button, "ws://h/ws")
            .is_none()
    );
    h.get_by_label("ws://other/ws");
    assert_eq!(h.state().selected_connection(), None);
    h.get_by_label_contains("All traffic (1 messages)");
    assert!(
        h.get_by_label("Clear disconnected")
            .accesskit_node()
            .is_disabled()
    );
    h.state_mut().shutdown();
}

#[test]
fn message_detail_formats_json_and_makes_a_rule() {
    let rt = Runtime::new().unwrap();
    let mut h = harness(&rt);
    open_socket(h.state_mut(), "1", "ws://h/ws");
    h.state_mut().apply(Event::Frame {
        request_id: "1".into(),
        dir: Direction::Up,
        opcode: 1,
        payload: r#"{"seq":1,"tag":"ping"}"#.into(),
    });
    h.run();
    h.get_by_label_contains("JSON shown formatted");
    h.get_by_value(
        "{
  \"seq\": 1,
  \"tag\": \"ping\"
}",
    );

    h.get_by_label("Make rule for messages like this").click();
    h.run();
    assert_eq!(h.state().tab(), Tab::Rules);
    let draft = h.state().draft().expect("no draft");
    assert_eq!(draft.url_contains, "ws://h/ws");
    assert_eq!(draft.direction, Some(Direction::Up));
    h.get_by_label("Save rule").click();
    h.run();
    assert_eq!(h.state().rules().len(), 1);
    h.state_mut().shutdown();
}

#[test]
fn empty_log_shows_how_to_start() {
    let rt = Runtime::new().unwrap();
    let mut h = harness(&rt);
    h.run();
    h.get_by_label("No WebSocket traffic yet");
    h.get_by_label("Open the browser to start capturing.");
    h.state_mut().shutdown();
}

fn proto_fixture(name: &str) -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../proto/tests/fixtures")
        .join(name)
}

fn binary(gui: &mut Gui, dir: Direction, base64: &str) {
    gui.apply(Event::Frame {
        request_id: "1".into(),
        dir,
        opcode: 2,
        payload: base64.into(),
    });
}

#[test]
fn binary_frames_decode_with_loaded_schemas() {
    let rt = Runtime::new().unwrap();
    let mut h = harness(&rt);
    for f in ["opcode.proto", "game.proto"] {
        h.state_mut().load_proto_path(&proto_fixture(f));
    }
    assert!(h.state().proto().schemas.problems().is_empty());
    open_socket(h.state_mut(), "1", "ws://h/ws");
    // Opcode 1001 + LoginRequest { username: "ab" }.
    binary(h.state_mut(), Direction::Up, "AAAD6QoCYWI=");
    // ChatMessage { sender_id: 42, text: "zz" }, no opcode: stays raw without a rule.
    binary(h.state_mut(), Direction::Down, "CCoSAnp6");
    h.run();
    h.get_by_label_contains("[#1001 LoginRequest] {\"username\":\"ab\"}");

    h.get_by_label("Wire").click();
    h.run();
    h.get_by_label("Hex").click();
    h.run();

    h.get_by_label("Decoders").click();
    h.run();
    h.get_by_label_contains("message type(s)");
    h.get_by_role_and_label(Role::TextInput, "Field").focus();
    h.get_by_role_and_label(Role::TextInput, "Field")
        .type_text("1");
    h.get_by_role_and_label(Role::TextInput, "Value").focus();
    h.get_by_role_and_label(Role::TextInput, "Value")
        .type_text("42");
    h.get_by_role_and_label(Role::TextInput, "Type").focus();
    h.get_by_role_and_label(Role::TextInput, "Type")
        .type_text("game.Player");
    h.run();
    h.get_by_label("Add rule").scroll_to_me();
    h.run();
    h.get_by_label("Add rule").click();
    h.run();
    assert_eq!(h.state().proto().rules().len(), 1);

    h.get_by_label("Enable auto-decode rules").scroll_to_me();
    h.run();
    h.get_by_label("Enable auto-decode rules").click();
    h.run();
    assert!(!h.state().proto().settings.rules_enabled);
    h.state_mut().shutdown();
}

const SHARED_OPCODE_A: &str = r#"syntax = "proto3"; package a;
enum Op { OP_UNSPEC = 0;
  // opcode: 1002
  // request: Ping
  OP_PING = 1002; }
message Ping { string who = 1; }"#;
const SHARED_OPCODE_B: &str = r#"syntax = "proto3"; package b;
enum Op { OP_UNSPEC = 0;
  // opcode: 1002
  // request: Join
  OP_JOIN = 1002; }
message Join { int32 room = 1; }"#;

#[test]
fn two_sockets_decode_the_same_opcode_with_their_own_profile() {
    use wsi_proto::{Binding, Match};
    let rt = Runtime::new().unwrap();
    let mut h = harness(&rt);
    let registry = h.state_mut().decoders_mut();
    let lobby = registry.add_profile("Lobby");
    let game = registry.add_profile("Game");
    for (id, name, source) in [
        (lobby, "a.proto", SHARED_OPCODE_A),
        (game, "b.proto", SHARED_OPCODE_B),
    ] {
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
    open_socket(h.state_mut(), "1", "ws://h/lobby");
    open_socket(h.state_mut(), "2", "ws://h/game");
    for (id, payload) in [("1", "AAAD6goBYQ=="), ("2", "AAAD6ggF")] {
        h.state_mut().apply(Event::Frame {
            request_id: id.into(),
            dir: Direction::Up,
            opcode: 2,
            payload: payload.into(),
        });
    }
    h.run();
    h.get_by_label_contains("[#1002 Ping] {\"who\":\"a\"}");
    h.get_by_label_contains("[#1002 Join] {\"room\":5}");
    h.state_mut().shutdown();
}

#[test]
fn decoders_tab_adds_a_profile_and_a_binding() {
    use wsi_proto::Match;
    let rt = Runtime::new().unwrap();
    let mut h = harness(&rt);
    h.get_by_label("Decoders").click();
    h.run();
    h.get_by_label("Add profile").click();
    h.run();
    assert_eq!(h.state().decoders().profiles().len(), 2);
    let new_id = h.state().decoders().profiles()[1].id;

    h.get_by_role_and_label(Role::TextInput, "Bind pattern")
        .focus();
    h.get_by_role_and_label(Role::TextInput, "Bind pattern")
        .type_text("/game");
    h.run();
    h.get_by_label("Add binding").click();
    h.run();
    let bindings = h.state().decoders().bindings();
    assert_eq!(bindings.len(), 1);
    assert_eq!(bindings[0].matcher, Match::UrlContains("/game".into()));
    assert_eq!(bindings[0].profile, new_id);

    h.get_by_label("Delete profile").click();
    h.run();
    assert_eq!(h.state().decoders().profiles().len(), 1);
    assert!(h.state().decoders().bindings().is_empty());
    h.state_mut().shutdown();
}

#[test]
fn a_socket_can_pick_its_decoder_and_bind_its_url() {
    use wsi_proto::Match;
    let rt = Runtime::new().unwrap();
    let mut h = harness(&rt);
    h.state_mut()
        .load_proto_path(&proto_fixture("opcode.proto"));
    open_socket(h.state_mut(), "1", "ws://h/ws");
    // Opcode 1001 + LoginRequest { username: "ab" }.
    binary(h.state_mut(), Direction::Up, "AAAD6QoCYWI=");
    h.run();
    h.get_by_label_contains("[#1001 LoginRequest]");

    h.get_by_role_and_label(Role::ComboBox, "Decode with")
        .click();
    h.run();
    h.get_by_label("Nothing").click();
    h.run();
    assert!(h.query_by_label_contains("[#1001 LoginRequest]").is_none());
    assert!(h.query_all_by_label_contains("decoding off").count() >= 1);

    h.get_by_role_and_label(Role::ComboBox, "Decode with")
        .click();
    h.run();
    h.get_by_label("Auto").click();
    h.run();
    h.get_by_label_contains("[#1001 LoginRequest]");

    h.get_by_label("Bind this URL to").click();
    h.run();
    h.get_by_label("Default").click();
    h.run();
    let bindings = h.state().decoders().bindings();
    assert_eq!(bindings.len(), 1);
    assert_eq!(bindings[0].matcher, Match::UrlContains("ws://h/ws".into()));
    h.get_by_label_contains("decode: Default");
    h.state_mut().shutdown();
}

#[test]
fn profiles_and_bindings_survive_a_restart() {
    let dir = std::env::temp_dir().join(format!("wsi-gui-persist-{}", std::process::id()));
    let path = dir.join("proto.json");
    let rt = Runtime::new().unwrap();
    let mut h = harness(&rt);
    h.state_mut().load_proto_config(path.clone());
    h.get_by_label("Decoders").click();
    h.run();
    h.get_by_label("Add profile").click();
    h.run();
    h.get_by_role_and_label(Role::TextInput, "Bind pattern")
        .focus();
    h.get_by_role_and_label(Role::TextInput, "Bind pattern")
        .type_text("/game");
    h.run();
    h.get_by_label("Add binding").click();
    h.run();
    h.state_mut().shutdown();

    let mut again = harness(&rt);
    again.state_mut().load_proto_config(path);
    assert_eq!(again.state().decoders().profiles().len(), 2);
    assert_eq!(again.state().decoders().bindings().len(), 1);
    again.state_mut().shutdown();
    std::fs::remove_dir_all(&dir).unwrap();
}
