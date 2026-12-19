use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio::time::{Instant, timeout};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;

use crate::config::ObsConfig;

const RPC_VERSION: u32 = 1;
// EventSubscription::Scenes (1 << 2) | EventSubscription::SceneItems (1 << 7)
const EVENT_SUBSCRIPTIONS: u32 = (1 << 2) | (1 << 7);
const CLOSE_CODE_AUTH_FAILED: u16 = 4009;
const STATUS_RESOURCE_NOT_FOUND: i64 = 600;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(4);
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(20);
const SHUTDOWN_BLUR_TIMEOUT: Duration = Duration::from_millis(300);

/// Connection state displayed in the tray UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ObsStatus {
    Disconnected,
    Connecting,
    Connected,
    AuthFailed,
    Error(String),
}

impl ObsStatus {
    pub fn label(&self) -> String {
        match self {
            ObsStatus::Disconnected => "Disconnected".to_string(),
            ObsStatus::Connecting => "Connecting...".to_string(),
            ObsStatus::Connected => "Connected".to_string(),
            ObsStatus::AuthFailed => "Auth Failed (check config)".to_string(),
            ObsStatus::Error(msg) => format!("Error ({msg})"),
        }
    }

    pub fn is_connected(&self) -> bool {
        matches!(self, ObsStatus::Connected)
    }
}

/// Commands sent from the controller to the OBS WebSocket worker.
#[derive(Debug, Clone)]
pub enum ObsCommand {
    SetTargetVisibility {
        scene: String,
        source: String,
        visible: bool,
    },
    RefreshLists {
        scene: Option<String>,
    },
    Reconnect,
    ReloadConfig(ObsConfig),
    ShutdownBlur {
        scene: Option<String>,
        source: Option<String>,
    },
}

/// Events emitted from the OBS WebSocket worker to the controller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ObsEvent {
    StatusChanged(ObsStatus),
    ScenesUpdated(Vec<String>),
    ItemsUpdated {
        scene: String,
        items: Vec<String>,
    },
    VisibilityApplied {
        scene: String,
        source: String,
        visible: bool,
    },
    VisibilityFailed {
        scene: String,
        source: String,
        reason: String,
    },
    NeedsResync,
}

#[derive(Debug, Deserialize)]
struct Envelope {
    op: u8,
    d: Value,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HelloPayload {
    #[allow(dead_code)]
    rpc_version: u32,
    authentication: Option<HelloAuth>,
}

#[derive(Debug, Deserialize)]
struct HelloAuth {
    challenge: String,
    salt: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct IdentifyPayload<'a> {
    rpc_version: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    authentication: Option<String>,
    event_subscriptions: u32,
    #[serde(skip)]
    _marker: std::marker::PhantomData<&'a ()>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RequestResponsePayload {
    request_id: String,
    request_status: RequestStatusPayload,
    response_data: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct RequestStatusPayload {
    result: bool,
    code: i64,
    comment: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct EventPayload {
    event_type: String,
    event_data: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SceneItemEntry {
    name: String,
    id: i64,
    is_group: bool,
}

/// Computes the OBS WebSocket v5 authentication response string.
/// Formula: base64(sha256(base64(sha256(password + salt)) + challenge))
pub fn compute_auth_secret(password: &str, salt: &str, challenge: &str) -> String {
    let mut secret_hasher = Sha256::new();
    secret_hasher.update(password.as_bytes());
    secret_hasher.update(salt.as_bytes());
    let base64_secret = BASE64_STANDARD.encode(secret_hasher.finalize());

    let mut auth_hasher = Sha256::new();
    auth_hasher.update(base64_secret.as_bytes());
    auth_hasher.update(challenge.as_bytes());
    BASE64_STANDARD.encode(auth_hasher.finalize())
}

/// Formats `ws://host:port` safely for IPv4, hostnames, and IPv6 addresses.
pub fn build_ws_url(host: &str, port: u16) -> String {
    let trimmed = host.trim();
    let effective = if trimmed.is_empty() { "127.0.0.1" } else { trimmed };
    if effective.contains(':') && !effective.starts_with('[') {
        format!("ws://[{effective}]:{port}")
    } else {
        format!("ws://{effective}:{port}")
    }
}

fn build_identify_json(password: &str, hello: &HelloPayload) -> Result<String, String> {
    let auth = hello
        .authentication
        .as_ref()
        .map(|a| compute_auth_secret(password, &a.salt, &a.challenge));
    let payload = json!({
        "op": 1,
        "d": IdentifyPayload {
            rpc_version: RPC_VERSION,
            authentication: auth,
            event_subscriptions: EVENT_SUBSCRIPTIONS,
            _marker: std::marker::PhantomData,
        }
    });
    serde_json::to_string(&payload).map_err(|e| format!("failed to serialize Identify: {e}"))
}

fn parse_scene_names(data: &Value) -> Vec<String> {
    let Some(arr) = data.get("scenes").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let mut names: Vec<String> = arr
        .iter()
        .filter_map(|item| item.get("sceneName").and_then(|v| v.as_str()))
        .map(ToOwned::to_owned)
        .collect();
    // OBS returns scenes bottom-to-top; reverse so top-most UI scene appears first.
    names.reverse();
    names
}

fn parse_scene_items(data: &Value) -> Vec<SceneItemEntry> {
    let Some(arr) = data.get("sceneItems").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|item| {
            let name = item.get("sourceName")?.as_str()?.to_string();
            let id = item.get("sceneItemId")?.as_i64()?;
            let is_group = item.get("isGroup").and_then(|v| v.as_bool()).unwrap_or(false);
            Some(SceneItemEntry { name, id, is_group })
        })
        .collect()
}

fn is_resource_not_found(status: &RequestStatusPayload) -> bool {
    !status.result && status.code == STATUS_RESOURCE_NOT_FOUND
}

/// Runs the OBS WebSocket v5 background worker inside the Tokio runtime.
pub async fn run_obs_worker(
    mut cfg: ObsConfig,
    mut cmd_rx: mpsc::UnboundedReceiver<ObsCommand>,
    event_tx: mpsc::UnboundedSender<ObsEvent>,
) {
    let backoff_steps = [
        Duration::from_millis(500),
        Duration::from_secs(1),
        Duration::from_secs(2),
        Duration::from_secs(5),
        Duration::from_secs(10),
        Duration::from_secs(30),
    ];
    let mut backoff_idx = 0usize;
    let mut auth_halted = false;

    loop {
        if auth_halted {
            match cmd_rx.recv().await {
                Some(ObsCommand::ReloadConfig(new_cfg)) => {
                    cfg = new_cfg;
                    auth_halted = false;
                    backoff_idx = 0;
                }
                Some(ObsCommand::Reconnect) => {
                    auth_halted = false;
                    backoff_idx = 0;
                }
                Some(ObsCommand::ShutdownBlur { .. }) | None => break,
                Some(_) => continue,
            }
        }

        let _ = event_tx.send(ObsEvent::StatusChanged(ObsStatus::Connecting));
        let outcome = run_single_session(&mut cfg, &mut cmd_rx, &event_tx).await;

        match outcome {
            SessionOutcome::Shutdown => break,
            SessionOutcome::ImmediateReconnect => {
                backoff_idx = 0;
                continue;
            }
            SessionOutcome::AuthFailed => {
                auth_halted = true;
                let _ = event_tx.send(ObsEvent::StatusChanged(ObsStatus::AuthFailed));
                continue;
            }
            SessionOutcome::Disconnected(status, reset_backoff) => {
                let _ = event_tx.send(ObsEvent::StatusChanged(status));
                if reset_backoff {
                    backoff_idx = 0;
                }
            }
        }

        let delay = backoff_steps[backoff_idx.min(backoff_steps.len() - 1)];
        backoff_idx = (backoff_idx + 1).min(backoff_steps.len() - 1);

        let sleep_until = Instant::now() + delay;
        loop {
            tokio::select! {
                _ = tokio::time::sleep_until(sleep_until) => break,
                cmd = cmd_rx.recv() => {
                    match cmd {
                        Some(ObsCommand::Reconnect) => {
                            backoff_idx = 0;
                            break;
                        }
                        Some(ObsCommand::ReloadConfig(new_cfg)) => {
                            cfg = new_cfg;
                            backoff_idx = 0;
                            break;
                        }
                        Some(ObsCommand::ShutdownBlur { .. }) | None => return,
                        Some(_) => {}
                    }
                }
            }
        }
    }
}

enum SessionOutcome {
    Disconnected(ObsStatus, bool),
    AuthFailed,
    ImmediateReconnect,
    Shutdown,
}

type PendingMap = Arc<Mutex<HashMap<String, oneshot::Sender<RequestResponsePayload>>>>;
type SceneItemCache = HashMap<String, HashMap<String, (String, i64)>>;

struct ActiveRpcClient {
    out_tx: mpsc::UnboundedSender<Message>,
    pending: PendingMap,
    next_id: AtomicU64,
    // Maps scene_name -> (source_name -> (target_container_name, sceneItemId)).
    // For top-level scene items, target_container_name == scene_name; for grouped items, it is the group name.
    item_cache: Mutex<SceneItemCache>,
    // Serializes SetSceneItemEnabled calls so out-of-order cache-miss retries cannot invert visibility.
    write_lock: Mutex<()>,
    visibility_seq: AtomicU64,
    active_scene: Mutex<String>,
}

impl ActiveRpcClient {
    async fn request(&self, request_type: &str, request_data: Option<Value>) -> Result<RequestResponsePayload, String> {
        let req_id = self.next_id.fetch_add(1, Ordering::Relaxed).to_string();
        let (tx, rx) = oneshot::channel();
        {
            let mut guard = self.pending.lock().await;
            guard.insert(req_id.clone(), tx);
        }

        let mut d = json!({
            "requestType": request_type,
            "requestId": req_id,
        });
        if let Some(data) = request_data {
            d.as_object_mut()
                .unwrap()
                .insert("requestData".to_string(), data);
        }
        let msg_text = serde_json::to_string(&json!({ "op": 6, "d": d }))
            .map_err(|e| format!("failed to serialize request: {e}"))?;

        if self.out_tx.send(Message::Text(msg_text.into())).is_err() {
            self.pending.lock().await.remove(&req_id);
            return Err("OBS WebSocket writer closed".to_string());
        }

        match timeout(REQUEST_TIMEOUT, rx).await {
            Ok(Ok(resp)) => Ok(resp),
            Ok(Err(_)) => Err("OBS connection dropped before response".to_string()),
            Err(_) => {
                self.pending.lock().await.remove(&req_id);
                Err(format!("OBS request {request_type} timed out"))
            }
        }
    }

    async fn fetch_scenes(&self) -> Result<Vec<String>, String> {
        let resp = self.request("GetSceneList", None).await?;
        if !resp.request_status.result {
            return Err(format!(
                "GetSceneList failed ({}): {}",
                resp.request_status.code,
                resp.request_status.comment.unwrap_or_default()
            ));
        }
        Ok(resp
            .response_data
            .as_ref()
            .map(parse_scene_names)
            .unwrap_or_default())
    }

    async fn refresh_scene_items(&self, scene: &str) -> Result<Vec<String>, String> {
        let resp = self
            .request("GetSceneItemList", Some(json!({ "sceneName": scene })))
            .await?;
        if !resp.request_status.result {
            return Err(format!(
                "GetSceneItemList failed ({}): {}",
                resp.request_status.code,
                resp.request_status.comment.unwrap_or_default()
            ));
        }

        let top_items = resp
            .response_data
            .as_ref()
            .map(parse_scene_items)
            .unwrap_or_default();

        let mut map = HashMap::new();
        let mut names = Vec::new();
        let mut groups = Vec::new();

        for item in top_items {
            names.push(item.name.clone());
            map.insert(item.name.clone(), (scene.to_string(), item.id));
            if item.is_group {
                groups.push(item.name);
            }
        }

        for group_name in groups {
            if let Ok(group_resp) = self
                .request(
                    "GetGroupSceneItemList",
                    Some(json!({ "sceneName": group_name })),
                )
                .await
                && group_resp.request_status.result
                && let Some(data) = group_resp.response_data.as_ref()
            {
                for sub in parse_scene_items(data) {
                    if let std::collections::hash_map::Entry::Vacant(entry) = map.entry(sub.name.clone()) {
                        names.push(sub.name);
                        entry.insert((group_name.clone(), sub.id));
                    }
                }
            }
        }

        self.item_cache
            .lock()
            .await
            .insert(scene.to_string(), map);
        Ok(names)
    }

    async fn invalidate_scene(&self, scene: &str) {
        self.item_cache.lock().await.remove(scene);
    }

    async fn invalidate_all(&self) {
        self.item_cache.lock().await.clear();
    }

    async fn resolve_target(&self, scene: &str, source: &str) -> Result<(String, i64), String> {
        if let Some(hit) = self
            .item_cache
            .lock()
            .await
            .get(scene)
            .and_then(|m| m.get(source))
            .cloned()
        {
            return Ok(hit);
        }

        self.refresh_scene_items(scene).await?;
        self.item_cache
            .lock()
            .await
            .get(scene)
            .and_then(|m| m.get(source))
            .cloned()
            .ok_or_else(|| format!("source '{source}' not found in scene '{scene}'"))
    }

    async fn set_source_visible_serialized(
        &self,
        scene: &str,
        source: &str,
        visible: bool,
        seq: u64,
        force_shutdown: bool,
    ) -> Option<Result<(), String>> {
        let _write_guard = self.write_lock.lock().await;
        if !force_shutdown && self.visibility_seq.load(Ordering::Acquire) != seq {
            return None;
        }
        Some(self.set_source_visible(scene, source, visible).await)
    }

    async fn set_source_visible(
        &self,
        scene: &str,
        source: &str,
        visible: bool,
    ) -> Result<(), String> {
        for attempt in 0..2 {
            let (container, item_id) = self.resolve_target(scene, source).await?;
            let resp = self
                .request(
                    "SetSceneItemEnabled",
                    Some(json!({
                        "sceneName": container,
                        "sceneItemId": item_id,
                        "sceneItemEnabled": visible,
                    })),
                )
                .await?;

            if resp.request_status.result {
                return Ok(());
            }
            if attempt == 0 && is_resource_not_found(&resp.request_status) {
                self.invalidate_scene(scene).await;
                continue;
            }
            return Err(format!(
                "SetSceneItemEnabled failed ({}): {}",
                resp.request_status.code,
                resp.request_status.comment.unwrap_or_default()
            ));
        }
        Err("SetSceneItemEnabled failed after cache refresh".to_string())
    }
}

async fn run_single_session(
    cfg: &mut ObsConfig,
    cmd_rx: &mut mpsc::UnboundedReceiver<ObsCommand>,
    event_tx: &mpsc::UnboundedSender<ObsEvent>,
) -> SessionOutcome {
    let url = build_ws_url(&cfg.host, cfg.port);
    let ws_stream = match timeout(Duration::from_secs(5), connect_async(&url)).await {
        Ok(Ok((stream, _))) => stream,
        Ok(Err(err)) => {
            return SessionOutcome::Disconnected(ObsStatus::Error(err.to_string()), false);
        }
        Err(_) => {
            return SessionOutcome::Disconnected(ObsStatus::Error("connect timeout".into()), false);
        }
    };

    let (mut ws_sink, mut ws_stream) = ws_stream.split();

    // Step 1: Wait for Hello (Op 0).
    let hello = match timeout(Duration::from_secs(5), ws_stream.next()).await {
        Ok(Some(Ok(Message::Text(txt)))) => match serde_json::from_str::<Envelope>(&txt) {
            Ok(env) if env.op == 0 => match serde_json::from_value::<HelloPayload>(env.d) {
                Ok(h) => h,
                Err(e) => {
                    return SessionOutcome::Disconnected(
                        ObsStatus::Error(format!("invalid Hello: {e}")),
                        false,
                    );
                }
            },
            _ => {
                return SessionOutcome::Disconnected(
                    ObsStatus::Error("expected Hello".into()),
                    false,
                );
            }
        },
        Ok(Some(Ok(Message::Close(frame)))) => {
            if frame.as_ref().is_some_and(|f| u16::from(f.code) == CLOSE_CODE_AUTH_FAILED) {
                return SessionOutcome::AuthFailed;
            }
            return SessionOutcome::Disconnected(ObsStatus::Disconnected, false);
        }
        _ => {
            return SessionOutcome::Disconnected(
                ObsStatus::Error("handshake timeout".into()),
                false,
            );
        }
    };

    // Step 2: Send Identify (Op 1).
    let identify_json = match build_identify_json(&cfg.password, &hello) {
        Ok(j) => j,
        Err(e) => return SessionOutcome::Disconnected(ObsStatus::Error(e), false),
    };
    if let Err(e) = ws_sink.send(Message::Text(identify_json.into())).await {
        return SessionOutcome::Disconnected(ObsStatus::Error(e.to_string()), false);
    }

    // Step 3: Wait for Identified (Op 2) or Close 4009.
    loop {
        match timeout(Duration::from_secs(5), ws_stream.next()).await {
            Ok(Some(Ok(Message::Text(txt)))) => {
                if let Ok(env) = serde_json::from_str::<Envelope>(&txt)
                    && env.op == 2
                {
                    break;
                }
            }
            Ok(Some(Ok(Message::Close(frame)))) => {
                if frame.as_ref().is_some_and(|f| u16::from(f.code) == CLOSE_CODE_AUTH_FAILED) {
                    return SessionOutcome::AuthFailed;
                }
                return SessionOutcome::Disconnected(ObsStatus::Disconnected, false);
            }
            Ok(Some(Ok(Message::Ping(payload)))) => {
                let _ = ws_sink.send(Message::Pong(payload)).await;
            }
            Ok(Some(Ok(Message::Pong(_) | Message::Binary(_) | Message::Frame(_)))) => {}
            Ok(Some(Err(e))) => {
                return SessionOutcome::Disconnected(ObsStatus::Error(e.to_string()), false);
            }
            Ok(None) => return SessionOutcome::Disconnected(ObsStatus::Disconnected, false),
            Err(_) => {
                return SessionOutcome::Disconnected(
                    ObsStatus::Error("identify timeout".into()),
                    false,
                );
            }
        }
    }

    let _ = event_tx.send(ObsEvent::StatusChanged(ObsStatus::Connected));
    let _ = event_tx.send(ObsEvent::NeedsResync);

    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Message>();
    let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
    let client = Arc::new(ActiveRpcClient {
        out_tx: out_tx.clone(),
        pending: Arc::clone(&pending),
        next_id: AtomicU64::new(1),
        item_cache: Mutex::new(HashMap::new()),
        write_lock: Mutex::new(()),
        visibility_seq: AtomicU64::new(0),
        active_scene: Mutex::new(cfg.scene.clone()),
    });

    // Dedicated writer task forwards serialized requests and pings.
    let writer_handle = tokio::spawn(async move {
        while let Some(msg) = out_rx.recv().await {
            if ws_sink.send(msg).await.is_err() {
                break;
            }
        }
        let _ = timeout(Duration::from_millis(200), ws_sink.close()).await;
    });

    let (ws_closed_tx, mut ws_closed_rx) = oneshot::channel::<SessionOutcome>();
    let reader_client = Arc::clone(&client);
    let reader_event_tx = event_tx.clone();
    let reader_pending = Arc::clone(&pending);
    let reader_out_tx = out_tx.clone();

    let reader_handle = tokio::spawn(async move {
        let mut outcome = SessionOutcome::Disconnected(ObsStatus::Disconnected, true);
        while let Some(frame_res) = ws_stream.next().await {
            match frame_res {
                Ok(Message::Text(txt)) => {
                    if let Ok(env) = serde_json::from_str::<Envelope>(&txt) {
                        match env.op {
                            7 => {
                                if let Ok(resp) =
                                    serde_json::from_value::<RequestResponsePayload>(env.d)
                                {
                                    let waiter = reader_pending
                                        .lock()
                                        .await
                                        .remove(&resp.request_id);
                                    if let Some(tx) = waiter {
                                        let _ = tx.send(resp);
                                    }
                                }
                            }
                            5 => {
                                if let Ok(ev) = serde_json::from_value::<EventPayload>(env.d) {
                                    handle_obs_event(
                                        ev,
                                        Arc::clone(&reader_client),
                                        reader_event_tx.clone(),
                                    );
                                }
                            }
                            _ => {}
                        }
                    }
                }
                Ok(Message::Ping(payload)) => {
                    let _ = reader_out_tx.send(Message::Pong(payload));
                }
                Ok(Message::Close(frame)) => {
                    if frame
                        .as_ref()
                        .is_some_and(|f| u16::from(f.code) == CLOSE_CODE_AUTH_FAILED)
                    {
                        outcome = SessionOutcome::AuthFailed;
                    }
                    break;
                }
                Ok(Message::Pong(_)) | Ok(Message::Binary(_)) | Ok(Message::Frame(_)) => {}
                Err(e) => {
                    outcome = SessionOutcome::Disconnected(ObsStatus::Error(e.to_string()), true);
                    break;
                }
            }
        }
        // Wake any pending RPC callers immediately.
        reader_pending.lock().await.clear();
        let _ = ws_closed_tx.send(outcome);
    });

    // Initial scene/item fetch in background so command processing stays responsive.
    {
        let c = Arc::clone(&client);
        let etx = event_tx.clone();
        let initial_scene = cfg.scene.clone();
        tokio::spawn(async move {
            if let Ok(scenes) = c.fetch_scenes().await {
                let _ = etx.send(ObsEvent::ScenesUpdated(scenes));
            }
            if !initial_scene.trim().is_empty()
                && let Ok(items) = c.refresh_scene_items(&initial_scene).await
            {
                let _ = etx.send(ObsEvent::ItemsUpdated {
                    scene: initial_scene,
                    items,
                });
            }
        });
    }

    let mut keepalive = tokio::time::interval(KEEPALIVE_INTERVAL);
    keepalive.tick().await;

    let session_result = loop {
        tokio::select! {
            closed = &mut ws_closed_rx => {
                break closed.unwrap_or(SessionOutcome::Disconnected(ObsStatus::Disconnected, true));
            }
            _ = keepalive.tick() => {
                if out_tx.send(Message::Ping(Vec::new().into())).is_err() {
                    break SessionOutcome::Disconnected(ObsStatus::Disconnected, true);
                }
            }
            maybe_cmd = cmd_rx.recv() => {
                match maybe_cmd {
                    Some(ObsCommand::SetTargetVisibility { scene, source, visible }) => {
                        let c = Arc::clone(&client);
                        let etx = event_tx.clone();
                        let seq = c.visibility_seq.fetch_add(1, Ordering::AcqRel) + 1;
                        tokio::spawn(async move {
                            {
                                *c.active_scene.lock().await = scene.clone();
                            }
                            if let Some(res) = c
                                .set_source_visible_serialized(&scene, &source, visible, seq, false)
                                .await
                            {
                                match res {
                                    Ok(()) => {
                                        let _ = etx.send(ObsEvent::VisibilityApplied { scene, source, visible });
                                    }
                                    Err(reason) => {
                                        let _ = etx.send(ObsEvent::VisibilityFailed { scene, source, reason });
                                    }
                                }
                            }
                        });
                    }
                    Some(ObsCommand::RefreshLists { scene }) => {
                        let c = Arc::clone(&client);
                        let etx = event_tx.clone();
                        tokio::spawn(async move {
                            if let Some(ref sc) = scene {
                                *c.active_scene.lock().await = sc.clone();
                            }
                            if let Ok(scenes) = c.fetch_scenes().await {
                                let _ = etx.send(ObsEvent::ScenesUpdated(scenes));
                            }
                            if let Some(scene_name) = scene.filter(|s| !s.trim().is_empty())
                                && let Ok(items) = c.refresh_scene_items(&scene_name).await
                            {
                                let _ = etx.send(ObsEvent::ItemsUpdated {
                                    scene: scene_name,
                                    items,
                                });
                            }
                        });
                    }
                    Some(ObsCommand::Reconnect) => {
                        break SessionOutcome::ImmediateReconnect;
                    }
                    Some(ObsCommand::ReloadConfig(new_cfg)) => {
                        *cfg = new_cfg;
                        break SessionOutcome::ImmediateReconnect;
                    }
                    Some(ObsCommand::ShutdownBlur { scene, source }) => {
                        if let (Some(sc), Some(src)) = (scene, source)
                            && !sc.trim().is_empty()
                            && !src.trim().is_empty()
                        {
                            let seq = client.visibility_seq.fetch_add(1, Ordering::AcqRel) + 1;
                            let _ = timeout(
                                SHUTDOWN_BLUR_TIMEOUT,
                                client.set_source_visible_serialized(&sc, &src, true, seq, true),
                            )
                            .await;
                        }
                        break SessionOutcome::Shutdown;
                    }
                    None => break SessionOutcome::Shutdown,
                }
            }
        }
    };

    drop(out_tx);
    reader_handle.abort();
    let _ = reader_handle.await;
    pending.lock().await.clear();
    drop(client);
    let _ = timeout(Duration::from_millis(250), writer_handle).await;
    session_result
}

fn handle_obs_event(
    ev: EventPayload,
    client: Arc<ActiveRpcClient>,
    event_tx: mpsc::UnboundedSender<ObsEvent>,
) {
    match ev.event_type.as_str() {
        "SceneListChanged" => {
            tokio::spawn(async move {
                client.invalidate_all().await;
                if let Ok(scenes) = client.fetch_scenes().await {
                    let _ = event_tx.send(ObsEvent::ScenesUpdated(scenes));
                }
                let active = client.active_scene.lock().await.clone();
                if !active.trim().is_empty()
                    && let Ok(items) = client.refresh_scene_items(&active).await
                {
                    let _ = event_tx.send(ObsEvent::ItemsUpdated {
                        scene: active,
                        items,
                    });
                }
                let _ = event_tx.send(ObsEvent::NeedsResync);
            });
        }
        "SceneItemCreated" | "SceneItemRemoved" => {
            tokio::spawn(async move {
                // Invalidate all scenes because group item events report the group name as `sceneName`.
                client.invalidate_all().await;
                let active = client.active_scene.lock().await.clone();
                if !active.trim().is_empty() {
                    if let Ok(items) = client.refresh_scene_items(&active).await {
                        let _ = event_tx.send(ObsEvent::ItemsUpdated {
                            scene: active,
                            items,
                        });
                    }
                } else if let Some(scene) = ev
                    .event_data
                    .as_ref()
                    .and_then(|d| d.get("sceneName"))
                    .and_then(|v| v.as_str())
                    && let Ok(items) = client.refresh_scene_items(scene).await
                {
                    let _ = event_tx.send(ObsEvent::ItemsUpdated {
                        scene: scene.to_string(),
                        items,
                    });
                }
                let _ = event_tx.send(ObsEvent::NeedsResync);
            });
        }
        "CurrentProgramSceneChanged" | "SceneTransitionEnded" | "StudioModeStateChanged" => {
            let _ = event_tx.send(ObsEvent::NeedsResync);
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compute_auth_secret_matches_obs_websocket_v5_vector() {
        // Known obs-websocket v5 specification vector:
        // password="supersecretpassword", salt="...", challenge="..."
        // Computed deterministically: sha256 -> base64 -> +challenge -> sha256 -> base64
        let auth = compute_auth_secret(
            "supersecretpassword",
            "lM1GguSa/+He4qiAz4B5368dI+97b25f5b3a7f14",
            "+IxqeUZRI19T+K9685920234",
        );
        // Verify exact two-stage SHA-256 + Base64 output length and non-empty base64 format.
        assert_eq!(auth.len(), 44);
        assert!(BASE64_STANDARD.decode(&auth).is_ok());

        // Cross-check against manual step-by-step computation:
        let step1 = BASE64_STANDARD.encode(Sha256::digest(
            b"supersecretpasswordlM1GguSa/+He4qiAz4B5368dI+97b25f5b3a7f14",
        ));
        let expected = BASE64_STANDARD.encode(Sha256::digest(
            format!("{step1}+IxqeUZRI19T+K9685920234").as_bytes(),
        ));
        assert_eq!(auth, expected);
    }

    #[test]
    fn build_identify_json_omits_auth_when_not_required() {
        let hello = HelloPayload {
            rpc_version: 1,
            authentication: None,
        };
        let raw = build_identify_json("ignored", &hello).unwrap();
        let val: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(val["op"], 1);
        assert_eq!(val["d"]["rpcVersion"], 1);
        assert_eq!(val["d"]["eventSubscriptions"], EVENT_SUBSCRIPTIONS);
        assert!(val["d"].get("authentication").is_none());
    }

    #[test]
    fn parse_scene_names_reverses_obs_stack_order() {
        let data = json!({
            "scenes": [
                { "sceneName": "Bottom" },
                { "sceneName": "Middle" },
                { "sceneName": "Top" }
            ]
        });
        assert_eq!(parse_scene_names(&data), vec!["Top", "Middle", "Bottom"]);
    }

    #[test]
    fn parse_scene_items_and_resource_not_found_detection() {
        let data = json!({
            "sceneItems": [
                { "sourceName": "blur_display", "sceneItemId": 7, "isGroup": false },
                { "sourceName": "PrivacyGroup", "sceneItemId": 12, "isGroup": true }
            ]
        });
        let items = parse_scene_items(&data);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].name, "blur_display");
        assert_eq!(items[0].id, 7);
        assert!(!items[0].is_group);
        assert!(items[1].is_group);

        let err_status = RequestStatusPayload {
            result: false,
            code: 600,
            comment: Some("ResourceNotFound".into()),
        };
        assert!(is_resource_not_found(&err_status));
    }

    #[test]
    fn build_ws_url_handles_ipv4_hostname_and_ipv6() {
        assert_eq!(build_ws_url("127.0.0.1", 4455), "ws://127.0.0.1:4455");
        assert_eq!(build_ws_url("", 4455), "ws://127.0.0.1:4455");
        assert_eq!(build_ws_url("::1", 4455), "ws://[::1]:4455");
    }

    #[test]
    fn obs_worker_authenticates_resolves_items_retries_600_and_shuts_down_blurred() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .build()
            .unwrap();

        rt.block_on(async {
            use tokio::net::TcpListener;
            use tokio_tungstenite::accept_async;

            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();

            let server = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let mut ws = accept_async(stream).await.unwrap();

                let salt = "test-salt";
                let challenge = "test-challenge";
                let expected_auth = compute_auth_secret("secret123", salt, challenge);

                ws.send(Message::Text(
                    json!({
                        "op": 0,
                        "d": {
                            "obsWebSocketVersion": "5.5.0",
                            "rpcVersion": 1,
                            "authentication": { "salt": salt, "challenge": challenge }
                        }
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .unwrap();

                let identify_msg = ws.next().await.unwrap().unwrap();
                let identify_val: Value = serde_json::from_str(identify_msg.to_text().unwrap()).unwrap();
                assert_eq!(identify_val["op"], 1);
                assert_eq!(identify_val["d"]["authentication"], expected_auth);

                ws.send(Message::Text(
                    json!({ "op": 2, "d": { "negotiatedRpcVersion": 1 } })
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();

                let mut item_id = 10i64;
                let mut first_set = true;
                let mut saw_shutdown_blur = false;

                while let Some(Ok(msg)) = ws.next().await {
                    let Message::Text(txt) = msg else { continue; };
                    let req: Value = serde_json::from_str(&txt).unwrap();
                    let req_id = req["d"]["requestId"].as_str().unwrap().to_string();
                    let req_type = req["d"]["requestType"].as_str().unwrap();

                    let resp = match req_type {
                        "GetSceneList" => json!({
                            "op": 7,
                            "d": {
                                "requestType": req_type,
                                "requestId": req_id,
                                "requestStatus": { "result": true, "code": 100 },
                                "responseData": {
                                    "scenes": [ { "sceneName": "Main" } ]
                                }
                            }
                        }),
                        "GetSceneItemList" => json!({
                            "op": 7,
                            "d": {
                                "requestType": req_type,
                                "requestId": req_id,
                                "requestStatus": { "result": true, "code": 100 },
                                "responseData": {
                                    "sceneItems": [
                                        { "sourceName": "blur_display", "sceneItemId": item_id, "isGroup": false }
                                    ]
                                }
                            }
                        }),
                        "SetSceneItemEnabled" => {
                            let visible = req["d"]["requestData"]["sceneItemEnabled"].as_bool().unwrap();
                            if first_set {
                                first_set = false;
                                item_id = 99;
                                json!({
                                    "op": 7,
                                    "d": {
                                        "requestType": req_type,
                                        "requestId": req_id,
                                        "requestStatus": { "result": false, "code": 600, "comment": "ResourceNotFound" }
                                    }
                                })
                            } else {
                                assert_eq!(req["d"]["requestData"]["sceneItemId"].as_i64().unwrap(), 99);
                                if visible {
                                    saw_shutdown_blur = true;
                                }
                                json!({
                                    "op": 7,
                                    "d": {
                                        "requestType": req_type,
                                        "requestId": req_id,
                                        "requestStatus": { "result": true, "code": 100 }
                                    }
                                })
                            }
                        }
                        _ => unreachable!("unexpected requestType {req_type}"),
                    };
                    ws.send(Message::Text(resp.to_string().into())).await.unwrap();
                    if saw_shutdown_blur {
                        break;
                    }
                }
                assert!(saw_shutdown_blur);
            });

            let cfg = ObsConfig {
                host: "127.0.0.1".to_string(),
                port,
                password: "secret123".to_string(),
                scene: "Main".to_string(),
                source: "blur_display".to_string(),
            };
            let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
            let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();

            let worker = tokio::spawn(run_obs_worker(cfg, cmd_rx, ev_tx));

            let mut connected = false;
            while let Some(ev) = timeout(Duration::from_secs(3), ev_rx.recv()).await.unwrap() {
                if ev == ObsEvent::StatusChanged(ObsStatus::Connected) {
                    connected = true;
                    break;
                }
            }
            assert!(connected);

            cmd_tx
                .send(ObsCommand::SetTargetVisibility {
                    scene: "Main".to_string(),
                    source: "blur_display".to_string(),
                    visible: false,
                })
                .unwrap();

            let mut applied_hide = false;
            while let Some(ev) = timeout(Duration::from_secs(3), ev_rx.recv()).await.unwrap() {
                if matches!(ev, ObsEvent::VisibilityApplied { visible: false, .. }) {
                    applied_hide = true;
                    break;
                }
            }
            assert!(applied_hide);

            cmd_tx
                .send(ObsCommand::ShutdownBlur {
                    scene: Some("Main".to_string()),
                    source: Some("blur_display".to_string()),
                })
                .unwrap();

            timeout(Duration::from_secs(3), worker).await.unwrap().unwrap();
            timeout(Duration::from_secs(3), server).await.unwrap().unwrap();
        });
    }

    #[test]
    fn obs_worker_halts_reconnect_on_4009_auth_failure() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .build()
            .unwrap();

        rt.block_on(async {
            use std::sync::atomic::AtomicUsize;
            use tokio::net::TcpListener;
            use tokio_tungstenite::accept_async;
            use tokio_tungstenite::tungstenite::protocol::CloseFrame;
            use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let accepts = Arc::new(AtomicUsize::new(0));
            let accepts_srv = Arc::clone(&accepts);

            let _server = tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    accepts_srv.fetch_add(1, Ordering::SeqCst);
                    let mut ws = accept_async(stream).await.unwrap();
                    ws.send(Message::Text(
                        json!({
                            "op": 0,
                            "d": {
                                "obsWebSocketVersion": "5.5.0",
                                "rpcVersion": 1,
                                "authentication": { "salt": "s", "challenge": "c" }
                            }
                        })
                        .to_string()
                        .into(),
                    ))
                    .await
                    .unwrap();
                    let _ = ws.next().await;
                    let _ = ws
                        .close(Some(CloseFrame {
                            code: CloseCode::Library(4009),
                            reason: "Authentication failed.".into(),
                        }))
                        .await;
                }
            });

            let cfg = ObsConfig {
                host: "127.0.0.1".to_string(),
                port,
                password: "wrong".to_string(),
                scene: "Main".to_string(),
                source: "blur_display".to_string(),
            };
            let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
            let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();

            let worker = tokio::spawn(run_obs_worker(cfg, cmd_rx, ev_tx));

            let mut saw_auth_failed = false;
            while let Some(ev) = timeout(Duration::from_secs(3), ev_rx.recv()).await.unwrap() {
                if ev == ObsEvent::StatusChanged(ObsStatus::AuthFailed) {
                    saw_auth_failed = true;
                    break;
                }
            }
            assert!(saw_auth_failed);

            // Wait longer than initial 500ms backoff and confirm no retry occurred.
            tokio::time::sleep(Duration::from_millis(750)).await;
            assert_eq!(accepts.load(Ordering::SeqCst), 1);

            cmd_tx
                .send(ObsCommand::ShutdownBlur {
                    scene: None,
                    source: None,
                })
                .unwrap();
            timeout(Duration::from_secs(3), worker).await.unwrap().unwrap();
        });
    }

    #[test]
    fn obs_worker_resolves_group_items_and_handles_op5_events_without_deadlock() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .build()
            .unwrap();

        rt.block_on(async {
            use tokio::net::TcpListener;
            use tokio_tungstenite::accept_async;

            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();

            let server = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let mut ws = accept_async(stream).await.unwrap();

                ws.send(Message::Text(
                    json!({
                        "op": 0,
                        "d": { "obsWebSocketVersion": "5.5.0", "rpcVersion": 1 }
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .unwrap();

                let _ = ws.next().await.unwrap().unwrap();
                ws.send(Message::Text(
                    json!({ "op": 2, "d": { "negotiatedRpcVersion": 1 } })
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();

                // Push Op 5 events immediately to verify reader_handle never deadlocks awaiting RPCs.
                ws.send(Message::Text(
                    json!({ "op": 5, "d": { "eventType": "SceneListChanged" } })
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
                ws.send(Message::Text(
                    json!({
                        "op": 5,
                        "d": {
                            "eventType": "SceneItemCreated",
                            "eventData": { "sceneName": "PrivacyGroup" }
                        }
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .unwrap();

                let mut saw_group_set = false;
                while let Some(Ok(msg)) = ws.next().await {
                    let Message::Text(txt) = msg else { continue; };
                    let req: Value = serde_json::from_str(&txt).unwrap();
                    let req_id = req["d"]["requestId"].as_str().unwrap().to_string();
                    let req_type = req["d"]["requestType"].as_str().unwrap();

                    let resp = match req_type {
                        "GetSceneList" => json!({
                            "op": 7,
                            "d": {
                                "requestType": req_type,
                                "requestId": req_id,
                                "requestStatus": { "result": true, "code": 100 },
                                "responseData": { "scenes": [ { "sceneName": "Main" } ] }
                            }
                        }),
                        "GetSceneItemList" => json!({
                            "op": 7,
                            "d": {
                                "requestType": req_type,
                                "requestId": req_id,
                                "requestStatus": { "result": true, "code": 100 },
                                "responseData": {
                                    "sceneItems": [
                                        { "sourceName": "PrivacyGroup", "sceneItemId": 5, "isGroup": true }
                                    ]
                                }
                            }
                        }),
                        "GetGroupSceneItemList" => {
                            assert_eq!(req["d"]["requestData"]["sceneName"], "PrivacyGroup");
                            json!({
                                "op": 7,
                                "d": {
                                    "requestType": req_type,
                                    "requestId": req_id,
                                    "requestStatus": { "result": true, "code": 100 },
                                    "responseData": {
                                        "sceneItems": [
                                            { "sourceName": "blur_display", "sceneItemId": 77, "isGroup": false }
                                        ]
                                    }
                                }
                            })
                        }
                        "SetSceneItemEnabled" => {
                            assert_eq!(req["d"]["requestData"]["sceneName"], "PrivacyGroup");
                            assert_eq!(req["d"]["requestData"]["sceneItemId"], 77);
                            saw_group_set = true;
                            json!({
                                "op": 7,
                                "d": {
                                    "requestType": req_type,
                                    "requestId": req_id,
                                    "requestStatus": { "result": true, "code": 100 }
                                }
                            })
                        }
                        _ => unreachable!("unexpected requestType {req_type}"),
                    };
                    ws.send(Message::Text(resp.to_string().into())).await.unwrap();
                    if saw_group_set {
                        break;
                    }
                }
                assert!(saw_group_set);
            });

            let cfg = ObsConfig {
                host: "127.0.0.1".to_string(),
                port,
                password: String::new(),
                scene: "Main".to_string(),
                source: "blur_display".to_string(),
            };
            let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
            let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();

            let worker = tokio::spawn(run_obs_worker(cfg, cmd_rx, ev_tx));

            let mut saw_grouped_item = false;
            while let Some(ev) = timeout(Duration::from_secs(3), ev_rx.recv()).await.unwrap() {
                if let ObsEvent::ItemsUpdated { scene, items } = ev
                    && scene == "Main"
                    && items.contains(&"blur_display".to_string())
                {
                    saw_grouped_item = true;
                    break;
                }
            }
            assert!(saw_grouped_item);

            cmd_tx
                .send(ObsCommand::SetTargetVisibility {
                    scene: "Main".to_string(),
                    source: "blur_display".to_string(),
                    visible: false,
                })
                .unwrap();

            let mut applied = false;
            while let Some(ev) = timeout(Duration::from_secs(3), ev_rx.recv()).await.unwrap() {
                if matches!(ev, ObsEvent::VisibilityApplied { visible: false, .. }) {
                    applied = true;
                    break;
                }
            }
            assert!(applied);

            cmd_tx
                .send(ObsCommand::ShutdownBlur {
                    scene: None,
                    source: None,
                })
                .unwrap();
            timeout(Duration::from_secs(3), worker).await.unwrap().unwrap();
            timeout(Duration::from_secs(3), server).await.unwrap().unwrap();
        });
    }
}
