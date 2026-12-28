//! PeerCode session management: creation, joining, peers, colors and
//! room_secret rotation (spec §5.1, §9, §10).

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::error::{CoreError, Result};
use crate::protocol::{
    hex, new_room_id, new_room_secret, FullInvitePayload, NodeIdBytes, PeerInfo,
};
use crate::storage::Storage;
use crate::{MAX_MESH_PEERS, PEER_COLORS};

/// Role of the local node in a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionRole {
    Host,
    Guest,
}

/// Current topology mode (spec §9.1, §9.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Topology {
    /// Full P2P mesh (≤ 15 peers).
    Mesh,
    /// Hub-and-spoke (> 15 peers): the always-on node or the smallest
    /// NodeId relays updates without merging them.
    Hub,
}

/// State of a peer connected to the session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerState {
    pub node_id: NodeIdBytes,
    pub display_name: String,
    /// Cursor color (among the 12 predefined colors, spec §8.2).
    pub color: String,
    /// Timestamp in ms of the last sign of life.
    pub last_seen_at: u64,
    /// True for 1.5 s after the last keystroke (spec §5.4).
    pub typing: bool,
}

/// PeerCode session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    /// UUID v7.
    pub id: String,
    pub name: String,
    pub room_id: [u8; 16],
    /// Room secret (32 bytes) — basis of the HMAC auth (spec §10).
    pub secret: [u8; 32],
    pub created_at: u64,
    pub last_active_at: u64,
    pub is_host: bool,
    /// iroh NodeId of the host (ourselves if host; filled in from the full
    /// invite code for a guest).
    pub host_node_id: Option<NodeIdBytes>,
    /// Full invite code (connectable payload).
    pub invite_code: String,
    /// Short display: `PC-XXXX-XXXX` (spec §11.2).
    pub invite_display: String,
    /// QUIC listening port of the host (invite payload).
    pub port: u16,
    pub peers: HashMap<NodeIdBytes, PeerState>,
}

impl Session {
    /// Displayable information about a peer (for the Welcome, spec §5.2).
    pub fn peer_infos(&self) -> Vec<PeerInfo> {
        self.peers
            .values()
            .map(|p| PeerInfo {
                node_id: p.node_id,
                display_name: p.display_name.clone(),
                color: p.color.clone(),
            })
            .collect()
    }

    /// **Connectable** invite payload for a given host NodeId
    /// (spec §5.1).
    pub fn full_invite(&self, host_node_id: NodeIdBytes) -> FullInvitePayload {
        FullInvitePayload {
            node_id: host_node_id,
            port: self.port,
            room_id: self.room_id,
            room_secret: self.secret,
        }
    }

    /// Number of peers (excluding ourselves).
    pub fn peer_count(&self) -> usize {
        self.peers.len()
    }

    /// Current topology: mesh up to 15 peers, hub beyond (spec §9.2).
    pub fn topology(&self) -> Topology {
        if self.peer_count() > MAX_MESH_PEERS {
            Topology::Hub
        } else {
            Topology::Mesh
        }
    }
}

/// Session information returned to the frontend via Tauri commands.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionInfo {
    pub id: String,
    pub name: String,
    /// room_id in hexadecimal.
    pub room_id: String,
    /// iroh NodeId of the host in hexadecimal (64 characters).
    pub node_id_hex: String,
    pub is_host: bool,
    /// Full invite code (connectable payload).
    pub invite_code: String,
    /// QR URL containing the same connectable payload.
    pub invite_qr_url: Option<String>,
    /// Short display: `PC-XXXX-XXXX`.
    pub invite_display: String,
    /// Full room_secret in hexadecimal (shared via QR only).
    pub room_secret_hex: String,
    pub port: u16,
    pub topology: Topology,
}

/// Summary returned for a saved session in the recent-session list.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecentSession {
    pub id: String,
    pub name: String,
    pub last_active_at: u64,
}

impl From<&Session> for SessionInfo {
    fn from(s: &Session) -> Self {
        Self {
            id: s.id.clone(),
            name: s.name.clone(),
            room_id: hex(&s.room_id),
            node_id_hex: s.host_node_id.map(|n| hex(&n)).unwrap_or_default(),
            is_host: s.is_host,
            invite_code: s.invite_code.clone(),
            invite_qr_url: s
                .host_node_id
                .map(|host_node_id| s.full_invite(host_node_id).to_qr_url(None)),
            invite_display: s.invite_display.clone(),
            room_secret_hex: hex(&s.secret),
            port: s.port,
            topology: s.topology(),
        }
    }
}

/// Session manager: in-memory state + SQLite persistence.
pub struct SessionManager {
    sessions: HashMap<String, Session>,
    storage: Storage,
}

impl SessionManager {
    pub fn new(storage: Storage) -> Self {
        Self {
            sessions: HashMap::new(),
            storage,
        }
    }

    /// Creates a local session (the node becomes host, spec §9.1). The iroh
    /// NodeId of the host is encoded in the full invite code.
    pub fn create_session(
        &mut self,
        name: &str,
        port: u16,
        node_id: NodeIdBytes,
        now_ms: u64,
    ) -> Result<Session> {
        let id = uuid::Uuid::now_v7().to_string();
        let room_id = new_room_id();
        let secret = new_room_secret();
        let payload = FullInvitePayload {
            node_id,
            port,
            room_id,
            room_secret: secret,
        };
        let session = Session {
            id: id.clone(),
            name: name.to_string(),
            room_id,
            secret,
            created_at: now_ms,
            last_active_at: now_ms,
            is_host: true,
            host_node_id: Some(node_id),
            invite_code: payload.to_invite_code(),
            invite_display: payload.to_display_code(),
            port,
            peers: HashMap::new(),
        };
        self.storage.insert_session(&session)?;
        self.sessions.insert(id, session.clone());
        Ok(session)
    }

    /// Prepares joining a remote session from a full code
    /// (connectable payload: node_id, port, room_id, room_secret). The actual
    /// dial of the host and the Hello/Welcome handshake are performed by the
    /// network layer (spec §5.2).
    pub fn join_session(
        &mut self,
        invite_code: &str,
        display_name: &str,
        now_ms: u64,
    ) -> Result<Session> {
        let payload = FullInvitePayload::from_invite_code(invite_code)?;
        let id = uuid::Uuid::now_v7().to_string();
        let session = Session {
            id: id.clone(),
            name: format!("session of {}", display_name),
            room_id: payload.room_id,
            secret: payload.room_secret,
            created_at: now_ms,
            last_active_at: now_ms,
            is_host: false,
            host_node_id: Some(payload.node_id),
            invite_code: payload.to_invite_code(),
            invite_display: payload.to_display_code(),
            port: payload.port,
            peers: HashMap::new(),
        };
        self.storage.insert_session(&session)?;
        self.sessions.insert(id, session.clone());
        Ok(session)
    }

    /// Injects a session reloaded from storage (resuming an always-on node,
    /// spec §9.3).
    pub fn load_session(&mut self, session: Session) {
        self.sessions.insert(session.id.clone(), session);
    }

    /// Current active session (the most recently active).
    pub fn active_session(&self) -> Option<&Session> {
        self.sessions.values().max_by_key(|s| s.last_active_at)
    }

    pub fn get_session(&self, session_id: &str) -> Result<&Session> {
        self.sessions
            .get(session_id)
            .ok_or_else(|| CoreError::SessionNotFound(session_id.to_string()))
    }

    pub fn get_session_mut(&mut self, session_id: &str) -> Result<&mut Session> {
        self.sessions
            .get_mut(session_id)
            .ok_or_else(|| CoreError::SessionNotFound(session_id.to_string()))
    }

    /// Registers a peer (validated handshake): assigns it the first free
    /// color of the 12-color palette (spec §8.2) and persists it.
    pub fn register_peer(
        &mut self,
        session_id: &str,
        node_id: NodeIdBytes,
        display_name: &str,
        now_ms: u64,
    ) -> Result<PeerState> {
        let session = self.get_session_mut(session_id)?;
        let used: Vec<&str> = session.peers.values().map(|p| p.color.as_str()).collect();
        let color = PEER_COLORS
            .iter()
            .copied()
            .find(|c| !used.contains(c))
            .unwrap_or(PEER_COLORS[0])
            .to_string();
        let peer = PeerState {
            node_id,
            display_name: display_name.to_string(),
            color,
            last_seen_at: now_ms,
            typing: false,
        };
        session.peers.insert(node_id, peer.clone());
        session.last_active_at = now_ms;
        self.storage.upsert_peer(session_id, &peer)?;
        Ok(peer)
    }

    /// Last sign of life of a peer (awareness heartbeat, spec §5.4).
    pub fn touch_peer(
        &mut self,
        session_id: &str,
        node_id: NodeIdBytes,
        now_ms: u64,
    ) -> Result<()> {
        if let Some(peer) = self.get_session_mut(session_id)?.peers.get_mut(&node_id) {
            peer.last_seen_at = now_ms;
        }
        self.storage.touch_peer(session_id, &node_id, now_ms)
    }

    /// Removes a peer from the session (disconnection or 30 s timeout, spec §5.4).
    pub fn remove_peer(&mut self, session_id: &str, node_id: NodeIdBytes) -> Result<bool> {
        let removed = self
            .get_session_mut(session_id)?
            .peers
            .remove(&node_id)
            .is_some();
        if removed {
            self.storage.delete_peer(session_id, &node_id)?;
        }
        Ok(removed)
    }

    /// Kicks a peer: rotation of the room_secret + new full invite code
    /// (spec §10 "Revocation"). Peers holding the old secret are
    /// disconnected at the next handshake.
    pub fn kick_peer(
        &mut self,
        session_id: &str,
        node_id: NodeIdBytes,
        host_node_id: NodeIdBytes,
        now_ms: u64,
    ) -> Result<Session> {
        {
            let session = self.get_session_mut(session_id)?;
            session.peers.remove(&node_id);
            session.secret = new_room_secret();
            session.last_active_at = now_ms;
            let payload = session.full_invite(host_node_id);
            session.invite_code = payload.to_invite_code();
            session.invite_display = payload.to_display_code();
        }
        self.storage.delete_peer(session_id, &node_id)?;
        let session = self.get_session(session_id)?.clone();
        self.storage.update_session_secret(&session)?;
        Ok(session)
    }

    /// Lists the peers of a session.
    pub fn list_peers(&self, session_id: &str) -> Result<Vec<PeerState>> {
        Ok(self
            .get_session(session_id)?
            .peers
            .values()
            .cloned()
            .collect())
    }

    /// Fallback hub election: the peer with the smallest NodeId takes the
    /// role when no always-on node is present (spec §9.2).
    pub fn elect_hub(&self, session_id: &str) -> Result<Option<NodeIdBytes>> {
        let session = self.get_session(session_id)?;
        if session.topology() != Topology::Hub {
            return Ok(None);
        }
        Ok(session.peers.keys().min().copied())
    }

    pub fn storage(&self) -> &Storage {
        &self.storage
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manager() -> SessionManager {
        SessionManager::new(Storage::open_in_memory().expect("in-memory sqlite"))
    }

    fn node(n: u8) -> NodeIdBytes {
        [n; 32]
    }

    #[test]
    fn peer_colors_assigned_without_duplicates() {
        let mut mgr = manager();
        let s = mgr.create_session("test", 0, node(1), 0).expect("session");
        let mut colors = std::collections::HashSet::new();
        for i in 0..12u8 {
            let peer = mgr
                .register_peer(&s.id, node(10 + i), &format!("peer{i}"), 0)
                .expect("peer");
            assert!(
                colors.insert(peer.color.clone()),
                "duplicate color: {}",
                peer.color
            );
        }
        // Beyond 12: fall back to the first color.
        let extra = mgr
            .register_peer(&s.id, node(99), "extra", 0)
            .expect("peer");
        assert_eq!(extra.color, crate::PEER_COLORS[0]);
    }

    #[test]
    fn topology_switches_to_hub_at_16_peers() {
        let mut mgr = manager();
        let s = mgr.create_session("test", 0, node(1), 0).expect("session");
        for i in 0..15u8 {
            mgr.register_peer(&s.id, node(10 + i), &format!("peer{i}"), 0)
                .expect("peer");
        }
        assert_eq!(s.topology(), Topology::Mesh);
        mgr.register_peer(&s.id, node(50), "16th", 0).expect("peer");
        assert_eq!(mgr.active_session().unwrap().topology(), Topology::Hub);
        // Election: the smallest NodeId
        let hub = mgr.elect_hub(&s.id).expect("election").expect("hub");
        assert_eq!(hub, node(10));
    }

    #[test]
    fn kick_peer_rotates_secret_and_code() {
        let mut mgr = manager();
        let s = mgr
            .create_session("test", 7777, node(1), 0)
            .expect("session");
        let old_secret = s.secret;
        let old_code = s.invite_code.clone();
        mgr.register_peer(&s.id, node(2), "intruder", 0)
            .expect("peer");
        let after = mgr.kick_peer(&s.id, node(2), node(1), 0).expect("kick");
        assert_ne!(after.secret, old_secret, "secret must rotate");
        assert_ne!(after.invite_code, old_code, "invite code regenerated");
        assert!(after.peers.is_empty());
        // The new code remains connectable with the port preserved.
        let payload = crate::protocol::FullInvitePayload::from_invite_code(&after.invite_code)
            .expect("new code decodable");
        assert_eq!(payload.port, 7777);
        assert_eq!(payload.room_id, after.room_id);
    }

    #[test]
    fn join_session_decodes_full_code() {
        let mut mgr = manager();
        let s = mgr
            .create_session("host", 9000, node(1), 0)
            .expect("session");
        let mut guest = manager();
        let joined = guest
            .join_session(&s.invite_code, "guest", 0)
            .expect("join");
        assert_eq!(joined.room_id, s.room_id, "actual room_id transmitted");
        assert_eq!(joined.secret, s.secret, "full room_secret transmitted");
        assert_eq!(joined.port, 9000);
        assert_eq!(joined.host_node_id, Some(node(1)));
        assert!(!joined.is_host);
    }

    #[test]
    fn session_info_qr_is_a_connectable_invite() {
        let mut mgr = manager();
        let session = mgr
            .create_session("host", 9000, node(1), 0)
            .expect("session");

        let info = SessionInfo::from(&session);
        let (invite, ip) =
            FullInvitePayload::from_qr_url(info.invite_qr_url.as_deref().expect("QR URL"))
                .expect("valid QR invite");

        assert_eq!(invite, session.full_invite(node(1)));
        assert_eq!(ip, None);
    }

    #[test]
    fn touch_and_purge_peers() {
        let mut mgr = manager();
        let s = mgr.create_session("test", 0, node(1), 0).expect("session");
        mgr.register_peer(&s.id, node(2), "alice", 100)
            .expect("peer");
        mgr.touch_peer(&s.id, node(2), 500).expect("touch");
        assert_eq!(mgr.list_peers(&s.id).unwrap()[0].last_seen_at, 500);
        assert!(mgr.remove_peer(&s.id, node(2)).unwrap());
        assert!(mgr.list_peers(&s.id).unwrap().is_empty());
    }
}
