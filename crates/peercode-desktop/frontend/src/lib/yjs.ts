/**
 * Yjs CRDT pipeline — LoneForge spec §2 (data flow) and offline mode.
 *
 * - One global Y.Doc whose 'files' map holds the metadata + Y.Text of each file.
 * - Local updates (origin !== 'remote') are pushed to the backend via
 *   apply_yjs_update; on network failure they are queued offline
 *   and flushed again when the connection comes back.
 * - Remote updates are applied with origin 'remote' (no loop-back).
 */
import * as Y from 'yjs';
import { applyYjsUpdate as ipcApplyYjsUpdate } from './ipc';
import { online, pendingOfflineUpdates } from './stores';

/** Origin of local edits (also used by the editor's UndoManager). */
export const localOrigin: string = 'local';

/** File metadata (read view from the Y.Map 'files'). */
export interface FileMeta {
  name: string;
  createdAt: number;
  updatedAt: number;
  content: Y.Text;
}

export interface FileEntry {
  id: string;
  name: string;
}

/** Kind of update queued offline: CRDT doc or awareness. */
export type QueuedKind = 'yjs' | 'awareness';

interface QueuedUpdate {
  session_id: string;
  kind: QueuedKind;
  update: number[];
}

let doc: Y.Doc | null = null;
let sessionId: string | null = null;

/** Offline queue (in memory, shared with awareness.ts). */
const offlineQueue: QueuedUpdate[] = [];

/**
 * PERSISTENT offline queue: saved to localStorage on every add / flush and
 * reloaded at startup (key 'peercode.offlineQueue'); each item is scoped
 * to its originating session so it cannot be replayed into another room.
 */
const OFFLINE_QUEUE_KEY = 'peercode.offlineQueue';
/** Maximum size of the persistent queue (protection against a full localStorage). */
const OFFLINE_QUEUE_MAX = 200;
let flushingOfflineQueue = false;

function persistOfflineQueue(): void {
  if (typeof localStorage === 'undefined') return;
  try {
    localStorage.setItem(OFFLINE_QUEUE_KEY, JSON.stringify(offlineQueue));
  } catch (err) {
    console.warn('[yjs] failed to persist the offline queue', err);
  }
}

function loadPersistedOfflineQueue(): void {
  if (typeof localStorage === 'undefined') return;
  try {
    const raw = localStorage.getItem(OFFLINE_QUEUE_KEY);
    if (!raw) return;
    const parsed: unknown = JSON.parse(raw);
    if (!Array.isArray(parsed)) return;
    for (const item of parsed) {
      const q = item as Partial<QueuedUpdate> | null;
      if (
        q &&
        typeof q.session_id === 'string' &&
        q.session_id.length > 0 &&
        (q.kind === 'yjs' || q.kind === 'awareness') &&
        Array.isArray(q.update) &&
        q.update.every((b) => Number.isInteger(b) && b >= 0 && b <= 255)
      ) {
        offlineQueue.push({ session_id: q.session_id, kind: q.kind, update: q.update });
      }
    }
    if (offlineQueue.length > OFFLINE_QUEUE_MAX) {
      offlineQueue.splice(0, offlineQueue.length - OFFLINE_QUEUE_MAX);
    }
    if (offlineQueue.length > 0) {
      console.info(`[yjs] ${offlineQueue.length} offline update(s) reloaded`);
    }
  } catch (err) {
    console.warn('[yjs] failed to reload the offline queue', err);
  }
}

if (typeof localStorage !== 'undefined') {
  loadPersistedOfflineQueue();
}

/**
 * Full Yjs snapshot received from the backend (get_room_state / restore_session)
 * waiting to be applied: set by Home.svelte after a successful join/restore,
 * applied by Session.svelte / Editor.svelte right after createProjectDoc()
 * (origin 'remote', before listing the files).
 */
let pendingRoomState: number[] | null = null;

/** Stores a Yjs snapshot to apply to the next created Y.Doc. */
export function setPendingRoomState(state: number[] | null): void {
  pendingRoomState = state !== null && state.length > 0 ? state : null;
}

/**
 * Applies the pending snapshot to the current doc (origin 'remote') then
 * consumes it. Returns true if a non-empty snapshot was applied.
 */
export function applyPendingRoomState(): boolean {
  const state = pendingRoomState;
  pendingRoomState = null;
  if (!doc || state === null || state.length === 0) return false;
  Y.applyUpdate(doc, Uint8Array.from(state), 'remote');
  return true;
}

/**
 * Remote updates received before the doc is created (yjs-update can arrive
 * between join_session and the Session mount): buffered then applied
 * to the doc when it is created, in order.
 */
const pendingRemoteUpdates: number[][] = [];

/** Current session; updates can only be sent while it is set. */
export function setSessionId(id: string | null): void {
  sessionId = id;
}

/** Identifier of the current session (null outside a session). */
export function getSessionId(): string | null {
  return sessionId;
}

function notifyQueueLength(): void {
  pendingOfflineUpdates.set(offlineQueue.length);
}

/** Adds an update to the offline queue (and persists it to localStorage). */
export function enqueueOfflineUpdate(
  kind: QueuedKind,
  update: number[],
  targetSessionId: string | null = sessionId
): void {
  if (targetSessionId === null) {
    console.warn('[offline] update not queued because it has no originating session');
    return;
  }
  offlineQueue.push({ session_id: targetSessionId, kind, update });
  // Size protection: drop the oldest updates.
  if (offlineQueue.length > OFFLINE_QUEUE_MAX) {
    offlineQueue.splice(0, offlineQueue.length - OFFLINE_QUEUE_MAX);
    console.warn('[yjs] offline queue saturated: oldest updates dropped');
  }
  persistOfflineQueue();
  notifyQueueLength();
}

function isOffline(): boolean {
  let off = false;
  online.subscribe((v) => (off = !v))();
  return off;
}

/**
 * Sends a CRDT update to the backend; when there is no session or a network
 * failure occurs, pushes it into the offline queue (offline-capable spec).
 * Returns true when the send succeeded.
 */
async function sendYjsUpdate(update: Uint8Array): Promise<boolean> {
  const targetSessionId = sessionId;
  const arr = Array.from(update);
  if (targetSessionId === null || isOffline()) {
    enqueueOfflineUpdate('yjs', arr, targetSessionId);
    return false;
  }
  try {
    await ipcApplyYjsUpdate(targetSessionId, arr);
    return true;
  } catch (err) {
    // Network failure: queue the update instead of losing it.
    console.warn('[yjs] send failed, update queued offline', err);
    enqueueOfflineUpdate('yjs', arr, targetSessionId);
    return false;
  }
}

/** Generates a file identifier (UUID when available). */
function newFileId(): string {
  if (typeof crypto !== 'undefined' && 'randomUUID' in crypto) {
    return crypto.randomUUID();
  }
  // Deterministic fallback, good enough for a local MVP.
  return 'f-' + Math.random().toString(36).slice(2) + '-' + Date.now().toString(36);
}

/** Hooks the observer that updates meta.updatedAt on every local edit. */
function observeContent(fileId: string, content: Y.Text): void {
  content.observe((_event, transaction) => {
    if (transaction?.origin === 'remote') return;
    const meta = doc?.getMap('files').get(fileId);
    if (meta instanceof Y.Map) {
      meta.set('updatedAt', Date.now());
    }
  });
}

/**
 * Creates a file entry in the Y.Map format (name, createdAt, updatedAt,
 * content: Y.Text). IMPORTANT: a plain JS object holding a Y.Text is NOT
 * integrated by Yjs (the Y.Text would stay with doc=null — verified at
 * runtime); an explicit Y.Map is required for content to be usable and
 * synchronized.
 */
function makeFileEntry(name: string, content: Y.Text, now: number): Y.Map<unknown> {
  const meta = new Y.Map();
  meta.set('name', name);
  meta.set('createdAt', now);
  meta.set('updatedAt', now);
  meta.set('content', content);
  return meta;
}

/**
 * Creates the project Y.Doc. The addFile/renameFile/deleteFile/listFiles/
 * getText/readFile helpers operate on this doc.
 */
export function createProjectDoc(): Y.Doc {
  if (doc) {
    doc.destroy();
  }
  doc = new Y.Doc();

  doc.on('update', (update: Uint8Array, origin: unknown) => {
    if (origin === 'remote') return;
    void sendYjsUpdate(update);
  });

  // Pre-existing files (snapshot) are hooked: observers on the Y.Map and
  // their Y.Text.
  const files = doc.getMap('files');
  const observeEntry = (id: string): void => {
    const meta = files.get(id);
    if (meta instanceof Y.Map) {
      const content = meta.get('content');
      if (content instanceof Y.Text) {
        observeContent(id, content);
      }
    }
  };
  files.observe((event) => {
    for (const key of event.keysChanged) {
      observeEntry(key);
    }
  });

  // Applies the pending snapshot (get_room_state / restore) BEFORE any
  // file listing, then the remote updates buffered in the meantime.
  applyPendingRoomState();
  while (pendingRemoteUpdates.length > 0) {
    const update = pendingRemoteUpdates.shift();
    if (update) {
      Y.applyUpdate(doc, Uint8Array.from(update), 'remote');
    }
  }

  // Entries already present in the snapshot are hooked.
  files.forEach((_meta, key) => {
    observeEntry(key);
  });

  return doc;
}

/** Current doc (must exist; Editor.svelte calls it after createProjectDoc). */
export function getDoc(): Y.Doc {
  if (!doc) {
    throw new Error('PeerCode: no active Y.Doc — call createProjectDoc() first.');
  }
  return doc;
}

/**
 * Applies an update received from the backend (origin 'remote': no loop-back).
 * If no doc exists yet (update arrived between join_session and the doc
 * creation), the update is buffered and applied when the doc is created.
 */
export function applyRemoteUpdate(update: number[]): void {
  if (!doc) {
    pendingRemoteUpdates.push(update);
    return;
  }
  Y.applyUpdate(doc, Uint8Array.from(update), 'remote');
}

// ---------------------------------------------------------------------------
// File helpers
// ---------------------------------------------------------------------------

/**
 * Creates a file in the local doc.
 * - `existingId`: identifier ALREADY generated by the backend (create_file) —
 *   the same id is reused to create our entry (the backend creates the entry
 *   in ITS copy of the doc with the same id → convergence via the same map key).
 * - otherwise a local UUID is generated.
 */
export function addFile(name: string, existingId?: string): string {
  const d = getDoc();
  const files = d.getMap('files');
  const id = existingId ?? newFileId();
  const now = Date.now();
  const content = new Y.Text();
  d.transact(() => {
    files.set(id, makeFileEntry(name, content, now));
  });
  observeContent(id, content);
  return id;
}

/**
 * Normalizes a file entry: returns its Y.Map, migrating along the way the
 * legacy entries stored as plain JS objects (MVP format: Y.Text never
 * integrated) to a proper Y.Map.
 */
function ensureMeta(id: string): Y.Map<unknown> | null {
  const d = getDoc();
  const files = d.getMap('files');
  const meta = files.get(id);
  if (meta instanceof Y.Map) return meta;
  if (meta && typeof meta === 'object') {
    // Local migration of the plain-object format: content recovered as text.
    const plain = meta as Partial<FileMeta> & Record<string, unknown>;
    const text =
      plain.content instanceof Y.Text ? plain.content.toString() : String(plain.content ?? '');
    const content = new Y.Text();
    if (text.length > 0) {
      content.insert(0, text);
    }
    const now = Date.now();
    const next = makeFileEntry(String(plain.name ?? ''), content, now);
    d.transact(() => {
      files.set(id, next);
    });
    observeContent(id, content);
    return next;
  }
  return null;
}

export function renameFile(id: string, name: string): void {
  const meta = ensureMeta(id);
  if (!meta) return;
  getDoc().transact(() => {
    meta.set('name', name);
    meta.set('updatedAt', Date.now());
  });
}

export function deleteFile(id: string): void {
  const d = getDoc();
  d.transact(() => {
    d.getMap('files').delete(id);
  });
}

/** Stable list of files, sorted alphabetically. */
export function listFiles(): FileEntry[] {
  const files = getDoc().getMap('files');
  const out: FileEntry[] = [];
  files.forEach((meta, id) => {
    const name = meta instanceof Y.Map ? String(meta.get('name') ?? '') : '';
    out.push({ id, name });
  });
  out.sort((a, b) => a.name.localeCompare(b.name));
  return out;
}

/** File metadata (regular view), or null if unknown. */
export function getFileMeta(id: string): FileMeta | null {
  const meta = ensureMeta(id);
  if (!meta) return null;
  const content = meta.get('content');
  if (!(content instanceof Y.Text)) return null;
  return {
    name: String(meta.get('name') ?? ''),
    createdAt: Number(meta.get('createdAt') ?? 0),
    updatedAt: Number(meta.get('updatedAt') ?? 0),
    content,
  };
}

/** Y.Text of the file (source of truth for the content, bound to Monaco). */
export function getText(id: string): Y.Text {
  const meta = getFileMeta(id);
  if (!meta) {
    throw new Error(`PeerCode: unknown file ${id}`);
  }
  return meta.content;
}

/** Raw file content as a string. */
export function readFile(id: string): string {
  return getText(id).toString();
}

/**
 * Loads the files returned by open_project / restore_session: [uuid, name]
 * pairs. The content itself arrives via the CRDT (yjs updates), so entries
 * are only created when missing.
 */
export function importProjectFiles(pairs: Array<[string, string]>): void {
  const d = getDoc();
  const files = d.getMap('files');
  const now = Date.now();
  d.transact(() => {
    for (const [id, name] of pairs) {
      if (!files.has(id)) {
        const content = new Y.Text();
        files.set(id, makeFileEntry(name, content, now));
        observeContent(id, content);
      }
    }
  });
}

// ---------------------------------------------------------------------------
// Offline queue
// ---------------------------------------------------------------------------

/**
 * Re-flush of the queue: attempts each update in order; failures stay at the
 * head of the queue to preserve the edit order.
 */
export async function flushOfflineQueue(): Promise<void> {
  const activeSessionId = sessionId;
  if (activeSessionId === null || offlineQueue.length === 0 || flushingOfflineQueue) return;
  flushingOfflineQueue = true;
  const remaining: QueuedUpdate[] = [];
  const pending = offlineQueue.splice(0);
  try {
    for (let index = 0; index < pending.length; index++) {
      const item = pending[index]!;
      if (item.session_id !== activeSessionId) {
        remaining.push(item);
        continue;
      }
      try {
        if (sessionId !== activeSessionId || isOffline()) {
          remaining.push(item);
          remaining.push(...pending.slice(index + 1));
          break;
        }
        if (item.kind === 'yjs') {
          await ipcApplyYjsUpdate(activeSessionId, item.update);
        } else {
          const { ipcApplyAwareness } = await import('./awareness');
          await ipcApplyAwareness(activeSessionId, item.update);
        }
      } catch (err) {
        console.warn('[offline] flush failed, update kept', err);
        remaining.push(item, ...pending.slice(index + 1));
        break;
      }
    }
  } finally {
    // Failed and other-session updates remain ahead of newly queued updates.
    offlineQueue.unshift(...remaining);
    persistOfflineQueue();
    notifyQueueLength();
    flushingOfflineQueue = false;
  }
}

// Automatic re-flush when the connection comes back.
if (typeof window !== 'undefined') {
  window.addEventListener('online', () => {
    void flushOfflineQueue();
  });
}

/**
 * Releases the current doc (called on leave_session / return Home).
 * Best-effort flush before destruction.
 */
export function destroyProjectDoc(): void {
  void flushOfflineQueue();
  if (doc) {
    doc.destroy();
    doc = null;
  }
  setSessionId(null);
}
