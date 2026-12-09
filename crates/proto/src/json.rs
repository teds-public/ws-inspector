//! Lossless JSON projection of a decoded message. Numbers are never rounded: values
//! JSON cannot carry exactly become tagged objects (`$number`, `$bytes`, `$enum`).

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use prost_reflect::{DynamicMessage, FieldDescriptor, Kind, MapKey, Value};
use serde_json::{Map, Value as Json, json};

const MAX_SAFE: i64 = (1 << 53) - 1;

pub fn message_to_json(msg: &DynamicMessage) -> Json {
    let mut out = Map::new();
    for (field, value) in msg.fields() {
        out.insert(field.name().to_string(), field_value(&field, value));
    }
    let unknown: Vec<u32> = msg.unknown_fields().map(|f| f.number()).collect();
    if !unknown.is_empty() {
        out.insert("$unknownFields".into(), json!(unknown));
    }
    Json::Object(out)
}

fn field_value(field: &FieldDescriptor, value: &Value) -> Json {
    match value {
        Value::List(items) => Json::Array(items.iter().map(|v| scalar(field, v)).collect()),
        Value::Map(map) => {
            let value_field = field
                .kind()
                .as_message()
                .map(|entry| entry.map_entry_value_field());
            let convert = |v: &Value| match &value_field {
                Some(vf) => scalar(vf, v),
                None => plain(v),
            };
            let mut entries: Vec<(&MapKey, &Value)> = map.iter().collect();
            entries.sort_by(|a, b| a.0.cmp(b.0));
            if entries.iter().all(|(k, _)| matches!(k, MapKey::String(_))) {
                let mut obj = Map::new();
                for (k, v) in entries {
                    if let MapKey::String(s) = k {
                        obj.insert(s.clone(), convert(v));
                    }
                }
                Json::Object(obj)
            } else {
                Json::Array(
                    entries
                        .into_iter()
                        .map(|(k, v)| json!({ "key": map_key(k), "value": convert(v) }))
                        .collect(),
                )
            }
        }
        other => scalar(field, other),
    }
}

fn scalar(field: &FieldDescriptor, value: &Value) -> Json {
    if let (Value::EnumNumber(n), Kind::Enum(e)) = (value, field.kind()) {
        return json!({ "$enum": e.get_value(*n).map(|v| v.name().to_string()), "value": n });
    }
    plain(value)
}

fn plain(value: &Value) -> Json {
    match value {
        Value::Bool(b) => json!(b),
        Value::I32(n) => json!(n),
        Value::U32(n) => json!(n),
        Value::I64(n) => int64(*n),
        Value::U64(n) => uint64(*n),
        Value::F32(n) => float(f64::from(*n)),
        Value::F64(n) => float(*n),
        Value::String(s) => json!(s),
        Value::Bytes(b) => json!({ "$bytes": BASE64.encode(b), "byteLength": b.len() }),
        Value::EnumNumber(n) => json!({ "$enum": null, "value": n }),
        Value::Message(m) => message_to_json(m),
        Value::List(items) => Json::Array(items.iter().map(plain).collect()),
        Value::Map(_) => json!(null),
    }
}

fn map_key(key: &MapKey) -> Json {
    match key {
        MapKey::Bool(b) => json!(b),
        MapKey::I32(n) => json!(n),
        MapKey::U32(n) => json!(n),
        MapKey::I64(n) => int64(*n),
        MapKey::U64(n) => uint64(*n),
        MapKey::String(s) => json!(s),
    }
}

fn int64(n: i64) -> Json {
    if (-MAX_SAFE..=MAX_SAFE).contains(&n) {
        json!(n)
    } else {
        json!({ "$number": n.to_string() })
    }
}

fn uint64(n: u64) -> Json {
    if n <= MAX_SAFE as u64 {
        json!(n)
    } else {
        json!({ "$number": n.to_string() })
    }
}

fn float(n: f64) -> Json {
    if n.is_nan() {
        json!({ "$number": "NaN" })
    } else if n.is_infinite() {
        json!({ "$number": if n > 0.0 { "Infinity" } else { "-Infinity" } })
    } else {
        json!(n)
    }
}
