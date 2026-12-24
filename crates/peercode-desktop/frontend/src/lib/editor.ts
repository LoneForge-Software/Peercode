/**
 * Monaco editor + CRDT binding — LoneForge spec §7.2.
 *
 * Dynamic loading of Monaco (spec §7.2):
 *  - get_server_info() then `initialize()` from @codingame/monaco-vscode-api
 *    BEFORE creating the editor (mandatory with the VSCode-backed instance —
 *    verified at runtime); the backend connection token is passed when present;
 *  - then dynamic import of 'monaco-editor' for the Monaco namespace.
 *
 * The npm alias `monaco-editor: npm:@codingame/monaco-vscode-editor-api` guarantees
 * a SINGLE Monaco instance shared between this module and y-monaco (which imports
 * 'monaco-editor/esm/vs/editor/editor.api.js') — verified at runtime:
 * MonacoBinding (y-monaco) works with this instance.
 *
 * Documented deviation from the spec: the `serviceConfig: { baseUrl, connectionToken }`
 * quoted in spec §7.2 is the API of @codingame/monaco-editor-wrapper; with
 * v41 of @codingame/monaco-vscode-api, `initialize(overrides, container?,
 * configuration?)` accepts `connectionToken` via IWorkbenchConstructionOptions
 * (3rd parameter). baseUrl has no direct equivalent and is therefore not
 * passed (see report).
 *
 * Actual API of y-monaco 0.1.6 (verified in node_modules/y-monaco/src/y-monaco.js):
 *   export class MonacoBinding {
 *     constructor(ytext: Y.Text, monacoModel, editors?: Set<IStandaloneCodeEditor>, awareness?: Awareness | null)
 *     destroy(): void
 *   }
 * - No `yCollab` in this version: the equivalent is MonacoBinding.
 * - Local edits are applied with origin = the binding instance
 *   (that instance is therefore added to undoManager.trackedOrigins).
 * - Remote cursors use the awareness `selection` field
 *   { anchor: Y.RelativePosition, head: Y.RelativePosition } and the
 *   `yRemoteSelection*` CSS classes (styled in app.css).
 */
import * as Y from 'yjs';
import type * as MonacoStatic from 'monaco-editor';
import type { Awareness } from 'y-protocols/awareness';
import { MonacoBinding } from 'y-monaco';
import { getText, localOrigin as docLocalOrigin } from './yjs';
import { setCursor, setSelection, setTyping, getLocalUserState } from './awareness';
import { currentFileId, type UserAwarenessState } from './stores';

/** Origin of the editor's local edits (distinct from 'remote'). */
const localOrigin: symbol = Symbol('local');

/** Full Monaco namespace — values are loaded dynamically via loadMonaco(). */
export type MonacoApi = typeof import('monaco-editor');

export type MonacoStandaloneEditor = MonacoStatic.editor.IStandaloneCodeEditor;
export type MonacoTextModel = MonacoStatic.editor.ITextModel;

/** Dynamically loaded Monaco instance (null until loadMonaco succeeded). */
let monaco: MonacoApi | null = null;

/** Loaded Monaco instance (throws if loadMonaco() has not been called). */
function getMonaco(): MonacoApi {
  if (monaco === null) {
    throw new Error('PeerCode: Monaco not loaded — call loadMonaco() first.');
  }
  return monaco;
}

/** Fault-tolerant get_server_info() (returns null when unavailable). */
async function loadServerInfo(): Promise<{ server_url: string; connection_token: string } | null> {
  try {
    const { getServerInfo } = await import('./ipc');
    return await getServerInfo();
  } catch (err) {
    console.warn('[editor] get_server_info unavailable, standard Monaco used', err);
    return null;
  }
}

/** Registers the Monaco web worker factory (used by advanced services). */
async function setupMonacoEnvironment(): Promise<void> {
  if (typeof window === 'undefined') return;
  if ((window as { MonacoEnvironment?: unknown }).MonacoEnvironment) return;
  try {
    const { default: EditorWorker } = await import(
      'monaco-editor/esm/vs/editor/editor.worker?worker'
    );
    window.MonacoEnvironment = { getWorker: () => new EditorWorker() };
  } catch (err) {
    console.warn('[editor] Monaco worker unavailable (reduced features)', err);
  }
}

/**
 * Loads Monaco dynamically (spec §7.2):
 *  1. get_server_info();
 *  2. `initialize()` from @codingame/monaco-vscode-api is ALWAYS called BEFORE
 *     creating the editor — mandatory with the Monaco instance backed by
 *     VSCode (verified at runtime: without initialize, `editor.create` fails with
 *     "MarkdownRendererService … is not supported"). When server_url is
 *     set, the backend connection token is passed;
 *  3. the Monaco namespace is then resolved via dynamic import
 *     'monaco-editor' (aliased to the monaco-vscode-api-backed instance).
 */
export async function loadMonaco(): Promise<MonacoApi> {
  if (monaco !== null) return monaco;
  await setupMonacoEnvironment();

  const server = await loadServerInfo();
  try {
    const { initialize } = await import('@codingame/monaco-vscode-api');
    const workbenchOptions: { connectionToken?: string } = {};
    if (server && server.connection_token && server.connection_token.trim() !== '') {
      workbenchOptions.connectionToken = server.connection_token;
    }
    await initialize({}, undefined, workbenchOptions);
  } catch (err) {
    // Best-effort: if the services are already initialized (editor created
    // before loadMonaco) or if the init fails, the default standalone
    // services still allow creating the editor.
    const msg = err instanceof Error ? err.message : String(err);
    if (!/already initialized/i.test(msg)) {
      console.warn('[editor] initialize(monaco-vscode-api) failed, default services', err);
    }
  }

  monaco = await import('monaco-editor');
  return monaco;
}

// ---------------------------------------------------------------------------
// Monaco languages
// ---------------------------------------------------------------------------

const EXT_LANGUAGE: Record<string, string> = {
  rs: 'rust',
  ts: 'typescript',
  tsx: 'typescript',
  mts: 'typescript',
  cts: 'typescript',
  js: 'javascript',
  jsx: 'javascript',
  mjs: 'javascript',
  cjs: 'javascript',
  py: 'python',
  pyw: 'python',
  json: 'json',
  jsonc: 'json',
  html: 'html',
  htm: 'html',
  css: 'css',
  scss: 'scss',
  less: 'less',
  sql: 'sql',
  md: 'markdown',
  markdown: 'markdown',
  yml: 'yaml',
  yaml: 'yaml',
  toml: 'ini',
  ini: 'ini',
  sh: 'shell',
  bash: 'shell',
  go: 'go',
  c: 'c',
  h: 'c',
  cpp: 'cpp',
  hpp: 'cpp',
  java: 'java',
  xml: 'xml',
  txt: 'plaintext',
};

/** Determines the Monaco language from the file name extension. */
export function languageForFile(name: string): string {
  const dot = name.lastIndexOf('.');
  if (dot === -1) return 'plaintext';
  const ext = name.slice(dot + 1).toLowerCase();
  return EXT_LANGUAGE[ext] ?? 'plaintext';
}

// ---------------------------------------------------------------------------
// CRDT binding
// ---------------------------------------------------------------------------

export interface FileBinding {
  fileId: string;
  model: MonacoTextModel;
  /** Binding type: 'y-monaco' or minimal fallback. */
  kind: 'y-monaco' | 'fallback';
  /** Detaches the binding (observers, decorations, undo). */
  dispose: () => void;
}

let active: FileBinding | null = null;

/** Active binding (file currently open in the editor). */
export function getActiveBinding(): FileBinding | null {
  return active;
}

/** File name cache, fed by Editor.svelte on every listFiles(). */
export const fileIdNameCache = new Map<string, string>();

/**
 * Binds a Monaco model to a Y.Text via MonacoBinding (main path).
 * The UndoManager is created separately (MonacoBinding does not handle undo);
 * its internal origin (= the binding instance) is added to trackedOrigins.
 */
function bindYMonaco(
  ytext: Y.Text,
  awareness: Awareness,
  model: MonacoTextModel,
  editor: MonacoStandaloneEditor
): { dispose: () => void; kind: 'y-monaco' } {
  const undoManager = new Y.UndoManager(ytext, {
    // Origins added after the binding is created; the doc local origin is included.
    trackedOrigins: new Set<unknown>([docLocalOrigin]),
    captureTimeout: 500,
  });
  const binding = new MonacoBinding(ytext, model, new Set([editor]), awareness);
  // y-monaco applies its local edits with origin = the binding instance.
  undoManager.trackedOrigins.add(binding);
  return {
    kind: 'y-monaco',
    dispose: () => {
      binding.destroy();
      undoManager.destroy();
    },
  };
}

/**
 * Minimal fallback binding: bidirectional sync Y.Text ↔ Monaco model
 * + remote cursor rendering via decorations, used only if MonacoBinding
 * fails at runtime.
 */
function bindFallback(
  doc: Y.Doc,
  ytext: Y.Text,
  awareness: Awareness,
  model: MonacoTextModel
): { dispose: () => void; kind: 'fallback' } {
  const m = getMonaco();
  const undoManager = new Y.UndoManager(ytext, {
    trackedOrigins: new Set<unknown>([localOrigin, docLocalOrigin]),
    captureTimeout: 500,
  });

  // Initial state: the Y.Text is the source of truth.
  const initial = ytext.toString();
  if (model.getValue() !== initial) {
    model.setValue(initial);
  }

  // Model → Y.Text (local edits: rangeOffset/rangeLength/text provided by Monaco).
  const modelListener = model.onDidChangeContent((event) => {
    doc.transact(() => {
      // Monaco provides the changes; apply them right-to-left.
      const changes = [...event.changes].sort((a, b) => b.rangeOffset - a.rangeOffset);
      for (const change of changes) {
        ytext.delete(change.rangeOffset, change.rangeLength);
        if (change.text.length > 0) {
          ytext.insert(change.rangeOffset, change.text);
        }
      }
    }, localOrigin);
  });

  // Y.Text → model (remote edits).
  const onYTextChange = (_event: Y.YTextEvent, transaction: Y.Transaction | null) => {
    if (transaction?.origin === localOrigin || transaction?.origin === docLocalOrigin) return;
    const current = ytext.toString();
    if (model.getValue() !== current) {
      // Simple fallback: reset the content (no fine diff in fallback mode).
      model.setValue(current);
    }
  };
  ytext.observe(onYTextChange);

  // Remote cursors: colored decorations from the awareness user field.
  const decorationIds = new Map<number, string[]>();
  const renderRemoteCursors = () => {
    const states = awareness.getStates();
    const seen = new Set<number>();
    states.forEach((state: unknown, clientId: number) => {
      if (clientId === awareness.clientID) return;
      seen.add(clientId);
      const user = (state as { user?: UserAwarenessState }).user;
      if (!user?.cursor) return;
      const line = Math.min(Math.max(user.cursor.line, 1), model.getLineCount());
      const col = Math.min(Math.max(user.cursor.col, 1), model.getLineMaxColumn(line));
      const existing = decorationIds.get(clientId);
      if (existing) {
        model.deltaDecorations(existing, []);
      }
      decorationIds.set(
        clientId,
        model.deltaDecorations([], [
          {
            range: new m.Range(line, col, line, col + 1),
            options: {
              className: 'peer-cursor',
              hoverMessage: { value: user.name },
              stickiness: m.editor.TrackedRangeStickiness.NeverGrowsWhenTypingAtEdges,
            },
          },
        ])
      );
    });
    decorationIds.forEach((ids, clientId) => {
      if (!seen.has(clientId)) {
        model.deltaDecorations(ids, []);
        decorationIds.delete(clientId);
      }
    });
  };
  const awarenessListener = () => {
    renderRemoteCursors();
  };
  awareness.on('change', awarenessListener);

  return {
    kind: 'fallback',
    dispose: () => {
      modelListener.dispose();
      ytext.unobserve(onYTextChange);
      awareness.off('change', awarenessListener);
      undoManager.destroy();
      decorationIds.forEach((ids) => {
        model.deltaDecorations(ids, []);
      });
      decorationIds.clear();
    },
  };
}

// ---------------------------------------------------------------------------
// Occupancy highlight (peers on the same line as the local cursor)
// ---------------------------------------------------------------------------

/** Collections of "occupied line" decorations, one per editor. */
const occupancyCollections = new WeakMap<
  MonacoStandaloneEditor,
  MonacoStatic.editor.IEditorDecorationsCollection
>();

/**
 * Sets/refreshes the colored highlight on lines occupied by a remote peer
 * (peer's cursor.line === local cursor line). Decorations are replaced on
 * every call — called by Editor.svelte on every local cursor or awareness
 * change.
 */
export function updateOccupancyDecorations(
  editor: MonacoStandaloneEditor,
  lines: number[]
): void {
  const m = getMonaco();
  let collection = occupancyCollections.get(editor);
  if (!collection) {
    collection = editor.createDecorationsCollection();
    occupancyCollections.set(editor, collection);
  }
  const model = editor.getModel();
  if (!model) {
    collection.clear();
    return;
  }
  const maxLine = model.getLineCount();
  const valid = [...new Set(lines)].filter((line) => line >= 1 && line <= maxLine);
  if (valid.length === 0) {
    collection.clear();
    return;
  }
  collection.set(
    valid.map((line) => ({
      range: new m.Range(line, 1, line, 1),
      options: {
        isWholeLine: true,
        className: 'peer-occupied-line',
        stickiness: m.editor.TrackedRangeStickiness.NeverGrowsWhenTypingAtEdges,
      },
    }))
  );
}

/** Removes all occupancy highlights from the editor. */
export function clearOccupancyDecorations(editor: MonacoStandaloneEditor): void {
  occupancyCollections.get(editor)?.clear();
}

// ---------------------------------------------------------------------------
// Editor
// ---------------------------------------------------------------------------

/** Loads Monaco then creates the instance inside the given DOM element (spec §7.2). */
export async function createEditor(el: HTMLElement): Promise<MonacoStandaloneEditor> {
  const m = await loadMonaco();
  return m.editor.create(el, {
    value: '',
    language: 'plaintext',
    theme: 'vs-dark',
    automaticLayout: true,
    fontSize: 14,
    fontFamily: "'JetBrains Mono', 'Fira Code', monospace",
    minimap: { enabled: true },
    scrollBeyondLastLine: false,
    tabSize: 4,
  });
}

/**
 * Opens/binds a file in the editor (detaches the previous binding).
 * `name` is used to pick the language (file metadata).
 * Precondition: loadMonaco() already succeeded (createEditor does it).
 */
export function switchFile(
  editor: MonacoStandaloneEditor,
  doc: Y.Doc,
  awareness: Awareness,
  fileId: string,
  name: string
): FileBinding {
  const m = getMonaco();
  // Detaches the previous file.
  if (active) {
    const oldModel = active.model;
    active.dispose();
    oldModel.dispose();
    active = null;
  }
  // The occupancy decorations belonged to the old model.
  clearOccupancyDecorations(editor);
  currentFileId.set(null);

  fileIdNameCache.set(fileId, name);
  const ytext = getText(fileId);

  const uri = m.Uri.parse(`peercode://file/${encodeURIComponent(fileId)}`);
  // Defensive purge: a residual model with the same URI (e.g. a previous
  // session reopened with the same ids) would make createModel fail.
  const stale = m.editor.getModel(uri);
  if (stale) {
    stale.dispose();
  }
  const model = m.editor.createModel(ytext.toString(), languageForFile(name), uri);

  let bound: { dispose: () => void; kind: FileBinding['kind'] };
  try {
    bound = bindYMonaco(ytext, awareness, model, editor);
  } catch (err) {
    console.warn('[editor] MonacoBinding unavailable, fallback binding used', err);
    bound = bindFallback(doc, ytext, awareness, model);
  }

  active = { fileId, model, dispose: bound.dispose, kind: bound.kind };
  editor.setModel(model);

  // Track the current file (store) + presence (cursor/selection/typing).
  currentFileId.set(fileId);
  const pos = editor.getPosition();
  if (pos) {
    setCursor(fileId, pos.lineNumber, pos.column);
  }

  const posListener = editor.onDidChangeCursorPosition((e) => {
    setCursor(fileId, e.position.lineNumber, e.position.column);
  });
  const selListener = editor.onDidChangeCursorSelection((e) => {
    const sel = e.selection;
    setSelection(
      fileId,
      { line: sel.startLineNumber, col: sel.startColumn },
      { line: sel.endLineNumber, col: sel.endColumn }
    );
  });
  const keyListener = editor.onKeyDown(() => {
    setTyping();
  });

  const origDispose = active.dispose;
  active.dispose = () => {
    posListener.dispose();
    selListener.dispose();
    keyListener.dispose();
    origDispose();
  };

  return active;
}

/** Global dispose (leave_session): also detaches the model, otherwise
 * re-opening a session with the same file ids would fail. */
export function disposeEditor(editor: MonacoStandaloneEditor | null): void {
  if (active) {
    const model = active.model;
    active.dispose();
    model.dispose();
    active = null;
  }
  if (editor) {
    clearOccupancyDecorations(editor);
  }
  currentFileId.set(null);
  editor?.dispose();
}

/** getLocalUserState is re-exported for the presence bar. */
export { getLocalUserState };
