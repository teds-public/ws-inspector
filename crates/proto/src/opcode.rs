//! Opcode-prefixed frames. Some protocols put a big-endian u32 opcode before the
//! protobuf body and document the mapping in the schema:
//!
//! ```proto
//! enum LobbyRealtimeOpcode {
//!   // opcode: 1002
//!   // request: GetLobbyConfigsRequest
//!   // response: GetLobbyConfigsResponse
//!   LOBBY_GET_LOBBY_CONFIGS = 1002;
//! }
//! ```

use std::collections::{BTreeMap, HashMap};

use prost_reflect::DescriptorPool;
use serde::{Deserialize, Serialize};

use crate::wire::parses_as_message;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpcodeEntry {
    /// Type of a frame the page sent; `None` means the frame has no body.
    pub request: Option<String>,
    /// Type of a frame the page received.
    pub response: Option<String>,
}

pub type OpcodeRegistry = BTreeMap<u32, OpcodeEntry>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrefixMode {
    /// Strip a 4-byte opcode only when the schema declares it and the frame needs it.
    #[default]
    Detect,
    /// Always strip 4 bytes.
    Always,
    None,
}

impl PrefixMode {
    pub const ALL: [PrefixMode; 3] = [PrefixMode::Detect, PrefixMode::Always, PrefixMode::None];

    pub fn label(self) -> &'static str {
        match self {
            PrefixMode::Detect => "Detect opcode declared in the schema",
            PrefixMode::Always => "Always skip 4 bytes",
            PrefixMode::None => "None",
        }
    }
}

pub const PREFIX_BYTES: usize = 4;

/// Splits a frame into its opcode (if any) and the protobuf body.
///
/// `Detect` strips the prefix only when the leading u32 is a declared opcode, the frame
/// as a whole does not parse as protobuf, and the remainder does (or is empty). A frame
/// that already parses is never reinterpreted.
pub fn split_frame<'a>(
    bytes: &'a [u8],
    mode: PrefixMode,
    registry: &OpcodeRegistry,
) -> (Option<u32>, &'a [u8]) {
    if mode == PrefixMode::None || bytes.len() < PREFIX_BYTES {
        return (None, bytes);
    }
    let opcode = u32::from_be_bytes(bytes[..PREFIX_BYTES].try_into().expect("4 bytes"));
    let rest = &bytes[PREFIX_BYTES..];
    if mode == PrefixMode::Always {
        return (Some(opcode), rest);
    }
    if !registry.contains_key(&opcode)
        || parses_as_message(bytes)
        || (!rest.is_empty() && !parses_as_message(rest))
    {
        return (None, bytes);
    }
    (Some(opcode), rest)
}

const NONE_WORDS: &[&str] = &["none", "null", "n/a", "-", ""];

struct Declared {
    opcode: u32,
    request: Option<String>,
    response: Option<String>,
}

fn parse_comment(comment: &str) -> Option<Declared> {
    let mut opcode = None;
    let mut request = None;
    let mut response = None;
    for line in comment.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim();
        match key {
            "opcode" => opcode = value.trim().parse::<u32>().ok(),
            "request" | "response" => {
                let value = value.split(';').next().unwrap_or("").trim();
                let ty = (!NONE_WORDS.contains(&value.to_ascii_lowercase().as_str()))
                    .then(|| value.to_string());
                if key == "request" {
                    request = ty;
                } else {
                    response = ty;
                }
            }
            _ => {}
        }
    }
    Some(Declared {
        opcode: opcode?,
        request,
        response,
    })
}

/// Resolves a comment's type name from the enum's package outwards.
fn resolve(pool: &DescriptorPool, package: &str, name: &str) -> Option<String> {
    let name = name.trim_start_matches('.');
    let parts: Vec<&str> = if package.is_empty() {
        Vec::new()
    } else {
        package.split('.').collect()
    };
    (0..=parts.len()).rev().find_map(|depth| {
        let prefix = parts[..depth].join(".");
        let candidate = if prefix.is_empty() {
            name.to_string()
        } else {
            format!("{prefix}.{name}")
        };
        pool.get_message_by_name(&candidate)
            .map(|m| m.full_name().to_string())
    })
}

/// Every enum value whose comment declares an `opcode`. The first declaration of an
/// opcode wins. Also returns a problem line for each type name that did not resolve.
pub fn read_registry(pool: &DescriptorPool) -> (OpcodeRegistry, Vec<String>) {
    let mut registry = OpcodeRegistry::new();
    let mut problems = Vec::new();
    let mut comments: HashMap<String, HashMap<Vec<i32>, String>> = HashMap::new();
    for file in pool.files() {
        let Some(info) = &file.file_descriptor_proto().source_code_info else {
            continue;
        };
        let by_path = info
            .location
            .iter()
            .filter_map(|loc| {
                let text = loc
                    .leading_comments
                    .clone()
                    .or_else(|| loc.trailing_comments.clone())?;
                Some((loc.path.clone(), text))
            })
            .collect();
        comments.insert(file.name().to_string(), by_path);
    }
    for en in pool.all_enums() {
        let file = en.parent_file();
        let Some(by_path) = comments.get(file.name()) else {
            continue;
        };
        for value in en.values() {
            let Some(declared) = by_path.get(value.path()).and_then(|c| parse_comment(c)) else {
                continue;
            };
            if registry.contains_key(&declared.opcode) {
                continue;
            }
            let mut lookup = |role: &str, name: Option<String>| {
                let name = name?;
                let found = resolve(pool, en.package_name(), &name);
                if found.is_none() {
                    problems.push(format!(
                        "opcode {} ({}): {role} type {name} not found",
                        declared.opcode,
                        value.full_name()
                    ));
                }
                found
            };
            let request = lookup("request", declared.request);
            let response = lookup("response", declared.response);
            registry.insert(declared.opcode, OpcodeEntry { request, response });
        }
    }
    (registry, problems)
}
