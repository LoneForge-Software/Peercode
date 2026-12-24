# PeerCode

**Local-first, P2P, offline-capable collaborative code editor.**
LoneForge Software — implementation of the Technical Specification v1.0.

PeerCode lets several developers collaborate in real time on a shared
project **with no account, no mandatory cloud, no central server**: one peer
hosts the session, the others join directly (full invite code,
`peercode://join?…` QR code, IP or mDNS), and synchronization converges
mathematically thanks to CRDTs (Yjs/yrs).

## Principles (spec §1)

| Principle | Implementation |
|---|---|
| Local-first | Project, sessions and history in local SQLite; the network is only a sync channel |
| P2P | iroh 1.7 (QUIC + hole-punching); no central server |
| Offline-capable | 100% offline editing; update queue **persisted** (localStorage) and replayed when the network returns |
| CRDT-first | Yjs (frontend) ↔ yrs 0.28 (Rust), binary v1 updates |
| Zero friction | Connectable full invite code, `peercode://join?node=…&room=…&secret=…` QR, LAN mDNS |
| Zero telemetry | iroh `Minimal` preset (TLS ring, no relays, no DNS); `--n0-relay` enables WAN |

## Features

- **Real P2P connectivity**: the full invite code encodes an iroh node_id +
  QUIC port + room_id + room_secret; the guest resolves the host's direct
  address via mDNS (QR also accepted: `peercode://join?node=…&ip=…&room=…&secret=…`),
  dials the host over QUIC, authenticates (HMAC-SHA256, 5-minute expiry),
  receives the `Welcome` snapshot and joins the gossip topic (host as
  bootstrap).
- **Collaborative editing**: Monaco + y-monaco (`MonacoBinding`), colored
  cursors and selections (12 colors), tracked local undo, working
  **monaco-vscode-api** integration (local axum asset server, §7).
- **File ↔ CRDT bridge** with loop protection (§6): 200 ms debounce, atomic
  writes (tmp + rename), notify watcher, hash-based filtering.
- **File CRUD** from the tree: create / rename (UUID stays stable, §4.1) /
  delete, propagated to both CRDT and disk.
- **Presence**: ephemeral awareness wrapped with the sender NodeId (host
  heartbeat, 30 s timeout), "N people in this file", **occupied-line gutter
  marker** on the current line, **follow mode** (file + line).
- **Session chat** persisted in SQLite, unread indicator.
- **Revocation**: kicking a peer rotates the room_secret and issues a new
  full invite code (§10).
- **Session resume**: "Reopen" a recent session (invites regenerated with
  the current network settings), `.peercode` snapshot export/import
  (magic `PCODE\0\0\0`, SHA-256 checksum, §11.1).
- **Always-on node** (§9.3): `peercode --always-on --room <hex>
  --data ./session-data`, persisted iroh identity, periodic snapshots,
  clean shutdown (Ctrl+C → endpoint closed, mDNS unregistered).
- **Native dialogs** (tauri-plugin-dialog), presence **toasts**, persistent
  offline queue, GitHub Actions CI (Rust check + tests, frontend build +
  svelte-check, Tauri check).

## Architecture

```
Frontend (Svelte 5 + TS)                Backend (Rust, Tauri 2)
├── Monaco (monaco-vscode-api) ─ IPC ─▶ ├── Session Manager (rooms, peers, colors)
├── Yjs + y-protocols                  ├── CRDT Bridge (yrs ↔ disk, loop-proof)
└── UI (session, chat, presence,       ├── FS Watcher (notify)
    follow mode, toasts)               ├── iroh Node (QUIC) + iroh-gossip
                                       └── SQLite (sessions, projects, peers, chat)
```

- Application ALPN `peercode/v1` (postcard Hello/Welcome handshake);
  iroh-gossip ALPN; topic `SHA-256("peercode/v1/" + room_id)`.
- Full P2P mesh up to 15 peers; hub-and-spoke beyond (smallest NodeId wins
  the election) — spec §9.
- 21 IPC commands (the 13 from spec §13 plus `list_sessions`,
  `restore_session`, `discover_sessions`, `kick_peer`, `create_file`,
  `rename_file`, `delete_file`, `get_room_state`).

## Repository layout

```
peercode/
├── Cargo.toml                  # workspace
├── .github/workflows/ci.yml    # CI (check, tests, clippy, frontend build, Tauri)
├── crates/
│   ├── peercode-core/          # shared library (8 modules + tests)
│   │   └── src/{lib,error,protocol,session,crdt_bridge,discovery,gossip,storage}.rs
│   ├── peercode-cli/           # always-on node: peercode --always-on
│   └── peercode-desktop/       # Tauri 2 app
│       ├── src-tauri/          # main.rs, commands.rs, vscode_server.rs, icons
│       └── frontend/           # Svelte 5 + TS (Monaco, Yjs, full English UI)
```

## Building

Prerequisites: Rust ≥ 1.80 (`rustup install stable`), Node ≥ 20.

```bash
# Backend Rust (core + CLI)
cargo build -p peercode-core -p peercode-cli

# Unit tests (protocol, sessions, CRDT bridge, storage)
cargo test -p peercode-core

# Always-on node (user's VPS / spare PC / NAS — spec §9.3)
cargo run -p peercode-cli -- --always-on --data ./session-data
#   --room <room_id hex>   resume a session
#   --n0-relay             enable n0 relays for WAN connectivity

# Desktop app (Linux: libwebkit2gtk-4.1-dev, libgtk-3-dev, etc.)
cargo tauri dev    # or: cargo build -p peercode-desktop
```

> The `peercode-desktop` crate (Tauri) requires the GTK/WebKit system
> libraries of Tauri 2: see https://tauri.app/start/prerequisites/.
> `peercode-core` and `peercode-cli` build without them.

## monaco-vscode-api (spec §7)

The frontend aliases `monaco-editor` → `@codingame/monaco-vscode-editor-api`:
a single Monaco instance, initialized via `initialize()` before the editor
is created. The backend exposes `get_server_info`: a local HTTP server
(axum) serving VS Code API assets from `<data_dir>/vscode-assets` — no data
ever leaves the machine (§7.3). Drop the assets into that directory to
enable extensions; without them, standard Monaco is used.

## Security (spec §10)

- Transport: QUIC/TLS 1.3 (iroh, rustls ring provider via the `Minimal`
  preset).
- Auth: HMAC-SHA256(room_secret, nonce‖timestamp), 5-minute expiry,
  constant-time comparison.
- Revocation: kick → secret rotation → new full code; peers holding the old
  secret are rejected at the next handshake.
- mDNS: publishes room_id, NodeId, hostname — no IP address in TXT records.
- Zero telemetry by default.

## Implementation notes (documented deviations from the spec)

1. **Invite code** (§5.1, §11.2): the full connectable payload (82 bytes:
   node_id 32 + port 2 + room_id 16 + secret 32) cannot fit in 8 base32
   characters. The full grouped code is ~135 characters (copy-paste / QR);
   `PC-XXXX-XXXX` remains the short display form.
2. **Join by IP**: iroh is pubkey-based — dialing by IP alone is
   impossible. The `join_by_ip` flow resolves the NodeId via mDNS and still
   requires the room_secret (full code/QR, or a previously joined session)
   for HMAC auth.
3. **Awareness ↔ NodeId**: awareness updates are wrapped with the sender
   NodeId (`AwarenessEnvelope`) for the host heartbeat; the y-protocols
   payload stays opaque on the Rust side.
4. **Gossip echo protection**: locally produced updates are deduplicated by
   hash before re-broadcast.

## Verification status

- `peercode-core` + `peercode-cli`: `cargo check` and **unit tests**
  (protocol, invites, HMAC tokens, sessions, loop-proof CRDT bridge,
  `.peercode` snapshots, chat) pass.
- Always-on node: **real functional test** (QUIC bind, mDNS, SQLite
  session, invite displayed, clean shutdown).
- Frontend: `npm run build` + `svelte-check` **pass**; monaco-vscode-api
  integration tested at runtime (vite preview).
- Multi-machine interconnection: to be tested on a real LAN (QUIC
  hole-punching cannot be tested in a sandbox).

## License

MIT — see [LICENSE](LICENSE).
