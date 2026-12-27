//! PeerCode CLI: always-on node (spec §9.3).
//!
//! ```text
//! peercode --always-on --room <room_id> --data ./session-data
//! ```
//!
//! - Persists the Y.Doc in memory + on disk (SQLite + periodic snapshot).
//! - Reconnects automatically (persistent iroh identity: key on disk).
//! - Acts as hub for sessions > 15 peers.
//! - This is not a LoneForge cloud: it is the user's cloud
//!   (their VPS, their old PC, their NAS).

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use clap::Parser;
use n0_future::StreamExt;
use peercode_core::crdt_bridge::CrdtBridge;
use peercode_core::discovery;
use peercode_core::gossip::PeerNetwork;
use peercode_core::protocol::{DataMessage, Hello, PeerInfo, RejectReason, Welcome};
use peercode_core::session::{SessionManager, Topology};
use peercode_core::storage::{SnapshotManifest, Storage};
use peercode_core::{ORIGIN_NETWORK, PROTOCOL_VERSION};

/// CLI arguments.
#[derive(Parser, Debug)]
#[command(
    name = "peercode",
    version,
    about = "P2P collaborative code editor — always-on node"
)]
struct Args {
    /// Runs the node in always-on mode (hub / headless host).
    #[arg(long)]
    always_on: bool,

    /// room_id of the session (32 hex characters). If absent, a
    /// new session is created and its room_id displayed.
    #[arg(long)]
    room: Option<String>,

    /// Data directory (SQLite, iroh key, snapshots).
    #[arg(long, default_value = "./session-data")]
    data: PathBuf,

    /// Name of the session created if `--room` is absent.
    #[arg(long, default_value = "PeerCode session")]
    name: String,

    /// Uses the n0 relays for Internet connectivity (disabled by
    /// default: zero telemetry, LAN/direct connectivity only).
    #[arg(long)]
    n0_relay: bool,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Loads or creates the persistent iroh identity (`<data>/node_key.bin`).
fn load_or_create_secret(data_dir: &std::path::Path) -> Result<iroh::SecretKey> {
    let path = data_dir.join("node_key.bin");
    if path.exists() {
        let bytes = std::fs::read(&path)?;
        if bytes.len() == 32 {
            return Ok(iroh::SecretKey::from_bytes(&bytes.try_into().unwrap()));
        }
        tracing::warn!("invalid iroh key, regenerating");
    }
    let key = iroh::SecretKey::generate();
    std::fs::write(&path, key.to_bytes())?;
    Ok(key)
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let args = Args::parse();
    if !args.always_on {
        anyhow::bail!(
            "This binary only supports --always-on mode (spec §9.3). \
             The graphical application is peercode-desktop."
        );
    }
    std::fs::create_dir_all(&args.data)?;
    let db_path = peercode_core::storage::default_db_path(&args.data);

    // 1. SQLite storage (sessions, projects, peers, chat) — spec §4.2.
    let db_path = peercode_core::storage::default_db_path(&args.data);
    let storage = Storage::open(&db_path)?;

    // 2. Persistent iroh identity (spec §9.3: automatic reconnection)
    //    + network BEFORE the session: the NodeId and the actual QUIC port go
    //    into the full invite code (spec §5.1).
    let secret = load_or_create_secret(&args.data)?;
    let network = Arc::new(PeerNetwork::new(Some(secret), args.n0_relay).await?);
    let node_id_bytes = network.node_id_bytes();
    let bound_port = network.bound_port();

    // 3. Session: resume by room_id or creation.
    let mut sessions = SessionManager::new(storage);
    let (session, created) = match &args.room {
        Some(hex_room) => {
            let room_id = parse_room_id(hex_room)?;
            let lookup = Storage::open(&db_path)?
                .load_session_by_room(&room_id)?
                .filter(|s| s.is_host);
            match lookup {
                Some(mut s) => {
                    // The port / actual NodeId may have changed since the
                    // last run: regenerate the full invitation.
                    s.port = bound_port;
                    s.host_node_id = Some(node_id_bytes);
                    let payload = s.full_invite(node_id_bytes);
                    s.invite_code = payload.to_invite_code();
                    s.invite_display = payload.to_display_code();
                    sessions.load_session(s.clone());
                    (s, false)
                }
                None => (
                    sessions.create_session(&args.name, bound_port, node_id_bytes, now_ms())?,
                    true,
                ),
            }
        }
        None => (
            sessions.create_session(&args.name, bound_port, node_id_bytes, now_ms())?,
            true,
        ),
    };

    // 4. Gossip topic.
    let topic_handle = network.subscribe_topic(&session.room_id, vec![]).await?;
    let (sender, mut receiver) = topic_handle.split();

    // 5. CRDT ↔ disk bridge (spec §6).
    let project_dir = args.data.join("project");
    std::fs::create_dir_all(&project_dir)?;
    let mut bridge = CrdtBridge::open_project(&project_dir, now_ms())?;
    bridge.start_watcher()?;
    let bridge = Arc::new(Mutex::new(bridge));

    // 6. Main loop: gossip (reception) + broadcast of locally produced
    //    updates + debounced flush + periodic snapshot.
    let room_id = session.room_id;
    let display = session.invite_display.clone();
    let sessions_hs = Arc::new(Mutex::new(sessions));
    let session_id = session.id.clone();

    // 6a. Host handshake: verifies token + version, registers the peer,
    //     returns the full snapshot (spec §5.2).
    let sessions_handshake = sessions_hs.clone();
    let bridge_handshake = bridge.clone();
    let net_handshake = network.clone();
    let hello_handler = std::sync::Arc::new(move |hello: Hello| {
        let mut sessions = sessions_handshake.lock().unwrap();
        validate_hello(&mut *sessions, &bridge_handshake, hello)
    });
    tokio::spawn(async move {
        net_handshake.run_accept_loop(hello_handler).await;
    });

    // 6b. mDNS publication (spec §5.1): TXT {room, node, host_name, version}.
    let room_hex = hex(&room_id);
    let node_hex = peercode_core::protocol::hex(&node_id_bytes);
    let mdns = match discovery::register(&room_hex, "peercode-host", bound_port.max(1), &node_hex) {
        Ok(daemon) => Some(daemon),
        Err(e) => {
            tracing::warn!("mDNS unavailable: {e}");
            None
        }
    };

    let node_id = network.node_id().to_string();
    println!("┌──────────────────────────────────────────────────────────┐");
    println!("│  PeerCode — always-on node                               │");
    println!("├──────────────────────────────────────────────────────────┤");
    println!("│  iroh NodeId : {node_id}");
    if created {
        println!("│  room_id     : {room_hex}   (new session)");
    } else {
        println!("│  room_id     : {room_hex}   (resumed session)");
    }
    println!("│  Short code    : {display}");
    println!("│  Full code : {}", session.invite_code);
    println!("│  Data       : {}", args.data.display());
    println!("└──────────────────────────────────────────────────────────┘");

    let mut displayed_topology = Topology::Mesh;
    let mut snapshot_interval = tokio::time::interval(Duration::from_secs(30));
    let mut bridge_tick = tokio::time::interval(Duration::from_millis(100));
    let net_loop = network.clone();
    loop {
        tokio::select! {
            // Incoming updates from the mesh / hub.
            event = receiver.next() => {
                let Some(event) = event else { break };
                match event {
                    Ok(event) => {
                        if let Some(payload) = PeerNetwork::event_data(&event) {
                            let Ok(msg) = postcard::from_bytes::<DataMessage>(&payload) else {
                                continue;
                            };
                            handle_data_message(msg, &bridge, &db_path, &sessions_hs, &session_id)
                                .await;
                        }
                    }
                    Err(e) => {
                        tracing::warn!("gossip: {e}");
                    }
                }
            }
            // Debounced flush + broadcast of local updates (spec §6.1).
            _ = bridge_tick.tick() => {
                let mut updates = {
                    let mut b = match bridge.try_lock() {
                        Ok(b) => b,
                        Err(_) => continue,
                    };
                    match b.tick() {
                        Ok((written, external)) => {
                            if written > 0 || !external.is_empty() {
                                tracing::debug!("tick: {written} file(s) written, {} disk event(s)", external.len());
                            }
                            b.drain_updates()
                        }
                        Err(e) => {
                            tracing::warn!("bridge: {e}");
                            Vec::new()
                        }
                    }
                };
                for update in updates.drain(..) {
                    let msg = DataMessage::YjsUpdate(peercode_core::protocol::sync::encode_update(&update));
                    if let Err(e) = net_loop.broadcast(&sender, &msg).await {
                        tracing::warn!("broadcast: {e}");
                    }
                }
            }
            // Periodic snapshot (SQLite + yjs_state, session resume).
            _ = snapshot_interval.tick() => {
                let Ok(storage) = Storage::open(&db_path) else { continue };
                let (state, files) = match bridge.lock() {
                    Ok(b) => (b.project().full_state(), b.project().list_files()),
                    Err(_) => continue,
                };
                let manifest = SnapshotManifest {
                    name: "always-on session".into(),
                    created_at: now_ms(),
                    peers: Vec::new(),
                    files,
                };
                let snap_path = args.data.join("snapshots/latest.peercode");
                if let Err(e) = peercode_core::storage::export_snapshot(&snap_path, &room_id, &state, &manifest) {
                    tracing::warn!("snapshot: {e}");
                }
                let _ = storage.upsert_project(
                    "always-on-project",
                    &session_id,
                    "always-on project",
                    &project_dir.to_string_lossy(),
                    &state,
                    now_ms(),
                );
            }
            // Clean shutdown on Ctrl+C (spec §9.3: the always-on node closes
            // the endpoint and unregisters mDNS).
            _ = tokio::signal::ctrl_c() => {
                tracing::info!("Ctrl+C: stopping the always-on node");
                break;
            }
        }

        // Fallback hub election (spec §9.2): the smallest NodeId.
        if let Ok(s) = sessions_hs.lock() {
            let topology = s
                .active_session()
                .map(|s| s.topology())
                .unwrap_or(Topology::Mesh);
            if topology != displayed_topology {
                displayed_topology = topology;
                match topology {
                    Topology::Hub => {
                        if let Ok(Some(hub)) = s.elect_hub(&session_id) {
                            tracing::info!("hub topology: elected hub = {hub:?}");
                        }
                    }
                    Topology::Mesh => tracing::info!("back to P2P mesh"),
                }
            }
        }
    }

    // 7. Clean shutdown: QUIC endpoint closed, mDNS publication removed.
    network.shutdown().await;
    if let Some(daemon) = mdns {
        discovery::unregister(&daemon, &room_hex);
    }
    Ok(())
}

/// Handles an incoming gossip message: Yjs (origin "network"), awareness
/// (ephemeral, used as heartbeat) and chat (persisted).
async fn handle_data_message(
    msg: DataMessage,
    bridge: &Arc<Mutex<CrdtBridge>>,
    db_path: &std::path::Path,
    sessions: &Arc<Mutex<SessionManager>>,
    session_id: &str,
) {
    match msg {
        DataMessage::YjsUpdate(update) => {
            if let Ok(mut b) = bridge.lock() {
                if let Err(e) = b.apply_remote_update(&update, ORIGIN_NETWORK) {
                    tracing::warn!("Yjs update: {e}");
                }
            }
        }
        DataMessage::AwarenessUpdate(envelope) => {
            // Ephemeral awareness (spec §5.4): never persisted, but the
            // sender NodeId serves as heartbeat (last_seen_at).
            if let Ok(mut s) = sessions.lock() {
                let _ = s.touch_peer(session_id, envelope.node_id, now_ms());
            }
            tracing::debug!("awareness: {} bytes", envelope.payload.len());
        }
        DataMessage::Chat(chat) => {
            if let Ok(storage) = Storage::open(db_path) {
                let _ = storage.insert_chat_message(&peercode_core::storage::ChatMessage {
                    id: chat.id,
                    session_id: session_id.to_string(),
                    sender_node_id: chat.sender_node_id,
                    sender_name: chat.sender_name,
                    content: chat.content,
                    sent_at: chat.sent_at,
                });
            }
        }
    }
}

/// Validates a `Hello`: version, room, HMAC token + 5-minute expiration,
/// available slots (spec §5.2, §10). Returns the `Welcome` (snapshot + peers).
fn validate_hello(
    sessions: &mut SessionManager,
    bridge: &Arc<Mutex<CrdtBridge>>,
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
    if session.topology() == Topology::Hub {
        // Hub-and-spoke (spec §9.2): the hub relays raw updates without
        // merging them; the member limit is that of the gossip swarm.
        tracing::debug!("hub mode active");
    }
    let room_secret = session.secret;
    let session_id = session.id.clone();
    let display_code = session.invite_display.clone();
    peercode_core::protocol::verify_token(&room_secret, &hello, now).map_err(|e| match e {
        peercode_core::CoreError::ExpiredToken => RejectReason::ExpiredToken,
        _ => RejectReason::InvalidToken,
    })?;
    let state = match bridge.lock() {
        Ok(b) => b.project().full_state(),
        Err(_) => return Err(RejectReason::RoomFull),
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
    tracing::info!(
        "peer accepted: {} ({}) — session {display_code}",
        hello.display_name,
        peer.color
    );
    Ok(Welcome {
        room_state: state,
        peers,
        host_name: "peercode-always-on".into(),
        protocol_version: PROTOCOL_VERSION,
    })
}

/// Parses a hexadecimal room_id (16 bytes = 32 characters).
fn parse_room_id(hex_str: &str) -> Result<[u8; 16]> {
    let s = hex_str.trim().to_lowercase();
    if s.len() != 32 {
        anyhow::bail!("invalid room_id: expected 32 hex characters");
    }
    let mut out = [0u8; 16];
    for i in 0..16 {
        out[i] = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16)
            .with_context(|| format!("room_id: byte {i}"))?;
    }
    Ok(out)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
