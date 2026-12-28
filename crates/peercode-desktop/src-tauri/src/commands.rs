//! Tauri commands (IPC) — spec §13 + extensions used by the UI.
//!
//! Data flow (spec §2):
//! - The user edits in Monaco → Yjs captures the deltas → IPC
//!   `apply_yjs_update` → CRDT bridge (yrs) → iroh gossip.
//! - Updates received from gossip → CRDT bridge → `yjs-update` event → Monaco.
//! - In parallel, the anti-loop bridge writes changes to disk
//!   (real files) with debounce + atomic write (spec §6).
//!
//! Real connection (spec §5.1, §5.2): the full invitation code is a
//! connectable payload (iroh node_id + port + room_id + room_secret); the
//! guest resolves the host's direct address via mDNS, dials over QUIC,
//! performs the Hello/Welcome handshake and applies the received snapshot.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use iroh_gossip::GossipSender;
use mdns_sd::ServiceDaemon;
use peercode_core::crdt_bridge::CrdtBridge;
use peercode_core::discovery::{self, DiscoveredSession};
use peercode_core::gossip::PeerNetwork;
use peercode_core::protocol::{
    ChatPayload, DataMessage, FullInvitePayload, Hello, PeerInfo, RejectReason, Welcome,
};
use peercode_core::session::{SessionInfo, SessionManager};
use peercode_core::storage::{ChatMessage, SnapshotManifest};
use peercode_core::{AWARENESS_TIMEOUT_SECS, ORIGIN_LOCAL_UI, ORIGIN_NETWORK, PROTOCOL_VERSION};
use tauri::{AppHandle, Emitter, State};

use crate::vscode_server::{ServerInfo, VSCodeServer};

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn err(e: impl std::fmt::Display) -> String {
    tracing::warn!("command: {e}");
    format!("{e}")
}

/// Shared application state (Tauri managed state).
pub struct AppState {
    pub sessions: Arc<Mutex<SessionManager>>,
    pub bridge: Arc<Mutex<Option<CrdtBridge>>>,
    pub network: Mutex<Option<NetworkBundle>>,
    pub vscode: VSCodeServer,
    pub display_name: Mutex<String>,
    /// Room mirror directory (guests, imports): every session
    /// without a local project opens a bridge here (local-first, spec §1).
    pub rooms_dir: PathBuf,
}

/// Active network of a session (endpoint + gossip + tasks).
pub struct NetworkBundle {
    pub node: Arc<PeerNetwork>,
    /// Broadcast on the topic (clonable, independent of the receiver).
    pub sender: GossipSender,
    pub session_id: String,
    pub room_hex: String,
    pub mdns_daemon: Option<ServiceDaemon>,
    /// Fingerprints of already-broadcast updates (anti-echo).
    pub seen: Arc<Mutex<HashSet<u64>>>,
    pub tasks: Vec<tokio::task::JoinHandle<()>>,
}

// ---------------------------------------------------------------------------
// Sessions (spec §13)
// ---------------------------------------------------------------------------

/// Creates a session and generates the full connectable invitation code
/// (real node_id + QUIC port, spec §13, §5.1).
#[tauri::command]
pub async fn create_session(
    name: String,
    state: State<'_, AppState>,
    app: AppHandle,
) -> Result<SessionInfo, String> {
    let network = get_or_create_network(&state).await?;
    let node_id = network.node_id_bytes();
    let port = network.bound_port();
    let session = state
        .sessions
        .lock()
        .unwrap()
        .create_session(&name, port, node_id, now_ms())
        .map_err(err)?;
    let info = SessionInfo::from(&session);
    attach_network(
        &state,
        app,
        network,
        &session.id,
        &session.room_id,
        true,
        vec![],
    )
    .await?;
    Ok(info)
}

/// Joins a session by full invitation code or QR (spec §13, §5.1,
/// §5.2): real dial of the host, Hello/Welcome handshake, application of
/// the received snapshot, then joining the gossip topic with the host as
/// bootstrap.
#[tauri::command]
pub async fn join_session(
    code: String,
    displayName: String,
    state: State<'_, AppState>,
    app: AppHandle,
) -> Result<SessionInfo, String> {
    *state.display_name.lock().unwrap() = displayName;
    let trimmed = code.trim().to_string();
    // Full code (PC-…) or QR content (peercode://join?…).
    let (payload, qr_ip) = if trimmed.starts_with("peercode://") {
        FullInvitePayload::from_qr_url(&trimmed).map_err(err)?
    } else {
        (
            FullInvitePayload::from_invite_code(&trimmed).map_err(err)?,
            None,
        )
    };
    let network = get_or_create_network(&state).await?;
    let display = state.display_name.lock().unwrap().clone();
    let session = state
        .sessions
        .lock()
        .unwrap()
        .join_session(&trimmed, &display, now_ms())
        .map_err(err)?;
    let info = SessionInfo::from(&session);

    // Resolve the host's direct address: QR IP, otherwise mDNS.
    let direct = resolve_host_direct(&payload, qr_ip).await?;
    let host_node_id = payload.node_id;
    let host_id = iroh::EndpointId::from_bytes(&host_node_id).map_err(err)?;

    // Real handshake (spec §5.2).
    let hello = network.make_hello(session.room_id, &session.secret, &display);
    let welcome = network
        .guest_handshake(
            PeerNetwork::host_addr(host_node_id, direct).map_err(err)?,
            hello,
        )
        .await
        .map_err(err)?;
    tracing::info!(
        "handshake succeeded: {} peers already present, {} byte snapshot",
        welcome.peers.len(),
        welcome.room_state.len()
    );

    // Join the gossip topic with the host as bootstrap (spec §5.3).
    attach_network(
        &state,
        app,
        network,
        &session.id,
        &session.room_id,
        false,
        vec![host_id],
    )
    .await?;

    // Room mirror + projection of the received snapshot.
    ensure_room_bridge(&state, &session.id)?;
    apply_room_state(&state, &welcome.room_state)?;

    Ok(info)
}

/// Joins by direct IP: resolves the host's NodeId via mDNS (spec §5.1).
/// Authentication requires the room_secret: either a full code / QR
/// (`code`), or a session already joined with this room_id.
#[tauri::command]
pub async fn join_by_ip(
    ip: String,
    port: u16,
    code: Option<String>,
    state: State<'_, AppState>,
    app: AppHandle,
) -> Result<SessionInfo, String> {
    let found = discovery::browse(3000).map_err(err)?;
    let matched = found
        .iter()
        .find(|s| s.ip == ip && (port == 0 || s.port == port))
        .cloned()
        .ok_or_else(|| format!("no PeerCode session found on the LAN ({ip}:{port})"))?;
    let direct_ip: std::net::IpAddr = matched.ip.parse().map_err(|e| format!("invalid IP: {e}"))?;

    // Auth: full code provided > session already known for this room_id.
    let payload = match code.as_deref().map(str::trim).filter(|c| !c.is_empty()) {
        Some(c) if c.starts_with("peercode://") => {
            FullInvitePayload::from_qr_url(c).map_err(err)?.0
        }
        Some(c) => FullInvitePayload::from_invite_code(c).map_err(err)?,
        None => {
            let room_id = parse_hex_room(&matched.room_id)?;
            let known = state
                .sessions
                .lock()
                .unwrap()
                .storage()
                .load_session_by_room(&room_id)
                .map_err(err)?
                .and_then(|s| (!s.invite_code.is_empty()).then(|| s.invite_code))
                .and_then(|c| FullInvitePayload::from_invite_code(&c).ok());
            known.ok_or_else(|| {
                "discovered session but authentication required: paste the host's full code or QR"
                    .to_string()
            })?
        }
    };
    if payload.room_id != parse_hex_room(&matched.room_id)?
        || payload.node_id
            != peercode_core::protocol::parse_hex_32(matched.node_id.clone()).map_err(err)?
    {
        return Err("the invitation does not match the selected LAN session".into());
    }

    let network = get_or_create_network(&state).await?;
    let display = state.display_name.lock().unwrap().clone();
    let code_str = payload.to_invite_code();
    let session = state
        .sessions
        .lock()
        .unwrap()
        .join_session(&code_str, &display, now_ms())
        .map_err(err)?;
    let info = SessionInfo::from(&session);

    let host_node_id = payload.node_id;
    let host_id = iroh::EndpointId::from_bytes(&host_node_id).map_err(err)?;
    let hello = network.make_hello(session.room_id, &session.secret, &display);
    let welcome = network
        .guest_handshake(
            PeerNetwork::host_addr(host_node_id, Some((direct_ip, matched.port))).map_err(err)?,
            hello,
        )
        .await
        .map_err(err)?;
    tracing::info!("join_by_ip: handshake succeeded with {}", matched.host_name);

    attach_network(
        &state,
        app,
        network,
        &session.id,
        &session.room_id,
        false,
        vec![host_id],
    )
    .await?;
    ensure_room_bridge(&state, &session.id)?;
    apply_room_state(&state, &welcome.room_state)?;
    Ok(info)
}

/// Reopens a recent session (host or guest): SQLite reload,
/// invitation regeneration (real port/node for the host), bridge
/// restored from the persisted Yjs snapshot.
#[tauri::command]
pub async fn restore_session(
    sessionId: String,
    state: State<'_, AppState>,
    app: AppHandle,
) -> Result<serde_json::Value, String> {
    let (mut s, stored_state, stored_root) = {
        let sessions = state.sessions.lock().unwrap();
        let storage = sessions.storage();
        let s = storage
            .load_session_by_id(&sessionId)
            .map_err(err)?
            .ok_or_else(|| "session not found".to_string())?;
        let stored_state = storage.get_project_state(&sessionId).map_err(err)?;
        let stored_root = storage
            .list_projects()
            .map_err(err)?
            .into_iter()
            .find(|p| p.session_id == sessionId)
            .map(|p| p.root_path);
        (s, stored_state, stored_root)
    };
    let network = get_or_create_network(&state).await?;
    let node_id = network.node_id_bytes();
    let port = network.bound_port();

    if s.is_host {
        // Invitation regenerated with the current network settings.
        s.port = port;
        s.host_node_id = Some(node_id);
        let payload = s.full_invite(node_id);
        s.invite_code = payload.to_invite_code();
        s.invite_display = payload.to_display_code();
    }
    state.sessions.lock().unwrap().load_session(s.clone());

    // Bridge: local project if it still exists, otherwise room mirror.
    let root = stored_root
        .filter(|p| std::path::Path::new(p).is_dir())
        .map(PathBuf::from)
        .unwrap_or_else(|| state.rooms_dir.join(&sessionId));
    std::fs::create_dir_all(&root).map_err(err)?;
    let mut bridge =
        CrdtBridge::open_project(std::path::Path::new(&root), now_ms()).map_err(err)?;
    if let Some(st) = stored_state.as_deref() {
        bridge.project().apply_update(st).map_err(err)?;
    }
    bridge.start_watcher().map_err(err)?;
    let files = bridge.project().list_files();
    let full_state = bridge.project().full_state();
    *state.bridge.lock().unwrap() = Some(bridge);

    let is_host = s.is_host;
    let room_id = s.room_id;
    // Bootstrap: the host for a guest (spec §5.3).
    let bootstrap: Vec<iroh::EndpointId> = match s.host_node_id {
        Some(h) if !is_host && h != node_id => {
            vec![iroh::EndpointId::from_bytes(&h).map_err(|e| format!("invalid NodeId: {e}"))?]
        }
        _ => vec![],
    };
    attach_network(&state, app, network, &s.id, &room_id, is_host, bootstrap).await?;

    let info = SessionInfo::from(&s);
    Ok(serde_json::json!({
        "info": info,
        "state": full_state,
        "project_path": root.to_string_lossy(),
        "files": files,
    }))
}

/// Leaves the session: stops tasks, mDNS unregistration, clean
/// shutdown of the QUIC endpoint (spec §13).
#[tauri::command]
pub async fn leave_session(sessionId: String, state: State<'_, AppState>) -> Result<(), String> {
    let bundle = state.network.lock().unwrap().take();
    if let Some(bundle) = bundle {
        if let Some(daemon) = bundle.mdns_daemon {
            discovery::unregister(&daemon, &bundle.room_hex);
        }
        for task in bundle.tasks {
            task.abort();
        }
        bundle.node.shutdown().await;
    }
    *state.bridge.lock().unwrap() = None;
    tracing::info!("left session: {sessionId}");
    Ok(())
}

/// Lists recent sessions (UI extension, spec §8.1).
#[tauri::command]
pub async fn list_sessions(
    state: State<'_, AppState>,
) -> Result<Vec<peercode_core::session::RecentSession>, String> {
    state
        .sessions
        .lock()
        .unwrap()
        .storage()
        .list_sessions()
        .map_err(err)
}

/// Lists connected peers (spec §13) — purges peers silent for more
/// than 30 s (spec §5.4).
#[tauri::command]
pub async fn list_peers(
    sessionId: String,
    state: State<'_, AppState>,
) -> Result<Vec<peercode_core::session::PeerState>, String> {
    let now = now_ms();
    let timeout_ms = AWARENESS_TIMEOUT_SECS * 1000;
    let mut sessions = state.sessions.lock().unwrap();
    let stale: Vec<peercode_core::session::PeerState> = sessions
        .list_peers(&sessionId)
        .map_err(err)?
        .into_iter()
        .filter(|p| now.saturating_sub(p.last_seen_at) > timeout_ms)
        .collect();
    for p in stale {
        let _ = sessions.remove_peer(&sessionId, p.node_id);
    }
    sessions.list_peers(&sessionId).map_err(err)
}

// ---------------------------------------------------------------------------
// Chat (spec §8.3, §13)
// ---------------------------------------------------------------------------

/// Sends a chat message: persists locally then broadcasts on the topic
/// (works offline, synchronized on network return — spec §8.3).
#[tauri::command]
pub async fn send_chat(
    sessionId: String,
    content: String,
    state: State<'_, AppState>,
    app: AppHandle,
) -> Result<(), String> {
    let payload = ChatPayload {
        id: uuid::Uuid::now_v7().to_string(),
        sender_node_id: local_node_id(&state),
        sender_name: state.display_name.lock().unwrap().clone(),
        content,
        sent_at: now_ms(),
    };
    let msg = ChatMessage {
        id: payload.id.clone(),
        session_id: sessionId.clone(),
        sender_node_id: payload.sender_node_id,
        sender_name: payload.sender_name.clone(),
        content: payload.content.clone(),
        sent_at: payload.sent_at,
    };
    state
        .sessions
        .lock()
        .unwrap()
        .storage()
        .insert_chat_message(&msg)
        .map_err(err)?;
    let bundle = state
        .network
        .lock()
        .unwrap()
        .as_ref()
        .map(|b| (b.node.clone(), b.sender.clone()));
    if let Some((node, sender)) = bundle {
        node.broadcast(&sender, &DataMessage::Chat(payload))
            .await
            .map_err(err)?;
    }
    let _ = app.emit("chat-message", serde_json::json!({ "message": msg }));
    Ok(())
}

/// Fetches the chat history (spec §13).
#[tauri::command]
pub async fn get_chat_history(
    sessionId: String,
    limit: u32,
    state: State<'_, AppState>,
) -> Result<Vec<ChatMessage>, String> {
    state
        .sessions
        .lock()
        .unwrap()
        .storage()
        .chat_history(&sessionId, limit)
        .map_err(err)
}

// ---------------------------------------------------------------------------
// Project + CRDT (spec §6, §13)
// ---------------------------------------------------------------------------

/// Opens a local project: imports the tree into the Y.Doc and starts
/// the anti-loop watcher (spec §6).
#[tauri::command]
pub async fn open_project(
    sessionId: String,
    path: String,
    state: State<'_, AppState>,
) -> Result<serde_json::Value, String> {
    let mut bridge =
        CrdtBridge::open_project(std::path::Path::new(&path), now_ms()).map_err(err)?;
    bridge.start_watcher().map_err(err)?;
    let files = bridge.project().list_files();
    let full_state = bridge.project().full_state();
    *state.bridge.lock().unwrap() = Some(bridge);
    state
        .sessions
        .lock()
        .unwrap()
        .storage()
        .upsert_project(
            &sessionId,
            &sessionId,
            "project open",
            &path,
            &full_state,
            now_ms(),
        )
        .map_err(err)?;
    Ok(serde_json::json!({
        "project_id": sessionId,
        "files": files,
    }))
}

/// Creates a file: CRDT + disk, propagated to peers (spec §4.1, §6).
#[tauri::command]
pub async fn create_file(
    sessionId: String,
    relPath: String,
    name: String,
    state: State<'_, AppState>,
) -> Result<serde_json::Value, String> {
    let _ = &sessionId;
    let mut guard = state.bridge.lock().unwrap();
    let bridge = guard.as_mut().ok_or("no project open")?;
    let rel = sanitize_rel_path(&relPath, &name)?;
    let file_id = bridge.create_file(&name, &rel, now_ms()).map_err(err)?;
    Ok(serde_json::json!({ "file_id": file_id }))
}

/// Renames a file: the UUID stays stable (spec §4.1), CRDT + disk.
#[tauri::command]
pub async fn rename_file(
    sessionId: String,
    fileId: String,
    newName: String,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let _ = &sessionId;
    let new_name = sanitize_name(&newName)?;
    let mut guard = state.bridge.lock().unwrap();
    let bridge = guard.as_mut().ok_or("no project open")?;
    bridge
        .rename_file_disk(&fileId, &new_name, now_ms())
        .map_err(err)
}

/// Deletes a file: CRDT + disk.
#[tauri::command]
pub async fn delete_file(
    sessionId: String,
    fileId: String,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let _ = &sessionId;
    let mut guard = state.bridge.lock().unwrap();
    let bridge = guard.as_mut().ok_or("no project open")?;
    bridge.delete_file_disk(&fileId).map_err(err)
}

/// Full Yjs snapshot from the backend (to be applied in the frontend Y.Doc
/// after a join or a restore, origin 'remote').
#[tauri::command]
pub async fn get_room_state(
    sessionId: String,
    state: State<'_, AppState>,
) -> Result<Vec<u8>, String> {
    let _ = &sessionId;
    let guard = state.bridge.lock().unwrap();
    Ok(guard
        .as_ref()
        .map(|b| b.project().full_state())
        .unwrap_or_default())
}

/// Applies a Yjs update from the frontend (IPC → bridge → gossip, spec §2).
#[tauri::command]
pub async fn apply_yjs_update(
    sessionId: String,
    update: Vec<u8>,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let _ = sessionId;
    let mut guard = state.bridge.lock().unwrap();
    if let Some(bridge) = guard.as_mut() {
        bridge
            .apply_remote_update(&update, ORIGIN_LOCAL_UI)
            .map_err(err)?;
        // The gossip broadcast + the frontend event happen in the network
        // loop (drain of the updates produced by the bridge).
    }
    Ok(())
}

/// Broadcasts an awareness update from the frontend (presence, spec §5.4),
/// wrapped with the local NodeId (heartbeat for the host).
#[tauri::command]
pub async fn apply_awareness_update(
    sessionId: String,
    update: Vec<u8>,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let _ = sessionId;
    let node_id = local_node_id(&state);
    let bundle = state
        .network
        .lock()
        .unwrap()
        .as_ref()
        .map(|b| (b.node.clone(), b.sender.clone()));
    if let Some((node, sender)) = bundle {
        node.broadcast(
            &sender,
            &DataMessage::AwarenessUpdate(peercode_core::protocol::AwarenessEnvelope {
                node_id,
                payload: update,
            }),
        )
        .await
        .map_err(err)?;
    }
    Ok(())
}

/// Kicks a peer: room_secret rotation + new full invitation
/// code (spec §10).
#[tauri::command]
pub async fn kick_peer(
    sessionId: String,
    nodeId: Vec<u8>,
    state: State<'_, AppState>,
    app: AppHandle,
) -> Result<SessionInfo, String> {
    let mut node_id = [0u8; 32];
    let n = nodeId.len().min(32);
    node_id[..n].copy_from_slice(&nodeId[..n]);
    let host_node = local_node_id(&state);
    let session = state
        .sessions
        .lock()
        .unwrap()
        .kick_peer(&sessionId, node_id, host_node, now_ms())
        .map_err(err)?;
    let info = SessionInfo::from(&session);
    let _ = app.emit(
        "session-updated",
        serde_json::json!({ "info": info.clone() }),
    );
    Ok(info)
}

// ---------------------------------------------------------------------------
// VS Code server + import/export (spec §7, §11, §13)
// ---------------------------------------------------------------------------

/// Info of the local VS Code server (spec §13).
#[tauri::command]
pub async fn get_server_info(state: State<'_, AppState>) -> Result<ServerInfo, String> {
    Ok(state.vscode.info())
}

/// Exports the session as a `.peercode` file (spec §11.1, §13).
#[tauri::command]
pub async fn export_session(
    sessionId: String,
    path: String,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let (room_id, yjs_state, files, peers) = {
        let bridge = state.bridge.lock().unwrap();
        let yjs_state = bridge
            .as_ref()
            .map(|b| b.project().full_state())
            .unwrap_or_default();
        let files = bridge
            .as_ref()
            .map(|b| b.project().list_files())
            .unwrap_or_default();
        let room = state
            .sessions
            .lock()
            .unwrap()
            .get_session(&sessionId)
            .map(|s| {
                (
                    s.room_id,
                    s.peers.values().map(|p| p.display_name.clone()).collect(),
                )
            })
            .map_err(err)?;
        (room.0, yjs_state, files, room.1)
    };
    let manifest = SnapshotManifest {
        name: sessionId.clone(),
        created_at: now_ms(),
        peers,
        files,
    };
    peercode_core::storage::export_snapshot(
        std::path::Path::new(&path),
        &room_id,
        &yjs_state,
        &manifest,
    )
    .map_err(err)
}

/// Imports a `.peercode` file and recreates the host session with a
/// connectable invitation (spec §11.1, §13).
#[tauri::command]
pub async fn import_session(
    path: String,
    state: State<'_, AppState>,
    app: AppHandle,
) -> Result<SessionInfo, String> {
    let (room_id, yjs_state, manifest) =
        peercode_core::storage::import_snapshot(std::path::Path::new(&path)).map_err(err)?;
    let network = get_or_create_network(&state).await?;
    let node_id = network.node_id_bytes();
    let port = network.bound_port();
    let session = {
        let mut sessions = state.sessions.lock().unwrap();
        let mut s = sessions
            .create_session(&manifest.name, port, node_id, now_ms())
            .map_err(err)?;
        // Force the snapshot's room_id (Session fields are public) and
        // regenerate the full invitation with the current network settings.
        s.room_id = room_id;
        let payload = s.full_invite(node_id);
        s.invite_code = payload.to_invite_code();
        s.invite_display = payload.to_display_code();
        sessions.load_session(s.clone());
        s
    };
    // Project the snapshot into a room mirror (session resume).
    ensure_room_bridge(&state, &session.id)?;
    apply_room_state(&state, &yjs_state)?;
    let info = SessionInfo::from(&session);
    attach_network(
        &state,
        app,
        network,
        &session.id,
        &session.room_id,
        true,
        vec![],
    )
    .await?;
    Ok(info)
}

/// Discovers PeerCode sessions on the LAN via mDNS (spec §5.1).
#[tauri::command]
pub async fn discover_sessions(timeoutMs: u64) -> Result<Vec<DiscoveredSession>, String> {
    discovery::browse(timeoutMs.max(500)).map_err(err)
}

// ---------------------------------------------------------------------------
// Network + room helpers
// ---------------------------------------------------------------------------

/// Fetches the existing network or creates one.
async fn get_or_create_network(state: &State<'_, AppState>) -> Result<Arc<PeerNetwork>, String> {
    if let Some(bundle) = state.network.lock().unwrap().as_ref() {
        return Ok(bundle.node.clone());
    }
    PeerNetwork::new(None, false)
        .await
        .map_err(err)
        .map(Arc::new)
}

/// Resolves the host's direct address: QR IP if provided, otherwise mDNS
/// (spec §5.1). Returns None if only relay-based resolution is possible.
async fn resolve_host_direct(
    payload: &FullInvitePayload,
    qr_ip: Option<std::net::IpAddr>,
) -> Result<Option<(std::net::IpAddr, u16)>, String> {
    if let Some(ip) = qr_ip {
        return Ok(Some((ip, payload.port)));
    }
    let node_hex = peercode_core::protocol::hex(&payload.node_id);
    let found = discovery::resolve_host_by_node(&node_hex, 2500).map_err(err)?;
    match found {
        Some((ip, port)) => {
            let ip = ip.parse().map_err(|e| format!("invalid mDNS IP: {e}"))?;
            Ok(Some((ip, port)))
        }
        None if payload.port > 0 => {
            // No direct address: dial by NodeId alone — possible only if
            // the host is reachable via relay/lookup.
            tracing::warn!("host not resolved by mDNS: dial by NodeId alone");
            Ok(None)
        }
        None => Err(
            "host not found on LAN (mDNS). The host must be on the same network \
             (or started with --n0-relay for WAN) — otherwise use the QR."
                .to_string(),
        ),
    }
}

/// Creates the room mirror bridge if it does not exist yet (guest / import).
fn ensure_room_bridge(state: &State<'_, AppState>, session_id: &str) -> Result<(), String> {
    let mut guard = state.bridge.lock().unwrap();
    if guard.is_some() {
        return Ok(());
    }
    let dir = state.rooms_dir.join(session_id);
    std::fs::create_dir_all(&dir).map_err(err)?;
    let mut bridge = CrdtBridge::open_project(&dir, now_ms()).map_err(err)?;
    bridge.start_watcher().map_err(err)?;
    *guard = Some(bridge);
    Ok(())
}

/// Projects a Yjs state into the current bridge (Welcome snapshot / import).
fn apply_room_state(state: &State<'_, AppState>, yjs_state: &[u8]) -> Result<(), String> {
    if yjs_state.is_empty() {
        return Ok(());
    }
    let mut guard = state.bridge.lock().unwrap();
    if let Some(bridge) = guard.as_mut() {
        bridge.project().apply_update(yjs_state).map_err(err)?;
    }
    Ok(())
}

/// Attaches the network to the session: host handshake, gossip + bridge
/// loop, mDNS publication. Stores the bundle in the state.
async fn attach_network(
    state: &State<'_, AppState>,
    app: AppHandle,
    network: Arc<PeerNetwork>,
    session_id: &str,
    room_id: &[u8; 16],
    is_host: bool,
    bootstrap: Vec<iroh::EndpointId>,
) -> Result<(), String> {
    let room_hex = peercode_core::protocol::hex(room_id);
    let node_hex = peercode_core::protocol::hex(&network.node_id_bytes());
    let topic = network
        .subscribe_topic(room_id, bootstrap)
        .await
        .map_err(err)?;
    let (sender, receiver) = topic.split();
    let seen = Arc::new(Mutex::new(HashSet::new()));
    let mut tasks: Vec<tokio::task::JoinHandle<()>> = Vec::new();

    // Host handshake: Hello validation → Welcome (spec §5.2).
    if is_host {
        let sessions_hs = state.sessions.clone();
        let bridge_hs = state.bridge.clone();
        let net = network.clone();
        let hello_handler = std::sync::Arc::new(move |hello: Hello| {
            let mut sessions = sessions_hs.lock().unwrap();
            host_validate_hello(&mut *sessions, &bridge_hs, hello)
        });
        tasks.push(tokio::spawn(async move {
            net.run_accept_loop(hello_handler).await;
        }));
    }

    // mDNS publication for the host (spec §5.1): TXT {room, node, …}.
    let mdns_daemon = if is_host {
        match discovery::register(
            &room_hex,
            "peercode-host",
            network.bound_port().max(1),
            &node_hex,
        ) {
            Ok(daemon) => Some(daemon),
            Err(e) => {
                tracing::warn!("mDNS unavailable: {e}");
                None
            }
        }
    } else {
        None
    };

    // Main loop: incoming gossip + bridge (tick + drain + broadcast).
    let bridge_loop = state.bridge.clone();
    let sessions_loop = state.sessions.clone();
    let seen_loop = seen.clone();
    let net_loop = network.clone();
    let sender_loop = sender.clone();
    let sid = session_id.to_string();
    tasks.push(tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_millis(100));
        let mut receiver = receiver;
        loop {
            tokio::select! {
                event = n0_future::StreamExt::next(&mut receiver) => {
                    let Some(event) = event else { break };
                    match event {
                        Ok(event) => {
                            if let Some(payload) = PeerNetwork::event_data(&event) {
                                handle_incoming(&bridge_loop, &sessions_loop, &app, &sid, payload).await;
                            }
                        }
                        Err(e) => tracing::warn!("gossip: {e}"),
                    }
                }
                _ = tick.tick() => {
                    let updates = {
                        let mut guard = bridge_loop.lock().unwrap();
                        let bridge = match guard.as_mut() { Some(b) => b, None => continue };
                        match bridge.tick() {
                            Ok((written, external)) => {
                                if written > 0 || !external.is_empty() {
                                    tracing::debug!(
                                        "bridge: {written} written, {} disk event(s)",
                                        external.len()
                                    );
                                }
                                bridge.drain_updates()
                            }
                            Err(e) => {
                                tracing::warn!("bridge: {e}");
                                Vec::new()
                            }
                        }
                    };
                    for update in updates {
                        forward_update(
                            &net_loop,
                            &sender_loop,
                            &seen_loop,
                            update,
                            &app,
                            &sid,
                        )
                        .await;
                    }
                }
            }
        }
    }));

    *state.network.lock().unwrap() = Some(NetworkBundle {
        node: network,
        sender,
        session_id: session_id.to_string(),
        room_hex,
        mdns_daemon,
        seen,
        tasks,
    });
    Ok(())
}

/// Broadcasts an update produced locally (anti-echo by fingerprint) and
/// notifies the frontend (spec §2).
async fn forward_update(
    node: &Arc<PeerNetwork>,
    sender: &GossipSender,
    seen: &Arc<Mutex<HashSet<u64>>>,
    update: Vec<u8>,
    app: &AppHandle,
    session_id: &str,
) {
    let hash = hash_bytes(&update);
    let is_new = seen.lock().unwrap().insert(hash);
    if !is_new {
        return; // already broadcast
    }
    let _ = app.emit(
        "yjs-update",
        serde_json::json!({ "session_id": session_id, "update": update }),
    );
    let _ = node
        .broadcast(sender, &DataMessage::YjsUpdate(update))
        .await;
}

/// Handles an incoming gossip message (spec §2, §5.3, §5.4, §8.3).
async fn handle_incoming(
    bridge: &Arc<Mutex<Option<CrdtBridge>>>,
    sessions: &Arc<Mutex<SessionManager>>,
    app: &AppHandle,
    session_id: &str,
    payload: Vec<u8>,
) {
    let Ok(msg) = postcard::from_bytes::<DataMessage>(&payload) else {
        return;
    };
    match msg {
        DataMessage::YjsUpdate(update) => {
            if let Ok(mut guard) = bridge.lock() {
                if let Some(b) = guard.as_mut() {
                    let _ = b.apply_remote_update(&update, ORIGIN_NETWORK);
                }
            }
            let _ = app.emit(
                "yjs-update",
                serde_json::json!({ "session_id": session_id, "update": update }),
            );
        }
        DataMessage::AwarenessUpdate(envelope) => {
            // Ephemeral awareness: never persisted (spec §5.4); the
            // sender's NodeId serves as the heartbeat (last_seen_at).
            if let Ok(mut guard) = sessions.lock() {
                let _ = guard.touch_peer(session_id, envelope.node_id, now_ms());
            }
            let _ = app.emit(
                "awareness-update",
                serde_json::json!({ "session_id": session_id, "update": envelope.payload }),
            );
        }
        DataMessage::Chat(chat) => {
            if let Ok(mut guard) = sessions.lock() {
                let _ = guard.touch_peer(session_id, chat.sender_node_id, now_ms());
                let _ = guard.storage().insert_chat_message(&ChatMessage {
                    id: chat.id.clone(),
                    session_id: session_id.to_string(),
                    sender_node_id: chat.sender_node_id,
                    sender_name: chat.sender_name.clone(),
                    content: chat.content.clone(),
                    sent_at: chat.sent_at,
                });
            }
            let _ = app.emit(
                "chat-message",
                serde_json::json!({ "message": {
                    "id": chat.id,
                    "session_id": session_id,
                    "sender_node_id": chat.sender_node_id,
                    "sender_name": chat.sender_name,
                    "content": chat.content,
                    "sent_at": chat.sent_at,
                }}),
            );
        }
    }
}

/// Host-side handshake validation: version, room, HMAC token (5 min
/// expiration), then Welcome = full snapshot + peers (spec §5.2).
fn host_validate_hello(
    sessions: &mut SessionManager,
    bridge: &Arc<Mutex<Option<CrdtBridge>>>,
    hello: Hello,
) -> std::result::Result<Welcome, RejectReason> {
    if hello.protocol_version != PROTOCOL_VERSION {
        return Err(RejectReason::VersionMismatch);
    }
    let now = now_ms();
    let Some(session) = sessions.active_session() else {
        return Err(RejectReason::RoomFull);
    };
    if session.room_id != hello.room_id {
        return Err(RejectReason::InvalidToken);
    }
    let room_secret = session.secret;
    let session_id = session.id.clone();
    peercode_core::protocol::verify_token(&room_secret, &hello, now).map_err(|e| match e {
        peercode_core::CoreError::ExpiredToken => RejectReason::ExpiredToken,
        _ => RejectReason::InvalidToken,
    })?;
    let state = match bridge.lock().unwrap().as_ref() {
        Some(b) => b.project().full_state(),
        None => Vec::new(),
    };
    let peer = sessions
        .register_peer(&session_id, hello.guest_node_id, &hello.display_name, now)
        .map_err(|_| RejectReason::RoomFull)?;
    let peers = sessions
        .list_peers(&session_id)
        .map(|ps| {
            ps.into_iter()
                .map(|p| PeerInfo {
                    node_id: p.node_id,
                    display_name: p.display_name,
                    color: p.color,
                })
                .collect()
        })
        .unwrap_or_default();
    tracing::info!("peer accepted: {} ({})", hello.display_name, peer.color);
    Ok(Welcome {
        room_state: state,
        peers,
        host_name: "peercode-desktop".into(),
        protocol_version: PROTOCOL_VERSION,
    })
}

/// Parses a hexadecimal room_id (32 characters).
fn parse_hex_room(hex_str: &str) -> Result<[u8; 16], String> {
    peercode_core::protocol::parse_hex_16(hex_str.trim().to_string()).map_err(err)
}

/// Safe file name (no separator and no `..`).
fn sanitize_name(name: &str) -> Result<String, String> {
    let name = name.trim();
    if name.is_empty()
        || name.starts_with('.')
        || name.contains('/')
        || name.contains('\\')
        || name.contains("..")
    {
        return Err(format!("invalid file name: {name:?}"));
    }
    Ok(name.to_string())
}

/// Safe relative path: components are simple names.
fn sanitize_rel_path(rel: &str, fallback_name: &str) -> Result<PathBuf, String> {
    let rel = rel.trim();
    if rel.is_empty() {
        return Ok(PathBuf::from(sanitize_name(fallback_name)?));
    }
    let mut out = PathBuf::new();
    for component in rel.split(['/', '\\']) {
        let component = component.trim();
        if component.is_empty() || component == "." {
            continue;
        }
        if component == ".." {
            return Err("invalid relative path: '..' not allowed".to_string());
        }
        out.push(sanitize_name(component)?);
    }
    if out.as_os_str().is_empty() {
        out.push(sanitize_name(fallback_name)?);
    }
    Ok(out)
}

/// Local NodeId as 32 bytes (chat / awareness payloads).
fn local_node_id(state: &State<'_, AppState>) -> [u8; 32] {
    state
        .network
        .lock()
        .unwrap()
        .as_ref()
        .map(|b| b.node.node_id_bytes())
        .unwrap_or([0u8; 32])
}

fn hash_bytes(data: &[u8]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    data.hash(&mut hasher);
    hasher.finish()
}
