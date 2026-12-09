//! Test server: serves the RTT test page over HTTP(S) and echoes WebSocket messages on `/ws`.

use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};

use anyhow::Result;
use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio_tungstenite::tungstenite::Message;

const PAGE: &str = include_str!("../../test-page/index.html");
const MAX_HEAD: usize = 16 * 1024;

pub struct EchoServer {
    pub http: SocketAddr,
    pub https: Option<SocketAddr>,
    received: Arc<AtomicU64>,
    tasks: Vec<JoinHandle<()>>,
}

impl EchoServer {
    /// Binds 127.0.0.1. Port 0 picks a free port; `https_port: None` disables TLS.
    pub async fn start(http_port: u16, https_port: Option<u16>) -> Result<EchoServer> {
        let received = Arc::new(AtomicU64::new(0));
        let plain = TcpListener::bind(("127.0.0.1", http_port)).await?;
        let http = plain.local_addr()?;
        let mut tasks = vec![tokio::spawn(accept(plain, None, received.clone()))];
        let mut https = None;
        if let Some(port) = https_port {
            let tls = TcpListener::bind(("127.0.0.1", port)).await?;
            https = Some(tls.local_addr()?);
            let acceptor = self_signed_acceptor()?;
            tasks.push(tokio::spawn(accept(tls, Some(acceptor), received.clone())));
        }
        Ok(EchoServer {
            http,
            https,
            received,
            tasks,
        })
    }

    /// WebSocket data messages received across all connections.
    pub fn received(&self) -> u64 {
        self.received.load(Ordering::Relaxed)
    }
}

impl Drop for EchoServer {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

fn self_signed_acceptor() -> Result<TlsAcceptor> {
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".into(), "127.0.0.1".into()])?;
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(cert.key_pair.serialize_der()));
    let config = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![cert.cert.der().clone()], key)?;
    Ok(TlsAcceptor::from(Arc::new(config)))
}

async fn accept(listener: TcpListener, tls: Option<TlsAcceptor>, received: Arc<AtomicU64>) {
    loop {
        let socket = match listener.accept().await {
            Ok((socket, _)) => socket,
            Err(e) => {
                tracing::warn!(%e, "accept failed");
                continue;
            }
        };
        let tls = tls.clone();
        let received = received.clone();
        tokio::spawn(async move {
            let result = match tls {
                Some(acceptor) => match acceptor.accept(socket).await {
                    Ok(stream) => serve(stream, received).await,
                    Err(e) => Err(e.into()),
                },
                None => serve(socket, received).await,
            };
            if let Err(e) = result {
                tracing::debug!(%e, "connection ended with an error");
            }
        });
    }
}

async fn serve<S>(mut stream: S, received: Arc<AtomicU64>) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (bytes, head_len) = read_head(&mut stream).await?;
    let head = String::from_utf8_lossy(&bytes[..head_len]).to_ascii_lowercase();
    let path = head
        .lines()
        .next()
        .and_then(|l| l.split(' ').nth(1))
        .unwrap_or("/")
        .to_string();

    if head.contains("\r\nupgrade: websocket") {
        let socket = tokio_tungstenite::accept_async(Replay::new(bytes, stream)).await?;
        let (mut tx, mut rx) = socket.split();
        while let Some(message) = rx.next().await {
            match message? {
                m @ (Message::Text(_) | Message::Binary(_)) => {
                    received.fetch_add(1, Ordering::Relaxed);
                    tx.send(m).await?;
                }
                Message::Close(_) => break,
                _ => {}
            }
        }
        return Ok(());
    }

    let route = path.split('?').next().unwrap_or("/");
    let (status, content_type, body) = match route {
        "/" | "/index.html" => ("200 OK", "text/html; charset=utf-8", PAGE.to_string()),
        "/stats" => (
            "200 OK",
            "application/json",
            format!("{{\"received\":{}}}", received.load(Ordering::Relaxed)),
        ),
        _ => ("404 Not Found", "text/plain", "not found".to_string()),
    };
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\
         Cache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).await?;
    stream.shutdown().await?;
    Ok(())
}

/// Returns everything read so far and the length of the head within it.
async fn read_head<S: AsyncRead + Unpin>(stream: &mut S) -> Result<(Vec<u8>, usize)> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 2048];
    loop {
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            anyhow::bail!("connection closed before a request head");
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            return Ok((buf, pos + 4));
        }
        if buf.len() > MAX_HEAD {
            anyhow::bail!("request head too large");
        }
    }
}

/// Feeds bytes already read back to the WebSocket handshake before reading the socket.
struct Replay<S> {
    prefix: Vec<u8>,
    pos: usize,
    inner: S,
}

impl<S> Replay<S> {
    fn new(prefix: Vec<u8>, inner: S) -> Self {
        Replay {
            prefix,
            pos: 0,
            inner,
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Replay<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.pos < this.prefix.len() {
            let n = (this.prefix.len() - this.pos).min(buf.remaining());
            buf.put_slice(&this.prefix[this.pos..this.pos + n]);
            this.pos += n;
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut this.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Replay<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}
