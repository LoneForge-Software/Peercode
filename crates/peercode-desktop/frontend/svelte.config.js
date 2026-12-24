import { vitePreprocess } from '@sveltejs/vite-plugin-svelte';

/**
 * Svelte configuration for PeerCode.
 * Keep the standard preprocessor (TypeScript in <script lang="ts"> blocks).
 */
export default {
  preprocess: vitePreprocess(),
};
