//! Drives the window through egui's accessibility tree. kittest also fails on any glyph
//! the bundled fonts cannot draw.

use eframe::egui;
use egui::accesskit::Role;
use egui_kittest::Harness;
use egui_kittest::Node;
use egui_kittest::kittest::Queryable;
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
