//! Local Monaco / monaco-vscode-api server (spec §7.1).
//!
//! The Rust backend starts a small **local** HTTP server that serves the
//! VS Code extension API assets; the frontend connects to it via
//! `@codingame/monaco-vscode-api` (`initialize()`). No data ever leaves
//! the machine (spec §7.3). If the assets directory is missing, the server
//! starts "disabled" and the frontend falls back to standard Monaco.

use std::path::PathBuf;

/// Information returned to the frontend by the `get_server_info` command
/// (spec §13).
#[derive(Debug, Clone, serde::Serialize)]
pub struct ServerInfo {
    pub server_url: String,
    pub connection_token: String,
}

/// Local server for the monaco-vscode-api assets.
#[derive(Debug, Clone)]
pub struct VSCodeServer {
    info: ServerInfo,
    #[allow(dead_code)]
    assets_dir: PathBuf,
}

impl VSCodeServer {
    /// Starts the server on 127.0.0.1:<random port>. If `assets_dir`
    /// does not exist (no downloaded asset), returns a disabled server.
    pub async fn start(assets_dir: PathBuf) -> Self {
        if !assets_dir.exists() {
            tracing::info!(
                "monaco-vscode-api assets missing ({}): standard Monaco",
                assets_dir.display()
            );
            return Self {
                info: ServerInfo {
                    server_url: String::new(),
                    connection_token: String::new(),
                },
                assets_dir,
            };
        }
        let token = uuid::Uuid::now_v7().to_string();
        let listener = match tokio::net::TcpListener::bind("127.0.0.1:0").await {
            Ok(l) => l,
            Err(e) => {
                tracing::warn!("VS Code server: bind failed ({e})");
                return Self {
                    info: ServerInfo {
                        server_url: String::new(),
                        connection_token: String::new(),
                    },
                    assets_dir,
                };
            }
        };
        let port = listener
            .local_addr()
            .map(|a| a.port())
            .unwrap_or(0);
        let app = axum::Router::new().fallback_service(
            tower_http::services::ServeDir::new(&assets_dir)
                .append_index_html_on_directories(true),
        );
        tokio::spawn(async move {
            if let Err(e) = axum::serve(listener, app).await {
                tracing::warn!("VS Code server stopped: {e}");
            }
        });
        tracing::info!("local VS Code server started on 127.0.0.1:{port}");
        Self {
            info: ServerInfo {
                server_url: format!("http://127.0.0.1:{port}"),
                connection_token: token,
            },
            assets_dir,
        }
    }

    /// Information for `get_server_info` (spec §13).
    pub fn info(&self) -> ServerInfo {
        self.info.clone()
    }
}
