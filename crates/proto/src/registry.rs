//! Several decoder profiles, and the bindings that pick one per socket. Each profile owns
//! its schemas, prefix mode and auto-decode rules, so two sockets can reuse the same
//! opcode or message name for different types.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value as Json, json};

use crate::schema::LoadReport;
use crate::session::{
    self, AutoRule, Config, Direction, Outcome, ProtoSession, Settings, Status, TypeSource,
};

pub type ProfileId = u32;

const REGISTRY_VERSION: u32 = 2;
const DEFAULT_PROFILE_NAME: &str = "Default";

pub struct Profile {
    pub id: ProfileId,
    pub name: String,
    /// Whether unbound sockets may be matched to this profile automatically.
    pub in_auto: bool,
    pub session: ProtoSession,
}

/// What a socket looks like to the registry. `id` is any key that is stable per socket.
#[derive(Debug, Clone, Copy)]
pub struct ConnInfo<'a> {
    pub id: usize,
    pub url: &'a str,
    pub subprotocol: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Match {
    UrlContains(String),
    /// One of the comma-separated `Sec-WebSocket-Protocol` values, ignoring case.
    Subprotocol(String),
}

impl Match {
    fn matches(&self, conn: &ConnInfo) -> bool {
        match self {
            Match::UrlContains(s) => !s.is_empty() && conn.url.contains(s.as_str()),
            Match::Subprotocol(s) => conn
                .subprotocol
                .is_some_and(|v| v.split(',').any(|t| t.trim().eq_ignore_ascii_case(s))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Binding {
    #[serde(rename = "match")]
    pub matcher: Match,
    /// `None` binds both directions.
    #[serde(default)]
    pub direction: Option<Direction>,
    pub profile: ProfileId,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolution {
    Bound(ProfileId),
    /// Chosen without a binding: the only profile whose rule or opcode matched.
    Auto(ProfileId),
    /// Several profiles matched; none is chosen.
    Ambiguous(Vec<ProfileId>),
    Unbound,
}

/// What the user picked for one socket, instead of bindings and auto-detect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    Profile(ProfileId),
    Off,
}

#[derive(Debug)]
pub struct Decoded {
    pub resolution: Resolution,
    /// `None` when no profile was chosen.
    pub outcome: Option<Outcome>,
}

#[derive(Default)]
pub struct DecoderRegistry {
    profiles: Vec<Profile>,
    bindings: Vec<Binding>,
    next_id: ProfileId,
    /// Bumped by every change made through the registry.
    rev: u64,
    overrides: HashMap<usize, Choice>,
    /// Auto choice per socket, valid for `sticky_gen`.
    sticky: HashMap<usize, ProfileId>,
    sticky_gen: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ProfileConfig {
    pub id: ProfileId,
    pub name: String,
    pub in_auto: bool,
    pub schema_paths: Vec<PathBuf>,
    pub settings: Settings,
    pub rules: Vec<AutoRule>,
}

impl Default for ProfileConfig {
    fn default() -> Self {
        ProfileConfig {
            id: 0,
            name: String::new(),
            in_auto: true,
            schema_paths: Vec::new(),
            settings: Settings::default(),
            rules: Vec::new(),
        }
    }
}

/// What is persisted between runs, never traffic.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RegistryConfig {
    pub version: u32,
    pub profiles: Vec<ProfileConfig>,
    pub bindings: Vec<Binding>,
}

impl Default for RegistryConfig {
    fn default() -> Self {
        RegistryConfig {
            version: REGISTRY_VERSION,
            profiles: Vec::new(),
            bindings: Vec::new(),
        }
    }
}

impl RegistryConfig {
    /// One empty profile and no bindings: what a first run starts with.
    pub fn with_default() -> Self {
        RegistryConfig {
            profiles: vec![ProfileConfig {
                id: 1,
                name: DEFAULT_PROFILE_NAME.into(),
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    /// A single-session config becomes one profile that every unbound socket may use.
    fn migrate(old: Config) -> Self {
        RegistryConfig {
            profiles: vec![ProfileConfig {
                id: 1,
                name: DEFAULT_PROFILE_NAME.into(),
                in_auto: true,
                schema_paths: old.schema_paths,
                settings: old.settings,
                rules: old.rules,
            }],
            ..Default::default()
        }
    }
}

impl DecoderRegistry {
    /// Entries of the file that are unusable (repeated or zero ids, bindings to missing
    /// profiles) are dropped: the file is untrusted input.
    pub fn from_config(config: RegistryConfig) -> (DecoderRegistry, Vec<(ProfileId, LoadReport)>) {
        let mut registry = DecoderRegistry::default();
        let mut reports = Vec::new();
        for p in config.profiles {
            if p.id == 0 || registry.profile(p.id).is_some() {
                continue;
            }
            let (session, loaded) = ProtoSession::from_config(Config {
                schema_paths: p.schema_paths,
                settings: p.settings,
                rules: p.rules,
            });
            reports.extend(loaded.into_iter().map(|r| (p.id, r)));
            registry.next_id = registry.next_id.max(p.id.saturating_add(1));
            registry.profiles.push(Profile {
                id: p.id,
                name: p.name,
                in_auto: p.in_auto,
                session,
            });
        }
        registry.bindings = config
            .bindings
            .into_iter()
            .filter(|b| registry.profile(b.profile).is_some())
            .collect();
        (registry, reports)
    }

    pub fn config(&self) -> RegistryConfig {
        RegistryConfig {
            version: REGISTRY_VERSION,
            profiles: self
                .profiles
                .iter()
                .map(|p| {
                    let c = p.session.config();
                    ProfileConfig {
                        id: p.id,
                        name: p.name.clone(),
                        in_auto: p.in_auto,
                        schema_paths: c.schema_paths,
                        settings: c.settings,
                        rules: c.rules,
                    }
                })
                .collect(),
            bindings: self.bindings.clone(),
        }
    }

    /// Bumped by any change that can alter a decode result, including edits made directly
    /// to a profile's session, so callers can cache by it.
    pub fn generation(&self) -> u64 {
        self.rev
            + self
                .profiles
                .iter()
                .map(|p| p.session.generation())
                .sum::<u64>()
    }

    pub fn profiles(&self) -> &[Profile] {
        &self.profiles
    }

    pub fn profile(&self, id: ProfileId) -> Option<&Profile> {
        self.profiles.iter().find(|p| p.id == id)
    }

    /// Counts as a change even if the caller only looks, which is safe: it only clears caches.
    pub fn profile_mut(&mut self, id: ProfileId) -> Option<&mut Profile> {
        self.rev += 1;
        self.profiles.iter_mut().find(|p| p.id == id)
    }

    pub fn add_profile(&mut self, name: &str) -> ProfileId {
        let id = self.next_id.max(1);
        self.next_id = id.saturating_add(1);
        self.profiles.push(Profile {
            id,
            name: name.trim().to_string(),
            in_auto: true,
            session: ProtoSession::default(),
        });
        self.rev += 1;
        id
    }

    /// Also removes the bindings that pointed at it.
    pub fn remove_profile(&mut self, id: ProfileId) {
        self.profiles.retain(|p| p.id != id);
        self.bindings.retain(|b| b.profile != id);
        self.rev += 1;
    }

    pub fn bindings(&self) -> &[Binding] {
        &self.bindings
    }

    /// Order is priority: the first binding that matches wins. Bindings to a profile that
    /// does not exist are dropped.
    pub fn set_bindings(&mut self, bindings: Vec<Binding>) {
        self.bindings = bindings
            .into_iter()
            .filter(|b| self.profile(b.profile).is_some())
            .collect();
        self.rev += 1;
    }

    /// The profile of the first binding that matches this socket and direction.
    pub fn bound(&self, conn: &ConnInfo, dir: Direction) -> Option<ProfileId> {
        self.bindings
            .iter()
            .find(|b| b.direction.is_none_or(|d| d == dir) && b.matcher.matches(conn))
            .map(|b| b.profile)
    }

    pub fn choice(&self, conn_id: usize) -> Option<Choice> {
        self.overrides.get(&conn_id).copied()
    }

    /// `None` goes back to bindings and auto-detect.
    pub fn set_choice(&mut self, conn_id: usize, choice: Option<Choice>) {
        match choice {
            Some(c) => self.overrides.insert(conn_id, c),
            None => self.overrides.remove(&conn_id),
        };
        self.rev += 1;
    }

    /// The profile auto-detect settled on for this socket, if it still stands.
    pub fn remembered(&self, conn_id: usize) -> Option<ProfileId> {
        if self.sticky_gen != self.generation() {
            return None;
        }
        self.sticky
            .get(&conn_id)
            .copied()
            .filter(|&id| self.profile(id).is_some())
    }

    /// Picks the profile for a frame of this socket and decodes it. Precedence: the
    /// socket's own choice, a binding,
    /// then the profile an earlier frame of this socket matched, then the only auto
    /// profile whose rule or opcode decodes the frame. Nothing is guessed: with several
    /// candidates no profile is chosen.
    pub fn decode_frame(&mut self, conn: &ConnInfo, frame: &[u8], dir: Direction) -> Decoded {
        let generation = self.generation();
        if generation != self.sticky_gen {
            self.sticky.clear();
            self.sticky_gen = generation;
        }
        match self.overrides.get(&conn.id) {
            Some(Choice::Off) => {
                return Decoded {
                    resolution: Resolution::Unbound,
                    outcome: None,
                };
            }
            Some(Choice::Profile(id)) => {
                if let Some(p) = self.profile(*id) {
                    return Decoded {
                        resolution: Resolution::Bound(*id),
                        outcome: Some(p.session.decode(frame, dir)),
                    };
                }
            }
            None => {}
        }
        if let Some(id) = self.bound(conn, dir)
            && let Some(p) = self.profile(id)
        {
            return Decoded {
                resolution: Resolution::Bound(id),
                outcome: Some(p.session.decode(frame, dir)),
            };
        }
        if let Some(&id) = self.sticky.get(&conn.id)
            && let Some(p) = self.profile(id)
        {
            return Decoded {
                resolution: Resolution::Auto(id),
                outcome: Some(p.session.decode(frame, dir)),
            };
        }
        let mut hits: Vec<(ProfileId, Outcome)> = self
            .profiles
            .iter()
            .filter(|p| p.in_auto)
            .map(|p| (p.id, p.session.decode(frame, dir)))
            .filter(|(_, o)| o.source.is_some() && matches!(o.status, Status::Decoded(_)))
            .collect();
        match hits.len() {
            0 => Decoded {
                resolution: Resolution::Unbound,
                outcome: None,
            },
            1 => {
                let (id, outcome) = hits.remove(0);
                self.sticky.insert(conn.id, id);
                Decoded {
                    resolution: Resolution::Auto(id),
                    outcome: Some(outcome),
                }
            }
            _ => Decoded {
                resolution: Resolution::Ambiguous(hits.into_iter().map(|(id, _)| id).collect()),
                outcome: None,
            },
        }
    }
}

/// Reads `path` as a registry file. A file written by the single-session version becomes
/// one profile; a missing or unreadable file gives one empty profile.
pub fn load_registry_config(path: &Path) -> RegistryConfig {
    let Some(value) = fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<Json>(&text).ok())
    else {
        return RegistryConfig::with_default();
    };
    let parsed = if value.get("profiles").is_some() {
        serde_json::from_value(value).ok()
    } else {
        serde_json::from_value::<Config>(value)
            .ok()
            .map(RegistryConfig::migrate)
    };
    parsed.unwrap_or_else(RegistryConfig::with_default)
}

pub fn save_registry_config(path: &Path, config: &RegistryConfig) -> std::io::Result<()> {
    session::write_json(path, config)
}

/// Adds a `protobuf` object to each binary frame of a `Store::export` document: the
/// profile that decoded it and how it was chosen, the type, the opcode, and the decoded
/// JSON or the error. Each frame is decoded the way its own socket is in the window.
pub fn annotate_export(doc: &mut Json, registry: &mut DecoderRegistry) {
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD as BASE64;

    let sockets: HashMap<u64, (String, Option<String>)> = doc
        .get("connections")
        .and_then(Json::as_array)
        .into_iter()
        .flatten()
        .filter_map(|c| {
            let url = c["url"].as_str()?.to_string();
            let subprotocol = c["response_headers"].as_object().and_then(|h| {
                h.iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case("sec-websocket-protocol"))
                    .and_then(|(_, v)| v.as_str().map(str::to_string))
            });
            Some((c["id"].as_u64()?, (url, subprotocol)))
        })
        .collect();
    let Some(entries) = doc.get_mut("entries").and_then(Json::as_array_mut) else {
        return;
    };
    for entry in entries.iter_mut() {
        if entry["type"] != "frame" || entry["opcode"] != 2 {
            continue;
        }
        let dir = if entry["dir"] == "up" {
            Direction::Sent
        } else {
            Direction::Received
        };
        let Some(bytes) = entry["payload"]
            .as_str()
            .and_then(|p| BASE64.decode(p).ok())
        else {
            continue;
        };
        let conn_id = entry["conn"].as_u64();
        let (url, subprotocol) = conn_id
            .and_then(|id| sockets.get(&id))
            .map_or(("", None), |(u, s)| (u.as_str(), s.as_deref()));
        let info = ConnInfo {
            id: conn_id.map_or(usize::MAX, |id| id as usize),
            url,
            subprotocol,
        };
        let Decoded {
            resolution,
            outcome,
        } = registry.decode_frame(&info, &bytes, dir);
        let name = |id: &ProfileId| registry.profile(*id).map(|p| p.name.clone());
        let (how, profile) = match &resolution {
            Resolution::Bound(id) => ("bound", name(id)),
            Resolution::Auto(id) => ("auto", name(id)),
            Resolution::Ambiguous(_) => ("ambiguous", None),
            Resolution::Unbound => ("none", None),
        };
        let mut protobuf = json!({ "profile": profile, "resolution": how });
        match (outcome, &resolution) {
            (Some(out), _) => {
                let (status, value) = match out.status {
                    Status::Empty => ("empty", Json::Null),
                    Status::Raw => ("raw", Json::Null),
                    Status::Decoded(v) => ("decoded", v),
                    Status::SchemaError(e) | Status::WireError(e) => ("error", json!(e)),
                };
                protobuf["status"] = json!(status);
                protobuf["type"] = json!(out.type_name);
                protobuf["source"] = json!(out.source.map(TypeSource::label));
                protobuf["opcode"] = json!(out.opcode);
                protobuf[if status == "error" { "error" } else { "json" }] = value;
            }
            (None, Resolution::Ambiguous(ids)) => {
                protobuf["status"] = json!("ambiguous");
                protobuf["candidates"] = json!(ids.iter().filter_map(name).collect::<Vec<_>>());
            }
            (None, _) => protobuf["status"] = json!("none"),
        }
        entry["protobuf"] = protobuf;
    }
}
