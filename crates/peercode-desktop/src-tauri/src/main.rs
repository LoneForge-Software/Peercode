//! PeerCode desktop application (Tauri 2, spec §2, §7, §13).
//!
//! Architecture: Svelte frontend (Monaco + Yjs) ⇄ IPC ⇄ Rust backend
//! (Session Manager, CRDT Bridge yrs, FS Watcher, iroh QUIC + gossip, SQLite).

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod commands;
mod vscode_server;

use std::sync::{Arc, Mutex};

use peercode_core::session::SessionManager;
use peercode_core::storage::Storage;
use tauri::Manager;

use crate::vscode_server::VSCodeServer;

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info".into()),
        )
        .init();

    tauri::Builder::default()
        // Native dialogs (open a project, export/import .peercode).
        .plugin(tauri_plugin_dialog::init())
        .setup(|app| {
            // Data directory: Tauri app data directory.
            let data_dir = app
                .path()
                .app_data_dir()
                .unwrap_or_else(|_| std::path::PathBuf::from(".peercode-data"));
            std::fs::create_dir_all(&data_dir)?;
            let storage = Storage::open(&peercode_core::storage::default_db_path(&data_dir))?;
            let sessions = SessionManager::new(storage);
            let rooms_dir = data_dir.join("rooms");
            std::fs::create_dir_all(&rooms_dir)?;

            // Local monaco-vscode-api server (spec §7.1). Assets are looked
            // up in <data_dir>/vscode-assets; if they are missing, the
            // server starts disabled and the frontend falls back to
            // standard Monaco.
            let assets = data_dir.join("vscode-assets");
            let vscode = tauri::async_runtime::block_on(VSCodeServer::start(assets));

            app.manage(commands::AppState {
                sessions: Arc::new(Mutex::new(sessions)),
                bridge: Arc::new(Mutex::new(None)),
                network: Mutex::new(None),
                vscode,
                display_name: Mutex::new("User".to_string()),
                rooms_dir,
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::create_session,
            commands::join_session,
            commands::join_by_ip,
            commands::restore_session,
            commands::leave_session,
            commands::list_sessions,
            commands::list_peers,
            commands::send_chat,
            commands::get_chat_history,
            commands::open_project,
            commands::create_file,
            commands::rename_file,
            commands::delete_file,
            commands::get_room_state,
            commands::apply_yjs_update,
            commands::apply_awareness_update,
            commands::kick_peer,
            commands::get_server_info,
            commands::export_session,
            commands::import_session,
            commands::discover_sessions,
        ])
        .run(tauri::generate_context!())
        .expect("failed to launch the Tauri application");
}
