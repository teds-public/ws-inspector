use std::collections::{HashMap, VecDeque};

use serde_json::{Value, json};

use crate::{ConnState, Connection, EntryKind, Event, LogEntry, now_ms, payload_size};

const DEFAULT_CAPACITY: usize = 50_000;

/// In-memory log. Nothing is written to disk unless `export` is called.
pub struct Store {
    conns: Vec<Connection>,
    by_request: HashMap<String, usize>,
    entries: VecDeque<LogEntry>,
    capacity: usize,
    evicted: usize,
}

impl Default for Store {
    fn default() -> Self {
        Store::with_capacity(DEFAULT_CAPACITY)
    }
}

impl Store {
    pub fn with_capacity(capacity: usize) -> Self {
        Store {
            conns: Vec::new(),
            by_request: HashMap::new(),
            entries: VecDeque::new(),
            capacity: capacity.max(1),
            evicted: 0,
        }
    }

    pub fn connections(&self) -> &[Connection] {
        &self.conns
    }

    pub fn entries(&self) -> &VecDeque<LogEntry> {
        &self.entries
    }

    /// Entries dropped because the log reached its capacity.
    pub fn evicted(&self) -> usize {
        self.evicted
    }

    pub fn apply(&mut self, event: Event) {
        let at = now_ms();
        match event {
            Event::Created { request_id, url } => {
                if let Some(&id) = self.by_request.get(&request_id) {
                    self.conns[id].url = url;
                } else {
                    self.insert(request_id, url, ConnState::Connecting, at);
                }
            }
            Event::HandshakeRequest {
                request_id,
                headers,
            } => {
                let id = self.conn_index(&request_id, at);
                self.conns[id].request_headers = headers;
            }
            Event::HandshakeResponse {
                request_id,
                status,
                headers,
            } => {
                let id = self.conn_index(&request_id, at);
                let conn = &mut self.conns[id];
                conn.status = Some(status);
                conn.response_headers = headers;
                // 200 is a WebSocket over HTTP/2 (RFC 8441).
                if status == 101 || status == 200 {
                    conn.state = ConnState::Open;
                    conn.opened_at = Some(at);
                } else {
                    conn.state = ConnState::Error;
                    conn.error = Some(format!("handshake returned HTTP {status}"));
                }
            }
            Event::Frame {
                request_id,
                dir,
                opcode,
                payload,
            } => {
                let id = self.conn_index(&request_id, at);
                let conn = &mut self.conns[id];
                conn.messages += 1;
                // A frame proves the socket is open, whatever was inferred before it:
                // the capture closes sockets itself when their document goes away.
                if conn.state != ConnState::Open {
                    conn.state = ConnState::Open;
                    conn.opened_at.get_or_insert(at);
                    conn.closed_at = None;
                }
                let size = payload_size(opcode, &payload);
                self.push(LogEntry {
                    conn: Some(id),
                    at,
                    kind: EntryKind::Frame {
                        dir,
                        opcode,
                        size,
                        payload,
                    },
                });
            }
            Event::FrameError {
                request_id,
                message,
            } => {
                let id = self.conn_index(&request_id, at);
                self.conns[id].error = Some(message.clone());
                self.push(LogEntry {
                    conn: Some(id),
                    at,
                    kind: EntryKind::Error { message },
                });
            }
            Event::Closed { request_id } => {
                let id = self.conn_index(&request_id, at);
                let conn = &mut self.conns[id];
                if conn.state != ConnState::Error {
                    conn.state = ConnState::Closed;
                }
                conn.closed_at = Some(at);
            }
            Event::Fault {
                url,
                dir,
                rule,
                action,
                size,
                preview,
            } => {
                let conn = self.live_conn_for_url(&url);
                self.push(LogEntry {
                    conn,
                    at,
                    kind: EntryKind::Fault {
                        dir,
                        rule,
                        action,
                        size,
                        preview,
                    },
                });
            }
            Event::RuleError { rule, message } => self.push(LogEntry {
                conn: None,
                at,
                kind: EntryKind::Error {
                    message: format!("rule #{rule}: {message}"),
                },
            }),
        }
    }

    /// Clears the log and closed connections; open connections stay listed with a zero count.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.evicted = 0;
        self.conns
            .retain(|c| matches!(c.state, ConnState::Connecting | ConnState::Open));
        self.by_request.clear();
        for (id, conn) in self.conns.iter_mut().enumerate() {
            conn.id = id;
            conn.messages = 0;
            self.by_request.insert(conn.request_id.clone(), id);
        }
    }

    pub fn export(&self) -> Value {
        json!({
            "exported_at_ms": now_ms(),
            "evicted_entries": self.evicted,
            "connections": self.conns,
            "entries": self.entries,
        })
    }

    fn insert(&mut self, request_id: String, url: String, state: ConnState, at: f64) -> usize {
        let id = self.conns.len();
        self.by_request.insert(request_id.clone(), id);
        self.conns.push(Connection {
            id,
            request_id,
            url,
            state,
            created_at: at,
            opened_at: (state == ConnState::Open).then_some(at),
            closed_at: None,
            status: None,
            request_headers: Default::default(),
            response_headers: Default::default(),
            messages: 0,
            error: None,
        });
        id
    }

    /// Events can arrive for a socket created before the tool attached to its target.
    fn conn_index(&mut self, request_id: &str, at: f64) -> usize {
        match self.by_request.get(request_id) {
            Some(&id) => id,
            None => self.insert(
                request_id.to_string(),
                "(opened before capture)".into(),
                ConnState::Open,
                at,
            ),
        }
    }

    fn live_conn_for_url(&self, url: &str) -> Option<usize> {
        let mut same_url = self.conns.iter().rev().filter(|c| c.url == url);
        let latest = same_url.clone().next().map(|c| c.id);
        same_url
            .find(|c| matches!(c.state, ConnState::Connecting | ConnState::Open))
            .map(|c| c.id)
            .or(latest)
    }

    fn push(&mut self, entry: LogEntry) {
        if self.entries.len() >= self.capacity {
            self.entries.pop_front();
            self.evicted += 1;
        }
        self.entries.push_back(entry);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Direction;

    fn frame(id: &str, dir: Direction, payload: &str) -> Event {
        Event::Frame {
            request_id: id.into(),
            dir,
            opcode: 1,
            payload: payload.into(),
        }
    }

    #[test]
    fn tracks_connection_lifecycle_and_frames() {
        let mut s = Store::default();
        s.apply(Event::Created {
            request_id: "1".into(),
            url: "ws://a/ws".into(),
        });
        s.apply(Event::HandshakeResponse {
            request_id: "1".into(),
            status: 101,
            headers: Default::default(),
        });
        s.apply(frame("1", Direction::Up, "hi"));
        s.apply(frame("1", Direction::Down, "hi"));
        s.apply(Event::Closed {
            request_id: "1".into(),
        });

        let c = &s.connections()[0];
        assert_eq!(c.state, ConnState::Closed);
        assert_eq!(c.messages, 2);
        assert!(c.opened_at.is_some() && c.closed_at.is_some());
        assert_eq!(s.entries().len(), 2);
    }

    #[test]
    fn fault_attaches_to_open_connection_with_same_url() {
        let mut s = Store::default();
        for id in ["1", "2"] {
            s.apply(Event::Created {
                request_id: id.into(),
                url: "ws://a/ws".into(),
            });
        }
        s.apply(Event::Closed {
            request_id: "2".into(),
        });
        s.apply(Event::Fault {
            url: "ws://a/ws".into(),
            dir: Direction::Up,
            rule: 1,
            action: "drop".into(),
            size: 2,
            preview: "hi".into(),
        });
        assert_eq!(s.entries()[0].conn, Some(0));
    }

    #[test]
    fn http2_handshake_opens_and_frames_reopen_a_closed_socket() {
        let mut s = Store::default();
        s.apply(Event::Created {
            request_id: "1".into(),
            url: "wss://h/ws".into(),
        });
        s.apply(Event::HandshakeResponse {
            request_id: "1".into(),
            status: 200,
            headers: Default::default(),
        });
        assert_eq!(s.connections()[0].state, ConnState::Open);
        s.apply(Event::Closed {
            request_id: "1".into(),
        });
        s.apply(frame("1", Direction::Down, "still here"));
        let conn = &s.connections()[0];
        assert_eq!((conn.state, conn.closed_at), (ConnState::Open, None));
    }

    #[test]
    fn capacity_evicts_oldest() {
        let mut s = Store::with_capacity(2);
        for p in ["a", "b", "c"] {
            s.apply(frame("1", Direction::Up, p));
        }
        assert_eq!(s.evicted(), 1);
        assert_eq!(s.entries()[0].text(), "b");
    }

    #[test]
    fn clear_keeps_open_connections_reindexed() {
        let mut s = Store::default();
        s.apply(Event::Created {
            request_id: "old".into(),
            url: "ws://a".into(),
        });
        s.apply(Event::Closed {
            request_id: "old".into(),
        });
        s.apply(frame("live", Direction::Up, "x"));
        s.clear();
        assert_eq!(s.connections().len(), 1);
        assert_eq!(s.connections()[0].id, 0);
        s.apply(frame("live", Direction::Down, "y"));
        assert_eq!(s.connections().len(), 1);
        assert_eq!(s.entries()[0].conn, Some(0));
    }

    #[test]
    fn binary_size_from_base64() {
        assert_eq!(payload_size(2, "AAEC"), 3);
        assert_eq!(payload_size(2, "AAE="), 2);
    }
}
