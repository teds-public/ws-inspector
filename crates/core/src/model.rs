use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// `Up` is browser to server, `Down` is server to browser.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Direction {
    Up,
    Down,
}

impl Direction {
    pub fn arrow(self) -> &'static str {
        match self {
            Direction::Up => "↑",
            Direction::Down => "↓",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Direction::Up => "up",
            Direction::Down => "down",
        }
    }
}

pub type Headers = BTreeMap<String, String>;

pub const OPCODE_TEXT: u8 = 1;
pub const OPCODE_BINARY: u8 = 2;

pub fn now_ms() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64() * 1000.0)
        .unwrap_or(0.0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ConnState {
    Connecting,
    Open,
    Closed,
    Error,
}

#[derive(Debug, Clone, Serialize)]
pub struct Connection {
    pub id: usize,
    pub request_id: String,
    pub url: String,
    pub state: ConnState,
    pub created_at: f64,
    pub opened_at: Option<f64>,
    pub closed_at: Option<f64>,
    pub status: Option<u16>,
    pub request_headers: Headers,
    pub response_headers: Headers,
    pub messages: usize,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct LogEntry {
    pub conn: Option<usize>,
    pub at: f64,
    #[serde(flatten)]
    pub kind: EntryKind,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EntryKind {
    /// A frame as the browser's network stack saw it. Binary payloads stay base64.
    Frame {
        dir: Direction,
        opcode: u8,
        size: usize,
        payload: String,
    },
    /// A message-level fault applied by an injected rule.
    Fault {
        dir: Direction,
        rule: u64,
        action: String,
        size: usize,
        preview: String,
    },
    Error {
        message: String,
    },
}

impl LogEntry {
    pub fn dir(&self) -> Option<Direction> {
        match &self.kind {
            EntryKind::Frame { dir, .. } | EntryKind::Fault { dir, .. } => Some(*dir),
            EntryKind::Error { .. } => None,
        }
    }

    pub fn text(&self) -> &str {
        match &self.kind {
            EntryKind::Frame { payload, .. } => payload,
            EntryKind::Fault { preview, .. } => preview,
            EntryKind::Error { message } => message,
        }
    }
}

/// What the capture layer reports; `Store::apply` folds these into the log.
#[derive(Debug, Clone)]
pub enum Event {
    Created {
        request_id: String,
        url: String,
    },
    HandshakeRequest {
        request_id: String,
        headers: Headers,
    },
    HandshakeResponse {
        request_id: String,
        status: u16,
        headers: Headers,
    },
    Frame {
        request_id: String,
        dir: Direction,
        opcode: u8,
        payload: String,
    },
    FrameError {
        request_id: String,
        message: String,
    },
    Closed {
        request_id: String,
    },
    Fault {
        url: String,
        dir: Direction,
        rule: u64,
        action: String,
        size: usize,
        preview: String,
    },
    RuleError {
        rule: u64,
        message: String,
    },
}

pub fn payload_size(opcode: u8, payload: &str) -> usize {
    if opcode == OPCODE_TEXT {
        return payload.len();
    }
    let padding = payload.bytes().rev().take_while(|&b| b == b'=').count();
    (payload.len() / 4 * 3).saturating_sub(padding)
}
