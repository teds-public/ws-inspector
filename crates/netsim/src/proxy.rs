use std::collections::BTreeMap;
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use rand::Rng;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::{Instant, sleep_until};

use crate::config::{DirParams, NetConfig};

const MAX_HEAD: usize = 64 * 1024;
const READ_CHUNK: usize = 16 * 1024;
const PACED_SLICE: usize = 4 * 1024;
const QUEUE_CHUNKS: usize = 64;

/// Live settings shared by the proxy and the UI. Changes reach open tunnels immediately.
pub struct NetControl {
    config: watch::Sender<NetConfig>,
    stall: watch::Sender<Option<Instant>>,
    cut: watch::Sender<u64>,
    tunnels: Mutex<BTreeMap<u64, Arc<TunnelStats>>>,
    next_id: AtomicU64,
}

struct TunnelStats {
    target: String,
    up_bytes: AtomicU64,
    down_bytes: AtomicU64,
}

#[derive(Debug, Clone)]
pub struct TunnelSnapshot {
    pub target: String,
    pub up_bytes: u64,
    pub down_bytes: u64,
}

impl NetControl {
    pub fn new() -> Arc<Self> {
        Arc::new(NetControl {
            config: watch::Sender::new(NetConfig::default()),
            stall: watch::Sender::new(None),
            cut: watch::Sender::new(0),
            tunnels: Mutex::default(),
            next_id: AtomicU64::new(1),
        })
    }

    pub fn config(&self) -> NetConfig {
        self.config.borrow().clone()
    }

    pub fn set_config(&self, config: NetConfig) {
        self.config.send_replace(config);
    }

    /// Holds bytes on every targeted tunnel for `duration`.
    pub fn stall_for(&self, duration: Duration) {
        self.stall.send_replace(Some(Instant::now() + duration));
    }

    pub fn stall_remaining(&self) -> Option<Duration> {
        let until = (*self.stall.borrow())?;
        until
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
    }

    /// Closes every open tunnel the host filter targets.
    pub fn cut(&self) {
        self.cut.send_modify(|generation| *generation += 1);
    }

    pub fn tunnels(&self) -> Vec<TunnelSnapshot> {
        self.registry()
            .values()
            .map(|t| TunnelSnapshot {
                target: t.target.clone(),
                up_bytes: t.up_bytes.load(Ordering::Relaxed),
                down_bytes: t.down_bytes.load(Ordering::Relaxed),
            })
            .collect()
    }

    fn registry(&self) -> std::sync::MutexGuard<'_, BTreeMap<u64, Arc<TunnelStats>>> {
        self.tunnels.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

struct Registration {
    control: Arc<NetControl>,
    id: u64,
    stats: Arc<TunnelStats>,
}

impl Registration {
    fn new(control: &Arc<NetControl>, target: String) -> Self {
        let id = control.next_id.fetch_add(1, Ordering::Relaxed);
        let stats = Arc::new(TunnelStats {
            target,
            up_bytes: AtomicU64::new(0),
            down_bytes: AtomicU64::new(0),
        });
        control.registry().insert(id, stats.clone());
        Registration {
            control: control.clone(),
            id,
            stats,
        }
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        self.control.registry().remove(&self.id);
    }
}

/// HTTP proxy on 127.0.0.1 that tunnels `CONNECT` and plain `http://` requests without
/// decrypting them, delaying and pacing the bytes per `NetControl`.
pub struct Proxy {
    addr: SocketAddr,
    task: JoinHandle<()>,
}

impl Proxy {
    pub async fn start(control: Arc<NetControl>) -> io::Result<Proxy> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let addr = listener.local_addr()?;
        let task = tokio::spawn(accept_loop(listener, control));
        Ok(Proxy { addr, task })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Stops accepting, closes every tunnel and releases the port.
    pub async fn shutdown(&mut self) {
        self.task.abort();
        if let Err(e) = (&mut self.task).await
            && !e.is_cancelled()
        {
            tracing::error!(%e, "proxy task failed");
        }
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn accept_loop(listener: TcpListener, control: Arc<NetControl>) {
    let mut tunnels = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((socket, _)) => {
                    tunnels.spawn(handle_client(socket, control.clone()));
                }
                Err(e) => {
                    tracing::warn!(%e, "proxy accept failed");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            },
            Some(done) = tunnels.join_next(), if !tunnels.is_empty() => {
                if let Ok(Err(e)) = done {
                    tracing::debug!(%e, "tunnel ended with an error");
                }
            }
        }
    }
}

struct Request {
    method: String,
    target: String,
    version: String,
    headers: Vec<(String, String)>,
}

async fn handle_client(mut client: TcpStream, control: Arc<NetControl>) -> io::Result<()> {
    client.set_nodelay(true)?;
    let (head, rest) = read_head(&mut client).await?;
    let req = parse_request(&head)?;

    if req.method.eq_ignore_ascii_case("CONNECT") {
        let (host, port) = split_authority(&req.target, 443)
            .ok_or_else(|| invalid(format!("bad CONNECT target {:?}", req.target)))?;
        let server = connect_or_502(&mut client, &host, port).await?;
        client
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await?;
        return tunnel(client, server, rest, host, port, control).await;
    }

    let Some(after_scheme) = req.target.strip_prefix("http://") else {
        client
            .write_all(
                b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await?;
        return Err(invalid(format!(
            "unsupported proxy target {:?}",
            req.target
        )));
    };
    let (authority, path) = match after_scheme.find('/') {
        Some(i) => after_scheme.split_at(i),
        None => (after_scheme, "/"),
    };
    let (host, port) = split_authority(authority, 80)
        .ok_or_else(|| invalid(format!("bad request target {:?}", req.target)))?;
    let server = connect_or_502(&mut client, &host, port).await?;

    // The tunnel is pinned to one origin, so a non-upgrade request must not let the
    // browser reuse this proxy connection for a different host.
    let upgrade = req
        .headers
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("upgrade"));
    let mut out = format!("{} {} {}\r\n", req.method, path, req.version);
    for (name, value) in &req.headers {
        let drop_always = name.eq_ignore_ascii_case("proxy-connection")
            || name.eq_ignore_ascii_case("proxy-authorization");
        let drop_unless_upgrade =
            name.eq_ignore_ascii_case("connection") || name.eq_ignore_ascii_case("keep-alive");
        if drop_always || (!upgrade && drop_unless_upgrade) {
            continue;
        }
        out.push_str(&format!("{name}: {value}\r\n"));
    }
    if !upgrade {
        out.push_str("Connection: close\r\n");
    }
    out.push_str("\r\n");
    let mut initial = out.into_bytes();
    initial.extend_from_slice(&rest);
    tunnel(client, server, initial, host, port, control).await
}

async fn connect_or_502(client: &mut TcpStream, host: &str, port: u16) -> io::Result<TcpStream> {
    match TcpStream::connect((host, port)).await {
        Ok(server) => {
            server.set_nodelay(true)?;
            Ok(server)
        }
        Err(e) => {
            client
                .write_all(
                    b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await?;
            Err(e)
        }
    }
}

async fn read_head(stream: &mut TcpStream) -> io::Result<(Vec<u8>, Vec<u8>)> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 4096];
    loop {
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "client closed before sending a request",
            ));
        }
        let search_from = buf.len().saturating_sub(3);
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf[search_from..].windows(4).position(|w| w == b"\r\n\r\n") {
            let rest = buf.split_off(search_from + pos + 4);
            return Ok((buf, rest));
        }
        if buf.len() > MAX_HEAD {
            return Err(invalid("request head too large".into()));
        }
    }
}

fn parse_request(head: &[u8]) -> io::Result<Request> {
    let text =
        std::str::from_utf8(head).map_err(|_| invalid("request head is not UTF-8".into()))?;
    let mut lines = text.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split(' ');
    let (Some(method), Some(target), Some(version)) = (parts.next(), parts.next(), parts.next())
    else {
        return Err(invalid(format!("bad request line {request_line:?}")));
    };
    let headers = lines
        .filter(|l| !l.is_empty())
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect();
    Ok(Request {
        method: method.to_string(),
        target: target.to_string(),
        version: version.to_string(),
        headers,
    })
}

fn split_authority(authority: &str, default_port: u16) -> Option<(String, u16)> {
    if let Some(v6) = authority.strip_prefix('[') {
        let (host, after) = v6.split_once(']')?;
        let port = match after.strip_prefix(':') {
            Some(p) => p.parse().ok()?,
            None if after.is_empty() => default_port,
            None => return None,
        };
        return Some((host.to_string(), port));
    }
    match authority.rsplit_once(':') {
        Some((host, port)) if !host.is_empty() => Some((host.to_string(), port.parse().ok()?)),
        Some(_) => None,
        None if authority.is_empty() => None,
        None => Some((authority.to_string(), default_port)),
    }
}

fn invalid(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[derive(Clone, Copy)]
enum Dir {
    Up,
    Down,
}

#[derive(Clone)]
struct Link {
    control: Arc<NetControl>,
    host: Arc<str>,
    port: u16,
    stats: Arc<TunnelStats>,
}

impl Link {
    fn targeted(&self) -> bool {
        self.control.config.borrow().targets(&self.host, self.port)
    }

    fn params(&self, dir: Dir) -> Option<DirParams> {
        let cfg = self.control.config.borrow();
        (cfg.enabled && cfg.targets(&self.host, self.port)).then(|| match dir {
            Dir::Up => cfg.up,
            Dir::Down => cfg.down,
        })
    }

    fn count(&self, dir: Dir, bytes: usize) {
        let counter = match dir {
            Dir::Up => &self.stats.up_bytes,
            Dir::Down => &self.stats.down_bytes,
        };
        counter.fetch_add(bytes as u64, Ordering::Relaxed);
    }

    async fn wait_while_stalled(&self, stall: &mut watch::Receiver<Option<Instant>>) {
        loop {
            let until = *stall.borrow_and_update();
            match until {
                Some(t) if t > Instant::now() && self.targeted() => {
                    tokio::select! {
                        () = sleep_until(t) => {}
                        changed = stall.changed() => if changed.is_err() { return },
                    }
                }
                _ => return,
            }
        }
    }

    async fn cut_requested(&self, cut: &mut watch::Receiver<u64>) {
        loop {
            if cut.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
            if self.targeted() {
                return;
            }
        }
    }
}

async fn tunnel(
    client: TcpStream,
    server: TcpStream,
    initial_up: Vec<u8>,
    host: String,
    port: u16,
    control: Arc<NetControl>,
) -> io::Result<()> {
    let registration = Registration::new(&control, format!("{host}:{port}"));
    let link = Link {
        control: control.clone(),
        host: host.into(),
        port,
        stats: registration.stats.clone(),
    };
    let mut cut = control.cut.subscribe();
    let (client_read, client_write) = client.into_split();
    let (server_read, server_write) = server.into_split();
    let both = async {
        let (up, down) = tokio::join!(
            pipe(client_read, server_write, Dir::Up, initial_up, link.clone()),
            pipe(
                server_read,
                client_write,
                Dir::Down,
                Vec::new(),
                link.clone()
            ),
        );
        up.and(down)
    };
    tokio::select! {
        result = both => result,
        () = link.cut_requested(&mut cut) => Ok(()),
    }
}

/// One direction: the reader stamps each chunk with a delivery time, the writer holds it
/// until then. Delivery times never decrease, so bytes are never reordered.
async fn pipe(
    from: OwnedReadHalf,
    to: OwnedWriteHalf,
    dir: Dir,
    initial: Vec<u8>,
    link: Link,
) -> io::Result<()> {
    let (tx, rx) = mpsc::channel(QUEUE_CHUNKS);
    let (read, write) = tokio::join!(
        read_side(from, tx, dir, initial, link.clone()),
        write_side(to, rx, dir, link),
    );
    read.and(write)
}

async fn read_side(
    mut from: OwnedReadHalf,
    tx: mpsc::Sender<(Instant, Vec<u8>)>,
    dir: Dir,
    initial: Vec<u8>,
    link: Link,
) -> io::Result<()> {
    let mut schedule = Schedule::default();
    if !initial.is_empty() {
        let at = schedule.next(link.params(dir));
        if tx.send((at, initial)).await.is_err() {
            return Ok(());
        }
    }
    let mut buf = vec![0u8; READ_CHUNK];
    loop {
        let n = from.read(&mut buf).await?;
        if n == 0 {
            return Ok(());
        }
        let at = schedule.next(link.params(dir));
        if tx.send((at, buf[..n].to_vec())).await.is_err() {
            return Ok(());
        }
    }
}

async fn write_side(
    mut to: OwnedWriteHalf,
    mut rx: mpsc::Receiver<(Instant, Vec<u8>)>,
    dir: Dir,
    link: Link,
) -> io::Result<()> {
    let mut stall = link.control.stall.subscribe();
    let mut pacer = Pacer::default();
    while let Some((at, data)) = rx.recv().await {
        sleep_until(at).await;
        link.wait_while_stalled(&mut stall).await;
        for slice in data.chunks(PACED_SLICE) {
            if let Some(rate) = link.params(dir).and_then(|p| p.bytes_per_sec()) {
                pacer.wait(slice.len(), rate).await;
            }
            to.write_all(slice).await?;
            link.count(dir, slice.len());
        }
    }
    to.shutdown().await
}

#[derive(Default)]
struct Schedule {
    last: Option<Instant>,
    consecutive_losses: u32,
}

impl Schedule {
    fn next(&mut self, params: Option<DirParams>) -> Instant {
        let mut at = Instant::now();
        if let Some(p) = params {
            let mut rng = rand::rng();
            at += Duration::from_millis(p.delay_ms);
            if p.jitter_ms > 0 {
                at += Duration::from_millis(rng.random_range(0..=p.jitter_ms));
            }
            if p.loss_pct > 0.0 && rng.random_bool((p.loss_pct / 100.0).clamp(0.0, 1.0)) {
                at += Duration::from_millis(retransmit_delay_ms(self.consecutive_losses));
                self.consecutive_losses += 1;
            } else {
                self.consecutive_losses = 0;
            }
        }
        if let Some(last) = self.last {
            at = at.max(last);
        }
        self.last = Some(at);
        at
    }
}

/// TCP-style backoff: 200, 400, 800, then 1000 ms for back-to-back losses.
fn retransmit_delay_ms(consecutive_losses: u32) -> u64 {
    (200u64 << consecutive_losses.min(3)).min(1000)
}

#[derive(Default)]
struct Pacer {
    free_at: Option<Instant>,
}

impl Pacer {
    async fn wait(&mut self, bytes: usize, bytes_per_sec: u64) {
        let now = Instant::now();
        let start = self.free_at.map_or(now, |t| t.max(now));
        let done = start + Duration::from_secs_f64(bytes as f64 / bytes_per_sec as f64);
        self.free_at = Some(done);
        sleep_until(done).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, BufReader};

    #[test]
    fn authority_parsing() {
        assert_eq!(
            split_authority("a.com:8443", 443),
            Some(("a.com".into(), 8443))
        );
        assert_eq!(split_authority("a.com", 80), Some(("a.com".into(), 80)));
        assert_eq!(
            split_authority("[::1]:9000", 443),
            Some(("::1".into(), 9000))
        );
        assert_eq!(split_authority("[::1]", 443), Some(("::1".into(), 443)));
        assert_eq!(split_authority(":80", 80), None);
        assert_eq!(split_authority("a.com:x", 80), None);
    }

    #[test]
    fn retransmit_backoff_is_capped() {
        let delays: Vec<u64> = (0..5).map(retransmit_delay_ms).collect();
        assert_eq!(delays, [200, 400, 800, 1000, 1000]);
    }

    #[test]
    fn schedule_never_goes_backwards() {
        let mut s = Schedule::default();
        let p = DirParams {
            jitter_ms: 200,
            loss_pct: 20.0,
            ..Default::default()
        };
        let mut prev = s.next(Some(p));
        for _ in 0..500 {
            let at = s.next(Some(p));
            assert!(at >= prev);
            prev = at;
        }
    }

    async fn echo_server() -> SocketAddr {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let (mut s, _) = listener.accept().await.unwrap();
                tokio::spawn(async move {
                    let (mut r, mut w) = s.split();
                    let _ = tokio::io::copy(&mut r, &mut w).await;
                });
            }
        });
        addr
    }

    async fn connect_via(proxy: SocketAddr, target: SocketAddr) -> BufReader<TcpStream> {
        let mut s = TcpStream::connect(proxy).await.unwrap();
        s.set_nodelay(true).unwrap();
        s.write_all(format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n\r\n").as_bytes())
            .await
            .unwrap();
        let mut s = BufReader::new(s);
        let mut line = String::new();
        s.read_line(&mut line).await.unwrap();
        assert!(line.starts_with("HTTP/1.1 200"), "{line}");
        s.read_line(&mut line).await.unwrap();
        s
    }

    async fn round_trip(s: &mut BufReader<TcpStream>, msg: &str) -> (String, Duration) {
        let start = Instant::now();
        s.get_mut()
            .write_all(format!("{msg}\n").as_bytes())
            .await
            .unwrap();
        let mut line = String::new();
        s.read_line(&mut line).await.unwrap();
        (line.trim_end().to_string(), start.elapsed())
    }

    async fn setup() -> (Arc<NetControl>, Proxy, BufReader<TcpStream>) {
        let echo = echo_server().await;
        let control = NetControl::new();
        let proxy = Proxy::start(control.clone()).await.unwrap();
        let conn = connect_via(proxy.addr(), echo).await;
        (control, proxy, conn)
    }

    #[tokio::test]
    async fn delay_adds_to_round_trip() {
        let (control, _proxy, mut conn) = setup().await;
        round_trip(&mut conn, "warm-up").await;
        let (_, base) = round_trip(&mut conn, "a").await;
        control.set_config(NetConfig {
            enabled: true,
            up: DirParams {
                delay_ms: 100,
                ..Default::default()
            },
            down: DirParams {
                delay_ms: 150,
                ..Default::default()
            },
            hosts: vec![],
        });
        let (reply, rtt) = round_trip(&mut conn, "b").await;
        assert_eq!(reply, "b");
        // Delays only add time, so the delayed round trip can never beat 250 ms.
        assert!(rtt >= Duration::from_millis(250), "{rtt:?}");
        assert!(
            rtt.saturating_sub(base) < Duration::from_millis(400),
            "{rtt:?} vs {base:?}"
        );
    }

    #[tokio::test]
    async fn jitter_and_loss_keep_order() {
        let (control, _proxy, conn) = setup().await;
        control.set_config(NetConfig {
            enabled: true,
            up: DirParams {
                jitter_ms: 50,
                loss_pct: 20.0,
                ..Default::default()
            },
            down: DirParams {
                jitter_ms: 50,
                loss_pct: 20.0,
                ..Default::default()
            },
            hosts: vec![],
        });
        let (r, mut w) = conn.into_inner().into_split();
        let writer = tokio::spawn(async move {
            for i in 0..100 {
                w.write_all(format!("{i}\n").as_bytes()).await.unwrap();
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            w
        });
        let mut lines = BufReader::new(r).lines();
        for expected in 0..100 {
            let line = lines.next_line().await.unwrap().unwrap();
            assert_eq!(line, expected.to_string());
        }
        writer.await.unwrap();
    }

    #[tokio::test]
    async fn bandwidth_limits_throughput() {
        let (control, _proxy, mut conn) = setup().await;
        control.set_config(NetConfig {
            enabled: true,
            up: DirParams {
                rate_kbit: 160,
                ..Default::default()
            },
            down: DirParams::default(),
            hosts: vec![],
        });
        let payload = "x".repeat(10_000);
        let (reply, rtt) = round_trip(&mut conn, &payload).await;
        assert_eq!(reply.len(), 10_000);
        // 10 001 bytes at 20 000 B/s is about 500 ms.
        assert!(rtt >= Duration::from_millis(450), "{rtt:?}");
        assert!(rtt < Duration::from_millis(900), "{rtt:?}");
    }

    #[tokio::test]
    async fn stall_holds_bytes_and_cut_closes() {
        let (control, _proxy, mut conn) = setup().await;
        control.stall_for(Duration::from_millis(400));
        let (_, rtt) = round_trip(&mut conn, "s").await;
        assert!(rtt >= Duration::from_millis(350), "{rtt:?}");
        assert_eq!(control.tunnels().len(), 1);

        control.cut();
        let mut line = String::new();
        let n = tokio::time::timeout(Duration::from_secs(2), conn.read_line(&mut line))
            .await
            .expect("tunnel was not closed")
            .unwrap_or(0);
        assert_eq!(n, 0);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(control.tunnels().is_empty());
    }

    #[tokio::test]
    async fn host_filter_limits_impairment() {
        let (control, _proxy, mut conn) = setup().await;
        control.set_config(NetConfig {
            enabled: true,
            up: DirParams {
                delay_ms: 300,
                ..Default::default()
            },
            down: DirParams::default(),
            hosts: vec!["example.invalid".into()],
        });
        let (_, rtt) = round_trip(&mut conn, "f").await;
        assert!(rtt < Duration::from_millis(200), "{rtt:?}");
    }

    #[tokio::test]
    async fn plain_http_request_is_rewritten_to_origin_form() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let origin = listener.local_addr().unwrap();
        let seen = tokio::spawn(async move {
            let (s, _) = listener.accept().await.unwrap();
            let mut s = BufReader::new(s);
            let mut head = String::new();
            loop {
                let mut line = String::new();
                s.read_line(&mut line).await.unwrap();
                if line == "\r\n" {
                    break;
                }
                head.push_str(&line);
            }
            s.get_mut()
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                .await
                .unwrap();
            head
        });

        let control = NetControl::new();
        let proxy = Proxy::start(control).await.unwrap();
        let mut c = TcpStream::connect(proxy.addr()).await.unwrap();
        c.write_all(
            format!(
                "GET http://{origin}/page?q=1 HTTP/1.1\r\nHost: {origin}\r\nProxy-Connection: keep-alive\r\nConnection: keep-alive\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .unwrap();
        let mut reply = String::new();
        c.read_to_string(&mut reply).await.unwrap();
        assert!(reply.ends_with("ok"));

        let head = seen.await.unwrap();
        assert!(head.starts_with("GET /page?q=1 HTTP/1.1\r\n"), "{head}");
        assert!(!head.to_ascii_lowercase().contains("proxy-connection"));
        assert!(head.contains("Connection: close"));
        assert!(!head.contains("keep-alive"));
    }

    #[tokio::test]
    async fn shutdown_releases_port() {
        let mut proxy = Proxy::start(NetControl::new()).await.unwrap();
        let addr = proxy.addr();
        proxy.shutdown().await;
        TcpListener::bind(addr).await.expect("port still in use");
    }
}
