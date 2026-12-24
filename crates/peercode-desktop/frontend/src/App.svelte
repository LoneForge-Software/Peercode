<script lang="ts">
  import { onMount } from 'svelte';
  import { screen, sessionInfo, peers, chat, nodeKey, pushToast } from './lib/stores';
  import { listenAll } from './lib/ipc';
  import { applyRemoteUpdate } from './lib/yjs';
  import { applyRemoteAwareness } from './lib/awareness';
  import Home from './routes/Home.svelte';
  import Session from './routes/Session.svelte';
  import Editor from './routes/Editor.svelte';
  import Toasts from './components/Toasts.svelte';

  // Backend events are listened to HERE, at the app level, to survive
  // navigation between screens (Home → Session → Editor).
  onMount(() => {
    listenAll({
      yjs: (payload) => applyRemoteUpdate(payload.update),
      awareness: (payload) => applyRemoteAwareness(payload.update),
      chat: (message) => {
        chat.update((messages) => [...messages, message].sort((a, b) => a.sent_at - b.sent_at));
      },
      peerJoined: (peer) => {
        peers.update((map) => {
          const next = new Map(map);
          next.set(nodeKey(peer.node_id), peer);
          return next;
        });
        pushToast(`${peer.display_name} joined the session`, 'success');
      },
      peerLeft: (nodeId) => {
        let name = 'A participant';
        peers.update((map) => {
          const peer = map.get(nodeKey(nodeId));
          if (peer) name = peer.display_name;
          const next = new Map(map);
          next.delete(nodeKey(nodeId));
          return next;
        });
        pushToast(`${name} left the session`, 'info');
      },
      sessionUpdated: (info) => {
        sessionInfo.set(info);
        pushToast(`Session updated: ${info.name}`, 'info');
      },
    }).catch((err) => console.warn('[app] failed to register backend events', err));
  });
</script>

<main class="screen">
  {#if $screen === 'home'}
    <div class="transition-fade screen-body">
      <Home />
    </div>
  {:else if $screen === 'session'}
    <div class="transition-fade">
      <Session />
    </div>
  {:else if $screen === 'editor'}
    <div class="transition-fade">
      <Editor />
    </div>
  {/if}
</main>

<!-- Global toasts (peer-joined / peer-left / network errors / confirmations) -->
<Toasts />
