<script lang="ts">
  import { onMount } from 'svelte';
  import QRCode from 'qrcode';
  // Native Tauri dialog (plugin-dialog): folder opening, export, import.
  import { open, save } from '@tauri-apps/plugin-dialog';
  import {
    screen,
    sessionInfo,
    peers,
    chat,
    online,
    projectPath,
    nodeKey,
    pushToast,
    type SessionInfo,
    type PeerState,
  } from '../lib/stores';
  import {
    listPeers,
    getChatHistory,
    sendChat,
    openProject,
    leaveSession,
    exportSession,
    importSession,
    kickPeer,
  } from '../lib/ipc';
  import {
    createProjectDoc,
    importProjectFiles,
    setSessionId,
    applyPendingRoomState,
    flushOfflineQueue,
    destroyProjectDoc,
  } from '../lib/yjs';
  import { createAwareness, destroyAwareness } from '../lib/awareness';

  // --- Local state ----------------------------------------------------------
  let chatInput = $state('');
  let busy = $state(false);
  let error = $state('');
  let qrDataUrl = $state('');
  let copiedFull = $state(false);
  let copiedShort = $state(false);

  const info = $derived($sessionInfo);

  // QR re-render on every session update (session-updated, App.svelte).
  $effect(() => {
    const current = $sessionInfo;
    if (current) {
      void renderQr(current);
    }
  });

  // --- Initialization -------------------------------------------------------
  onMount(() => {
    void initSession();
  });

  /**
   * Initializes (or re-initializes after an import) the current session:
   * CRDT doc + pending snapshot + awareness + peers + chat history.
   */
  function initSession(): void {
    if (!$sessionInfo) {
      // Session lost (reload): back to the home screen.
      screen.set('home');
      return;
    }

    // CRDT doc + awareness (backend events are listened to globally
    // in App.svelte to survive Session → Editor navigation).
    const doc = createProjectDoc(); // also applies the pending snapshot (join/restore)
    createAwareness(doc);
    setSessionId($sessionInfo.id);
    applyPendingRoomState(); // no-op if already applied by createProjectDoc

    const sessionId = $sessionInfo.id;

    listPeers(sessionId)
      .then((list) => {
        const map = new Map<string, PeerState>();
        for (const p of list) {
          map.set(nodeKey(p.node_id), p);
        }
        peers.set(map);
      })
      .catch((err) => console.warn('[session] list_peers failed', err));

    getChatHistory(sessionId, 100)
      .then((messages) => {
        chat.set([...messages].sort((a, b) => a.sent_at - b.sent_at));
      })
      .catch((err) => console.warn('[session] chat history unavailable', err));

    // Re-flush the updates accumulated offline after the join (offline spec).
    void flushOfflineQueue();
  }

  // NB: the awareness is NOT destroyed when the component unmounts — it must
  // survive Session → Editor navigation. It is released in handleLeave.

  // --- QR code --------------------------------------------------------------
  async function renderQr(session: SessionInfo): Promise<void> {
    try {
      const ip = await resolveHostIp();
      // If the room secret is known, it serves as the invite token.
      const token = session.room_secret_hex ? session.room_secret_hex : '';
      const payload = `peercode://join?ip=${encodeURIComponent(ip)}&port=${session.port}${token ? `&token=${encodeURIComponent(token)}` : ''}`;
      qrDataUrl = await QRCode.toDataURL(payload, {
        margin: 1,
        width: 280,
        color: { dark: '#121417', light: '#ffffff' },
      });
    } catch (err) {
      console.warn('[session] QR rendering failed', err);
      qrDataUrl = '';
    }
  }

  /**
   * Resolves the IP to encode in the QR: get_server_info() gives the invite
   * server URL; the host is extracted if it is an IPv4, otherwise local fallback.
   */
  async function resolveHostIp(): Promise<string> {
    try {
      const { getServerInfo } = await import('../lib/ipc');
      const server = await getServerInfo();
      try {
        const host = new URL(server.server_url).hostname;
        if (/^\d{1,3}(\.\d{1,3}){3}$/.test(host)) {
          return host;
        }
      } catch {
        // Unusable URL: fallback below.
      }
    } catch {
      // get_server_info unavailable: fallback below.
    }
    return '127.0.0.1';
  }

  // --- Actions --------------------------------------------------------------

  async function copyText(text: string, which: 'full' | 'short'): Promise<void> {
    try {
      await navigator.clipboard.writeText(text);
      if (which === 'full') {
        copiedFull = true;
        setTimeout(() => (copiedFull = false), 2000);
      } else {
        copiedShort = true;
        setTimeout(() => (copiedShort = false), 2000);
      }
    } catch {
      pushToast('Failed to copy to the clipboard.', 'error');
    }
  }

  async function handleSendChat(): Promise<void> {
    if (!info) return;
    const content = chatInput.trim();
    if (!content) return;
    chatInput = '';
    try {
      await sendChat(info.id, content);
    } catch (err) {
      pushToast('Failed to send the message: ' + (err instanceof Error ? err.message : String(err)), 'error');
    }
  }

  /** "Open project": native dialog (folder selection) then open_project. */
  async function handleOpenProject(): Promise<void> {
    if (!info) return;
    busy = true;
    error = '';
    try {
      const selected = await open({ directory: true, title: 'Open project' });
      if (!selected || typeof selected !== 'string') return;
      projectPath.set(selected);
      const result = await openProject(info.id, selected);
      importProjectFiles(result.files);
      void flushOfflineQueue();
      screen.set('editor');
    } catch (err) {
      error = 'Failed to open the project: ' + (err instanceof Error ? err.message : String(err));
    } finally {
      busy = false;
    }
  }

  /** "Export (.peercode)": native save dialog then export_session. */
  async function handleExport(): Promise<void> {
    if (!info) return;
    try {
      const path = await save({
        defaultPath: `${info.name || 'session'}.peercode`.replace(/[/\\:*?"<>|]/g, '-'),
        filters: [{ name: 'PeerCode', extensions: ['peercode'] }],
        title: 'Export session',
      });
      if (!path) return;
      await exportSession(info.id, path);
      pushToast(`Session exported to ${path}`, 'success');
    } catch (err) {
      pushToast('Export failed: ' + (err instanceof Error ? err.message : String(err)), 'error');
    }
  }

  /** "Import a session": native dialog then import_session, then re-init. */
  async function handleImport(): Promise<void> {
    try {
      const selected = await open({
        filters: [{ name: 'PeerCode', extensions: ['peercode'] }],
        title: 'Import a session',
      });
      if (!selected || typeof selected !== 'string') return;
      const imported = await importSession(selected);
      // Clean re-initialization of the screen with the new session:
      destroyAwareness();
      destroyProjectDoc();
      chat.set([]);
      peers.set(new Map());
      sessionInfo.set(imported);
      initSession();
      pushToast(`Session "${imported.name}" imported`, 'success');
    } catch (err) {
      pushToast('Import failed: ' + (err instanceof Error ? err.message : String(err)), 'error');
    }
  }

  /** Kicks a peer (host only); session-updated refreshes the invite code. */
  async function handleKick(peer: PeerState): Promise<void> {
    if (!info) return;
    try {
      const updated = await kickPeer(info.id, peer.node_id);
      sessionInfo.set(updated);
      peers.update((map) => {
        const next = new Map(map);
        next.delete(nodeKey(peer.node_id));
        return next;
      });
      pushToast(`${peer.display_name} was kicked from the session`, 'success');
    } catch (err) {
      pushToast('Failed to kick the peer: ' + (err instanceof Error ? err.message : String(err)), 'error');
    }
  }

  async function handleLeave(): Promise<void> {
    if (!info) return;
    try {
      await leaveSession(info.id);
    } catch (err) {
      console.warn('[session] leave_session failed', err);
    } finally {
      // CRDT/awareness cleanup + back home, whatever the IPC result.
      destroyAwareness();
      destroyProjectDoc();
      chat.set([]);
      peers.set(new Map());
      sessionInfo.set(null);
      screen.set('home');
    }
  }

  function formatChatTime(ts: number): string {
    return new Date(ts).toLocaleTimeString('en-US', { hour: '2-digit', minute: '2-digit' });
  }
</script>

{#if info}
  <div class="session-screen screen">
    <!-- Session banner -->
    <div class="session-banner">
      <div class="invite-box">
        <div>
          <h2 style="margin-bottom: 4px">{info.name}</h2>
          <div class="invite-code">Full code: <span class="mono-select">{info.invite_code}</span></div>
          <div class="invite-code">Short code: <span class="mono-select">{info.invite_display}</span></div>
          <div class="actions-row" style="margin-top: 10px">
            <button class="small" onclick={() => copyText(info.invite_code, 'full')}>
              {copiedFull ? 'Copied ✓' : 'Copy full code'}
            </button>
            <button class="small ghost" onclick={() => copyText(info.invite_display, 'short')}>
              {copiedShort ? 'Copied ✓' : 'Copy short code'}
            </button>
            <span class="badge {info.topology === 'Hub' ? 'hub' : ''}">
              {info.topology === 'Hub' ? 'Hub' : 'P2P mesh'}
            </span>
            {#if !$online}
              <span class="badge offline"><span class="dot pulse"></span> Offline</span>
            {/if}
          </div>
          <p class="faint" style="margin-top: 8px; max-width: 420px">
            Guests must use the full code, the QR, or the LAN scan — the short code alone may be rejected.
          </p>
        </div>
        {#if qrDataUrl}
          <img class="qr-canvas" src={qrDataUrl} alt="Session invite QR code" />
        {/if}
      </div>
      <div class="actions-row" style="align-items: flex-start">
        <button class="small" onclick={() => handleExport()}>Export (.peercode)</button>
        <button class="small" onclick={() => handleImport()}>Import a session</button>
        <button class="danger" onclick={() => handleLeave()}>Leave session</button>
      </div>
    </div>

    {#if error}
      <p class="error-text" style="padding: 0 20px">{error}</p>
    {/if}

    <!-- Body: peers + chat -->
    <div class="session-body">
      <section class="card">
        <h2>Participants ({$peers.size})</h2>
        {#if $peers.size === 0}
          <p class="muted">Nobody yet — share the invite code.</p>
        {:else}
          <div>
            {#each $peers.values() as peer (nodeKey(peer.node_id))}
              <div class="peer-row">
                <span class="dot" style="background: {peer.color}"></span>
                <span class="peer-name">{peer.display_name}</span>
                {#if peer.typing}
                  <span class="typing">typing…</span>
                {/if}
                {#if info.is_host}
                  <button
                    class="small ghost kick-btn"
                    title="Kick {peer.display_name} from the session"
                    onclick={() => handleKick(peer)}
                  >✕</button>
                {/if}
              </div>
            {/each}
          </div>
        {/if}
      </section>

      <section class="card chat-panel">
        <h2>Session chat</h2>
        <div class="chat-messages">
          {#if $chat.length === 0}
            <p class="muted">No messages yet. Start the conversation!</p>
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
        <div class="chat-input-row">
          <input
            type="text"
            placeholder="Your message…"
            bind:value={chatInput}
            onkeydown={(e) => e.key === 'Enter' && handleSendChat()}
          />
          <button class="primary" onclick={() => handleSendChat()}>Send</button>
        </div>
      </section>
    </div>

    <!-- Project opening -->
    <section class="card" style="margin: 0 20px 20px">
      <h2>Open project</h2>
      <div class="form-row">
        <div class="field grow">
          <label for="project-path">Project folder</label>
          <input
            id="project-path"
            type="text"
            readonly
            placeholder="No folder selected — click 'Open project…'"
            value={$projectPath ?? ''}
          />
        </div>
        <button class="primary" disabled={busy} onclick={() => handleOpenProject()}>
          {busy ? 'Opening…' : 'Open project…'}
        </button>
      </div>
    </section>
  </div>
{:else}
  <div class="container">
    <p class="muted">Redirecting to the home screen…</p>
  </div>
{/if}

<style>
  .session-screen {
    overflow-y: auto;
  }

  .session-banner {
    display: flex;
    align-items: flex-start;
    justify-content: space-between;
    gap: 16px;
    padding: 20px;
    background: var(--card);
    border-bottom: 1px solid var(--border);
    flex-wrap: wrap;
  }

  .session-body {
    display: grid;
    grid-template-columns: 280px 1fr;
    gap: 20px;
    padding: 20px;
    min-height: 420px;
  }

  .session-body .chat-panel {
    min-height: 360px;
  }

  .mono-select {
    user-select: all;
    font-family: var(--font-mono);
  }

  .grow {
    flex: 1;
    min-width: 0;
  }

  .kick-btn {
    color: var(--danger);
    border-color: transparent;
  }

  .kick-btn:hover:not(:disabled) {
    color: var(--danger);
    background: rgba(239, 68, 68, 0.12);
    border-color: rgba(239, 68, 68, 0.4);
  }

  @media (max-width: 800px) {
    .session-body {
      grid-template-columns: 1fr;
    }
  }
</style>
