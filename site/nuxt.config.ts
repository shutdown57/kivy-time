import { readFileSync } from 'node:fs'
import { basename } from 'node:path'
import { DOCS, toSite } from './docs'

export default defineNuxtConfig({
  extends: ['docus'],
  modules: ['@scalar/nuxt'],
  site: { name: 'kivy-time' }, // url: NUXT_SITE_URL
  // Static site: no server for the AI assistant or the MCP endpoint.
  docus: { assistant: { enabled: false } },
  mcp: { enabled: false },
  // Icons set in front-matter (docs.ts) aren't found by the scan; SSR reads the
  // installed sets instead of the Iconify API.
  icon: {
    serverBundle: 'local',
    clientBundle: { icons: ['lucide:book-open', 'lucide:pen', 'lucide:braces'] },
  },
  // A sitemap needs the public URL; there is none until the site is hosted.
  sitemap: { enabled: Boolean(process.env.NUXT_SITE_URL) },
  content: { build: { markdown: { highlight: { langs: ['toml', 'rust', 'python', 'ini'] } } } },
  scalar: {
    content: JSON.parse(readFileSync(`${DOCS}/openapi.json`, 'utf8')),
    pathRouting: { basePath: '/api' }, // the default, /docs, is Docus' route
    metaData: { title: 'HTTP API - kivy-time' },
    // A plain reference: no Scalar toolbar, developer tools, AI agent,
    // telemetry or fonts from Scalar's CDN.
    showToolbar: 'never',
    showDeveloperTools: 'never',
    agent: { disabled: true },
    telemetry: false,
    withDefaultFonts: false,
  },
  // A broken internal link fails the build.
  nitro: { prerender: { routes: ['/api'], failOnError: true } },
  hooks: {
    'content:file:beforeParse'({ file, collection }) {
      if (collection.name === 'docs' && file.id.endsWith('.md')) {
        file.body = toSite(basename(file.id), String(file.body))
      }
    },
  },
})
