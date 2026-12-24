import { defineConfig } from 'vite';
import { svelte } from '@sveltejs/vite-plugin-svelte';

// https://vitejs.dev/config/
export default defineConfig({
  plugins: [svelte()],
  server: {
    port: 5173,
    strictPort: true,
  },
  clearScreen: false,
  envPrefix: ['VITE_', 'TAURI_ENV_'],
  build: {
    // Target recommended by Tauri (WebKit / WebView2)
    target: 'safari13',
    // minify disabled to keep bundles readable in debug builds
    minify: false,
  },
  // Monaco web workers (monaco-vscode-api) rely on code-splitting:
  // the ES module format is mandatory (IIFE is rejected by rollup).
  worker: {
    format: 'es',
  },
  watch: {
    // Do not watch the Rust code: those are two distinct build cycles
    ignored: ['**/src-tauri/**'],
  },
});
