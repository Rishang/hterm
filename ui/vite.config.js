import { defineConfig } from 'vite'
import { svelte } from '@sveltejs/vite-plugin-svelte'
import { readFileSync, rmSync, writeFileSync } from 'node:fs'
import { join } from 'node:path'
import { gzipSync } from 'node:zlib'

/** Replace each asset by a .gz for the server to send as is: compressing
 * per request would hold up the terminals that share its thread. Works on the
 * written files, as Vite still edits chunks while it generates them. */
const precompress = {
  name: 'precompress',
  apply: 'build',
  writeBundle({ dir }, bundle) {
    for (const fileName of Object.keys(bundle)) {
      if (!/\.(js|css|svg|wasm|ttf|json)$/.test(fileName)) continue;
      const source = readFileSync(join(dir, fileName));
      const gzipped = gzipSync(source, { level: 9 });
      if (gzipped.length >= source.length * 0.9) continue;
      writeFileSync(join(dir, `${fileName}.gz`), gzipped);
      rmSync(join(dir, fileName)); // every browser takes gzip: no need to embed both
    }
  },
};

export default defineConfig({
  plugins: [svelte(), precompress],
  base: '/static/',
  build: {
    chunkSizeWarningLimit: 1000,
    rollupOptions: {
      output: {
        manualChunks(id) {
          if (id.includes('ghostty-web')) return 'ghostty';
          // lang-* and legacy-modes are dynamic imports in CodeEditor — let Rollup keep them as individual chunks
          if (id.includes('@codemirror/lang-') || id.includes('@codemirror/legacy-modes')) return undefined;
          if (id.includes('@codemirror/') || id.includes('@lezer/') || id.includes('@replit/codemirror')) return 'codemirror';
          if (id.includes('marked')) return 'marked';
        },
      },
    },
  },
})
