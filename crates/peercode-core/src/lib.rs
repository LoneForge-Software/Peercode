//! # peercode-core
//!
//! Shared library of PeerCode, the local-first, P2P and offline-capable
//! collaborative code editor by LoneForge Software.
//!
//! Modules:
//! - [`error`]      : unified error types.
//! - [`protocol`]   : binary Hello/Welcome messages (postcard), HMAC-SHA256
//!                    token, base32 invite codes, Yjs sync helpers
//!                    (SyncStep1/2/Update).
//! - [`session`]    : session, peer, color and secret rotation (revocation)
//!                    management.
//! - [`crdt_bridge`]: loop-free file ↔ CRDT bridge (yrs ↔ disk),
//!                    atomic writes + watcher (spec §6).
//! - [`discovery`]  : mDNS discovery `_peercode._udp.local.` and QR code
//!                    URL `peercode://join?...` (spec §5.1).
//! - [`gossip`]     : iroh node (QUIC), gossip topic `peercode/v1/<room_id>`,
//!                    mesh ≤ 15 peers / hub-and-spoke beyond (spec §9).
//! - [`storage`]    : SQLite (sessions, projects, peers, chat) and the
//!                    `.peercode` binary snapshot format (spec §4.2, §11.1).

pub mod crdt_bridge;
pub mod discovery;
pub mod error;
pub mod gossip;
pub mod protocol;
pub mod session;
pub mod storage;

pub use error::{CoreError, Result};

// ---------------------------------------------------------------------------
// Global protocol constants (spec §1, §5, §6, §9)
// ---------------------------------------------------------------------------

/// Version of the binary Hello/Welcome protocol.
pub const PROTOCOL_VERSION: u16 = 1;

/// Prefix of iroh gossip topics (spec §5.3).
pub const GOSSIP_TOPIC_PREFIX: &str = "peercode/v1/";

/// QUIC ALPN used by iroh for direct connections.
pub const ALPN: &[u8] = b"peercode/v1";

/// Maximum P2P mesh size before switching to hub-and-spoke (spec §9.1).
pub const MAX_MESH_PEERS: usize = 15;

/// Disk write debounce of the CRDT bridge (spec §6.1).
pub const DEBOUNCE_MS: u64 = 200;

/// Authentication token validity window (spec §5.2: 5 min).
pub const TOKEN_TTL_SECS: u64 = 300;

/// Awareness presence timeout: a disconnected peer disappears after 30 s
/// (spec §5.4).
pub const AWARENESS_TIMEOUT_SECS: u64 = 30;

/// Magic of the `.peercode` snapshot format (spec §11.1).
pub const SNAPSHOT_MAGIC: &[u8; 8] = b"PCODE\0\0\0";

/// Yjs client identity on the Rust backend side (origin of transactions
/// applied from the network).
pub const ORIGIN_NETWORK: &str = "network";

/// Origin of transactions triggered by the disk watcher (loop-prevention
/// marker, spec §6.1).
pub const ORIGIN_DISK: &str = "disk";

/// Origin of transactions applied from the frontend (IPC).
pub const ORIGIN_LOCAL_UI: &str = "local-ui";

/// Name of the root Y.Map of the project Y.Doc (spec §4.1).
pub const FILES_MAP: &str = "files";

/// Palette of 12 predefined peer colors (spec §8.2).
pub const PEER_COLORS: [&str; 12] = [
    "#3b82f6", "#10b981", "#f59e0b", "#8b5cf6", "#ef4444", "#14b8a6",
    "#f97316", "#ec4899", "#22c55e", "#6366f1", "#eab308", "#06b6d4",
];
