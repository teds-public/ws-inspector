use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};
use wsi_core::{Direction, Event, Headers, Rule};

use crate::cdp::{Cdp, CdpEvent};
use crate::inject;

const MAX_PREVIEW_CHARS: usize = 200;

pub(crate) fn auto_attach_params() -> Value {
    json!({ "autoAttach": true, "waitForDebuggerOnStart": true, "flatten": true })
}

#[derive(Default)]
struct PageSession {
    script_id: Option<String>,
    /// Default (main world) execution contexts, one per frame in this target.
    contexts: HashSet<i64>,
}

struct Capture {
    cdp: Arc<Cdp>,
    out: mpsc::UnboundedSender<Event>,
    pages: HashMap<String, PageSession>,
    /// Open sockets per session. Chrome sends no `webSocketClosed` when the document that
    /// owns a socket goes away, so the capture closes them itself.
    sockets: HashMap<String, HashSet<String>>,
    rules: Vec<Rule>,
}

pub(crate) async fn run(
    cdp: Arc<Cdp>,
    mut cdp_events: mpsc::UnboundedReceiver<CdpEvent>,
    out: mpsc::UnboundedSender<Event>,
    mut rules: watch::Receiver<Vec<Rule>>,
) {
    let initial_rules = rules.borrow_and_update().clone();
    let mut capture = Capture {
        cdp,
        out,
        pages: HashMap::new(),
        sockets: HashMap::new(),
        rules: initial_rules,
    };
    loop {
        tokio::select! {
            event = cdp_events.recv() => match event {
                Some(event) => capture.handle(event).await,
                None => break,
            },
            changed = rules.changed() => {
                if changed.is_err() {
                    break;
                }
                let latest = rules.borrow_and_update().clone();
                capture.update_rules(latest).await;
            }
        }
    }
    tracing::debug!("capture loop ended");
}

impl Capture {
    async fn handle(&mut self, event: CdpEvent) {
        let CdpEvent {
            method,
            params,
            session_id,
        } = event;
        let session = session_id.as_deref();
        match method.as_str() {
            "Target.attachedToTarget" => self.attached(&params).await,
            "Target.detachedFromTarget" => {
                if let Some(id) = str_at(&params, "/sessionId") {
                    self.pages.remove(id);
                    self.close_sockets(id);
                }
            }
            "Page.frameNavigated" => {
                // Events of one session arrive in order, so every socket seen so far
                // belongs to the document this navigation replaced.
                let main_frame = params.pointer("/frame/parentId").is_none();
                if let (true, Some(session)) = (main_frame, session) {
                    self.close_sockets(session);
                }
            }
            "Runtime.executionContextCreated" => {
                let is_default = params
                    .pointer("/context/auxData/isDefault")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if let (true, Some(id), Some(page)) = (
                    is_default,
                    params.pointer("/context/id").and_then(Value::as_i64),
                    session.and_then(|s| self.pages.get_mut(s)),
                ) {
                    page.contexts.insert(id);
                }
            }
            "Runtime.executionContextDestroyed" => {
                if let (Some(id), Some(page)) = (
                    params.get("executionContextId").and_then(Value::as_i64),
                    session.and_then(|s| self.pages.get_mut(s)),
                ) {
                    page.contexts.remove(&id);
                }
            }
            "Runtime.executionContextsCleared" => {
                if let Some(page) = session.and_then(|s| self.pages.get_mut(s)) {
                    page.contexts.clear();
                }
            }
            "Runtime.bindingCalled" => {
                if str_at(&params, "/name") == Some(inject::BINDING)
                    && let Some(payload) = str_at(&params, "/payload")
                    && let Some(event) = report_event(payload)
                {
                    self.emit(event);
                }
            }
            m if m.starts_with("Network.webSocket") => {
                if let Some(event) = network_event(m, &params) {
                    self.track(session, &event);
                    self.emit(event);
                }
            }
            _ => {}
        }
    }

    async fn attached(&mut self, params: &Value) {
        let Some(session_id) = str_at(params, "/sessionId") else {
            return;
        };
        let session = Some(session_id);
        let kind = str_at(params, "/targetInfo/type").unwrap_or_default();
        match kind {
            "page" | "iframe" => {
                self.pages
                    .insert(session_id.to_string(), PageSession::default());
                self.call("Network.enable", json!({}), session).await;
                self.call("Page.enable", json!({}), session).await;
                self.call("Runtime.enable", json!({}), session).await;
                self.call(
                    "Runtime.addBinding",
                    json!({ "name": inject::BINDING }),
                    session,
                )
                .await;
                let source = inject::script(&self.rules);
                let script_id = self
                    .call(
                        "Page.addScriptToEvaluateOnNewDocument",
                        json!({ "source": source, "runImmediately": true }),
                        session,
                    )
                    .await
                    .and_then(|r| str_at(&r, "/identifier").map(String::from));
                if let Some(page) = self.pages.get_mut(session_id) {
                    page.script_id = script_id;
                }
                self.call("Target.setAutoAttach", auto_attach_params(), session)
                    .await;
            }
            // Workers get capture but not rule injection.
            "worker" | "shared_worker" | "service_worker" => {
                self.call("Network.enable", json!({}), session).await;
                self.call("Target.setAutoAttach", auto_attach_params(), session)
                    .await;
            }
            _ => {}
        }
        let waiting = params
            .get("waitingForDebugger")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if waiting {
            self.call("Runtime.runIfWaitingForDebugger", json!({}), session)
                .await;
        }
    }

    async fn update_rules(&mut self, rules: Vec<Rule>) {
        self.rules = rules;
        let source = inject::script(&self.rules);
        let expression = inject::set_rules_expression(&self.rules);
        let sessions: Vec<String> = self.pages.keys().cloned().collect();
        for session_id in sessions {
            let session = Some(session_id.as_str());
            let Some(page) = self.pages.get(&session_id) else {
                continue;
            };
            let old_script = page.script_id.clone();
            let contexts: Vec<i64> = page.contexts.iter().copied().collect();

            if let Some(identifier) = old_script {
                self.call(
                    "Page.removeScriptToEvaluateOnNewDocument",
                    json!({ "identifier": identifier }),
                    session,
                )
                .await;
            }
            let new_script = self
                .call(
                    "Page.addScriptToEvaluateOnNewDocument",
                    json!({ "source": source }),
                    session,
                )
                .await
                .and_then(|r| str_at(&r, "/identifier").map(String::from));
            if let Some(page) = self.pages.get_mut(&session_id) {
                page.script_id = new_script;
            }
            for context in contexts {
                self.call(
                    "Runtime.evaluate",
                    json!({ "expression": expression, "contextId": context }),
                    session,
                )
                .await;
            }
        }
    }

    /// Setup calls are best effort: a target can disappear between attach and setup.
    async fn call(&self, method: &str, params: Value, session: Option<&str>) -> Option<Value> {
        match self.cdp.call(method, params, session).await {
            Ok(result) => Some(result),
            Err(e) => {
                tracing::debug!(%e, session, "CDP call failed");
                None
            }
        }
    }

    fn track(&mut self, session: Option<&str>, event: &Event) {
        let key = session.unwrap_or_default();
        match event {
            Event::Created { request_id, .. } => {
                self.sockets
                    .entry(key.to_string())
                    .or_default()
                    .insert(request_id.clone());
            }
            Event::Closed { request_id } => {
                if let Some(ids) = self.sockets.get_mut(key) {
                    ids.remove(request_id);
                }
            }
            _ => {}
        }
    }

    fn close_sockets(&mut self, session: &str) {
        for request_id in self.sockets.remove(session).unwrap_or_default() {
            self.emit(Event::Closed { request_id });
        }
    }

    fn emit(&self, event: Event) {
        // The receiver goes away only when the app is shutting down.
        self.out.send(event).ok();
    }
}

fn str_at<'a>(value: &'a Value, pointer: &str) -> Option<&'a str> {
    value.pointer(pointer).and_then(Value::as_str)
}

fn headers(value: Option<&Value>) -> Headers {
    value
        .and_then(Value::as_object)
        .map(|map| {
            map.iter()
                .map(|(k, v)| {
                    let v = v.as_str().map_or_else(|| v.to_string(), String::from);
                    (k.clone(), v)
                })
                .collect()
        })
        .unwrap_or_default()
}

fn network_event(method: &str, p: &Value) -> Option<Event> {
    let request_id = str_at(p, "/requestId")?.to_string();
    let event = match method {
        "Network.webSocketCreated" => Event::Created {
            request_id,
            url: str_at(p, "/url")?.to_string(),
        },
        "Network.webSocketWillSendHandshakeRequest" => Event::HandshakeRequest {
            request_id,
            headers: headers(p.pointer("/request/headers")),
        },
        "Network.webSocketHandshakeResponseReceived" => Event::HandshakeResponse {
            request_id,
            status: p
                .pointer("/response/status")
                .and_then(Value::as_u64)
                .and_then(|s| u16::try_from(s).ok())
                .unwrap_or(0),
            headers: headers(p.pointer("/response/headers")),
        },
        "Network.webSocketFrameSent" | "Network.webSocketFrameReceived" => Event::Frame {
            request_id,
            dir: if method.ends_with("Sent") {
                Direction::Up
            } else {
                Direction::Down
            },
            opcode: p
                .pointer("/response/opcode")
                .and_then(Value::as_u64)
                .and_then(|o| u8::try_from(o).ok())
                .unwrap_or(wsi_core::OPCODE_TEXT),
            payload: str_at(p, "/response/payloadData")
                .unwrap_or_default()
                .to_string(),
        },
        "Network.webSocketFrameError" => Event::FrameError {
            request_id,
            message: str_at(p, "/errorMessage")
                .unwrap_or("frame error")
                .to_string(),
        },
        "Network.webSocketClosed" => Event::Closed { request_id },
        _ => return None,
    };
    Some(event)
}

/// Parses a report from the injected script. The page can call the binding too, so
/// treat the payload as untrusted and bound what it can put in the log.
fn report_event(payload: &str) -> Option<Event> {
    let v: Value = serde_json::from_str(payload).ok()?;
    let rule = v.get("rule").and_then(Value::as_u64)?;
    let text = |key: &str| {
        v.get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .chars()
            .take(MAX_PREVIEW_CHARS)
            .collect::<String>()
    };
    match str_at(&v, "/kind")? {
        "fault" => Some(Event::Fault {
            url: text("url"),
            dir: match str_at(&v, "/dir")? {
                "up" => Direction::Up,
                "down" => Direction::Down,
                _ => return None,
            },
            rule,
            action: text("action"),
            size: v
                .get("size")
                .and_then(Value::as_u64)
                .and_then(|s| usize::try_from(s).ok())
                .unwrap_or(0),
            preview: text("preview"),
        }),
        "rule_error" => Some(Event::RuleError {
            rule,
            message: text("message"),
        }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_events_map_direction_and_opcode() {
        let p = json!({ "requestId": "7", "response": { "opcode": 2, "payloadData": "AAE=" } });
        let Some(Event::Frame {
            dir,
            opcode,
            payload,
            ..
        }) = network_event("Network.webSocketFrameReceived", &p)
        else {
            panic!("expected a frame");
        };
        assert_eq!(
            (dir, opcode, payload.as_str()),
            (Direction::Down, 2, "AAE=")
        );
    }

    #[test]
    fn report_is_bounded_and_validated() {
        let long = "x".repeat(1000);
        let payload = json!({ "kind": "fault", "rule": 3, "dir": "up", "action": "drop", "url": "ws://a", "size": 5, "preview": long }).to_string();
        let Some(Event::Fault { preview, rule, .. }) = report_event(&payload) else {
            panic!("expected a fault");
        };
        assert_eq!((preview.len(), rule), (MAX_PREVIEW_CHARS, 3));
        assert!(report_event(r#"{"kind":"fault","rule":1,"dir":"sideways"}"#).is_none());
        assert!(report_event("not json").is_none());
    }
}
