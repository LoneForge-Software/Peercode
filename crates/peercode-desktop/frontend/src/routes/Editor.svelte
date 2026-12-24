<script lang="ts">
  import { onMount, onDestroy } from 'svelte';
  import {
    sessionInfo,
    chat,
    online,
    remoteAwareness,
    peersInCurrentFile,
    currentFileId,
    pendingOfflineUpdates,
    pushToast,
    type UserAwarenessState,
  } from '../lib/stores';
  import {
    getDoc,
    addFile,
    deleteFile,
    renameFile,
    listFiles,
    getText,
    getFileMeta,
    flushOfflineQueue,
    applyPendingRoomState,
    type FileEntry,
  } from '../lib/yjs';
  import { getAwareness } from '../lib/awareness';
  import {
    sendChat,
    createFile as ipcCreateFile,
    renameFileIpc,
    deleteFileIpc,
  } from '../lib/ipc';
  import {
    createEditor,
    switchFile,
    disposeEditor,
    fileIdNameCache,
    updateOccupancyDecorations,
    clearOccupancyDecorations,
    type FileBinding,
    type MonacoStandaloneEditor,
  } from '../lib/editor';

  // --- Local state ----------------------------------------------------------
  let editorEl: HTMLDivElement | undefined = $state();
  let editorInstance: MonacoStandaloneEditor | null = $state(null);
  let files: FileEntry[] = $state([]);
  let activeFileId = $state<string | null>(null);
  let showNewFileInput = $state(false);
  let newFileName = $state('');
  let creating = $state(false);
  let renamingId = $state<string | null>(null);
  let renameValue = $state('');
  let chatInput = $state('');
  let chatOpen = $state(true);
  let unread = $state(0);
  let lastSeenChatCount = $state(0);
  let error = $state('');

  // "Follow" mode: clientId of the followed peer (null = not following).
  let followTarget: number | null = $state(null);
  // Line of the LOCAL cursor (for the occupancy highlight).
  let localCursorLine = $state(1);

  // Detachment of the 'files' map observer on destroy.
  let filesObserver: { unobserve: () => void } | null = null;

  // --- Helpers --------------------------------------------------------------
  function readableError(err: unknown): string {
    return err instanceof Error ? err.message : String(err);
  }

  // --- Reactive tree --------------------------------------------------------
  function refreshFiles(): void {
    files = listFiles();
    // Feeds the name cache (language, presence, sidebar).
    for (const f of files) {
      fileIdNameCache.set(f.id, f.name);
    }
  }

  function fileName(id: string): string {
    return fileIdNameCache.get(id) ?? id;
  }

  // --- Initialization -------------------------------------------------------
  onMount(() => {
    void (async () => {
      if (!editorEl) return;
      try {
        const doc = getDoc();
        const awareness = getAwareness(); // created when entering the session (Session.svelte)
        // CRDT snapshot (get_room_state / restore) if not applied yet:
        // BEFORE listing the files (spec).
        applyPendingRoomState();
        editorInstance = await createEditor(editorEl);
        refreshFiles();

        // Tree reactivity: any mutation of the 'files' map
        // (local or remote) refreshes the sidebar.
        const filesMap = doc.getMap('files');
        const observer = () => refreshFiles();
        filesMap.observe(observer);
        filesObserver = { unobserve: () => filesMap.unobserve(observer) };

        // Line of the local cursor (occupancy highlight).
        editorInstance.onDidChangeCursorPosition((e) => {
          localCursorLine = e.position.lineNumber;
        });

        // Opens the first file if there is one.
        const first = files[0] as FileEntry | undefined;
        if (first) {
          open(first);
        }

        // Re-flush the updates accumulated offline after join/restore (offline spec).
        void flushOfflineQueue();
      } catch (err) {
        error = 'Editor unavailable: ' + readableError(err);
      }
    })();
  });

  onDestroy(() => {
    filesObserver?.unobserve();
    if (editorInstance) {
      clearOccupancyDecorations(editorInstance);
      disposeEditor(editorInstance);
    }
    editorInstance = null;
  });

  // --- "Follow" mode --------------------------------------------------------
  // Follows the chosen peer's cursor: file change when cursor.file changes
  // and scrolling (revealLineInCenter) to their line.
  $effect(() => {
    const target = followTarget;
    if (target === null) return;
    const state = $remoteAwareness.get(target);
    const cursor = state?.cursor;
    if (!cursor) return;
    if ($currentFileId !== cursor.file) {
      const targetFile = files.find((f) => f.id === cursor.file);
      if (targetFile) {
        open(targetFile);
      }
    }
    if (editorInstance && cursor.file === $currentFileId) {
      editorInstance.revealLineInCenter(cursor.line);
    }
  });

  // --- Occupancy highlight --------------------------------------------------
  // A remote peer whose cursor.file === current file AND cursor.line ===
  // local cursor line → CSS decoration on that line.
  $effect(() => {
    const editor = editorInstance;
    if (!editor) return;
    const occupied = new Set<number>();
    $remoteAwareness.forEach((state: UserAwarenessState) => {
      if (
        state.cursor &&
        state.cursor.file === $currentFileId &&
        state.cursor.line === localCursorLine
      ) {
        occupied.add(state.cursor.line);
      }
    });
    updateOccupancyDecorations(editor, [...occupied]);
  });

  // --- Unread chat ----------------------------------------------------------
  // Counter of messages received while the panel is collapsed.
  $effect(() => {
    if (chatOpen) {
      lastSeenChatCount = $chat.length;
      unread = 0;
    } else {
      unread = Math.max(0, $chat.length - lastSeenChatCount);
    }
  });

  // --- File actions ---------------------------------------------------------
  function open(file: FileEntry): void {
    if (!editorInstance) return;
    try {
      const doc = getDoc();
      const awareness = getAwareness();
      const binding: FileBinding = switchFile(editorInstance, doc, awareness, file.id, file.name);
      activeFileId = binding.fileId;
      localCursorLine = editorInstance.getPosition()?.lineNumber ?? 1;
    } catch (err) {
      error = 'Failed to open the file: ' + readableError(err);
    }
  }

  /**
   * "+ New file": create_file on the backend side (creates in the CRDT AND on
   * disk) → the returned file_id is reused by the local addFile (same map
   * key → convergence). Fallback: local CRDT-only creation.
   */
  async function handleAddFile(): Promise<void> {
    const name = newFileName.trim();
    if (!name) return;
    const session = $sessionInfo;
    creating = true;
    let id: string;
    try {
      if (session) {
        const res = await ipcCreateFile(session.id, name, name);
        id = addFile(name, res.file_id);
      } else {
        id = addFile(name);
      }
    } catch (err) {
      console.warn('[editor] create_file failed, local CRDT-only creation', err);
      id = addFile(name);
    } finally {
      creating = false;
    }
    newFileName = '';
    showNewFileInput = false;
    refreshFiles();
    open({ id, name });

    // Reconciliation: the backend broadcasts ITS copy of the entry (same map
    // key); if it replaces ours (Yjs resolution rule), we re-bind
    // the editor to the canonical Y.Text.
    const ourContent = getText(id);
    window.setTimeout(() => {
      try {
        const meta = getFileMeta(id);
        if (!meta) return;
        refreshFiles();
        if (activeFileId === id && meta.content !== ourContent) {
          open({ id, name: meta.name });
        }
      } catch {
        // Doc destroyed in the meantime: nothing to do.
      }
    }, 800);
  }

  function startRename(file: FileEntry): void {
    renamingId = file.id;
    renameValue = file.name;
  }

  /** Rename: rename_file on the backend side + local CRDT rename. */
  async function commitRename(): Promise<void> {
    const id = renamingId;
    renamingId = null;
    if (id === null) return;
    const file = files.find((f) => f.id === id);
    if (!file) return;
    const name = renameValue.trim();
    if (!name || name === file.name) return;
    const session = $sessionInfo;
    if (session) {
      try {
        await renameFileIpc(session.id, id, name);
      } catch (err) {
        pushToast('Rename failed: ' + readableError(err), 'error');
        return;
      }
    }
    renameFile(id, name);
    fileIdNameCache.set(id, name);
    refreshFiles();
  }

  /** Delete: confirm() then backend delete_file + local CRDT deletion. */
  async function handleDelete(file: FileEntry): Promise<void> {
    if (
      !window.confirm(
        `Delete "${file.name}"? This action is broadcast to all participants.`
      )
    ) {
      return;
    }
    const session = $sessionInfo;
    if (session) {
      try {
        await deleteFileIpc(session.id, file.id);
      } catch (err) {
        pushToast('Backend-side deletion failed: ' + readableError(err), 'error');
      }
    }
    deleteFile(file.id);
    fileIdNameCache.delete(file.id);
    refreshFiles();
    // If the deleted file was open: switch to another file.
    if (activeFileId === file.id) {
      activeFileId = null;
      const next = files[0] as FileEntry | undefined;
      if (next) {
        open(next);
      } else if (editorInstance) {
        editorInstance.setModel(null);
      }
    }
  }

  // --- Chat -----------------------------------------------------------------
  async function handleSendChat(): Promise<void> {
    const session = $sessionInfo;
    const content = chatInput.trim();
    if (!session || !content) return;
    chatInput = '';
    try {
      await sendChat(session.id, content);
    } catch (err) {
      pushToast('Failed to send the message: ' + readableError(err), 'error');
    }
  }

  function formatChatTime(ts: number): string {
    return new Date(ts).toLocaleTimeString('en-US', { hour: '2-digit', minute: '2-digit' });
  }

  // --- Presence -------------------------------------------------------------
  interface PresenceEntry {
    clientId: number;
    name: string;
    color: string;
    typing: boolean;
    location: string;
  }

  const presence = $derived.by(() => {
    const list: PresenceEntry[] = [];
    $remoteAwareness.forEach((state: UserAwarenessState, clientId: number) => {
      const location = state.cursor
        ? `${fileName(state.cursor.file)}:${state.cursor.line}:${state.cursor.col}`
        : 'not in a file';
      list.push({ clientId, name: state.name, color: state.color, typing: state.typing, location });
    });
    return list;
  });

  function followPeer(value: string): void {
    followTarget = value === '' ? null : Number(value);
  }
</script>

<div class="editor-layout screen">
  <!-- Presence bar -->
  <div class="presence-bar">
    <strong>PeerCode</strong>
    {#if $sessionInfo}
      <span class="badge" title="Current session">{$sessionInfo.name}</span>
    {/if}
    <span class="divider"></span>
    {#each presence as p (p.clientId)}
      <button
        class="presence-chip as-button"
        title="Follow {p.name}"
        onclick={() => (followTarget = p.clientId)}
      >
        <span class="dot" style="background: {p.color}"></span>
        <span class="presence-name">{p.name}</span>
        <span class="faint">{p.location}</span>
        {#if p.typing}
          <span class="typing">typing…</span>
        {/if}
      </button>
    {/each}
    {#if presence.length === 0}
      <span class="muted">No peer connected</span>
    {/if}
    <span class="divider"></span>
    {#if presence.length > 0}
      <select
        class="follow-select"
        value={followTarget === null ? '' : String(followTarget)}
        onchange={(e) => followPeer(e.currentTarget.value)}
        title="Follow a peer's cursor"
      >
        <option value="">Follow a peer…</option>
        {#each presence as p (p.clientId)}
          <option value={String(p.clientId)}>Follow {p.name}</option>
        {/each}
      </select>
    {/if}
    {#if followTarget !== null}
      <button class="small" onclick={() => (followTarget = null)}>Stop following</button>
    {/if}
  </div>

  <!-- File sidebar -->
  <aside class="editor-sidebar">
    <div class="sidebar-head">
      <h3>Files</h3>
      <button
        class="small primary new-file-btn"
        onclick={() => {
          showNewFileInput = !showNewFileInput;
          if (showNewFileInput) newFileName = '';
        }}
      >+ New file</button>
    </div>
    {#if showNewFileInput}
      <div class="sidebar-form">
        <input
          type="text"
          placeholder="file-name.rs"
          bind:value={newFileName}
          onkeydown={(e) => {
            if (e.key === 'Enter') void handleAddFile();
            if (e.key === 'Escape') showNewFileInput = false;
          }}
        />
        <button class="small primary" disabled={creating} onclick={() => void handleAddFile()}>
          Add
        </button>
      </div>
    {/if}
    <div class="file-list">
      {#if files.length === 0}
        <p class="muted" style="padding: 8px">
          No files. Open a project (session screen) or add one.
        </p>
      {/if}
      {#each files as file (file.id)}
        <div
          class="file-item {activeFileId === file.id ? 'active' : ''}"
          role="button"
          tabindex="0"
          onclick={() => open(file)}
          onkeydown={(e) => e.key === 'Enter' && open(file)}
        >
          {#if renamingId === file.id}
            <input
              class="rename-input"
              bind:value={renameValue}
              onclick={(e) => e.stopPropagation()}
              onkeydown={(e) => {
                if (e.key === 'Enter') void commitRename();
                if (e.key === 'Escape') renamingId = null;
              }}
              onblur={() => void commitRename()}
            />
          {:else}
            <span
              class="file-name"
              role="button"
              tabindex="-1"
              title="{file.name} (double-click to rename)"
              ondblclick={() => startRename(file)}
            >{file.name}</span>
            <button
              class="small ghost icon-btn"
              title="Rename"
              onclick={(e) => { e.stopPropagation(); startRename(file); }}
            >✎</button>
            <button
              class="small ghost icon-btn danger-text"
              title="Delete"
              onclick={(e) => { e.stopPropagation(); void handleDelete(file); }}
            >✕</button>
          {/if}
        </div>
      {/each}
    </div>
  </aside>

  <!-- Editor -->
  <div class="editor-main">
    {#if error}
      <p class="error-text" style="padding: 8px 14px">{error}</p>
    {/if}
    <div class="editor-container" bind:this={editorEl}></div>
  </div>

  <!-- Collapsible chat -->
  <section class="editor-chat {chatOpen ? '' : 'collapsed'}">
    <button class="chat-toggle" onclick={() => (chatOpen = !chatOpen)} title="Collapse / expand the chat">
      <span class="chat-toggle-label">{chatOpen ? 'Chat ⇥' : '⇤ Chat'}</span>
      {#if !chatOpen && unread > 0}
        <span class="chat-badge">{unread}</span>
      {/if}
    </button>
    {#if chatOpen}
      <div class="chat-messages">
        {#if $chat.length === 0}
          <p class="muted">No messages.</p>
        {/if}
        {#each $chat as message (message.id)}
          <div class="chat-message">
            <div class="chat-meta">
              <span class="chat-sender">{message.sender_name}</span>
              <span class="chat-time">{formatChatTime(message.sent_at)}</span>
            </div>
            <div>{message.content}</div>
          </div>
        {/each}
      </div>
      <div class="chat-input-row" style="padding: 10px">
        <input
          type="text"
          placeholder="Your message…"
          bind:value={chatInput}
          onkeydown={(e) => e.key === 'Enter' && handleSendChat()}
        />
        <button class="primary" onclick={() => handleSendChat()}>➤</button>
      </div>
    {/if}
  </section>

  <!-- Status bar -->
  <div class="status-bar">
    <span class="badge success">
      {$peersInCurrentFile} {$peersInCurrentFile > 1 ? 'people' : 'person'} in this file
    </span>
    {#if !$online}
      <span class="badge offline"><span class="dot pulse"></span> Offline</span>
    {:else}
      <span class="badge success">Online</span>
    {/if}
    {#if $sessionInfo}
      <span class="badge {$sessionInfo.topology === 'Hub' ? 'hub' : ''}">
        {$sessionInfo.topology === 'Hub' ? 'Hub' : 'P2P mesh'}
      </span>
    {/if}
    {#if $pendingOfflineUpdates > 0}
      <span class="badge offline" title="Updates queued offline (persistent)">
        {$pendingOfflineUpdates} {$pendingOfflineUpdates > 1 ? 'changes' : 'change'} pending sync
      </span>
    {/if}
    {#if $currentFileId}
      <span class="faint mono">{fileName($currentFileId)}</span>
    {/if}
    <span class="grow"></span>
    {#if followTarget !== null}
      <span class="badge">Following</span>
    {/if}
    <span class="faint">Yjs CRDT · P2P session</span>
  </div>
</div>

<style>
  .divider {
    width: 1px;
    height: 20px;
    background: var(--border);
    flex-shrink: 0;
  }

  .presence-chip {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    background: var(--bg-elevated);
    border: 1px solid var(--border);
    border-radius: 999px;
    padding: 3px 10px;
    font-size: 0.82rem;
    cursor: pointer;
    flex-shrink: 0;
  }

  .presence-chip.as-button {
    font-family: inherit;
    color: var(--text);
  }

  .presence-chip:hover {
    border-color: var(--accent);
    background: var(--accent-soft);
  }

  .presence-name {
    font-weight: 600;
  }

  .follow-select {
    background: var(--bg-elevated);
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    color: var(--text);
    padding: 4px 8px;
    font-size: 0.82rem;
    font-family: inherit;
    flex-shrink: 0;
  }

  .sidebar-head {
    padding: 12px 14px 4px;
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
  }

  .sidebar-head h3 {
    margin: 0;
  }

  .new-file-btn {
    flex-shrink: 0;
  }

  .sidebar-form {
    display: flex;
    gap: 6px;
    padding: 8px 10px;
  }

  .sidebar-form input {
    flex: 1;
    min-width: 0;
    font-size: 0.8rem;
    padding: 6px 8px;
  }

  .icon-btn {
    padding: 2px 6px;
    border: none;
    background: transparent;
    color: var(--text-faint);
  }

  .icon-btn:hover {
    color: var(--text);
  }

  .danger-text {
    color: var(--danger);
  }

  .rename-input {
    flex: 1;
    min-width: 0;
    font-size: 0.82rem;
    padding: 3px 6px;
    background: var(--bg-elevated);
    border: 1px solid var(--accent);
    border-radius: var(--radius-sm);
    color: var(--text);
    font-family: var(--font-mono);
    outline: none;
  }

  .mono {
    font-family: var(--font-mono);
  }

  .chat-toggle {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
  }

  .chat-badge {
    background: var(--danger);
    color: #fff;
    border-radius: 999px;
    font-size: 0.72rem;
    font-weight: 700;
    min-width: 20px;
    padding: 1px 6px;
    text-align: center;
  }

  .grow {
    flex: 1;
  }
</style>
