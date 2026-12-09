use serde_json::json;
use wsi_proto::registry::{load_registry_config, save_registry_config};
use wsi_proto::session::save_config;
use wsi_proto::{
    AutoRule, Binding, ConnInfo, DecoderRegistry, Direction, Match, PrefixMode, ProfileId,
    ProtoSession, RegistryConfig, Resolution, Status,
};

const A: &str = r#"syntax = "proto3"; package a;
enum Op { OP_UNSPEC = 0;
  // opcode: 1002
  // request: Ping
  // response: Pong
  OP_PING = 1002; }
message Ping { string who = 1; }
message Pong { bool ok = 1; }"#;
const B: &str = r#"syntax = "proto3"; package b;
enum Op { OP_UNSPEC = 0;
  // opcode: 1002
  // request: Join
  // response: Joined
  OP_JOIN = 1002; }
message Join { int32 room = 1; }
message Joined { string name = 1; }"#;

/// 1002 big-endian, then `Ping { who: "a" }` or `Join { room: 5 }`.
const PING: [u8; 7] = [0, 0, 3, 0xea, 0x0a, 0x01, b'a'];
const JOIN: [u8; 6] = [0, 0, 3, 0xea, 0x08, 0x05];

fn conn<'a>(id: usize, url: &'a str) -> ConnInfo<'a> {
    ConnInfo {
        id,
        url,
        subprotocol: None,
    }
}

fn two_profiles() -> (DecoderRegistry, ProfileId, ProfileId) {
    let mut r = DecoderRegistry::default();
    let a = r.add_profile("A");
    let b = r.add_profile("B");
    r.profile_mut(a)
        .unwrap()
        .session
        .schemas
        .add_sources([("a.proto", A)]);
    r.profile_mut(b)
        .unwrap()
        .session
        .schemas
        .add_sources([("b.proto", B)]);
    (r, a, b)
}

fn type_of(r: &mut DecoderRegistry, c: &ConnInfo, frame: &[u8]) -> Option<String> {
    r.decode_frame(c, frame, Direction::Sent)
        .outcome
        .and_then(|o| o.type_name)
}

fn bind(matcher: Match, profile: ProfileId) -> Binding {
    Binding {
        matcher,
        direction: None,
        profile,
    }
}

#[test]
fn the_same_opcode_decodes_per_profile() {
    let (mut r, a, b) = two_profiles();
    r.set_bindings(vec![
        bind(Match::UrlContains("/lobby".into()), a),
        bind(Match::UrlContains("/game".into()), b),
    ]);
    let lobby = conn(1, "wss://x.test/lobby");
    let game = conn(2, "wss://x.test/game");
    assert_eq!(type_of(&mut r, &lobby, &PING).as_deref(), Some("a.Ping"));
    assert_eq!(type_of(&mut r, &game, &JOIN).as_deref(), Some("b.Join"));
    let out = r.decode_frame(&game, &JOIN, Direction::Received);
    assert_eq!(out.resolution, Resolution::Bound(b));
    assert_eq!(out.outcome.unwrap().type_name.as_deref(), Some("b.Joined"));
}

#[test]
fn rules_with_the_same_field_and_value_coexist_across_profiles() {
    let (mut r, a, b) = two_profiles();
    let rule = |ty: &str| {
        vec![AutoRule {
            field_number: 1,
            field_value: 42,
            message_type: ty.into(),
        }]
    };
    r.profile_mut(a).unwrap().session.set_rules(rule("a.Ping"));
    r.profile_mut(b).unwrap().session.set_rules(rule("b.Join"));
    r.set_bindings(vec![
        bind(Match::UrlContains("one".into()), a),
        bind(Match::UrlContains("two".into()), b),
    ]);
    let frame = [0x08, 42];
    assert_eq!(
        type_of(&mut r, &conn(1, "ws://one"), &frame).as_deref(),
        Some("a.Ping")
    );
    assert_eq!(
        type_of(&mut r, &conn(2, "ws://two"), &frame).as_deref(),
        Some("b.Join")
    );
}

#[test]
fn bindings_use_the_first_match_direction_and_subprotocol() {
    let (mut r, a, b) = two_profiles();
    r.set_bindings(vec![
        Binding {
            matcher: Match::UrlContains("/x".into()),
            direction: Some(Direction::Received),
            profile: a,
        },
        bind(Match::Subprotocol("proto-b".into()), b),
        bind(Match::UrlContains("/x".into()), b),
    ]);
    let c = conn(1, "ws://h/x");
    assert_eq!(r.bound(&c, Direction::Received), Some(a));
    assert_eq!(r.bound(&c, Direction::Sent), Some(b));
    let sub = ConnInfo {
        id: 2,
        url: "ws://other",
        subprotocol: Some("chat, Proto-B"),
    };
    assert_eq!(r.bound(&sub, Direction::Sent), Some(b));
    assert_eq!(r.bound(&conn(3, "ws://other"), Direction::Sent), None);
    // An empty pattern would match everything; it matches nothing.
    r.set_bindings(vec![bind(Match::UrlContains(String::new()), a)]);
    assert_eq!(r.bound(&c, Direction::Sent), None);
}

#[test]
fn removing_a_profile_drops_its_bindings() {
    let (mut r, a, b) = two_profiles();
    r.set_bindings(vec![
        bind(Match::UrlContains("x".into()), a),
        bind(Match::UrlContains("y".into()), b),
    ]);
    r.remove_profile(a);
    assert_eq!(r.bindings().len(), 1);
    assert_eq!(r.bindings()[0].profile, b);
    r.set_bindings(vec![bind(Match::UrlContains("x".into()), a)]);
    assert!(r.bindings().is_empty());
}

#[test]
fn auto_picks_the_only_matching_profile_and_remembers_it() {
    let (mut r, a, b) = two_profiles();
    // Both declare opcode 1002, so give B's schema its own opcode to make it unique.
    r.profile_mut(b)
        .unwrap()
        .session
        .schemas
        .add_sources([("b.proto", B.replace("1002", "2002"))]);
    let c = conn(1, "ws://unbound");
    let first = r.decode_frame(&c, &PING, Direction::Sent);
    assert_eq!(first.resolution, Resolution::Auto(a));
    // Sticky: a later frame goes to the same profile even though it would not match alone.
    let later = r.decode_frame(&c, &[0x08, 0x01], Direction::Sent);
    assert_eq!(later.resolution, Resolution::Auto(a));
    // Another socket is judged on its own frames.
    let join = [0, 0, 7, 0xd2, 0x08, 0x05];
    assert_eq!(
        r.decode_frame(&conn(2, "ws://other"), &join, Direction::Sent)
            .resolution,
        Resolution::Auto(b)
    );
}

#[test]
fn auto_does_not_choose_between_profiles_that_both_match() {
    let (mut r, a, b) = two_profiles();
    // Opcode 1002 is declared by both; a body of only an unknown field decodes as either.
    let frame = [0, 0, 3, 0xea, 0x10, 0x05];
    let c = conn(1, "ws://u");
    let out = r.decode_frame(&c, &frame, Direction::Sent);
    assert_eq!(out.resolution, Resolution::Ambiguous(vec![a, b]));
    assert!(out.outcome.is_none());
    // Not remembered: a frame only B can decode still resolves.
    let out = r.decode_frame(&c, &JOIN, Direction::Sent);
    assert_eq!(out.resolution, Resolution::Auto(b));
}

#[test]
fn auto_skips_profiles_left_out_and_unmatched_frames_stay_unbound() {
    let (mut r, a, b) = two_profiles();
    r.profile_mut(b).unwrap().in_auto = false;
    let c = conn(1, "ws://u");
    assert_eq!(
        r.decode_frame(&c, &PING, Direction::Sent).resolution,
        Resolution::Auto(a)
    );
    r.profile_mut(a).unwrap().in_auto = false;
    let out = r.decode_frame(&c, &PING, Direction::Sent);
    assert_eq!(out.resolution, Resolution::Unbound);
    assert!(out.outcome.is_none());
}

#[test]
fn a_change_clears_the_remembered_choice() {
    let (mut r, a, b) = two_profiles();
    let c = conn(1, "ws://u");
    assert_eq!(
        r.decode_frame(&c, &PING, Direction::Sent).resolution,
        Resolution::Auto(a)
    );
    let before = r.generation();
    r.profile_mut(a).unwrap().in_auto = false;
    assert!(r.generation() > before);
    // A is out; B declares the same opcode, so the same frame now resolves to B.
    assert_eq!(
        r.decode_frame(&c, &JOIN, Direction::Sent).resolution,
        Resolution::Auto(b)
    );
}

#[test]
fn editing_a_session_directly_changes_the_generation() {
    let (mut r, a, _) = two_profiles();
    let before = r.generation();
    r.profile_mut(a).unwrap().session.settings.prefix = PrefixMode::None;
    r.profile_mut(a).unwrap().session.touch();
    assert!(r.generation() > before);
}

#[test]
fn a_bound_profile_reports_what_it_cannot_decode() {
    let (mut r, a, _) = two_profiles();
    r.set_bindings(vec![bind(Match::UrlContains("u".into()), a)]);
    let out = r.decode_frame(&conn(1, "ws://u"), &[0x0e, 0x01], Direction::Received);
    assert_eq!(out.resolution, Resolution::Bound(a));
    assert!(matches!(out.outcome.unwrap().status, Status::WireError(_)));
}

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("wsi-registry-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn an_old_config_becomes_one_default_profile_that_decodes_the_same() {
    let dir = temp_dir("migrate");
    let proto_dir = dir.join("schemas");
    std::fs::create_dir_all(&proto_dir).unwrap();
    std::fs::write(proto_dir.join("a.proto"), A).unwrap();
    let rule = AutoRule {
        field_number: 1,
        field_value: 7,
        message_type: "a.Ping".into(),
    };
    let mut old = ProtoSession::default();
    old.load_path(&proto_dir);
    old.set_rules(vec![rule.clone()]);
    old.settings.rules_enabled = false;
    let path = dir.join("proto.json");
    save_config(&path, &old.config()).unwrap();

    let config = load_registry_config(&path);
    assert_eq!(config.profiles.len(), 1);
    assert_eq!(config.profiles[0].name, "Default");
    assert!(config.bindings.is_empty());
    let (mut r, reports) = DecoderRegistry::from_config(config);
    assert_eq!(reports[0].1.loaded, 1);
    let p = &r.profiles()[0];
    assert!(!p.session.settings.rules_enabled);
    assert_eq!(p.session.rules(), [rule]);
    let c = conn(1, "ws://any");
    assert_eq!(type_of(&mut r, &c, &PING).as_deref(), Some("a.Ping"));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_registry_round_trips_through_a_file_and_drops_bad_entries() {
    let dir = temp_dir("roundtrip");
    let (mut r, a, b) = two_profiles();
    r.set_bindings(vec![
        bind(Match::UrlContains("lobby".into()), a),
        bind(Match::Subprotocol("p".into()), b),
    ]);
    let path = dir.join("cfg/proto.json");
    save_registry_config(&path, &r.config()).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(
        text.contains("\"match\"") && text.contains("urlContains"),
        "{text}"
    );
    let (back, _) = DecoderRegistry::from_config(load_registry_config(&path));
    assert_eq!(back.config(), r.config());

    // Untrusted file: zero and repeated ids, and a binding to a missing profile.
    let hostile = json!({
        "profiles": [
            {"id": 0, "name": "zero"},
            {"id": 3, "name": "ok"},
            {"id": 3, "name": "again"}
        ],
        "bindings": [
            {"match": {"urlContains": "x"}, "profile": 3},
            {"match": {"urlContains": "y"}, "profile": 9}
        ]
    });
    std::fs::write(&path, hostile.to_string()).unwrap();
    let (mut back, _) = DecoderRegistry::from_config(load_registry_config(&path));
    assert_eq!(back.profiles().len(), 1);
    assert_eq!(back.profiles()[0].name, "ok");
    assert_eq!(back.bindings().len(), 1);
    assert_eq!(back.add_profile("next"), 4);

    std::fs::write(&path, "not json").unwrap();
    assert_eq!(load_registry_config(&path), RegistryConfig::with_default());
    assert_eq!(
        load_registry_config(&dir.join("missing.json")),
        RegistryConfig::with_default()
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn export_annotates_each_frame_with_its_sockets_profile() {
    use wsi_proto::Choice;
    use wsi_proto::registry::annotate_export;
    let (mut r, a, b) = two_profiles();
    r.set_bindings(vec![
        bind(Match::UrlContains("/lobby".into()), a),
        bind(Match::Subprotocol("game-v1".into()), b),
    ]);
    r.set_choice(2, Some(Choice::Off));
    // "AAAD6goBYQ==" is PING, "AAAD6ggF" is JOIN.
    let frame = |conn: u64, payload: &str| {
        json!({"type": "frame", "conn": conn, "dir": "up", "opcode": 2, "payload": payload})
    };
    let mut doc = json!({
        "connections": [
            {"id": 0, "url": "wss://x.test/lobby", "response_headers": {}},
            {"id": 1, "url": "wss://x.test/other", "response_headers": {"sec-websocket-protocol": "game-v1"}},
            {"id": 2, "url": "wss://x.test/lobby", "response_headers": {}}
        ],
        "entries": [
            frame(0, "AAAD6goBYQ=="),
            frame(1, "AAAD6ggF"),
            frame(2, "AAAD6goBYQ=="),
            {"type": "frame", "conn": 0, "dir": "up", "opcode": 1, "payload": "text"}
        ]
    });
    annotate_export(&mut doc, &mut r);
    let e = &doc["entries"];
    assert_eq!(e[0]["protobuf"]["profile"], "A");
    assert_eq!(e[0]["protobuf"]["type"], "a.Ping");
    assert_eq!(e[0]["protobuf"]["json"], json!({"who": "a"}));
    assert_eq!(e[1]["protobuf"]["profile"], "B");
    assert_eq!(e[1]["protobuf"]["type"], "b.Join");
    assert_eq!(e[1]["protobuf"]["resolution"], "bound");
    assert_eq!(e[2]["protobuf"]["status"], "none");
    assert!(e[3].get("protobuf").is_none());
}
