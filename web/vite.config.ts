import { defineConfig } from 'vitest/config';
import type { Plugin, ProxyOptions } from 'vite';
import { svelte } from '@sveltejs/vite-plugin-svelte';
import { readFileSync } from 'node:fs';

const pkg = JSON.parse(readFileSync(new URL('./package.json', import.meta.url), 'utf8')) as { version: string };

const daemon = 'http://127.0.0.1:47770';

// The daemon checks Origin on mutations and WS upgrades (ARCHITECTURE §13). In dev the
// browser origin is the Vite server, so present the daemon's own origin instead.
const proxy: ProxyOptions = {
  target: daemon,
  ws: true,
  configure: (p) => {
    p.on('proxyReq', (req) => req.setHeader('origin', daemon));
    p.on('proxyReqWs', (req) => req.setHeader('origin', daemon));
  },
};

// `whisper.worker.ts` loads ONNX Runtime Web WASM lazily on first voice use via the daemon's
// `/api/voice/models/ort/` cache proxy. Neutralize onnxruntime-web's static `new URL("ort-wasm*.wasm",
// import.meta.url)` fallback so Vite does not emit a ~27 MB `.wasm` into `dist/` (which gets embedded
// into the Rust daemon binary via `rust-embed`).
const stripOrtBundledWasm: Plugin = {
  name: 'strip-ort-bundled-wasm',
  enforce: 'pre',
  transform(code, id) {
    if (!id.includes('onnxruntime-web') && !id.includes('@huggingface/transformers')) return null;
    if (!code.includes('ort-wasm')) return null;
    const replaced = code.replace(
      /new URL\(\s*["']ort-wasm[^"']*\.wasm["']\s*,\s*import\.meta\.url\s*\)/g,
      '({ href: "" })',
    );
    return replaced === code ? null : { code: replaced, map: null };
  },
};

export default defineConfig({
  plugins: [svelte()],
  worker: {
    format: 'es',
    plugins: () => [stripOrtBundledWasm],
  },
  define: { __APP_VERSION__: JSON.stringify(pkg.version) },
  server: {
    port: 5173,
    proxy: { '/api': proxy, '/mcp': proxy },
  },
  // One chunk (~230 KB gzip, mostly xterm) served from localhost or the LAN portal; splitting buys nothing.
  build: { outDir: 'dist', target: 'es2022', emptyOutDir: true, chunkSizeWarningLimit: 1024 },
  test: { include: ['src/**/*.test.ts'], environment: 'node' },
});
