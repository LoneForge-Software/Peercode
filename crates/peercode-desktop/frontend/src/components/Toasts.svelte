<script lang="ts">
  /**
   * PeerCode toasts: ephemeral notifications in the top-right corner,
   * auto-dismissed after 4 s (logic in stores.ts pushToast).
   */
  import { toasts, dismissToast } from '../lib/stores';
</script>

<div class="toast-stack" aria-live="polite">
  {#each $toasts as t (t.id)}
    <div class="toast {t.kind}" role="status">
      <span class="toast-message">{t.message}</span>
      <button class="toast-close" aria-label="Close notification" onclick={() => dismissToast(t.id)}>✕</button>
    </div>
  {/each}
</div>

<style>
  .toast-stack {
    position: fixed;
    top: 16px;
    right: 16px;
    display: flex;
    flex-direction: column;
    gap: 10px;
    z-index: 1000;
    max-width: min(420px, calc(100vw - 32px));
  }

  .toast {
    display: flex;
    align-items: flex-start;
    gap: 10px;
    background: var(--card);
    border: 1px solid var(--border);
    border-left: 3px solid var(--accent);
    border-radius: var(--radius-sm);
    padding: 10px 12px;
    box-shadow: 0 8px 24px rgba(0, 0, 0, 0.45);
    font-size: 0.88rem;
    animation: toast-in 0.2s ease;
  }

  .toast.success {
    border-left-color: var(--success);
  }

  .toast.error {
    border-left-color: var(--danger);
  }

  .toast-message {
    flex: 1;
    min-width: 0;
    word-break: break-word;
  }

  .toast-close {
    border: none;
    background: transparent;
    color: var(--text-faint);
    padding: 0 2px;
    font-size: 0.85rem;
    flex-shrink: 0;
  }

  .toast-close:hover {
    color: var(--text);
  }

  @keyframes toast-in {
    from {
      opacity: 0;
      transform: translateX(12px);
    }
    to {
      opacity: 1;
      transform: none;
    }
  }
</style>
