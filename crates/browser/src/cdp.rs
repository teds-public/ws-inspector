use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message;

const CALL_TIMEOUT: Duration = Duration::from_secs(10);

type Reply = std::result::Result<Value, String>;
type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Reply>>>>;

#[derive(Debug, Clone)]
pub struct CdpEvent {
    pub method: String,
    pub params: Value,
    pub session_id: Option<String>,
}

/// Minimal Chrome DevTools Protocol client over one browser-level WebSocket, using
/// flattened sessions.
pub struct Cdp {
    out: mpsc::UnboundedSender<String>,
    pending: Pending,
    next_id: AtomicU64,
    reader: JoinHandle<()>,
    writer: JoinHandle<()>,
}

impl Cdp {
    pub async fn connect(url: &str) -> Result<(Arc<Cdp>, mpsc::UnboundedReceiver<CdpEvent>)> {
        let (socket, _) = tokio_tungstenite::connect_async(url).await?;
        let (mut sink, mut stream) = socket.split();
        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let pending: Pending = Arc::default();

        let writer = tokio::spawn(async move {
            while let Some(text) = out_rx.recv().await {
                if let Err(e) = sink.send(Message::text(text)).await {
                    tracing::debug!(%e, "CDP send failed");
                    break;
                }
            }
        });
        let reader_pending = pending.clone();
        let reader = tokio::spawn(async move {
            while let Some(message) = stream.next().await {
                let message = match message {
                    Ok(m) => m,
                    Err(e) => {
                        tracing::debug!(%e, "CDP connection error");
                        break;
                    }
                };
                let Message::Text(text) = message else {
                    continue;
                };
                match serde_json::from_str(text.as_str()) {
                    Ok(Value::Object(map)) => route(map, &reader_pending, &event_tx),
                    _ => tracing::warn!("ignoring a CDP message that is not a JSON object"),
                }
            }
            // Dropping the senders fails every call still waiting.
            reader_pending
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clear();
        });

        let cdp = Cdp {
            out: out_tx,
            pending,
            next_id: AtomicU64::new(1),
            reader,
            writer,
        };
        Ok((Arc::new(cdp), event_rx))
    }

    pub async fn call(&self, method: &str, params: Value, session: Option<&str>) -> Result<Value> {
        if self.reader.is_finished() {
            bail!("CDP connection closed");
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending().insert(id, tx);
        let mut message = json!({ "id": id, "method": method, "params": params });
        if let Some(session) = session {
            message["sessionId"] = json!(session);
        }
        if self.out.send(message.to_string()).is_err() {
            self.pending().remove(&id);
            bail!("CDP connection closed");
        }
        match tokio::time::timeout(CALL_TIMEOUT, rx).await {
            Ok(Ok(Ok(result))) => Ok(result),
            Ok(Ok(Err(e))) => Err(anyhow!("{method}: {e}")),
            Ok(Err(_)) => bail!("CDP connection closed during {method}"),
            Err(_) => {
                self.pending().remove(&id);
                bail!("{method} timed out")
            }
        }
    }

    fn pending(&self) -> std::sync::MutexGuard<'_, HashMap<u64, oneshot::Sender<Reply>>> {
        self.pending.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Drop for Cdp {
    fn drop(&mut self) {
        self.reader.abort();
        self.writer.abort();
    }
}

fn route(
    mut message: Map<String, Value>,
    pending: &Pending,
    events: &mpsc::UnboundedSender<CdpEvent>,
) {
    if let Some(id) = message.get("id").and_then(Value::as_u64) {
        let waiter = pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&id);
        let Some(waiter) = waiter else { return };
        let reply = match message.remove("error") {
            Some(error) => Err(error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("unknown CDP error")
                .to_string()),
            None => Ok(message.remove("result").unwrap_or(Value::Null)),
        };
        // The caller may have timed out and gone away.
        waiter.send(reply).ok();
        return;
    }
    let Some(Value::String(method)) = message.remove("method") else {
        return;
    };
    let event = CdpEvent {
        method,
        params: message.remove("params").unwrap_or(Value::Null),
        session_id: match message.remove("sessionId") {
            Some(Value::String(s)) => Some(s),
            _ => None,
        },
    };
    // No receiver means capture has stopped; there is nobody left to tell.
    events.send(event).ok();
}
