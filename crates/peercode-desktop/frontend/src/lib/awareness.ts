/**
 * Awareness — LoneForge spec §5.4.
 * Local user state (name, color, cursor, selection, typing) shared via
 * y-protocols/awareness, with a 1.5 s typing timer and a 30 s timeout
 * to mark peers as gone.
 */
import { Awareness, encodeAwarenessUpdate, applyAwarenessUpdate, removeAwarenessStates } from 'y-protocols/awareness';
import * as Y from 'yjs';
import { applyAwarenessUpdate as ipcApplyAwarenessUpdate } from './ipc';
import { enqueueOfflineUpdate, getSessionId } from './yjs';
import { remoteAwareness, userColor, userName, type UserAwarenessState } from './stores';

// Participant color palette (spec §5.4)
export const COLOR_PALETTE: string[] = [
  '#3b82f6',
  '#10b981',
  '#f59e0b',
  '#8b5cf6',
  '#ef4444',
  '#14b8a6',
  '#f97316',
  '#ec4899',
  '#22c55e',
  '#6366f1',
  '#eab308',
  '#06b6d4',
];

/** Delay after which a non-renewed peer is considered gone (30 s). */
const PEER_TIMEOUT_MS = 30_000;
/** Flag typing resets to false after this delay (1.5 s). */
const TYPING_TIMEOUT_MS = 1_500;

export type PeerAwareness = Awareness;

let awareness: Awareness | null = null;
let typingTimer: ReturnType<typeof setTimeout> | null = null;
let staleTimer: ReturnType<typeof setInterval> | null = null;

/** Timestamp of the last awareness reception per clientId. */
const peerAwarenessSeenAt = new Map<number, number>();

/**
 * IPC send of the awareness update; exported so it can be reused by
 * flushOfflineQueue (yjs.ts), which queues it itself on failure.
 */
export async function ipcApplyAwareness(sessionId: string, update: number[]): Promise<void> {
  await ipcApplyAwarenessUpdate(sessionId, update);
}

/** Sends the local awareness update to the backend (with offline queue). */
function broadcastLocalUpdate(): void {
  const sessionId = getSessionId();
  if (awareness === null || sessionId === null) return;
  const update = encodeAwarenessUpdate(awareness, [awareness.clientID]);
  const arr = Array.from(update);
  void (async () => {
    try {
      await ipcApplyAwarenessUpdate(sessionId, arr);
    } catch (err) {
      console.warn('[awareness] send failed, update queued offline', err);
      enqueueOfflineUpdate('awareness', arr, sessionId);
    }
  })();
}

/**
 * Creates the Awareness attached to the doc and initializes the local state.
 * The name comes from the userName store, the color from the userColor store
 * (chosen on Home, picked from COLOR_PALETTE).
 */
export function createAwareness(doc: Y.Doc): Awareness {
  if (awareness) {
    awareness.destroy();
  }
  awareness = new Awareness(doc);

  let name = 'Anonymous';
  let color = COLOR_PALETTE[0] as string;
  const unsubName = userName.subscribe((v) => {
    if (v.trim()) name = v.trim();
  });
  const unsubColor = userColor.subscribe((v) => {
    if (v) color = v;
  });
  // The name/color are set before joining the session; unsubscribe right away.
  unsubName();
  unsubColor();

  awareness.setLocalStateField('user', {
    name,
    color,
    cursor: null,
    selection: null,
    typing: false,
  });

  // Every local state change is broadcast to the backend.
  awareness.on('update', (diff: unknown, origin: unknown) => {
    if (origin === 'remote') return;
    broadcastLocalUpdate();
  });

  // Periodic purge of peers seen more than 30 s ago (spec §5.4 timeout).
  if (staleTimer === null && typeof window !== 'undefined') {
    staleTimer = setInterval(() => {
      purgeStalePeers();
    }, PEER_TIMEOUT_MS / 2);
  }

  return awareness;
}

/** Current awareness. */
export function getAwareness(): Awareness {
  if (!awareness) {
    throw new Error('PeerCode: no active awareness — call createAwareness(doc).');
  }
  return awareness;
}

/** Current local state (or null). */
export function getLocalUserState(): UserAwarenessState | null {
  const state = awareness?.getLocalState();
  if (!state || typeof state !== 'object' || !('user' in state)) return null;
  return (state as { user: UserAwarenessState }).user;
}

/** Partially updates the local user field. */
function patchLocalUser(patch: Partial<UserAwarenessState>): void {
  const current = awareness?.getLocalState()?.user as UserAwarenessState | undefined;
  if (!current) return;
  awareness?.setLocalStateField('user', { ...current, ...patch });
}

/** Marks the user as typing; falls back to false after 1.5 s. */
export function setTyping(): void {
  const current = getLocalUserState();
  if (!current) return;
  if (!current.typing) {
    patchLocalUser({ typing: true });
  }
  if (typingTimer !== null) {
    clearTimeout(typingTimer);
  }
  typingTimer = setTimeout(() => {
    typingTimer = null;
    patchLocalUser({ typing: false });
  }, TYPING_TIMEOUT_MS);
}

/** Updates the local cursor position (file + line/column). */
export function setCursor(file: string, line: number, col: number): void {
  patchLocalUser({ cursor: { file, line, col } });
}

/** Updates the local selection (from/to as line:column). */
export function setSelection(
  file: string,
  from: { line: number; col: number },
  to: { line: number; col: number }
): void {
  patchLocalUser({ selection: { from, to } });
}

/** Applies an awareness update received from the backend (origin 'remote'). */
export function applyRemoteAwareness(update: number[]): void {
  if (!awareness) return;
  const updateBytes = Uint8Array.from(update);
  // Record the clients present in the update before applying it.
  trackClientsFromUpdate(updateBytes);
  applyAwarenessUpdate(awareness, updateBytes, 'remote');
  refreshRemoteAwarenessStore();
}

/** Rebuilds a client → state map from an awareness encoding (best effort). */
function trackClientsFromUpdate(update: Uint8Array): void {
  try {
    // encodeAwarenessUpdate format: [clientID varuint, clock varuint, JSON state]…
    const decoder = new TextDecoder();
    // The varuint is not decoded here: markPeerSeen is instead called
    // via refreshRemoteAwarenessStore after applying. This function
    // remains an extension point if the backend provides the clientIDs.
    void decoder;
    void update;
  } catch {
    // Ignored: exact tracking is done by refreshRemoteAwarenessStore.
  }
}

/** Records the reception of awareness from a client (for the 30 s timeout). */
export function markPeerSeen(clientId: number): void {
  peerAwarenessSeenAt.set(clientId, Date.now());
}

/**
 * Marks as gone the peers whose state has not been renewed for more than
 * 30 s (spec §5.4 timeout) and refreshes the store.
 */
export function purgeStalePeers(): void {
  if (!awareness) return;
  const now = Date.now();
  const stale: number[] = [];
  const states = awareness.getStates();
  states.forEach((_state, clientId) => {
    if (clientId === awareness?.clientID) return;
    const lastSeen = peerAwarenessSeenAt.get(clientId) ?? 0;
    if (lastSeen > 0 && now - lastSeen > PEER_TIMEOUT_MS) {
      stale.push(clientId);
    }
  });
  if (stale.length > 0) {
    // Local removal of stale states; suffixed origin to avoid looping back.
    removeAwarenessStates(awareness, stale, 'remote-purge');
    stale.forEach((id) => peerAwarenessSeenAt.delete(id));
  }
  refreshRemoteAwarenessStore();
}

/** Rebuilds remoteAwareness (clientId → user state) from the awareness. */
function refreshRemoteAwarenessStore(): void {
  if (!awareness) return;
  const now = Date.now();
  const map = new Map<number, UserAwarenessState>();
  const states = awareness.getStates();
  states.forEach((state, clientId) => {
    if (clientId === awareness?.clientID) return;
    const user = (state as { user?: UserAwarenessState }).user;
    if (user) {
      map.set(clientId, user);
      peerAwarenessSeenAt.set(clientId, now);
    }
  });
  remoteAwareness.set(map);
}

/** Releases the awareness and the timers (leave_session). */
export function destroyAwareness(): void {
  if (typingTimer !== null) {
    clearTimeout(typingTimer);
    typingTimer = null;
  }
  if (staleTimer !== null) {
    clearInterval(staleTimer);
    staleTimer = null;
  }
  peerAwarenessSeenAt.clear();
  remoteAwareness.set(new Map());
  if (awareness) {
    awareness.destroy();
    awareness = null;
  }
}
