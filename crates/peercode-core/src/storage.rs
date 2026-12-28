//! SQLite persistence: sessions, projects, peers, chat (spec §4.2) + the
//! `.peercode` binary snapshot format (spec §11.1).

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use rusqlite::{params, Connection, Row};
use serde::{Deserialize, Serialize};

use crate::error::{CoreError, Result};
use crate::protocol::NodeIdBytes;
use crate::session::PeerState;
use crate::SNAPSHOT_MAGIC;

/// Exact schema of spec §4.2.
const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS sessions (
    id TEXT PRIMARY KEY,              -- UUID v7
    name TEXT NOT NULL,
    room_id BLOB NOT NULL,            -- 16 bytes
    created_at INTEGER NOT NULL,
    last_active_at INTEGER NOT NULL,
    is_host INTEGER NOT NULL DEFAULT 0,
    host_node_id BLOB,                -- iroh NodeId of the host
    invite_code TEXT,                 -- Short code (e.g. PC-7K2M-9QXR)
    secret BLOB NOT NULL              -- 32 bytes, for auth
);

CREATE TABLE IF NOT EXISTS projects (
    id TEXT PRIMARY KEY,              -- UUID v7
    session_id TEXT REFERENCES sessions(id),
    name TEXT NOT NULL,
    root_path TEXT NOT NULL,          -- Local path of the project
    yjs_state BLOB,                   -- Yjs snapshot (for resuming)
    updated_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS peers (
    session_id TEXT REFERENCES sessions(id),
    node_id BLOB NOT NULL,
    display_name TEXT,
    color TEXT,                       -- Cursor color
    last_seen_at INTEGER NOT NULL,
    PRIMARY KEY (session_id, node_id)
);

CREATE TABLE IF NOT EXISTS chat_messages (
    id TEXT PRIMARY KEY,
    session_id TEXT REFERENCES sessions(id),
    sender_node_id BLOB NOT NULL,
    sender_name TEXT,
    content TEXT NOT NULL,
    sent_at INTEGER NOT NULL
);
";

/// Encapsulated SQLite connection.
pub struct Storage {
    conn: Connection,
}

/// A persisted chat message.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessage {
    pub id: String,
    pub session_id: String,
    pub sender_node_id: NodeIdBytes,
    pub sender_name: String,
    pub content: String,
    pub sent_at: u64,
}

/// A persisted project.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectRecord {
    pub id: String,
    pub session_id: String,
    pub name: String,
    pub root_path: String,
    pub updated_at: u64,
}

impl Storage {
    /// Opens (or creates) the database at `db_path` and applies the schema.
    pub fn open(db_path: &Path) -> Result<Self> {
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(db_path)?;
        conn.execute_batch(SCHEMA)?;
        Ok(Self { conn })
    }

    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(SCHEMA)?;
        Ok(Self { conn })
    }

    // -- sessions -----------------------------------------------------------

    /// Inserts a session. `room_secret_hex` (field `secret`, 32 bytes)
    /// is used for HMAC auth (spec §4.2).
    pub fn insert_session(&self, session: &crate::session::Session) -> Result<()> {
        self.conn.execute(
            "INSERT INTO sessions (id, name, room_id, created_at, last_active_at,
                                   is_host, host_node_id, invite_code, secret)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                session.id,
                session.name,
                session.room_id.as_slice(),
                session.created_at as i64,
                session.last_active_at as i64,
                session.is_host as i64,
                session.host_node_id.map(|b| b.to_vec()),
                session.invite_code,
                session.secret.as_slice(),
            ],
        )?;
        Ok(())
    }

    /// Secret rotation after kicking a peer (spec §10).
    pub fn update_session_secret(&self, session: &crate::session::Session) -> Result<()> {
        self.conn.execute(
            "UPDATE sessions SET secret = ?2, invite_code = ?3, last_active_at = ?4
             WHERE id = ?1",
            params![
                session.id,
                session.secret.as_slice(),
                session.invite_code,
                session.last_active_at as i64,
            ],
        )?;
        Ok(())
    }

    pub fn list_sessions(&self) -> Result<Vec<crate::session::RecentSession>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, name, last_active_at FROM sessions ORDER BY last_active_at DESC",
        )?;
        let rows = stmt
            .query_map([], |row| {
                Ok(crate::session::RecentSession {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    last_active_at: row.get::<_, i64>(2)? as u64,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Reloads a persisted session from its room_id (resuming an always-on
    /// node, spec §9.3).
    pub fn load_session_by_room(
        &self,
        room_id: &[u8; 16],
    ) -> Result<Option<crate::session::Session>> {
        let row = self.conn.query_row(
            "SELECT id, name, room_id, created_at, last_active_at, is_host,
                    host_node_id, invite_code, secret
             FROM sessions WHERE room_id = ?1
             ORDER BY last_active_at DESC LIMIT 1",
            params![room_id.as_slice()],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Vec<u8>>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, i64>(5)?,
                    row.get::<_, Option<Vec<u8>>>(6)?,
                    row.get::<_, Option<String>>(7)?,
                    row.get::<_, Vec<u8>>(8)?,
                ))
            },
        );
        let Ok((
            id,
            name,
            room,
            created_at,
            last_active_at,
            is_host,
            host_node_id,
            invite_code,
            _secret,
        )) = row
        else {
            return Ok(None);
        };
        let mut room_id = [0u8; 16];
        room_id.copy_from_slice(&room);
        let mut secret = [0u8; 32];
        let raw = self
            .conn
            .query_row(
                "SELECT secret FROM sessions WHERE id = ?1",
                params![id],
                |r| r.get::<_, Vec<u8>>(0),
            )
            .unwrap_or_default();
        secret[..raw.len().min(32)].copy_from_slice(&raw[..raw.len().min(32)]);
        Ok(Some(crate::session::Session {
            id,
            name,
            room_id,
            secret,
            created_at: created_at as u64,
            last_active_at: last_active_at as u64,
            is_host: is_host != 0,
            host_node_id: host_node_id.and_then(|b| b.try_into().ok()),
            invite_code: invite_code.clone().unwrap_or_default(),
            invite_display: String::new(),
            port: invite_code
                .as_deref()
                .and_then(|c| crate::protocol::FullInvitePayload::from_invite_code(c).ok())
                .map(|p| p.port)
                .unwrap_or(0),
            peers: HashMap::new(),
        }))
    }

    /// Reloads a persisted session from its id ("Reopen" resume in the UI).
    pub fn load_session_by_id(&self, id: &str) -> Result<Option<crate::session::Session>> {
        let row = self.conn.query_row(
            "SELECT id, name, room_id, created_at, last_active_at, is_host,
                    host_node_id, invite_code, secret
             FROM sessions WHERE id = ?1",
            params![id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Vec<u8>>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, i64>(5)?,
                    row.get::<_, Option<Vec<u8>>>(6)?,
                    row.get::<_, Option<String>>(7)?,
                    row.get::<_, Vec<u8>>(8)?,
                ))
            },
        );
        let Ok((
            id,
            name,
            room,
            created_at,
            last_active_at,
            is_host,
            host_node_id,
            invite_code,
            secret_raw,
        )) = row
        else {
            return Ok(None);
        };
        let mut room_id = [0u8; 16];
        room_id.copy_from_slice(&room);
        let mut secret = [0u8; 32];
        secret[..secret_raw.len().min(32)].copy_from_slice(&secret_raw[..secret_raw.len().min(32)]);
        Ok(Some(crate::session::Session {
            id,
            name,
            room_id,
            secret,
            created_at: created_at as u64,
            last_active_at: last_active_at as u64,
            is_host: is_host != 0,
            host_node_id: host_node_id.and_then(|b| b.try_into().ok()),
            invite_code: invite_code.clone().unwrap_or_default(),
            invite_display: invite_code
                .as_deref()
                .and_then(|c| crate::protocol::FullInvitePayload::from_invite_code(c).ok())
                .map(|p| p.to_display_code())
                .unwrap_or_default(),
            port: invite_code
                .as_deref()
                .and_then(|c| crate::protocol::FullInvitePayload::from_invite_code(c).ok())
                .map(|p| p.port)
                .unwrap_or(0),
            peers: HashMap::new(),
        }))
    }

    // -- projects -----------------------------------------------------------

    /// Saves / updates a project and its Yjs snapshot (resume).
    pub fn upsert_project(
        &self,
        id: &str,
        session_id: &str,
        name: &str,
        root_path: &str,
        yjs_state: &[u8],
        updated_at: u64,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO projects (id, session_id, name, root_path, yjs_state, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(id) DO UPDATE SET
                session_id = ?2, name = ?3, root_path = ?4,
                yjs_state = ?5, updated_at = ?6",
            params![
                id,
                session_id,
                name,
                root_path,
                yjs_state,
                updated_at as i64
            ],
        )?;
        Ok(())
    }

    pub fn get_project_state(&self, project_id: &str) -> Result<Option<Vec<u8>>> {
        let found = self
            .conn
            .query_row(
                "SELECT yjs_state FROM projects WHERE id = ?1",
                params![project_id],
                |row| row.get::<_, Option<Vec<u8>>>(0),
            )
            .ok();
        Ok(found.flatten())
    }

    pub fn list_projects(&self) -> Result<Vec<ProjectRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, session_id, name, root_path, updated_at
             FROM projects ORDER BY updated_at DESC",
        )?;
        let rows = stmt
            .query_map([], Self::row_to_project)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    fn row_to_project(row: &Row<'_>) -> std::result::Result<ProjectRecord, rusqlite::Error> {
        Ok(ProjectRecord {
            id: row.get(0)?,
            session_id: row.get(1)?,
            name: row.get(2)?,
            root_path: row.get(3)?,
            updated_at: row.get::<_, i64>(4)? as u64,
        })
    }

    // -- peers ---------------------------------------------------------------

    pub fn upsert_peer(&self, session_id: &str, peer: &PeerState) -> Result<()> {
        self.conn.execute(
            "INSERT INTO peers (session_id, node_id, display_name, color, last_seen_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(session_id, node_id) DO UPDATE SET
                display_name = ?3, color = ?4, last_seen_at = ?5",
            params![
                session_id,
                peer.node_id.to_vec(),
                peer.display_name,
                peer.color,
                peer.last_seen_at as i64,
            ],
        )?;
        Ok(())
    }

    pub fn touch_peer(&self, session_id: &str, node_id: &NodeIdBytes, now_ms: u64) -> Result<()> {
        self.conn.execute(
            "UPDATE peers SET last_seen_at = ?3 WHERE session_id = ?1 AND node_id = ?2",
            params![session_id, node_id.to_vec(), now_ms as i64],
        )?;
        Ok(())
    }

    pub fn delete_peer(&self, session_id: &str, node_id: &NodeIdBytes) -> Result<()> {
        self.conn.execute(
            "DELETE FROM peers WHERE session_id = ?1 AND node_id = ?2",
            params![session_id, node_id.to_vec()],
        )?;
        Ok(())
    }

    // -- chat (spec §8.3) -----------------------------------------------------

    pub fn insert_chat_message(&self, msg: &ChatMessage) -> Result<()> {
        self.conn.execute(
            "INSERT INTO chat_messages (id, session_id, sender_node_id, sender_name,
                                        content, sent_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                msg.id,
                msg.session_id,
                msg.sender_node_id.to_vec(),
                msg.sender_name,
                msg.content,
                msg.sent_at as i64,
            ],
        )?;
        Ok(())
    }

    pub fn chat_history(&self, session_id: &str, limit: u32) -> Result<Vec<ChatMessage>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, session_id, sender_node_id, sender_name, content, sent_at
             FROM chat_messages WHERE session_id = ?1
             ORDER BY sent_at ASC LIMIT ?2",
        )?;
        let rows = stmt
            .query_map(params![session_id, limit], |row| {
                Ok(ChatMessage {
                    id: row.get(0)?,
                    session_id: row.get(1)?,
                    sender_node_id: row.get::<_, Vec<u8>>(2)?.try_into().unwrap_or([0u8; 32]),
                    sender_name: row.get::<_, Option<String>>(3)?.unwrap_or_default(),
                    content: row.get(4)?,
                    sent_at: row.get::<_, i64>(5)? as u64,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }
}

// ---------------------------------------------------------------------------
// .peercode format (spec §11.1)
// ---------------------------------------------------------------------------

/// JSON metadata embedded in a `.peercode` snapshot.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotManifest {
    /// Name of the session.
    pub name: String,
    /// Creation date (ms).
    pub created_at: u64,
    /// Peers present at export time (display names).
    pub peers: Vec<String>,
    /// Files: `[(uuid, name)]`.
    pub files: Vec<(String, String)>,
}

/// Exports a binary snapshot:
/// `[magic 8B][version u16][room_id 16B][yjs_state][manifest JSON][SHA-256]`.
pub fn export_snapshot(
    path: &Path,
    room_id: &[u8; 16],
    yjs_state: &[u8],
    manifest: &SnapshotManifest,
) -> Result<()> {
    let mut buf = Vec::with_capacity(yjs_state.len() + 256);
    buf.extend_from_slice(SNAPSHOT_MAGIC);
    buf.extend_from_slice(&1u16.to_le_bytes()); // version
    buf.extend_from_slice(room_id);
    buf.extend_from_slice(&(yjs_state.len() as u32).to_le_bytes());
    buf.extend_from_slice(yjs_state);
    let manifest_json =
        serde_json::to_vec(manifest).map_err(|e| CoreError::Internal(format!("manifest: {e}")))?;
    buf.extend_from_slice(&(manifest_json.len() as u32).to_le_bytes());
    buf.extend_from_slice(&manifest_json);
    let checksum = crate::crdt_bridge::sha256(&buf);
    buf.extend_from_slice(&checksum);

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut file = std::fs::File::create(path)?;
    file.write_all(&buf)?;
    file.flush()?;
    Ok(())
}

/// Imports a `.peercode` snapshot and verifies the SHA-256 checksum.
pub fn import_snapshot(path: &Path) -> Result<([u8; 16], Vec<u8>, SnapshotManifest)> {
    let mut file = std::fs::File::open(path)?;
    let mut buf = Vec::new();
    file.read_to_end(&mut buf)?;

    if buf.len() < 8 + 2 + 16 + 4 + 4 + 32 {
        return Err(CoreError::InvalidSnapshot("too short".into()));
    }
    let (body, checksum) = buf.split_at(buf.len() - 32);
    let expected = crate::crdt_bridge::sha256(body);
    if expected != checksum {
        return Err(CoreError::ChecksumMismatch);
    }
    if &body[..8] != SNAPSHOT_MAGIC {
        return Err(CoreError::InvalidSnapshot("invalid magic".into()));
    }
    let version = u16::from_le_bytes(body[8..10].try_into().unwrap());
    if version != 1 {
        return Err(CoreError::InvalidSnapshot(format!("version {version}")));
    }
    let mut room_id = [0u8; 16];
    room_id.copy_from_slice(&body[10..26]);
    let mut cursor = 26usize;
    let state_len = u32::from_le_bytes(body[cursor..cursor + 4].try_into().unwrap()) as usize;
    cursor += 4;
    if cursor + state_len > body.len() {
        return Err(CoreError::InvalidSnapshot("truncated state".into()));
    }
    let yjs_state = body[cursor..cursor + state_len].to_vec();
    cursor += state_len;
    let manifest_len = u32::from_le_bytes(body[cursor..cursor + 4].try_into().unwrap()) as usize;
    cursor += 4;
    if cursor + manifest_len > body.len() {
        return Err(CoreError::InvalidSnapshot("truncated manifest".into()));
    }
    let manifest: SnapshotManifest =
        serde_json::from_slice(&body[cursor..cursor + manifest_len])
            .map_err(|e| CoreError::InvalidSnapshot(format!("manifest JSON: {e}")))?;

    Ok((room_id, yjs_state, manifest))
}

/// Default database path: `<data_dir>/peercode.db`.
pub fn default_db_path(data_dir: &Path) -> PathBuf {
    data_dir.join("peercode.db")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::FullInvitePayload;

    fn store() -> Storage {
        Storage::open_in_memory().expect("in-memory sqlite")
    }

    fn sample_session(port: u16) -> crate::session::Session {
        // Session built directly (SessionManager would open its own
        // in-memory database, distinct from the one used by the test).
        let payload = FullInvitePayload {
            node_id: [1u8; 32],
            port,
            room_id: [2u8; 16],
            room_secret: [3u8; 32],
        };
        crate::session::Session {
            id: uuid::Uuid::now_v7().to_string(),
            name: "test session".into(),
            room_id: payload.room_id,
            secret: payload.room_secret,
            created_at: 1_700_000_000_000,
            last_active_at: 1_700_000_000_000,
            is_host: true,
            host_node_id: Some(payload.node_id),
            invite_code: payload.to_invite_code(),
            invite_display: payload.to_display_code(),
            port,
            peers: HashMap::new(),
        }
    }

    #[test]
    fn resume_by_id_and_by_room() {
        let storage = store();
        let session = sample_session(8123);
        storage.insert_session(&session).expect("insert");

        let by_id = storage
            .load_session_by_id(&session.id)
            .expect("query")
            .expect("present");
        assert_eq!(by_id.id, session.id);
        assert_eq!(by_id.room_id, session.room_id);
        assert_eq!(by_id.secret, session.secret);
        assert_eq!(by_id.port, 8123, "port decoded from the invite code");
        assert_eq!(by_id.host_node_id, Some([1u8; 32]));
        assert_eq!(by_id.invite_display, session.invite_display);

        let by_room = storage
            .load_session_by_room(&session.room_id)
            .expect("query")
            .expect("present");
        assert_eq!(by_room.id, session.id);
        assert_eq!(by_room.port, 8123);

        let absent = storage.load_session_by_id("unknown").expect("query");
        assert!(absent.is_none());
    }

    #[test]
    fn recent_sessions_serialize_as_frontend_objects() {
        let storage = store();
        let session = sample_session(4242);
        storage.insert_session(&session).expect("insert session");

        let listed = storage.list_sessions().expect("list sessions");
        assert_eq!(listed.len(), 1);
        let json = serde_json::to_value(&listed[0]).expect("serialize recent session");
        assert_eq!(json["id"], session.id);
        assert_eq!(json["name"], session.name);
        assert!(json.get("last_active_at").is_some());
    }

    #[test]
    fn snapshot_peercode_roundtrip() {
        let storage = store();
        let session = sample_session(0);
        let dir = tempfile::tempdir().expect("tmp");
        let path = dir.path().join("export.peercode");
        let yjs_state = vec![7u8; 128];
        let manifest = SnapshotManifest {
            name: "export test".into(),
            created_at: 42,
            peers: vec!["alice".into()],
            files: vec![("uuid-1".into(), "main.rs".into())],
        };
        export_snapshot(&path, &session.room_id, &yjs_state, &manifest).expect("export");
        let (room_id, state, manifest2) = import_snapshot(&path).expect("import");
        assert_eq!(room_id, session.room_id);
        assert_eq!(state, yjs_state);
        assert_eq!(manifest2.name, "export test");
        assert_eq!(manifest2.files.len(), 1);
        assert_eq!(manifest2.peers, vec!["alice".to_string()]);
    }

    #[test]
    fn snapshot_checksum_rejected_if_tampered() {
        let session = sample_session(0);
        let dir = tempfile::tempdir().expect("tmp");
        let path = dir.path().join("tampered.peercode");
        export_snapshot(
            &path,
            &session.room_id,
            &[1u8; 16],
            &SnapshotManifest {
                name: "x".into(),
                created_at: 0,
                peers: vec![],
                files: vec![],
            },
        )
        .expect("export");
        // Tampering with one byte of the state.
        let mut bytes = std::fs::read(&path).unwrap();
        let n = bytes.len();
        bytes[n - 40] ^= 0xff;
        std::fs::write(&path, &bytes).unwrap();
        assert!(matches!(
            import_snapshot(&path),
            Err(crate::error::CoreError::ChecksumMismatch)
        ));
    }

    #[test]
    fn chat_persists_and_roundtrips() {
        let storage = store();
        let session = sample_session(0);
        // The foreign key chat_messages.session_id → sessions(id) requires
        // the session to be persisted first.
        storage.insert_session(&session).expect("insert session");
        let msg = ChatMessage {
            id: "m1".into(),
            session_id: session.id.clone(),
            sender_node_id: [2u8; 32],
            sender_name: "alice".into(),
            content: "hi".into(),
            sent_at: 123,
        };
        storage.insert_chat_message(&msg).expect("insert");
        let history = storage.chat_history(&session.id, 10).expect("read");
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].content, "hi");
        assert_eq!(history[0].sender_name, "alice");
    }

    #[test]
    fn invite_code_persists_connectable() {
        let storage = store();
        let session = sample_session(9100);
        storage.insert_session(&session).expect("insert");
        let reloaded = storage.load_session_by_id(&session.id).unwrap().unwrap();
        let payload = FullInvitePayload::from_invite_code(&reloaded.invite_code)
            .expect("full code decodable after resume");
        assert_eq!(payload.port, 9100);
        assert_eq!(payload.room_id, session.room_id);
        assert_eq!(payload.room_secret, session.secret);
    }
}
