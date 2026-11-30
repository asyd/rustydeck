//! Home Assistant WebSocket client, shared by every `homeassistant` plugin
//! instance: one connection, a cache of the watched entities' states, and a
//! callback per watcher, run whenever its entity changes.
//!
//! Credentials come from `HASS_SERVER` / `HASS_TOKEN` (the names hass-cli uses)
//! or from `~/.config/rustydeck/homeassistant.toml`, kept out of the main config
//! so that the latter can live in a dotfiles repository:
//!
//! ```toml
//! url = "http://homeassistant.local:8123"
//! token = "…"   # a long-lived access token (HA profile → Security)
//! ```
//!
//! The connection runs on its own thread for the daemon's lifetime. It
//! reconnects with backoff and resubscribes every entity watched so far.
//! Entities are followed with `subscribe_entities`, whose compressed diffs
//! are applied to the cache.

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    fs, io,
    net::TcpStream,
    path::Path,
    sync::{
        Arc, Mutex, MutexGuard,
        mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tungstenite::{Message, WebSocket, stream::MaybeTlsStream};

/// How long a socket read waits before outgoing requests are looked at again.
const POLL: Duration = Duration::from_millis(100);
/// A `ping` is sent this often; twice this without any message drops the connection.
const PING_EVERY: Duration = Duration::from_secs(30);
/// Time allowed for the authentication exchange.
const AUTH_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_BACKOFF: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Credentials {
    pub url: String,
    pub token: String,
}

impl Credentials {
    pub fn load() -> Result<Self> {
        if let (Ok(url), Ok(token)) = (std::env::var("HASS_SERVER"), std::env::var("HASS_TOKEN")) {
            return Ok(Self { url, token });
        }
        let path = dirs::config_dir()
            .context("no config directory")?
            .join("rustydeck/homeassistant.toml");
        let text = fs::read_to_string(&path).with_context(|| {
            format!(
                "reading {} (or set HASS_SERVER and HASS_TOKEN)",
                path.display()
            )
        })?;
        warn_if_readable(&path);
        let creds: Self =
            toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        if creds.token.trim().is_empty() {
            bail!("{}: empty token", path.display());
        }
        websocket_url(&creds.url).with_context(|| format!("{}: url", path.display()))?;
        Ok(creds)
    }
}

fn warn_if_readable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(meta) = fs::metadata(path)
        && meta.permissions().mode() & 0o077 != 0
    {
        log::warn!(
            "{} holds a token but other users can read it: chmod 600 it",
            path.display()
        );
    }
}

/// `http://host:8123` → `ws://host:8123/api/websocket` (`https` → `wss`).
/// A path is kept (reverse proxy), with `/api/websocket` appended if missing.
pub fn websocket_url(url: &str) -> Result<String> {
    let url = url.trim().trim_end_matches('/');
    let (scheme, rest) = url
        .split_once("://")
        .context("expected an http://, https://, ws:// or wss:// url")?;
    let scheme = match scheme {
        "http" | "ws" => "ws",
        "https" | "wss" => "wss",
        other => bail!("unsupported url scheme {other:?}"),
    };
    if rest.is_empty() {
        bail!("url has no host");
    }
    let suffix = if rest.ends_with("/api/websocket") {
        ""
    } else {
        "/api/websocket"
    };
    Ok(format!("{scheme}://{rest}{suffix}"))
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct EntityState {
    pub state: String,
    pub attributes: Map<String, Value>,
}

impl EntityState {
    /// A numeric attribute (numbers sent as strings are accepted too).
    pub fn attr_f64(&self, key: &str) -> Option<f64> {
        match self.attributes.get(key)? {
            Value::Number(n) => n.as_f64(),
            Value::String(s) => s.trim().parse().ok(),
            _ => None,
        }
    }

    pub fn attr_str(&self, key: &str) -> Option<&str> {
        self.attributes.get(key)?.as_str()
    }
}

/// What the client knows about an entity.
#[derive(Debug, Clone, PartialEq)]
pub enum View {
    /// Not connected; with the reason of the last failure, if any.
    Offline(Option<String>),
    /// Connected, but no state received (yet, or the entity does not exist).
    Missing,
    Entity(EntityState),
}

#[derive(Debug, Clone, PartialEq)]
pub struct ServiceCall {
    pub domain: String,
    pub service: String,
    pub entity_id: String,
    pub data: Map<String, Value>,
}

/// Run when the watched entity changes; returns `false` once the watcher is
/// gone, which unregisters it.
type Notify = Box<dyn Fn() -> bool + Send>;

#[derive(Default)]
struct Inner {
    connected: bool,
    error: Option<String>,
    states: HashMap<String, EntityState>,
    /// Every entity ever watched: subscribed again on each connection.
    entities: BTreeSet<String>,
    watchers: Vec<(String, Notify)>,
}

impl Inner {
    fn notify(&mut self, concerned: impl Fn(&str) -> bool) {
        self.watchers
            .retain(|(entity, f)| !concerned(entity) || f());
    }
}

/// Receives the `result` of a request, or why there is none.
pub type Reply = Box<dyn FnOnce(Result<Value>) + Send>;

enum Cmd {
    Subscribe(String),
    Call(ServiceCall),
    Request(Value, Reply),
}

pub struct Client {
    inner: Arc<Mutex<Inner>>,
    tx: Sender<Cmd>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The client all plugins share, started on first use. While credentials are
/// missing this fails, and the next call tries again.
pub fn shared() -> Result<&'static Client> {
    static CLIENT: Mutex<Option<&'static Client>> = Mutex::new(None);
    let mut slot = lock(&CLIENT);
    if let Some(client) = *slot {
        return Ok(client);
    }
    let client: &'static Client = Box::leak(Box::new(Client::start(Credentials::load()?)?));
    *slot = Some(client);
    Ok(client)
}

impl Client {
    pub fn start(creds: Credentials) -> Result<Self> {
        let url = websocket_url(&creds.url)?;
        let inner = Arc::new(Mutex::new(Inner::default()));
        let (tx, rx) = mpsc::channel();
        let shared = inner.clone();
        thread::Builder::new()
            .name("homeassistant".into())
            .spawn(move || run(&url, &creds.token, &shared, &rx))?;
        Ok(Self { inner, tx })
    }

    /// Calls `notify` whenever `entity` changes or the connection goes up or down.
    pub fn watch(&self, entity: &str, notify: impl Fn() -> bool + Send + 'static) {
        let mut inner = lock(&self.inner);
        inner.watchers.push((entity.to_owned(), Box::new(notify)));
        if inner.entities.insert(entity.to_owned()) {
            let _ = self.tx.send(Cmd::Subscribe(entity.to_owned()));
        }
    }

    pub fn view(&self, entity: &str) -> View {
        let inner = lock(&self.inner);
        if !inner.connected {
            return View::Offline(inner.error.clone());
        }
        inner
            .states
            .get(entity)
            .cloned()
            .map_or(View::Missing, View::Entity)
    }

    /// Sends a service call; failures reported by Home Assistant are logged.
    pub fn call(&self, call: ServiceCall) {
        let _ = self.tx.send(Cmd::Call(call));
    }

    /// Sends a command (`msg` without its `id`) and hands its `result` to
    /// `reply`, on the connection thread. `reply` gets an error instead when
    /// Home Assistant refuses the command or the connection is or goes down.
    pub fn request(&self, msg: Value, reply: impl FnOnce(Result<Value>) + Send + 'static) {
        if let Err(mpsc::SendError(Cmd::Request(_, reply))) =
            self.tx.send(Cmd::Request(msg, Box::new(reply)))
        {
            reply(Err(anyhow::anyhow!("Home Assistant client stopped")));
        }
    }
}

/// The connection thread: sessions separated by an increasing backoff.
fn run(url: &str, token: &str, inner: &Mutex<Inner>, rx: &Receiver<Cmd>) {
    let mut backoff = Duration::from_secs(1);
    let mut last_error = String::new();
    let mut pending: HashMap<u64, Reply> = HashMap::new();
    loop {
        let started = Instant::now();
        let result = session(url, token, inner, rx, &mut pending);
        for (_, reply) in pending.drain() {
            reply(Err(anyhow::anyhow!("connection to Home Assistant lost")));
        }
        let error = match result {
            Ok(()) => return, // the client is gone
            Err(e) => format!("{e:#}"),
        };
        if error != last_error {
            log::warn!("homeassistant: {error}");
            last_error = error.clone();
        }
        {
            let mut inner = lock(inner);
            inner.connected = false;
            inner.error = Some(error);
            inner.states.clear();
            inner.notify(|_| true);
        }
        if started.elapsed() > Duration::from_secs(60) {
            backoff = Duration::from_secs(1);
        }
        // Wait, dropping service calls: acting later on a stale press would surprise.
        let deadline = Instant::now() + backoff;
        loop {
            match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(Cmd::Call(c)) => log::warn!(
                    "homeassistant: offline, dropping {}.{} on {}",
                    c.domain,
                    c.service,
                    c.entity_id
                ),
                Ok(Cmd::Subscribe(_)) => {} // in `entities`, subscribed on connect
                Ok(Cmd::Request(_, reply)) => {
                    reply(Err(anyhow::anyhow!("not connected to Home Assistant")));
                }
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

type Socket = WebSocket<MaybeTlsStream<TcpStream>>;

/// One connection, until it fails (`Err`) or the client is dropped (`Ok`).
fn session(
    url: &str,
    token: &str,
    inner: &Mutex<Inner>,
    rx: &Receiver<Cmd>,
    pending: &mut HashMap<u64, Reply>,
) -> Result<()> {
    let (mut ws, _) = tungstenite::connect(url).with_context(|| format!("connecting to {url}"))?;
    let tcp = match ws.get_ref() {
        MaybeTlsStream::Plain(s) => s,
        MaybeTlsStream::Rustls(s) => s.get_ref(),
        _ => bail!("unsupported stream type"),
    };
    tcp.set_read_timeout(Some(POLL))?;

    let deadline = Instant::now() + AUTH_TIMEOUT;
    let hello = read_json(&mut ws, deadline)?;
    if hello["type"] != "auth_required" {
        bail!("unexpected greeting: {hello}");
    }
    send(&mut ws, &json!({"type": "auth", "access_token": token}))?;
    let reply = read_json(&mut ws, deadline)?;
    match reply["type"].as_str() {
        Some("auth_ok") => {}
        Some("auth_invalid") => bail!(
            "authentication refused: {}",
            reply["message"].as_str().unwrap_or("no reason given")
        ),
        _ => bail!("unexpected authentication reply: {reply}"),
    }
    log::info!(
        "homeassistant: connected to {url} (Home Assistant {})",
        reply["ha_version"].as_str().unwrap_or("?")
    );

    let mut next_id = 0u64;
    let mut id = move || {
        next_id += 1;
        next_id
    };
    let mut subscribed = HashSet::new();
    let entities: Vec<String> = lock(inner).entities.iter().cloned().collect();
    for entity in entities {
        subscribe(&mut ws, id(), &mut subscribed, entity)?;
    }
    {
        let mut inner = lock(inner);
        inner.connected = true;
        inner.error = None;
        inner.notify(|_| true);
    }

    let mut last_heard = Instant::now();
    let mut last_ping = Instant::now();
    loop {
        loop {
            match rx.try_recv() {
                Ok(Cmd::Subscribe(entity)) => subscribe(&mut ws, id(), &mut subscribed, entity)?,
                Ok(Cmd::Call(call)) => {
                    log::debug!(
                        "homeassistant: {}.{} on {} {:?}",
                        call.domain,
                        call.service,
                        call.entity_id,
                        call.data
                    );
                    send(&mut ws, &call_message(id(), &call))?;
                }
                Ok(Cmd::Request(mut msg, reply)) => {
                    let n = id();
                    msg["id"] = json!(n);
                    send(&mut ws, &msg)?;
                    pending.insert(n, reply);
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return Ok(()),
            }
        }
        match ws.read() {
            Ok(Message::Text(text)) => {
                last_heard = Instant::now();
                handle(&text, inner, pending);
            }
            Ok(Message::Close(_)) => bail!("connection closed by Home Assistant"),
            Ok(_) => last_heard = Instant::now(),
            Err(tungstenite::Error::Io(e)) if is_timeout(&e) => {}
            Err(e) => return Err(e).context("reading from Home Assistant"),
        }
        // Sends the pongs tungstenite queued in answer to the server's pings.
        match ws.flush() {
            Err(tungstenite::Error::Io(e)) if is_timeout(&e) => {}
            other => other.context("writing to Home Assistant")?,
        }
        if last_ping.elapsed() >= PING_EVERY {
            send(&mut ws, &json!({"id": id(), "type": "ping"}))?;
            last_ping = Instant::now();
        }
        if last_heard.elapsed() >= PING_EVERY * 2 {
            bail!(
                "no answer from Home Assistant for {}s",
                last_heard.elapsed().as_secs()
            );
        }
    }
}

fn is_timeout(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

fn send(ws: &mut Socket, msg: &Value) -> Result<()> {
    ws.send(Message::text(msg.to_string()))
        .context("writing to Home Assistant")
}

fn read_json(ws: &mut Socket, deadline: Instant) -> Result<Value> {
    loop {
        match ws.read() {
            Ok(Message::Text(text)) => {
                return serde_json::from_str(&text).context("invalid JSON from Home Assistant");
            }
            Ok(Message::Close(_)) => bail!("connection closed by Home Assistant"),
            Ok(_) => {}
            Err(tungstenite::Error::Io(e)) if is_timeout(&e) => {
                if Instant::now() >= deadline {
                    bail!("Home Assistant did not answer in time");
                }
            }
            Err(e) => return Err(e).context("reading from Home Assistant"),
        }
    }
}

fn subscribe(
    ws: &mut Socket,
    id: u64,
    subscribed: &mut HashSet<String>,
    entity: String,
) -> Result<()> {
    if subscribed.contains(&entity) {
        return Ok(());
    }
    send(
        ws,
        &json!({"id": id, "type": "subscribe_entities", "entity_ids": [entity]}),
    )?;
    subscribed.insert(entity);
    Ok(())
}

fn call_message(id: u64, call: &ServiceCall) -> Value {
    json!({
        "id": id,
        "type": "call_service",
        "domain": call.domain,
        "service": call.service,
        "service_data": call.data,
        "target": {"entity_id": call.entity_id},
    })
}

fn handle(text: &str, inner: &Mutex<Inner>, pending: &mut HashMap<u64, Reply>) {
    let mut msg: Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(e) => {
            log::warn!("homeassistant: invalid message: {e}");
            return;
        }
    };
    if msg["type"] == "result"
        && let Some(reply) = msg["id"].as_u64().and_then(|id| pending.remove(&id))
    {
        reply(if msg["success"] == true {
            Ok(msg["result"].take())
        } else {
            Err(anyhow::anyhow!(
                "{}",
                msg["error"]["message"].as_str().unwrap_or("request failed")
            ))
        });
        return;
    }
    match msg["type"].as_str() {
        Some("event") => {
            let mut inner = lock(inner);
            let changed = apply_event(&mut inner.states, &msg["event"]);
            if !changed.is_empty() {
                inner.notify(|entity| changed.contains(entity));
            }
        }
        Some("result") if msg["success"] == false => log::warn!(
            "homeassistant: request {} failed: {}",
            msg["id"],
            msg["error"]["message"].as_str().unwrap_or("unknown error")
        ),
        _ => {}
    }
}

/// Applies a `subscribe_entities` event: `a` = full states, `c` = diffs
/// (`+` = new state and/or changed attributes, `-` = removed attributes),
/// `r` = removed entities. Returns the entities that changed.
fn apply_event(states: &mut HashMap<String, EntityState>, event: &Value) -> HashSet<String> {
    let mut changed = HashSet::new();
    if let Some(added) = event["a"].as_object() {
        for (id, s) in added {
            states.insert(
                id.clone(),
                EntityState {
                    state: s["s"].as_str().unwrap_or_default().to_owned(),
                    attributes: s["a"].as_object().cloned().unwrap_or_default(),
                },
            );
            changed.insert(id.clone());
        }
    }
    if let Some(diffs) = event["c"].as_object() {
        for (id, diff) in diffs {
            let Some(st) = states.get_mut(id) else {
                continue;
            };
            if let Some(s) = diff["+"]["s"].as_str() {
                st.state = s.to_owned();
            }
            if let Some(attrs) = diff["+"]["a"].as_object() {
                for (k, v) in attrs {
                    st.attributes.insert(k.clone(), v.clone());
                }
            }
            if let Some(gone) = diff["-"]["a"].as_array() {
                for k in gone.iter().filter_map(Value::as_str) {
                    st.attributes.remove(k);
                }
            }
            changed.insert(id.clone());
        }
    }
    if let Some(removed) = event["r"].as_array() {
        for id in removed.iter().filter_map(Value::as_str) {
            if states.remove(id).is_some() {
                changed.insert(id.to_owned());
            }
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn websocket_urls() {
        let ok = |u: &str| websocket_url(u).unwrap();
        assert_eq!(
            ok("http://ha.local:8123"),
            "ws://ha.local:8123/api/websocket"
        );
        assert_eq!(
            ok("https://ha.example.org/"),
            "wss://ha.example.org/api/websocket"
        );
        assert_eq!(ok("ws://h:8123/api/websocket"), "ws://h:8123/api/websocket");
        assert_eq!(ok("https://proxy/ha"), "wss://proxy/ha/api/websocket");
        assert!(websocket_url("ha.local:8123").is_err());
        assert!(websocket_url("ftp://ha").is_err());
        assert!(websocket_url("http://").is_err());
    }

    #[test]
    fn applies_compressed_events() {
        let mut states = HashMap::new();
        let ev = |v: Value| v;
        let changed = apply_event(
            &mut states,
            &ev(
                json!({"a": {"light.living_room": {"s": "on", "a": {"brightness": 128, "friendly_name": "Living room"}}}}),
            ),
        );
        assert!(changed.contains("light.living_room"));
        assert_eq!(
            states["light.living_room"].attr_f64("brightness"),
            Some(128.0)
        );

        apply_event(
            &mut states,
            &ev(
                json!({"c": {"light.living_room": {"+": {"s": "off"}, "-": {"a": ["brightness"]}}}}),
            ),
        );
        let st = &states["light.living_room"];
        assert_eq!(st.state, "off");
        assert_eq!(st.attr_f64("brightness"), None);
        assert_eq!(st.attr_str("friendly_name"), Some("Living room"));

        apply_event(
            &mut states,
            &ev(json!({"c": {"light.living_room": {"+": {"a": {"brightness": "64"}}}}})),
        );
        assert_eq!(states["light.living_room"].state, "off");
        assert_eq!(
            states["light.living_room"].attr_f64("brightness"),
            Some(64.0)
        );

        // A diff for an unknown entity is ignored.
        assert!(
            apply_event(
                &mut states,
                &ev(json!({"c": {"light.x": {"+": {"s": "on"}}}}))
            )
            .is_empty()
        );

        let changed = apply_event(&mut states, &ev(json!({"r": ["light.living_room"]})));
        assert!(changed.contains("light.living_room") && states.is_empty());
    }

    /// The whole exchange against a minimal fake Home Assistant.
    #[test]
    fn talks_to_a_fake_home_assistant() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut ws = tungstenite::accept(stream).unwrap();
            let recv = |ws: &mut WebSocket<TcpStream>| -> Value {
                loop {
                    if let Message::Text(t) = ws.read().unwrap() {
                        return serde_json::from_str(&t).unwrap();
                    }
                }
            };
            let send = |ws: &mut WebSocket<TcpStream>, v: Value| {
                ws.send(Message::text(v.to_string())).unwrap();
            };
            send(&mut ws, json!({"type": "auth_required"}));
            let auth = recv(&mut ws);
            assert_eq!(auth, json!({"type": "auth", "access_token": "secret"}));
            send(&mut ws, json!({"type": "auth_ok", "ha_version": "test"}));

            let sub = recv(&mut ws);
            assert_eq!(sub["type"], "subscribe_entities");
            assert_eq!(sub["entity_ids"], json!(["light.living_room"]));
            send(
                &mut ws,
                json!({"id": sub["id"], "type": "result", "success": true}),
            );
            send(
                &mut ws,
                json!({"id": sub["id"], "type": "event",
                       "event": {"a": {"light.living_room": {"s": "on", "a": {"brightness": 255}}}}}),
            );

            let call = recv(&mut ws);
            send(
                &mut ws,
                json!({"id": call["id"], "type": "result", "success": true}),
            );
            send(
                &mut ws,
                json!({"id": sub["id"], "type": "event",
                       "event": {"c": {"light.living_room": {"+": {"s": "off"}}}}}),
            );
            let stat = recv(&mut ws);
            assert_eq!(stat["type"], "recorder/statistic_during_period");
            send(
                &mut ws,
                json!({"id": stat["id"], "type": "result", "success": true,
                       "result": {"change": 1.5}}),
            );
            let bad = recv(&mut ws);
            send(
                &mut ws,
                json!({"id": bad["id"], "type": "result", "success": false,
                       "error": {"code": "x", "message": "nope"}}),
            );
            let _ = ws.read(); // until the client goes away
            call
        });

        let client = Client::start(Credentials {
            url: format!("http://127.0.0.1:{port}"),
            token: "secret".into(),
        })
        .unwrap();
        let (tx, woken) = mpsc::channel();
        client.watch("light.living_room", move || tx.send(()).is_ok());

        let wait_state = |want: &str| {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                if let View::Entity(st) = client.view("light.living_room")
                    && st.state == want
                {
                    return;
                }
                assert!(Instant::now() < deadline, "never saw state {want:?}");
                let _ = woken.recv_timeout(Duration::from_millis(200));
            }
        };
        wait_state("on");
        client.call(ServiceCall {
            domain: "light".into(),
            service: "toggle".into(),
            entity_id: "light.living_room".into(),
            data: Map::new(),
        });
        wait_state("off");

        let (tx, replies) = mpsc::channel();
        let tx2 = tx.clone();
        client.request(
            json!({"type": "recorder/statistic_during_period"}),
            move |r| tx.send(r.unwrap()["change"].to_string()).unwrap(),
        );
        client.request(json!({"type": "bogus"}), move |r| {
            tx2.send(format!("{:#}", r.unwrap_err())).unwrap()
        });
        let wait = || replies.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(wait(), "1.5");
        assert_eq!(wait(), "nope");
        drop(client);
        let call = server.join().unwrap();
        assert_eq!(call["type"], "call_service");
        assert_eq!(call["domain"], "light");
        assert_eq!(call["service"], "toggle");
        assert_eq!(call["target"], json!({"entity_id": "light.living_room"}));
    }
}
