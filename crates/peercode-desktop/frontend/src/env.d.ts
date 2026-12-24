/// <reference types="svelte" />
/// <reference types="vite/client" />

// Environment variables exposed to the frontend (VITE_ prefix, see vite.config.ts)
interface ImportMetaEnv {
  readonly VITE_APP_NAME?: string;
}

interface ImportMeta {
  readonly env: ImportMetaEnv;
}
