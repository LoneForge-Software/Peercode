/**
 * Global PeerCode state (plain Svelte stores).
 * The whole app stays on svelte/store (consistency with lib/*).
 */
import { writable, derived, type Writable } from 'svelte/store';

/** Current screen of the state-based router. */
export type Screen = 'home' | 'session' | 'editor';

/** Shared types of the IPC contract (mirror of Rust structs, camelCase keys on the TS side). */
export interface SessionInfo {
  id: string;
  name: string;
  room_id: string;
  is_host: boolean;
  invite_code: string;
  invite_qr_url: string | null;
  invite_display: string;
  room_secret_hex: string;
  port: number;
  topology: 'Mesh' | 'Hub';
}

export interface PeerState {
  node_id: number[];
  display_name: string;
  color: string;
  last_seen_at: number;
  typing: boolean;
}

export interface ChatMessage {
  id: string;
  session_id: string;
  sender_node_id: number[];
  sender_name: string;
  content: string;
  sent_at: number;
}

export interface RecentSession {
  id: string;
  name: string;
  last_active_at: number;
}

export interface DiscoveredSession {
  room_id: string;
  host_name: string;
  port: number;
  ip: string;
  /** Host node_id (64 hex) — provided by discover_sessions. */
  node_id: string;
}

/** Position of a user cursor (awareness). */
export interface UserCursor {
  file: string;
  line: number;
  col: number;
}

export interface SelectionRange {
  from: { line: number; col: number };
  to: { line: number; col: number };
}

export interface UserAwarenessState {
  name: string;
  color: string;
  cursor: UserCursor | null;
  selection: SelectionRange | null;
  typing: boolean;
}

/** Current screen: home | session | editor. */
export const screen: Writable<Screen> = writable('home');

/** Current session (null on home). */
export const sessionInfo: Writable<SessionInfo | null> = writable(null);

/** Path of the local project opened (null until a project is loaded). */
export const projectPath: Writable<string | null> = writable(null);

/**
 * Username chosen on the Home screen, persisted in localStorage.
 * Used everywhere: awareness, chat, session create/join.
 */
const USER_NAME_KEY = 'peercode.username';

function loadSavedUserName(): string {
  try {
    return localStorage.getItem(USER_NAME_KEY) ?? '';
  } catch {
    return '';
  }
}

export const userName: Writable<string> = writable(loadSavedUserName());

if (typeof localStorage !== 'undefined') {
  userName.subscribe((value) => {
    try {
      localStorage.setItem(USER_NAME_KEY, value);
    } catch {
      // localStorage unavailable (private mode…): ignore.
    }
  });
}

/** Color assigned to the local user (picked from the awareness palette). */
export const userColor: Writable<string> = writable('#3b82f6');

/** Connected peers, indexed by stable key (hex of node_id). */
export const peers: Writable<Map<string, PeerState>> = writable(new Map());

/** Chat messages of the current session (chronological order). */
export const chat: Writable<ChatMessage[]> = writable([]);

/**
 * Awareness map of remote peers: clientId -> user state.
 * Fed by applyRemoteAwareness and purged on the 30 s timeout.
 */
export const remoteAwareness: Writable<Map<number, UserAwarenessState>> = writable(new Map());

/** Network connectivity: navigator.onLine + window 'online'/'offline' events. */
export const online: Writable<boolean> =
  typeof navigator !== 'undefined' ? writable(navigator.onLine) : writable(true);

if (typeof window !== 'undefined') {
  window.addEventListener('online', () => online.set(true));
  window.addEventListener('offline', () => online.set(false));
}

/** Number of updates pending in the offline queue (yjs + awareness). */
export const pendingOfflineUpdates: Writable<number> = writable(0);

/** Number of peers seen in the current file (derived, see Editor.svelte). */
export const currentFileId: Writable<string | null> = writable(null);

/** Helper: stable key for a node_id (byte array). */
export function nodeKey(nodeId: number[]): string {
  return nodeId.map((b) => b.toString(16).padStart(2, '0')).join('');
}

/** Helper: count the peers present on a given file via awareness. */
export const peersInCurrentFile = derived(
  [remoteAwareness, currentFileId],
  ([$awareness, $fileId]) => {
    if ($fileId === null) return 0;
    let count = 0;
    for (const state of $awareness.values()) {
      if (state.cursor?.file === $fileId) count += 1;
    }
    return count;
  }
);

/** Helper: English label of the topology. */
export function topologyLabel(topology: SessionInfo['topology']): string {
  return topology === 'Hub' ? 'Hub' : 'P2P mesh';
}

// ---------------------------------------------------------------------------
// Toasts (ephemeral notifications in the top-right corner, auto-dismiss 4 s)
// ---------------------------------------------------------------------------

export type ToastKind = 'info' | 'success' | 'error';

export interface Toast {
  id: number;
  kind: ToastKind;
  message: string;
}

const TOAST_DURATION_MS = 4000;

export const toasts: Writable<Toast[]> = writable([]);

let toastSeq = 0;

/** Shows a toast in the top-right corner; automatically dismissed after 4 s. */
export function pushToast(message: string, kind: ToastKind = 'info'): void {
  const id = ++toastSeq;
  toasts.update((list) => [...list, { id, kind, message }]);
  setTimeout(() => dismissToast(id), TOAST_DURATION_MS);
}

/** Manually closes a toast. */
export function dismissToast(id: number): void {
  toasts.update((list) => list.filter((t) => t.id !== id));
}
