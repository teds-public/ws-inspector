use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use wsi_proto::session::{import_rules, load_config, save_config, validate_rules};
use wsi_proto::{AutoRule, Direction, PrefixMode, ProtoSession, Status, TypeSource};

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn hex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

fn session_with(files: &[&str]) -> ProtoSession {
    let mut s = ProtoSession::default();
    for f in files {
        let report = s.load_path(&fixtures().join(f));
        assert!(report.problems.is_empty(), "{f}: {:?}", report.problems);
    }
    assert!(
        s.schemas.problems().is_empty(),
        "{:?}",
        s.schemas.problems()
    );
    s
}

fn decoded(outcome: &wsi_proto::Outcome) -> &Value {
    match &outcome.status {
        Status::Decoded(v) => v,
        other => panic!("not decoded: {other:?}"),
    }
}

#[test]
fn every_fixture_payload_decodes_with_its_schema() {
    let s = session_with(&["game.proto", "common.proto", "imports.proto"]);
    let doc: Value =
        serde_json::from_str(&std::fs::read_to_string(fixtures().join("payloads.json")).unwrap())
            .unwrap();
    let mut count = 0;
    for case in doc["cases"].as_array().unwrap() {
        if case["kind"] != "schema" {
            continue;
        }
        let ty = case["messageType"].as_str().unwrap();
        let body = hex(case["hex"].as_str().unwrap());
        let result = s.decode_as(ty, &body);
        assert!(result.is_ok(), "{}: {result:?}", case["name"]);
        count += 1;
    }
    assert_eq!(count, 9);
}

#[test]
fn json_is_lossless() {
    let s = session_with(&["game.proto", "common.proto", "imports.proto"]);
    let big = s
        .decode_as(
            "game.Player",
            &hex("0881808080808080104080808080808080808001"),
        )
        .unwrap();
    assert_eq!(
        big,
        json!({
            "id": {"$number": "9007199254740993"},
            "high_score": {"$number": "-9223372036854775808"}
        })
    );

    let login = s
        .decode_as(
            "game.LoginRequest",
            &hex("0a09636f6d6d616e646572120768756e7465723218072002"),
        )
        .unwrap();
    assert_eq!(
        login["preferred_class"],
        json!({"$enum": "ROGUE", "value": 2})
    );
    assert_eq!(login["protocol_version"], json!(7));

    let resp = s
        .decode_as("game.LoginResponse", &hex(LOGIN_RESPONSE))
        .unwrap();
    assert_eq!(
        resp["player"]["id"],
        json!({"$number": "18446744073709551615"})
    );
    assert_eq!(
        resp["player"]["avatar"],
        json!({"$bytes": "AAEC/w==", "byteLength": 4})
    );
    assert_eq!(resp["player"]["stats"]["strength"], json!(12));
    assert_eq!(resp["player"]["scores"], json!([10, -20, 30]));
    assert_eq!(
        resp["labels"],
        json!([{"key": 7, "value": "seven"}, {"key": 42, "value": "answer"}])
    );

    let group = s
        .decode_as(
            "common.WithGroup",
            &hex("0b10071a05616c7068610c22047461696c"),
        )
        .unwrap();
    assert_eq!(group["meta"]["tag"], json!("alpha"));

    let frame = s
        .decode_as(
            "game.net.Frame",
            &hex("086312090880e2cfaa0610f4032a08080112026869187b"),
        )
        .unwrap();
    assert_eq!(frame["observed_at"]["seconds"], json!(1_700_000_000));
    assert_eq!(frame["chat"]["text"], json!("hi"));
}

const LOGIN_RESPONSE: &str = "08011a5708ffffffffffffffffff0112035a65641803220a0d0000c03f15000010c02a0c0aecffffffffffffffff011e3204000102ff3a0c0a08737472656e677468100c3a0b0a076167696c697479100740ffffffffffffffff7f2200220a0d000020411d0000a0402a0d73657373696f6e2d746f6b656e3a0908071205736576656e3a0a082a1206616e73776572";

#[test]
fn folder_load_uses_relative_names_and_skips_non_schemas() {
    let mut s = ProtoSession::default();
    let report = s.load_path(&fixtures().join("proto-folder"));
    assert_eq!(report.loaded, 2);
    assert_eq!(report.skipped, 3);
    assert!(report.problems.is_empty(), "{:?}", report.problems);
    let names: Vec<&str> = s.schemas.file_names().collect();
    assert_eq!(names, ["lobby.proto", "realtime/realtime.proto"]);
    assert!(
        s.schemas
            .types()
            .contains(&"fixture.lobby.LobbyOpened".to_string())
    );
}

#[test]
fn a_broken_file_does_not_hide_the_others() {
    let mut s = ProtoSession::default();
    s.schemas.add_sources([
        (
            "good.proto",
            "syntax = \"proto3\"; message Good { int32 a = 1; }",
        ),
        (
            "bad.proto",
            "syntax = \"proto3\"; message Bad { int32 = 1; }",
        ),
    ]);
    assert_eq!(s.schemas.types(), ["Good"]);
    assert_eq!(s.schemas.problems().len(), 1);
    assert!(s.schemas.problems()[0].starts_with("bad.proto"));
}

#[test]
fn opcode_prefix_picks_request_and_response_types() {
    let mut s = session_with(&["opcode.proto"]);
    let entry = &s.schemas.opcodes()[&1001];
    assert_eq!(entry.request.as_deref(), Some("fixture.wire.LoginRequest"));
    assert_eq!(
        entry.response.as_deref(),
        Some("fixture.wire.LoginResponse")
    );

    // 1001 big-endian, then LoginRequest { username: "ab" }.
    let sent = hex("000003e90a026162");
    let out = s.decode(&sent, Direction::Sent);
    assert_eq!(out.opcode, Some(1001));
    assert_eq!(out.source, Some(TypeSource::Opcode));
    assert_eq!(decoded(&out)["username"], json!("ab"));
    assert_eq!(out.row_label().as_deref(), Some("#1001 LoginRequest"));

    let received = hex("000003e90801");
    let out = s.decode(&received, Direction::Received);
    assert_eq!(decoded(&out)["ok"], json!(true));

    let header_only = hex("000003e9");
    assert_eq!(
        s.decode(&header_only, Direction::Sent).status,
        Status::Empty
    );

    // Unknown opcode: left alone in detect mode, stripped when told to.
    let unknown = hex("000007d00801");
    assert_eq!(s.decode(&unknown, Direction::Sent).opcode, None);
    s.settings.prefix = PrefixMode::Always;
    assert_eq!(s.decode(&unknown, Direction::Sent).opcode, Some(2000));
    s.settings.prefix = PrefixMode::None;
    assert_eq!(s.decode(&sent, Direction::Sent).opcode, None);
}

#[test]
fn a_rule_decodes_a_frame_and_can_be_turned_off() {
    let mut s = session_with(&["game.proto", "common.proto", "imports.proto"]);
    let chat = hex("082a12027a7a"); // sender_id 42, text "zz"
    assert_eq!(s.decode(&chat, Direction::Received).status, Status::Raw);

    s.set_rules(vec![AutoRule {
        field_number: 1,
        field_value: 42,
        message_type: "game.ChatMessage".into(),
    }]);
    let out = s.decode(&chat, Direction::Received);
    assert_eq!(
        (out.source, out.type_name.as_deref()),
        (Some(TypeSource::Rule), Some("game.ChatMessage"))
    );
    assert_eq!(decoded(&out)["text"], json!("zz"));

    s.settings.rules_enabled = false;
    assert_eq!(s.decode(&chat, Direction::Received).source, None);

    // A type that does not fit is reported, not hidden.
    let out = s.decode_as("game.Vector3", &hex("0a026869"));
    assert!(out.is_err());
}

#[test]
fn text_or_garbage_is_a_wire_error_not_a_guess() {
    let s = session_with(&["game.proto"]);
    let out = s.decode(b"\x0e\x01", Direction::Received);
    assert!(
        matches!(out.status, Status::WireError(_)),
        "{:?}",
        out.status
    );
}

#[test]
fn rules_validate_and_round_trip_through_a_file() {
    let rules = validate_rules(vec![
        json!({"fieldNumber": 1, "fieldValue": 701, "messageType": " heartbeat.Recall "}),
        json!({"fieldNumber": 1, "fieldValue": 701, "messageType": "dup.Type"}),
        json!({"fieldNumber": 0, "fieldValue": 1, "messageType": "x.Y"}),
        json!({"fieldNumber": 2, "fieldValue": -1, "messageType": "x.Y"}),
        json!({"fieldNumber": 2, "fieldValue": 3}),
        json!("junk"),
    ]);
    assert_eq!(
        rules,
        [AutoRule {
            field_number: 1,
            field_value: 701,
            message_type: "heartbeat.Recall".into()
        }]
    );

    let dir = std::env::temp_dir().join(format!("wsi-proto-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut s = ProtoSession::default();
    s.set_rules(rules.clone());
    let file = dir.join("rules.json");
    std::fs::write(&file, s.export_rules("now").to_string()).unwrap();
    let (back, total) = import_rules(&file).unwrap();
    assert_eq!((back, total), (rules, 1));

    std::fs::write(&file, "[1,2]").unwrap();
    assert_eq!(import_rules(&file).unwrap(), (vec![], 2));
    std::fs::write(&file, "{}").unwrap();
    assert!(import_rules(&file).is_err());

    let config_path = dir.join("cfg/proto.json");
    let mut s = session_with(&["game.proto"]);
    s.settings.rules_enabled = false;
    save_config(&config_path, &s.config()).unwrap();
    let config = load_config(&config_path);
    let (restored, reports) = ProtoSession::from_config(config);
    assert_eq!(reports[0].loaded, 1);
    assert!(!restored.settings.rules_enabled);
    assert!(
        restored
            .schemas
            .types()
            .contains(&"game.Player".to_string())
    );
    std::fs::remove_dir_all(&dir).unwrap();
}
