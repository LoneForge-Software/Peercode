/**
 * IPC layer: typed wrappers around invoke/listen (Tauri v2).
 * Follows EXACTLY the backend Rust contract:
 *  - commands in camelCase (Tauri converts automatically to snake_case on the Rust side)
 *  - backend → frontend events listened to via @tauri-apps/api/event
 */
import { invoke } from '@tauri-apps/api/core';
import { listen, type UnlistenFn } from '@tauri-apps/api/event';
import type {
  SessionInfo,
  PeerState,
  ChatMessage,
  RecentSession,
  DiscoveredSession,
} from './stores';

// ---------------------------------------------------------------------------
// Specific return types
// ---------------------------------------------------------------------------

export interface ProjectResult {
  project_id: string;
  /** [uuid, file name] pairs. */
  files: Array<[string, string]>;
}

/** Result of create_file: identifier of the file created on the backend side. */
export interface CreateFileResult {
  file_id: string;
}

/** Result of restore_session: reopening of a recent session (host). */
export interface RestoreResult {
  info: SessionInfo;
  /** Full Yjs CRDT snapshot (may be null). */
  state: number[] | null;
  project_path: string | null;
  /** [uuid, file name] pairs of the reopened project. */
  files: Array<[string, string]>;
}

export interface ServerInfo {
  server_url: string;
  connection_token: string;
}

export interface YjsUpdatePayload {
  session_id: string;
  update: number[];
}

export interface AwarenessUpdatePayload {
  session_id: string;
  update: number[];
}

export interface ChatMessagePayload {
  message: ChatMessage;
}

export interface PeerJoinedPayload {
  peer: PeerState;
}

export interface PeerLeftPayload {
  node_id: number[];
}

export interface SessionUpdatedPayload {
  info: SessionInfo;
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

export function createSession(name: string): Promise<SessionInfo> {
  return invoke('create_session', { name });
}

export function joinSession(code: string, displayName: string): Promise<SessionInfo> {
  return invoke('join_session', { code, displayName });
}

export function joinByIp(ip: string, port: number, code?: string): Promise<SessionInfo> {
  return invoke('join_by_ip', { ip, port, code });
}

export function leaveSession(sessionId: string): Promise<void> {
  return invoke('leave_session', { sessionId });
}

export function listSessions(): Promise<RecentSession[]> {
  return invoke('list_sessions');
}

export function listPeers(sessionId: string): Promise<PeerState[]> {
  return invoke('list_peers', { sessionId });
}

export function sendChat(sessionId: string, content: string): Promise<void> {
  return invoke('send_chat', { sessionId, content });
}

export function getChatHistory(sessionId: string, limit: number): Promise<ChatMessage[]> {
  return invoke('get_chat_history', { sessionId, limit });
}

export function openProject(sessionId: string, path: string): Promise<ProjectResult> {
  return invoke('open_project', { sessionId, path });
}

export function applyYjsUpdate(sessionId: string, update: number[]): Promise<void> {
  return invoke('apply_yjs_update', { sessionId, update });
}

export function applyAwarenessUpdate(sessionId: string, update: number[]): Promise<void> {
  return invoke('apply_awareness_update', { sessionId, update });
}

export function getServerInfo(): Promise<ServerInfo> {
  return invoke('get_server_info');
}

export function exportSession(sessionId: string, path: string): Promise<void> {
  return invoke('export_session', { sessionId, path });
}

export function importSession(path: string): Promise<SessionInfo> {
  return invoke('import_session', { path });
}

export function discoverSessions(timeoutMs: number): Promise<DiscoveredSession[]> {
  return invoke('discover_sessions', { timeoutMs });
}

export function kickPeer(sessionId: string, nodeId: number[]): Promise<SessionInfo> {
  return invoke('kick_peer', { sessionId, nodeId });
}

export function restoreSession(sessionId: string): Promise<RestoreResult> {
  return invoke('restore_session', { sessionId });
}

export function getRoomState(sessionId: string): Promise<number[]> {
  return invoke('get_room_state', { sessionId });
}

export function createFile(sessionId: string, relPath: string, name: string): Promise<CreateFileResult> {
  return invoke('create_file', { sessionId, relPath, name });
}

export function renameFileIpc(sessionId: string, fileId: string, newName: string): Promise<void> {
  return invoke('rename_file', { sessionId, fileId, newName });
}

export function deleteFileIpc(sessionId: string, fileId: string): Promise<void> {
  return invoke('delete_file', { sessionId, fileId });
}

// ---------------------------------------------------------------------------
// Backend → frontend events
// ---------------------------------------------------------------------------

export function onYjsUpdate(handler: (payload: YjsUpdatePayload) => void): Promise<UnlistenFn> {
  return listen<YjsUpdatePayload>('yjs-update', (event) => handler(event.payload));
}

export function onAwarenessUpdate(
  handler: (payload: AwarenessUpdatePayload) => void
): Promise<UnlistenFn> {
  return listen<AwarenessUpdatePayload>('awareness-update', (event) => handler(event.payload));
}

export function onChatMessage(handler: (message: ChatMessage) => void): Promise<UnlistenFn> {
  return listen<ChatMessagePayload>('chat-message', (event) => handler(event.payload.message));
}

export function onPeerJoined(handler: (peer: PeerState) => void): Promise<UnlistenFn> {
  return listen<PeerJoinedPayload>('peer-joined', (event) => handler(event.payload.peer));
}

export function onPeerLeft(handler: (nodeId: number[]) => void): Promise<UnlistenFn> {
  return listen<PeerLeftPayload>('peer-left', (event) => handler(event.payload.node_id));
}

export function onSessionUpdated(handler: (info: SessionInfo) => void): Promise<UnlistenFn> {
  return listen<SessionUpdatedPayload>('session-updated', (event) => handler(event.payload.info));
}

/** Registers all event listeners at once; returns the global unlisten function. */
export function listenAll(handlers: {
  yjs: (payload: YjsUpdatePayload) => void;
  awareness: (payload: AwarenessUpdatePayload) => void;
  chat: (message: ChatMessage) => void;
  peerJoined: (peer: PeerState) => void;
  peerLeft: (nodeId: number[]) => void;
  sessionUpdated: (info: SessionInfo) => void;
}): Promise<() => void> {
  const promises = [
    onYjsUpdate(handlers.yjs),
    onAwarenessUpdate(handlers.awareness),
    onChatMessage(handlers.chat),
    onPeerJoined(handlers.peerJoined),
    onPeerLeft(handlers.peerLeft),
    onSessionUpdated(handlers.sessionUpdated),
  ];
  return Promise.all(promises).then((unlisteners) => () => unlisteners.forEach((fn) => fn()));
}
