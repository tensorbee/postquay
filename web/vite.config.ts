import tailwindcss from '@tailwindcss/vite'
import react from '@vitejs/plugin-react'
import { readFileSync, writeFileSync } from 'node:fs'
import { fileURLToPath } from 'node:url'
import { defineConfig, type Plugin } from 'vite'

/** The bundler lists only script licences, so add the font's. */
const fontLicence: Plugin = {
  name: 'font-licence',
  // Not for tests, which would add another copy each time.
  apply: 'build',
  closeBundle() {
    const read = (path: string) => readFileSync(new URL(path, import.meta.url), 'utf8')
    const font = read('./node_modules/@fontsource-variable/schibsted-grotesk/LICENSE')
    const text = `${read('./dist/licences.txt')}\n## Schibsted Grotesk (OFL-1.1)\n\n${font}`
    // Some packages ship Windows line endings; the committed file has one kind.
    writeFileSync(
      new URL('./dist/licences.txt', import.meta.url),
      `${text.replace(/\r\n?/g, '\n').replace(/[ \t]+$/gm, '').trimEnd()}\n`,
    )
  },
}

// The server embeds these files by name, so the names never change. It serves
// them under /web/ with a content tag instead of a hashed file name.
export default defineConfig(({ command }) => ({
  base: command === 'build' ? '/web/' : '/',
  plugins: [react(), tailwindcss(), fontLicence],
  resolve: { alias: { '@': fileURLToPath(new URL('./src', import.meta.url)) } },
  build: {
    modulePreload: false,
    license: { fileName: 'licences.txt' },
    assetsInlineLimit: 0,
    rolldownOptions: {
      output: {
        entryFileNames: 'app.js',
        assetFileNames: (asset) =>
          asset.names[0]?.endsWith('.css') ? 'app.css' : 'font[extname]',
      },
    },
  },
  server: {
    proxy: { '/web/api': 'http://localhost:8787', '/v1': 'http://localhost:8787' },
  },
}))
