<script lang="ts">
  import { onMount } from 'svelte';
  import {
    screen,
    sessionInfo,
    userName,
    userColor,
    online,
    projectPath,
    pushToast,
    type SessionInfo,
    type RecentSession,
    type DiscoveredSession,
  } from '../lib/stores';
  import { COLOR_PALETTE, createAwareness } from '../lib/awareness';
  import {
    setSessionId,
    createProjectDoc,
    importProjectFiles,
    setPendingRoomState,
    flushOfflineQueue,
  } from '../lib/yjs';
  import {
    createSession,
    joinSession,
    joinByIp,
    listSessions,
    discoverSessions,
    restoreSession,
    getRoomState,
  } from '../lib/ipc';

  // --- Local state ----------------------------------------------------------
  let recentSessions: RecentSession[] = $state([]);
  let newSessionName = $state('');
  let joinCode = $state('');
  let joinIp = $state('');
  let joinPort = $state('58080');
  let discovered: DiscoveredSession[] = $state([]);
  let scanError = $state('');
  let scanning = $state(false);
  let busy = $state(false);
  let createError = $state('');
  let joinCodeError = $state('');
  let joinIpError = $state('');

  // --- Recent sessions ------------------------------------------------------
  onMount(() => {
    listSessions()
      .then((sessions) => {
        recentSessions = sessions;
      })
      .catch((err) => {
        console.warn('[home] list_sessions unavailable', err);
        recentSessions = [];
      });
  });

  // --- Helpers --------------------------------------------------------------

  /** Readable error message (the backend returns strings via invoke). */
  function readableError(err: unknown): string {
    return err instanceof Error ? err.message : String(err);
  }

  /** Deterministic color in the palette, derived from the name. */
  function colorForName(name: string): string {
    let hash = 0;
    for (let i = 0; i < name.length; i++) {
      hash = (hash * 31 + name.charCodeAt(i)) >>> 0;
    }
    return COLOR_PALETTE[hash % COLOR_PALETTE.length] as string;
  }

  function formatDate(ts: number): string {
    const d = new Date(ts);
    return d.toLocaleDateString('en-US') + ' ' + d.toLocaleTimeString('en-US', { hour: '2-digit', minute: '2-digit' });
  }

  /** Prepares entering a session: stores + persisted name/color. */
  function enterSession(info: SessionInfo): void {
    const trimmed = $userName.trim() || 'Anonymous';
    userName.set(trimmed);
    userColor.set(colorForName(trimmed));
    sessionInfo.set(info);
    projectPath.set(null);
  }

  /**
   * Fetches the full Yjs snapshot from the backend (get_room_state) and
   * memorizes it: it will be applied to the Y.Doc (origin 'remote') when it
   * is created, before listing the files.
   */
  async function prepareRoomState(info: SessionInfo): Promise<void> {
    try {
      const state = await getRoomState(info.id);
      setPendingRoomState(Array.isArray(state) ? state : null);
    } catch (err) {
      console.warn('[home] get_room_state unavailable', err);
      setPendingRoomState(null);
    }
  }

  // --- Actions --------------------------------------------------------------

  async function handleCreate(): Promise<void> {
    createError = '';
    busy = true;
    try {
      const info = await createSession(newSessionName.trim() || 'New session');
      enterSession(info);
      setPendingRoomState(null);
      setSessionId(info.id);
      screen.set('session');
    } catch (err) {
      createError = 'Failed to create the session: ' + readableError(err);
    } finally {
      busy = false;
    }
  }

  /** Short code in the PC-XXXX-XXXX format (13 characters). */
  function isShortCode(code: string): boolean {
    return /^PC-[A-Z0-9]{4}-[A-Z0-9]{4}$/.test(code);
  }

  /**
   * Joining requires the full invite code; the short code is display-only.
   * Normalizes input punctuation; the backend validates the full invite code.
   */
  function normalizeCode(raw: string): string {
    const trimmed = raw.trim().toUpperCase().replace(/\s+/g, '');
    if (trimmed.includes('-')) return trimmed;
    const cleaned = trimmed.replace(/[^A-Z0-9]/g, '');
    if (cleaned.startsWith('PC') && cleaned.length === 10) {
      const body = cleaned.slice(2);
      return `PC-${body.slice(0, 4)}-${body.slice(4)}`;
    }
    return trimmed;
  }

  async function handleJoinByCode(): Promise<void> {
    joinCodeError = '';
    const code = normalizeCode(joinCode);
    if (!code) {
      joinCodeError = 'Please enter the full invite code (the long PC-… code). The short display code cannot be used to join.';
      return;
    }
    busy = true;
    try {
      const info = await joinSession(code, $userName.trim() || 'Anonymous');
      enterSession(info);
      await prepareRoomState(info);
      setSessionId(info.id);
      screen.set('session');
    } catch (err) {
      joinCodeError = 'Failed to join the session: ' + readableError(err);
      if (isShortCode(code)) {
        pushToast(
          'The short code is not always enough: use the full code, the QR, or the LAN scan.',
          'info'
        );
      }
    } finally {
      busy = false;
    }
  }

  async function handleJoinByIp(): Promise<void> {
    joinIpError = '';
    if (!joinIp.trim()) {
      joinIpError = 'Please enter an IP address.';
      return;
    }
    const port = Number.parseInt(joinPort, 10);
    if (!Number.isFinite(port) || port <= 0 || port > 65535) {
      joinIpError = 'Invalid port.';
      return;
    }
    busy = true;
    try {
      const info = await joinByIp(joinIp.trim(), port, joinCode.trim() || undefined);
      enterSession(info);
      await prepareRoomState(info);
      setSessionId(info.id);
      screen.set('session');
    } catch (err) {
      joinIpError = 'Failed to join ' + joinIp.trim() + ': ' + readableError(err);
    } finally {
      busy = false;
    }
  }

  async function handleScan(): Promise<void> {
    scanning = true;
    scanError = '';
    try {
      discovered = await discoverSessions(3000);
    } catch (err) {
      scanError = 'LAN scan failed: ' + readableError(err);
      discovered = [];
    } finally {
      scanning = false;
    }
  }

  async function joinDiscovered(target: DiscoveredSession): Promise<void> {
    joinIpError = '';
    busy = true;
    try {
      const info = await joinByIp(target.ip, target.port, joinCode.trim() || undefined);
      enterSession(info);
      await prepareRoomState(info);
      setSessionId(info.id);
      screen.set('session');
    } catch (err) {
      const message = readableError(err);
      if (message.includes('authentication required')) {
        joinIp = target.ip;
        joinPort = String(target.port);
        joinIpError = `Found ${target.host_name} at ${target.ip}:${target.port}. Paste its full invite code above, then click Join. LAN discovery does not reveal the session secret.`;
      } else {
        joinIpError = 'Failed to join ' + target.host_name + ': ' + message;
      }
    } finally {
      busy = false;
    }
  }

  /**
   * "Reopen" a recent session (host): restore_session returns the CRDT
   * snapshot, the project path and its files.
   * - files present → project initialized, straight into the editor;
   * - otherwise → session screen (a project can be opened next).
   */
  async function reopenRecent(session: RecentSession): Promise<void> {
    busy = true;
    try {
      const res = await restoreSession(session.id);
      enterSession(res.info);
      const state = Array.isArray(res.state) ? res.state : null;
      if (res.files && res.files.length > 0) {
        setPendingRoomState(state);
        setSessionId(res.info.id);
        projectPath.set(res.project_path ?? null);
        const doc = createProjectDoc(); // applies the snapshot (origin 'remote')
        createAwareness(doc);
        importProjectFiles(res.files);
        void flushOfflineQueue();
        screen.set('editor');
        pushToast(`Session "${res.info.name}" reopened`, 'success');
      } else {
        setPendingRoomState(state);
        setSessionId(res.info.id);
        void flushOfflineQueue();
        screen.set('session');
        pushToast(`Session "${res.info.name}" reopened — no project loaded`, 'info');
      }
    } catch (err) {
      pushToast('Failed to reopen: ' + readableError(err), 'error');
    } finally {
      busy = false;
    }
  }
</script>

<div class="container">
  <header>
    <h1>Peer<span class="brand-accent">Code</span></h1>
    <p class="subtitle">Local-first, P2P, offline-capable collaborative code editor</p>
    {#if !$online}
      <span class="badge offline">
        <span class="dot pulse"></span> Offline — edits will be queued
      </span>
    {/if}
  </header>

  <!-- Username (persisted in localStorage, used everywhere) -->
  <section class="card">
    <h2>Your name</h2>
    <div class="form-row">
      <div class="field">
        <label for="username">Username</label>
        <input
          id="username"
          type="text"
          placeholder="e.g. Alice"
          bind:value={$userName}
          maxlength="40"
        />
      </div>
      <span class="faint grow" style="align-self: center">Stored on this machine; used for your presence and the chat.</span>
    </div>
  </section>

  <!-- Recent sessions -->
  <section class="card">
    <h2>Recent sessions</h2>
    {#if recentSessions.length === 0}
      <p class="muted">No recent session on this machine.</p>
    {:else}
      <div class="list">
        {#each recentSessions as s (s.id)}
          <div class="list-item">
            <div class="grow">
              <div class="peer-name">{s.name}</div>
              <div class="faint">Last activity: {formatDate(s.last_active_at)}</div>
            </div>
            <button class="small" disabled={busy} onclick={() => reopenRecent(s)}>Reopen</button>
          </div>
        {/each}
      </div>
    {/if}
  </section>

  <!-- Create a session -->
  <section class="card">
    <h2>Create a session</h2>
    <div class="form-row">
      <div class="field">
        <label for="session-name">Session name</label>
        <input
          id="session-name"
          type="text"
          placeholder="e.g. Rust backend rework"
          bind:value={newSessionName}
          onkeydown={(e) => e.key === 'Enter' && handleCreate()}
        />
      </div>
      <button class="primary" disabled={busy} onclick={() => handleCreate()}>Create</button>
    </div>
    {#if createError}
      <p class="error-text" style="margin-top: 8px">{createError}</p>
    {/if}
  </section>

  <!-- Join by code -->
  <section class="card">
    <h2>Join by code</h2>
    <p class="muted">Paste the full invite code or a peercode:// QR link. The short display code cannot join.</p>
    <div class="form-row">
      <div class="field">
        <label for="join-code">Invite code</label>
        <input
          id="join-code"
          type="text"
          class={joinCodeError ? 'input-error' : ''}
          placeholder="PC-… full invite code"
          bind:value={joinCode}
          onkeydown={(e) => e.key === 'Enter' && handleJoinByCode()}
        />
        {#if joinCodeError}
          <span class="error-text">{joinCodeError}</span>
        {/if}
      </div>
      <button class="primary" disabled={busy} onclick={() => handleJoinByCode()}>Join</button>
    </div>
    <p class="faint" style="margin-top: 8px">LAN discovery finds hosts, but joining still requires the full invite code or a previously saved invitation.</p>
  </section>

  <!-- Join by IP -->
  <section class="card">
    <h2>Join by IP</h2>
    <div class="form-row">
      <div class="field">
        <label for="join-ip">Host IP address</label>
        <input
          id="join-ip"
          type="text"
          class={joinIpError ? 'input-error' : ''}
          placeholder="192.168.1.42"
          bind:value={joinIp}
        />
        {#if joinIpError}
          <span class="error-text">{joinIpError}</span>
        {/if}
      </div>
      <div class="field">
        <label for="join-port">Port</label>
        <input id="join-port" type="number" placeholder="58080" bind:value={joinPort} />
      </div>
      <button class="primary" disabled={busy} onclick={() => handleJoinByIp()}>Join</button>
    </div>
  </section>

  <!-- LAN discovery -->
  <section class="card">
    <h2>Sessions detected on the LAN</h2>
    <p class="muted">mDNS search for sessions open on your local network (3 s).</p>
    <div class="actions-row">
      <button disabled={scanning} onclick={() => handleScan()}>
        {#if scanning}<span class="spinner"></span>{/if}
        {scanning ? 'Scanning…' : 'Start scan'}
      </button>
    </div>
    {#if scanError}
      <p class="error-text" style="margin-top: 8px">{scanError}</p>
    {/if}
    {#if discovered.length > 0}
      <div class="list" style="margin-top: 12px">
        {#each discovered as d (d.room_id + ':' + d.port)}
          <div
            class="list-item clickable"
            role="button"
            tabindex="0"
            onclick={() => joinDiscovered(d)}
            onkeydown={(e) => e.key === 'Enter' && joinDiscovered(d)}
          >
            <span class="dot" style="background: var(--accent)"></span>
            <div class="grow">
              <div class="peer-name">{d.host_name}</div>
              <div class="faint mono">{d.ip}:{d.port}</div>
            </div>
            <button class="small" onclick={(e) => { e.stopPropagation(); joinDiscovered(d); }}>Join</button>
          </div>
        {/each}
      </div>
    {:else if !scanning}
      <p class="faint" style="margin-top: 8px">No session detected at the moment.</p>
    {/if}
  </section>

</div>

<style>
  .mono {
    font-family: var(--font-mono);
  }

  .grow {
    flex: 1;
    min-width: 0;
  }
</style>
