//! JSON-RPC 2.0 over a Unix domain socket (newline-delimited).
//!
//! Original design. Every message is one JSON object per line, UTF-8:
//! - requests: `{"jsonrpc":"2.0","id":1,"method":"status","params":{...}}`
//! - responses: `{"jsonrpc":"2.0","id":1,"result":{...}}` or `{"...","error":{...}}`
//! - notifications: `{"jsonrpc":"2.0","method":"wallpaper.changed","params":{...}}`
//!
//! Method names, params and result shapes are part of Wallflux's public API and
//! are documented in `docs/ipc.md`. The transport here only frames them.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum IpcError {
    #[error("socket io: {0}")]
    Io(#[from] std::io::Error),
    #[error("protocol: {0}")]
    Protocol(String),
    #[error("remote error {code}: {message}")]
    Remote { code: i64, message: String },
    #[error("daemon unreachable at {0}")]
    Unreachable(PathBuf),
}

/// Well-known method names.
///
/// Only commands that need the running daemon are here: painting wallpapers,
/// the daemon's own state, and the light/dark override. Palette generation,
/// template rendering and configuration reads are local CLI work.
pub mod methods {
    pub const WALLPAPER_SET: &str = "wallpaper.set";
    pub const WALLPAPER_GET: &str = "wallpaper.get";
    pub const WALLPAPER_LIST: &str = "wallpaper.list";
    pub const WALLPAPER_TRANSITION: &str = "wallpaper.transition";
    pub const WALLPAPER_PREVIEW: &str = "wallpaper.preview";
    pub const WALLPAPER_PREVIEW_CLEAR: &str = "wallpaper.preview_clear";
    pub const THEME_GET: &str = "theme.get";
    pub const THEME_SET: &str = "theme.set";
    pub const STATUS: &str = "status";
    pub const CACHE_INFO: &str = "cache.info";
    pub const CACHE_CLEAR: &str = "cache.clear";
    pub const DAEMON_RELOAD: &str = "daemon.reload";
    pub const DAEMON_QUIT: &str = "daemon.quit";
    pub const EVENTS_SUBSCRIBE: &str = "events.subscribe";
    pub const PING: &str = "ping";
}

/// Well-known event (notification) names.
pub mod events {
    pub const WALLPAPER_CHANGED: &str = "wallpaper.changed";
    pub const PALETTE_CHANGED: &str = "palette.changed";
    pub const THEME_CHANGED: &str = "theme.changed";
    pub const ENGINE_STATUS_CHANGED: &str = "engine.status_changed";
    pub const PIPELINE_FAILED: &str = "pipeline.failed";
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Request {
    pub jsonrpc: String,
    pub id: Option<u64>,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Response {
    pub jsonrpc: String,
    pub id: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

impl Response {
    pub fn ok(id: Option<u64>, result: Value) -> Self {
        Self {
            jsonrpc: "2.0".into(),
            id,
            result: Some(result),
            error: None,
        }
    }

    pub fn err(id: Option<u64>, code: i64, message: impl Into<String>) -> Self {
        Self {
            jsonrpc: "2.0".into(),
            id,
            result: None,
            error: Some(RpcError {
                code,
                message: message.into(),
                data: None,
            }),
        }
    }

    /// Standard codes used by Wallflux (JSON-RPC compatible ranges).
    pub const METHOD_NOT_FOUND: i64 = -32601;
    pub const INVALID_PARAMS: i64 = -32602;
    pub const ENGINE_FAILED: i64 = -32000;
}

pub fn socket_path() -> PathBuf {
    if let Ok(dir) = std::env::var("XDG_RUNTIME_DIR") {
        if !dir.is_empty() {
            return PathBuf::from(dir).join("wallflux/wallflux.sock");
        }
    }
    // A pid-suffixed fallback could never be reached by a client (nor by the
    // readiness probe): every process computes a different path. Use a stable
    // per-user location instead.
    if let Ok(home) = std::env::var("HOME") {
        if !home.is_empty() {
            return PathBuf::from(home).join(".cache/wallflux/wallflux.sock");
        }
    }
    std::env::temp_dir().join("wallflux.sock")
}

/// True when a live daemon answers `ping` on the socket.
/// Longest request line accepted from a client (1 MiB). A wall of unterminated
/// bytes used to grow one `String` until the daemon ran out of memory.
const MAX_LINE: u64 = 1 << 20;
/// Events queued for one subscriber before it is dropped. A client that stops
/// reading used to accumulate every event forever in an unbounded channel.
const EVENT_QUEUE: usize = 256;
/// Idle request connections are closed after this long, so a buggy client
/// cannot pin one thread per connection indefinitely.
const CONNECTION_TIMEOUT: Duration = Duration::from_secs(300);
/// Client-side reply timeout. Must exceed the daemon's longest stage (a chain
/// includes palette generation and a template render pass), otherwise a slow
/// but successful chain would be reported as a transport error.
const REPLY_TIMEOUT: Duration = Duration::from_secs(60);

pub fn is_live(path: &Path) -> bool {
    let mut client = match Client::connect(path) {
        Ok(c) => c,
        Err(_) => return false,
    };
    client.call(methods::PING, Value::Null).is_ok()
}

// ---------------------------------------------------------------------------
// Client
// ---------------------------------------------------------------------------

/// Blocking JSON-RPC client. One connection per call; cheap for a local socket.
pub struct Client {
    /// Kept across calls: a fresh `BufReader` per call could buffer bytes past
    /// the first reply line and silently drop them.
    reader: BufReader<UnixStream>,
    writer: UnixStream,
    next_id: u64,
}

impl Client {
    pub fn connect(path: &Path) -> Result<Self, IpcError> {
        let stream =
            UnixStream::connect(path).map_err(|_| IpcError::Unreachable(path.to_path_buf()))?;
        stream.set_read_timeout(Some(REPLY_TIMEOUT))?;
        stream.set_write_timeout(Some(Duration::from_secs(10)))?;
        let writer = stream.try_clone()?;
        Ok(Self {
            reader: BufReader::new(stream),
            writer,
            next_id: 1,
        })
    }

    pub fn call(&mut self, method: &str, params: Value) -> Result<Value, IpcError> {
        let id = self.next_id;
        self.next_id += 1;
        let req = Request {
            jsonrpc: "2.0".into(),
            id: Some(id),
            method: method.into(),
            params,
        };
        let mut line =
            serde_json::to_string(&req).map_err(|e| IpcError::Protocol(e.to_string()))?;
        line.push('\n');
        self.writer.write_all(line.as_bytes())?;
        self.writer.flush()?;

        let mut out = String::new();
        self.reader.read_line(&mut out)?;
        if out.trim().is_empty() {
            return Err(IpcError::Protocol("empty reply".into()));
        }
        let resp: Response =
            serde_json::from_str(&out).map_err(|e| IpcError::Protocol(e.to_string()))?;
        if let Some(err) = resp.error {
            return Err(IpcError::Remote {
                code: err.code,
                message: err.message,
            });
        }
        Ok(resp.result.unwrap_or(Value::Null))
    }
}

// ---------------------------------------------------------------------------
// Server
// ---------------------------------------------------------------------------

/// In-process fan-out for event subscribers.
///
/// Each subscriber may carry a filter: `events --event wallpaper.changed` used
/// to be accepted and ignored, so the client received everything.
#[derive(Debug, Default)]
pub struct EventHub {
    subscribers: Mutex<Vec<(mpsc::SyncSender<String>, Vec<String>)>>,
}

/// Event names requested by an `events.subscribe` call (empty = all).
fn event_filter(params: &Value) -> Vec<String> {
    params
        .get("events")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

impl EventHub {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            subscribers: Mutex::new(Vec::new()),
        })
    }

    pub fn publish(self: &Arc<Self>, event: &str, params: Value) {
        let line = serde_json::to_string(&serde_json::json!({
            "jsonrpc": "2.0",
            "method": event,
            "params": params,
        }))
        .expect("event serializable");
        let mut subs = self.subscribers.lock().unwrap_or_else(|e| e.into_inner());
        subs.retain(|(tx, filter)| {
            if !filter.is_empty() && !filter.iter().any(|f| f == event) {
                return true; // subscribed to other events
            }
            // A subscriber that cannot keep up is dropped instead of growing the
            // queue without bound; its connection then ends and it can resubscribe.
            tx.try_send(line.clone()).is_ok()
        });
    }

    fn subscribe(&self, filter: Vec<String>) -> mpsc::Receiver<String> {
        let (tx, rx) = mpsc::sync_channel(EVENT_QUEUE);
        self.subscribers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((tx, filter));
        rx
    }
}

/// Request handler implemented by the daemon.
pub trait Handler: Send + Sync + 'static {
    fn handle(&self, method: &str, params: &Value) -> Result<Value, RpcError>;

    /// True once a request (or a signal) asked the daemon to stop. The server
    /// checks it after writing a reply so `daemon.quit` is answered before the
    /// process shuts down, and the accept loop can leave cleanly.
    fn stopping(&self) -> bool {
        false
    }

    /// Called exactly once after `stopping()` became true: stop external work
    /// (players), publish the final event and wake the accept loop. Must be
    /// idempotent.
    fn on_shutdown(&self) {}
}

/// Blocking multi-threaded server. Each connection gets a thread; each request on
/// that connection is answered in order. `events.subscribe` parks the connection
/// as a subscriber until it disconnects.
pub struct Server {
    listener: UnixListener,
}

impl Server {
    pub fn bind(path: &Path) -> Result<Self, IpcError> {
        if path.exists() {
            if is_live(path) {
                return Err(IpcError::Protocol(format!(
                    "another daemon owns {}",
                    path.display()
                )));
            }
            let _ = std::fs::remove_file(path);
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let listener = UnixListener::bind(path)?;
        Ok(Self { listener })
    }

    pub fn run<H: Handler>(self, handler: Arc<H>, hub: Arc<EventHub>) -> Result<(), IpcError> {
        loop {
            // A shutdown request wakes this loop with a throw-away connection
            // (see `Daemon::on_shutdown`), then this check leaves cleanly.
            if handler.stopping() {
                break;
            }
            let stream = match self.listener.accept() {
                Ok((stream, _)) => stream,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                // `accept` failing persistently (EMFILE, …) used to spin a core.
                Err(e) => {
                    eprintln!("wallflux: accept failed: {e}");
                    std::thread::sleep(Duration::from_millis(50));
                    continue;
                }
            };
            if handler.stopping() {
                break;
            }
            let handler = Arc::clone(&handler);
            let hub = Arc::clone(&hub);
            std::thread::spawn(move || serve_conn(stream, &*handler, &hub));
        }
        Ok(())
    }
}

fn serve_conn<H: Handler>(stream: UnixStream, handler: &H, hub: &Arc<EventHub>) {
    let mut reader = match stream.try_clone() {
        Ok(s) => BufReader::new(s),
        Err(e) => {
            eprintln!("wallflux: cannot split connection: {e}");
            return;
        }
    };
    let mut writer = stream;
    if let Err(e) = reader.get_ref().set_read_timeout(Some(CONNECTION_TIMEOUT)) {
        eprintln!("wallflux: cannot set connection timeout: {e}");
    }
    loop {
        let mut line = String::new();
        let read = reader.by_ref().take(MAX_LINE).read_line(&mut line);
        match read {
            Ok(0) => break, // EOF
            Ok(_) => {}
            Err(_) => break,
        }
        if line.len() as u64 >= MAX_LINE && !line.ends_with('\n') {
            let resp = Response::err(None, -32700, "request line too long");
            let _ = write_line(&mut writer, &resp);
            break;
        }
        if line.trim().is_empty() {
            continue;
        }
        let req: Request = match serde_json::from_str(&line) {
            Ok(r) => r,
            Err(e) => {
                let resp = Response::err(None, -32700, format!("parse error: {e}"));
                let _ = write_line(&mut writer, &resp);
                continue;
            }
        };

        if req.method == methods::EVENTS_SUBSCRIBE {
            // Register before acknowledging: a client that acts on the ack
            // must not miss an event published between ack and registration.
            let rx = hub.subscribe(event_filter(&req.params));
            let resp = Response::ok(req.id, serde_json::json!({"subscribed": true}));
            if write_line(&mut writer, &resp).is_err() {
                break;
            }
            for msg in rx {
                if writeln!(writer, "{msg}").is_err() || writer.flush().is_err() {
                    break;
                }
            }
            break;
        }

        let resp = match handler.handle(&req.method, &req.params) {
            Ok(result) => Response::ok(req.id, result),
            Err(err) => Response {
                jsonrpc: "2.0".into(),
                id: req.id,
                result: None,
                error: Some(err),
            },
        };
        if write_line(&mut writer, &resp).is_err() {
            break;
        }
        if handler.stopping() {
            // The reply is on the wire; now stop players, publish the final
            // event and wake the accept loop. No `process::exit` from a worker.
            handler.on_shutdown();
            break;
        }
    }
}

fn write_line(writer: &mut UnixStream, resp: &Response) -> std::io::Result<()> {
    let mut line = serde_json::to_string(resp).expect("response serializable");
    line.push('\n');
    writer.write_all(line.as_bytes())?;
    writer.flush()
}

/// Collected params helper: fetch an optional string field.
pub fn opt_str(params: &Value, key: &str) -> Option<String> {
    params.get(key).and_then(Value::as_str).map(str::to_string)
}

/// Collected params helper: fetch a required string field.
pub fn req_str(params: &Value, key: &str) -> Result<String, RpcError> {
    opt_str(params, key).ok_or_else(|| RpcError {
        code: Response::INVALID_PARAMS,
        message: format!("missing required param '{key}'"),
        data: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Echo;
    impl Handler for Echo {
        fn handle(&self, method: &str, params: &Value) -> Result<Value, RpcError> {
            match method {
                methods::PING => Ok(serde_json::json!({"pong": true})),
                methods::STATUS => Ok(serde_json::json!({"echo": params})),
                _ => Err(RpcError {
                    code: Response::METHOD_NOT_FOUND,
                    message: format!("unknown method {method}"),
                    data: None,
                }),
            }
        }
    }

    fn test_sock(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("wf-ipc-test-{}-{}.sock", name, std::process::id()))
    }

    #[test]
    fn framing_roundtrip() {
        let path = test_sock("rt");
        let _ = std::fs::remove_file(&path);
        let server = Server::bind(&path).unwrap();
        let hub = EventHub::new();
        let handler = Arc::new(Echo);
        let h2 = Arc::clone(&handler);
        let hub2 = Arc::clone(&hub);
        std::thread::spawn(move || server.run(h2, hub2).unwrap());
        std::thread::sleep(Duration::from_millis(100));

        let mut client = Client::connect(&path).unwrap();
        let pong = client.call(methods::PING, Value::Null).unwrap();
        assert_eq!(pong, serde_json::json!({"pong": true}));

        let err = client.call("nope.nope", Value::Null).unwrap_err();
        assert!(matches!(err, IpcError::Remote { code: -32601, .. }));

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn malformed_line_gets_parse_error() {
        let path = test_sock("mal");
        let _ = std::fs::remove_file(&path);
        let server = Server::bind(&path).unwrap();
        let hub = EventHub::new();
        std::thread::spawn(move || server.run(Arc::new(Echo), hub).unwrap());
        std::thread::sleep(Duration::from_millis(100));

        let mut raw = UnixStream::connect(&path).unwrap();
        raw.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        raw.write_all(b"{not json\n").unwrap();
        let mut reader = BufReader::new(raw.try_clone().unwrap());
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let resp: Response = serde_json::from_str(&line).unwrap();
        assert_eq!(resp.error.unwrap().code, -32700);
        let _ = std::fs::remove_file(&path);
    }

    /// An unterminated line must not grow memory without bound: it is rejected
    /// and the connection closed once it passes `MAX_LINE`.
    #[test]
    fn oversized_line_is_rejected() {
        let path = test_sock("big");
        let _ = std::fs::remove_file(&path);
        let server = Server::bind(&path).unwrap();
        std::thread::spawn(move || server.run(Arc::new(Echo), EventHub::new()).unwrap());
        std::thread::sleep(Duration::from_millis(100));

        let mut raw = UnixStream::connect(&path).unwrap();
        raw.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let chunk = vec![b'x'; 64 * 1024];
        let mut written = 0u64;
        while written <= MAX_LINE {
            if raw.write_all(&chunk).is_err() {
                break; // the server already closed the connection
            }
            written += chunk.len() as u64;
        }
        let mut reader = BufReader::new(raw);
        let mut line = String::new();
        let _ = reader.read_line(&mut line);
        let resp: Response = serde_json::from_str(&line).unwrap();
        assert_eq!(resp.error.unwrap().code, -32700);
        let _ = std::fs::remove_file(&path);
    }

    /// A subscriber that stops reading is dropped instead of accumulating every
    /// event in an unbounded queue.
    #[test]
    fn slow_subscriber_is_dropped() {
        let hub = EventHub::new();
        let rx = hub.subscribe(Vec::new());
        for i in 0..(EVENT_QUEUE + 3) {
            hub.publish(events::WALLPAPER_CHANGED, serde_json::json!({"i": i}));
        }
        // The queue is bounded, so nothing beyond its capacity was buffered.
        assert!(rx.try_iter().count() <= EVENT_QUEUE);
        // A later publish has nobody left to talk to and must not panic.
        hub.publish(events::WALLPAPER_CHANGED, serde_json::json!({"i": 99}));
    }

    #[test]
    fn subscribe_receives_broadcast() {
        static N: AtomicUsize = AtomicUsize::new(0);
        let n = N.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!("wf-ipc-sub-{n}-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let server = Server::bind(&path).unwrap();
        let hub = EventHub::new();
        let hub_pub = Arc::clone(&hub);
        std::thread::spawn(move || server.run(Arc::new(Echo), hub).unwrap());
        std::thread::sleep(Duration::from_millis(100));

        let mut raw = UnixStream::connect(&path).unwrap();
        raw.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        raw.write_all(
            b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"events.subscribe\",\"params\":{}}\n",
        )
        .unwrap();
        let mut reader = BufReader::new(raw.try_clone().unwrap());
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert!(line.contains("subscribed"));

        // Retry the publish: the server registers the subscriber in a different
        // thread, so a single publish can land just before the event loop starts
        // and be lost. Short timeouts keep the retry window bounded.
        raw.set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        let mut line2 = String::new();
        for _ in 0..20 {
            hub_pub.publish(events::WALLPAPER_CHANGED, serde_json::json!({"pong": true}));
            line2.clear();
            match reader.read_line(&mut line2) {
                Ok(0) => panic!("subscriber connection closed"),
                Ok(_) => break,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
                Err(e) if e.kind() == std::io::ErrorKind::TimedOut => continue,
                Err(e) => panic!("unexpected read error: {e}"),
            }
        }
        assert!(line2.contains("pong"), "got: {line2:?}");
        let _ = std::fs::remove_file(&path);
    }
}
