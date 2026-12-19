use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{Sink, SinkExt, Stream, StreamExt};
use serde_json::{Map, Value};
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::{self, Message};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);
const INITIAL_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(60);
const COMMAND_QUEUE_DEPTH: usize = 64;
const SEND_TIMEOUT: Duration = Duration::from_secs(10);

type Reply = oneshot::Sender<Result<Value, HaWsError>>;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HaWsError {
    #[error("Home Assistant websocket is not connected")]
    NotConnected,
    #[error("Home Assistant websocket request timed out")]
    Timeout,
    #[error("Home Assistant websocket connection was lost before a reply arrived")]
    ConnectionLost,
    #[error("Home Assistant rejected the command ({code}): {message}")]
    Command { code: String, message: String },
    #[error("Home Assistant websocket authentication failed: {0}")]
    Auth(String),
    #[error("Home Assistant websocket protocol error: {0}")]
    Protocol(String),
    #[error("cannot derive websocket URL from HA_URL '{0}': expected http:// or https://")]
    InvalidUrl(String),
}

/// Derives the HA websocket endpoint from the configured REST base URL.
///
/// `http://host:8123` becomes `ws://host:8123/api/websocket`, `https://` becomes `wss://`.
pub fn websocket_url(base_url: &str) -> Result<String, HaWsError> {
    let trimmed = base_url.trim().trim_end_matches('/');
    let (scheme, rest) = match trimmed.split_once("://") {
        Some((s, r)) if s.eq_ignore_ascii_case("https") => ("wss", r),
        Some((s, r)) if s.eq_ignore_ascii_case("http") => ("ws", r),
        _ => return Err(HaWsError::InvalidUrl(base_url.to_string())),
    };
    if rest.is_empty() {
        return Err(HaWsError::InvalidUrl(base_url.to_string()));
    }
    Ok(format!("{scheme}://{rest}/api/websocket"))
}

struct Command {
    payload: Map<String, Value>,
    reply: Reply,
}

/// Matches HA websocket replies to the requests that caused them, by message id.
pub(crate) struct Correlator {
    next_id: u64,
    pending: HashMap<u64, Reply>,
    ping_id: Option<u64>,
}

impl Correlator {
    pub(crate) fn new() -> Self {
        Self {
            next_id: 1,
            pending: HashMap::new(),
            ping_id: None,
        }
    }

    fn allocate_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    pub(crate) fn register(&mut self, mut payload: Map<String, Value>, reply: Reply) -> String {
        self.pending.retain(|_, tx| !tx.is_closed());
        let id = self.allocate_id();
        payload.insert("id".to_string(), Value::from(id));
        self.pending.insert(id, reply);
        Value::Object(payload).to_string()
    }

    pub(crate) fn register_ping(&mut self) -> String {
        let id = self.allocate_id();
        self.ping_id = Some(id);
        serde_json::json!({"id": id, "type": "ping"}).to_string()
    }

    pub(crate) fn ping_outstanding(&self) -> bool {
        self.ping_id.is_some()
    }

    #[cfg(test)]
    pub(crate) fn pending_len(&self) -> usize {
        self.pending.len()
    }

    pub(crate) fn handle_text(&mut self, text: &str) {
        match serde_json::from_str::<Value>(text) {
            Ok(Value::Array(messages)) => messages.into_iter().for_each(|m| self.handle(m)),
            Ok(message) => self.handle(message),
            Err(e) => tracing::debug!(error = %e, "ignoring non-JSON websocket frame from HA"),
        }
    }

    fn handle(&mut self, mut message: Value) {
        let Some(id) = message.get("id").and_then(Value::as_u64) else {
            return;
        };
        match message.get("type").and_then(Value::as_str) {
            Some("result") => {
                let Some(reply) = self.pending.remove(&id) else {
                    return;
                };
                let outcome = if message.get("success").and_then(Value::as_bool) == Some(true) {
                    Ok(message
                        .get_mut("result")
                        .map(Value::take)
                        .unwrap_or(Value::Null))
                } else {
                    Err(command_error(message.get("error")))
                };
                let _ = reply.send(outcome);
            }
            Some("pong") if self.ping_id == Some(id) => self.ping_id = None,
            _ => {}
        }
    }

    pub(crate) fn fail_all(&mut self, error: &HaWsError) {
        for (_, reply) in self.pending.drain() {
            let _ = reply.send(Err(error.clone()));
        }
        self.ping_id = None;
    }
}

fn command_error(error: Option<&Value>) -> HaWsError {
    let field = |name: &str| {
        error
            .and_then(|e| e.get(name))
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string()
    };
    HaWsError::Command {
        code: field("code"),
        message: field("message"),
    }
}

struct Shared {
    url: Result<String, HaWsError>,
    token: String,
    connected: AtomicBool,
    started: AtomicBool,
    cmd_rx: Mutex<Option<mpsc::Receiver<Command>>>,
    last_error: Mutex<Option<String>>,
}

impl Shared {
    fn set_status(&self, connected: bool, error: Option<String>) {
        self.connected.store(connected, Ordering::Relaxed);
        if let Ok(mut guard) = self.last_error.lock() {
            *guard = error;
        }
    }
}

/// Persistent, auto-reconnecting client for the Home Assistant websocket API.
///
/// Cloning is cheap; all clones share one connection.
#[derive(Clone)]
pub struct HaWsClient {
    shared: Arc<Shared>,
    cmd_tx: mpsc::Sender<Command>,
}

impl fmt::Debug for HaWsClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HaWsClient")
            .field("url", &self.shared.url)
            .field("connected", &self.is_connected())
            .finish()
    }
}

impl HaWsClient {
    /// Builds the client without connecting. Call [`HaWsClient::start`] inside a tokio runtime.
    pub fn new(base_url: &str, token: &str) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel(COMMAND_QUEUE_DEPTH);
        Self {
            shared: Arc::new(Shared {
                url: websocket_url(base_url),
                token: token.to_string(),
                connected: AtomicBool::new(false),
                started: AtomicBool::new(false),
                cmd_rx: Mutex::new(Some(cmd_rx)),
                last_error: Mutex::new(None),
            }),
            cmd_tx,
        }
    }

    /// Spawns the connection task. Safe to call more than once.
    pub fn start(&self) {
        if self.shared.started.swap(true, Ordering::SeqCst) {
            return;
        }
        if let Err(e) = &self.shared.url {
            tracing::error!(error = %e, "HA websocket disabled");
            self.shared.set_status(false, Some(e.to_string()));
            return;
        }
        let receiver = self.shared.cmd_rx.lock().ok().and_then(|mut rx| rx.take());
        let Some(receiver) = receiver else {
            return;
        };
        tokio::spawn(connection_loop(self.shared.clone(), receiver));
    }

    pub fn is_connected(&self) -> bool {
        self.shared.connected.load(Ordering::Relaxed)
    }

    pub fn last_error(&self) -> Option<String> {
        self.shared.last_error.lock().ok().and_then(|g| g.clone())
    }

    /// Sends one command and waits for its `result` message.
    ///
    /// `fields` must be a JSON object (or null); `type` and `id` are filled in.
    pub async fn request(&self, msg_type: &str, fields: Value) -> Result<Value, HaWsError> {
        self.start();
        if let Err(e) = &self.shared.url {
            return Err(e.clone());
        }
        if !self.is_connected() {
            return Err(HaWsError::NotConnected);
        }
        let mut payload = match fields {
            Value::Object(map) => map,
            Value::Null => Map::new(),
            other => {
                return Err(HaWsError::Protocol(format!(
                    "command fields must be a JSON object, got {other}"
                )));
            }
        };
        payload.insert("type".to_string(), Value::String(msg_type.to_string()));

        let (reply, receiver) = oneshot::channel();
        let exchange = async {
            self.cmd_tx
                .send(Command { payload, reply })
                .await
                .map_err(|_| HaWsError::NotConnected)?;
            receiver.await.map_err(|_| HaWsError::ConnectionLost)?
        };
        tokio::time::timeout(REQUEST_TIMEOUT, exchange)
            .await
            .unwrap_or(Err(HaWsError::Timeout))
    }
}

enum Disconnect {
    Shutdown,
    Lost(HaWsError),
}

async fn connection_loop(shared: Arc<Shared>, mut commands: mpsc::Receiver<Command>) {
    let Ok(url) = shared.url.clone() else {
        return;
    };
    let mut backoff = INITIAL_BACKOFF;
    loop {
        match tokio::time::timeout(CONNECT_TIMEOUT, open(&url, &shared.token)).await {
            Ok(Ok(socket)) => {
                tracing::info!("HA websocket connected");
                shared.set_status(true, None);
                backoff = INITIAL_BACKOFF;
                match serve(socket, &mut commands).await {
                    Disconnect::Shutdown => {
                        shared.set_status(false, None);
                        return;
                    }
                    Disconnect::Lost(e) => {
                        tracing::warn!(error = %e, "HA websocket disconnected");
                        shared.set_status(false, Some(e.to_string()));
                    }
                }
            }
            Ok(Err(e)) => {
                tracing::warn!(error = %e, "HA websocket connect failed");
                shared.set_status(false, Some(e.to_string()));
            }
            Err(_) => {
                tracing::warn!("HA websocket connect timed out");
                shared.set_status(false, Some(HaWsError::Timeout.to_string()));
            }
        }

        while let Ok(stale) = commands.try_recv() {
            let _ = stale.reply.send(Err(HaWsError::NotConnected));
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

async fn open(
    url: &str,
    token: &str,
) -> Result<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    HaWsError,
> {
    let (mut socket, _) = tokio_tungstenite::connect_async(url)
        .await
        .map_err(|e| HaWsError::Protocol(e.to_string()))?;
    authenticate(&mut socket, token).await?;
    Ok(socket)
}

async fn next_json<S>(socket: &mut S) -> Result<Value, HaWsError>
where
    S: Stream<Item = Result<Message, tungstenite::Error>> + Unpin,
{
    loop {
        match socket.next().await {
            Some(Ok(Message::Text(text))) => {
                return serde_json::from_str(text.as_str())
                    .map_err(|e| HaWsError::Protocol(format!("invalid JSON from HA: {e}")));
            }
            Some(Ok(Message::Close(_))) | None => return Err(HaWsError::ConnectionLost),
            Some(Ok(_)) => continue,
            Some(Err(e)) => return Err(HaWsError::Protocol(e.to_string())),
        }
    }
}

pub(crate) async fn authenticate<S>(socket: &mut S, token: &str) -> Result<(), HaWsError>
where
    S: Stream<Item = Result<Message, tungstenite::Error>>
        + Sink<Message, Error = tungstenite::Error>
        + Unpin,
{
    let hello = next_json(socket).await?;
    if hello.get("type").and_then(Value::as_str) != Some("auth_required") {
        return Err(HaWsError::Protocol(format!(
            "expected auth_required, got {hello}"
        )));
    }
    let auth = serde_json::json!({"type": "auth", "access_token": token}).to_string();
    socket
        .send(Message::text(auth))
        .await
        .map_err(|e| HaWsError::Protocol(e.to_string()))?;

    let answer = next_json(socket).await?;
    match answer.get("type").and_then(Value::as_str) {
        Some("auth_ok") => Ok(()),
        Some("auth_invalid") => Err(HaWsError::Auth(
            answer
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("invalid access token")
                .to_string(),
        )),
        _ => Err(HaWsError::Protocol(format!(
            "unexpected auth reply: {answer}"
        ))),
    }
}

async fn send_frame<S>(sink: &mut S, text: String) -> Result<(), HaWsError>
where
    S: Sink<Message, Error = tungstenite::Error> + Unpin,
{
    match tokio::time::timeout(SEND_TIMEOUT, sink.send(Message::text(text))).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(HaWsError::Protocol(e.to_string())),
        Err(_) => Err(HaWsError::Protocol("sending to HA timed out".to_string())),
    }
}

async fn serve<S>(socket: S, commands: &mut mpsc::Receiver<Command>) -> Disconnect
where
    S: Stream<Item = Result<Message, tungstenite::Error>>
        + Sink<Message, Error = tungstenite::Error>
        + Unpin,
{
    let (mut sink, mut stream) = socket.split();
    let mut correlator = Correlator::new();
    let mut heartbeat = tokio::time::interval(HEARTBEAT_INTERVAL);
    heartbeat.tick().await;

    let lost = loop {
        tokio::select! {
            command = commands.recv() => {
                let Some(command) = command else {
                    let _ = sink.close().await;
                    correlator.fail_all(&HaWsError::ConnectionLost);
                    return Disconnect::Shutdown;
                };
                if command.reply.is_closed() {
                    continue;
                }
                let text = correlator.register(command.payload, command.reply);
                if let Err(e) = send_frame(&mut sink, text).await {
                    break e;
                }
            }
            frame = stream.next() => match frame {
                Some(Ok(Message::Text(text))) => correlator.handle_text(text.as_str()),
                Some(Ok(Message::Close(_))) | None => break HaWsError::ConnectionLost,
                Some(Ok(_)) => {}
                Some(Err(e)) => break HaWsError::Protocol(e.to_string()),
            },
            _ = heartbeat.tick() => {
                if correlator.ping_outstanding() {
                    break HaWsError::Protocol("no pong from HA within heartbeat interval".to_string());
                }
                let ping = correlator.register_ping();
                if let Err(e) = send_frame(&mut sink, ping).await {
                    break e;
                }
            }
        }
    };

    correlator.fail_all(&HaWsError::ConnectionLost);
    Disconnect::Lost(lost)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    fn payload(msg_type: &str) -> Map<String, Value> {
        let mut map = Map::new();
        map.insert("type".to_string(), Value::from(msg_type));
        map
    }

    #[test]
    fn websocket_url_from_http() {
        assert_eq!(
            websocket_url("http://homeassistant.local:8123").as_deref(),
            Ok("ws://homeassistant.local:8123/api/websocket")
        );
    }

    #[test]
    fn websocket_url_from_https_with_path_and_slash() {
        assert_eq!(
            websocket_url("HTTPS://ha.example.com/proxy/").as_deref(),
            Ok("wss://ha.example.com/proxy/api/websocket")
        );
    }

    #[test]
    fn websocket_url_rejects_other_schemes() {
        assert!(websocket_url("ftp://ha").is_err());
        assert!(websocket_url("homeassistant.local:8123").is_err());
        assert!(websocket_url("http://").is_err());
    }

    #[test]
    fn register_assigns_increasing_ids() {
        let mut c = Correlator::new();
        let (a, _ra) = oneshot::channel();
        let (b, _rb) = oneshot::channel();
        let first: Value = serde_json::from_str(&c.register(payload("x"), a)).unwrap_or_default();
        let second: Value = serde_json::from_str(&c.register(payload("y"), b)).unwrap_or_default();
        assert_eq!(first["id"], 1);
        assert_eq!(first["type"], "x");
        assert_eq!(second["id"], 2);
    }

    #[tokio::test]
    async fn result_routes_to_matching_request_only() {
        let mut c = Correlator::new();
        let (a, ra) = oneshot::channel();
        let (b, mut rb) = oneshot::channel();
        c.register(payload("x"), a);
        c.register(payload("y"), b);
        c.handle_text(r#"{"id":1,"type":"result","success":true,"result":{"ok":1}}"#);
        assert_eq!(ra.await, Ok(Ok(serde_json::json!({"ok": 1}))));
        assert!(rb.try_recv().is_err());
        assert_eq!(c.pending_len(), 1);
    }

    #[tokio::test]
    async fn failed_result_becomes_command_error() {
        let mut c = Correlator::new();
        let (a, ra) = oneshot::channel();
        c.register(payload("x"), a);
        c.handle_text(
            r#"{"id":1,"type":"result","success":false,"error":{"code":"invalid_format","message":"bad"}}"#,
        );
        assert_eq!(
            ra.await,
            Ok(Err(HaWsError::Command {
                code: "invalid_format".to_string(),
                message: "bad".to_string()
            }))
        );
    }

    #[tokio::test]
    async fn success_without_result_field_is_null() {
        let mut c = Correlator::new();
        let (a, ra) = oneshot::channel();
        c.register(payload("x"), a);
        c.handle_text(r#"{"id":1,"type":"result","success":true}"#);
        assert_eq!(ra.await, Ok(Ok(Value::Null)));
    }

    #[test]
    fn unknown_ids_events_and_garbage_are_ignored() {
        let mut c = Correlator::new();
        let (a, _ra) = oneshot::channel();
        c.register(payload("x"), a);
        c.handle_text(r#"{"id":99,"type":"result","success":true}"#);
        c.handle_text(r#"{"id":1,"type":"event","event":{}}"#);
        c.handle_text("not json");
        assert_eq!(c.pending_len(), 1);
    }

    #[tokio::test]
    async fn coalesced_array_messages_are_routed() {
        let mut c = Correlator::new();
        let (a, ra) = oneshot::channel();
        let (b, rb) = oneshot::channel();
        c.register(payload("x"), a);
        c.register(payload("y"), b);
        c.handle_text(
            r#"[{"id":2,"type":"result","success":true,"result":2},{"id":1,"type":"result","success":true,"result":1}]"#,
        );
        assert_eq!(ra.await, Ok(Ok(Value::from(1))));
        assert_eq!(rb.await, Ok(Ok(Value::from(2))));
    }

    #[test]
    fn pong_clears_outstanding_ping() {
        let mut c = Correlator::new();
        let ping: Value = serde_json::from_str(&c.register_ping()).unwrap_or_default();
        assert!(c.ping_outstanding());
        c.handle_text(&serde_json::json!({"id": ping["id"], "type": "pong"}).to_string());
        assert!(!c.ping_outstanding());
    }

    #[tokio::test]
    async fn fail_all_notifies_every_pending_request() {
        let mut c = Correlator::new();
        let (a, ra) = oneshot::channel();
        let (b, rb) = oneshot::channel();
        c.register(payload("x"), a);
        c.register(payload("y"), b);
        c.fail_all(&HaWsError::ConnectionLost);
        assert_eq!(ra.await, Ok(Err(HaWsError::ConnectionLost)));
        assert_eq!(rb.await, Ok(Err(HaWsError::ConnectionLost)));
        assert_eq!(c.pending_len(), 0);
    }

    #[test]
    fn abandoned_requests_are_pruned_on_register() {
        let mut c = Correlator::new();
        let (a, ra) = oneshot::channel();
        c.register(payload("x"), a);
        drop(ra);
        let (b, _rb) = oneshot::channel();
        c.register(payload("y"), b);
        assert_eq!(c.pending_len(), 1);
    }

    async fn fake_ha(listener: TcpListener, token: &'static str, seen: Arc<Mutex<Vec<String>>>) {
        while let Ok((tcp, _)) = listener.accept().await {
            let seen = seen.clone();
            tokio::spawn(async move {
                let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await else {
                    return;
                };
                let _ = ws.send(Message::text(r#"{"type":"auth_required"}"#)).await;
                let Ok(auth) = next_json(&mut ws).await else {
                    return;
                };
                if auth["access_token"] != token {
                    let _ = ws
                        .send(Message::text(
                            r#"{"type":"auth_invalid","message":"Invalid access token"}"#,
                        ))
                        .await;
                    return;
                }
                let _ = ws.send(Message::text(r#"{"type":"auth_ok"}"#)).await;
                while let Ok(msg) = next_json(&mut ws).await {
                    if let (Ok(mut log), Some(t)) = (seen.lock(), msg["type"].as_str()) {
                        log.push(t.to_string());
                    }
                    if msg["type"] == "drop_connection" {
                        return;
                    }
                    let reply = serde_json::json!({
                        "id": msg["id"],
                        "type": "result",
                        "success": true,
                        "result": {"echo": msg["type"]},
                    });
                    let _ = ws.send(Message::text(reply.to_string())).await;
                }
            });
        }
    }

    async fn wait_connected(client: &HaWsClient) -> bool {
        for _ in 0..100 {
            if client.is_connected() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        false
    }

    async fn spawn_fake_ha(token: &'static str) -> Option<String> {
        spawn_recording_fake_ha(token, Arc::new(Mutex::new(Vec::new()))).await
    }

    async fn spawn_recording_fake_ha(
        token: &'static str,
        seen: Arc<Mutex<Vec<String>>>,
    ) -> Option<String> {
        let listener = TcpListener::bind("127.0.0.1:0").await.ok()?;
        let addr = listener.local_addr().ok()?;
        tokio::spawn(fake_ha(listener, token, seen));
        Some(format!("http://{addr}"))
    }

    #[tokio::test]
    async fn abandoned_command_is_never_sent_to_ha() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let Some(url) = spawn_recording_fake_ha("good", seen.clone()).await else {
            panic!("could not bind fake HA");
        };
        let client = HaWsClient::new(&url, "good");
        let (reply, receiver) = oneshot::channel();
        drop(receiver);
        let mut payload = Map::new();
        payload.insert("type".to_string(), Value::from("lovelace/config/save"));
        assert!(client.cmd_tx.send(Command { payload, reply }).await.is_ok());
        client.start();
        assert!(wait_connected(&client).await);
        assert_eq!(
            client.request("after", Value::Null).await,
            Ok(serde_json::json!({"echo": "after"}))
        );
        let seen = seen.lock().map(|s| s.clone()).unwrap_or_default();
        assert_eq!(seen, vec!["after".to_string()]);
    }

    #[tokio::test]
    async fn authenticates_and_correlates_against_fake_ha() {
        let Some(url) = spawn_fake_ha("good").await else {
            panic!("could not bind fake HA");
        };
        let client = HaWsClient::new(&url, "good");
        client.start();
        assert!(wait_connected(&client).await);
        let (a, b) = tokio::join!(
            client.request("first", Value::Null),
            client.request("second", serde_json::json!({"x": 1}))
        );
        assert_eq!(a, Ok(serde_json::json!({"echo": "first"})));
        assert_eq!(b, Ok(serde_json::json!({"echo": "second"})));
    }

    #[tokio::test]
    async fn reconnects_after_connection_drop() {
        let Some(url) = spawn_fake_ha("good").await else {
            panic!("could not bind fake HA");
        };
        let client = HaWsClient::new(&url, "good");
        client.start();
        assert!(wait_connected(&client).await);
        let dropped = client.request("drop_connection", Value::Null).await;
        assert_eq!(dropped, Err(HaWsError::ConnectionLost));
        assert!(wait_connected(&client).await);
        assert_eq!(
            client.request("again", Value::Null).await,
            Ok(serde_json::json!({"echo": "again"}))
        );
    }

    #[tokio::test]
    async fn bad_token_reports_auth_error() {
        let Some(url) = spawn_fake_ha("good").await else {
            panic!("could not bind fake HA");
        };
        let client = HaWsClient::new(&url, "bad");
        client.start();
        for _ in 0..100 {
            if client.last_error().is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!client.is_connected());
        let error = client.last_error().unwrap_or_default();
        assert!(error.contains("authentication failed"), "{error}");
        assert_eq!(
            client.request("x", Value::Null).await,
            Err(HaWsError::NotConnected)
        );
    }

    #[tokio::test]
    async fn non_object_fields_are_rejected() {
        let client = HaWsClient::new("http://127.0.0.1:1", "t");
        client.shared.connected.store(true, Ordering::Relaxed);
        let err = client.request("x", Value::from(3)).await;
        assert!(matches!(err, Err(HaWsError::Protocol(_))));
    }
}
