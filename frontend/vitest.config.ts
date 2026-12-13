// @ts-nocheck  (vitest 3 bundles its own vite; its Plugin type differs from vite 8)
import { defineConfig } from 'vitest/config';
import react from '@vitejs/plugin-react';
import { readFileSync } from 'node:fs';

export default defineConfig({
  plugins: [react({ jsxRuntime: 'automatic' })],
  define: {
    'import.meta.env.VITE_CHANGELOG': JSON.stringify(readFileSync(new URL('../CHANGELOG.md', import.meta.url), 'utf8')),
  },
  esbuild: {
    jsx: 'automatic',
    jsxImportSource: 'react',
  },
  test: {
    environment: 'jsdom',
    globals: true,
  },
});
