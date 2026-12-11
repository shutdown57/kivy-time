import { readFileSync } from 'node:fs'
import { basename } from 'node:path'
import { DOCS, toSite } from './docs'

const baseURL = (process.env.NUXT_APP_BASE_URL || '/').replace(/\/?$/, '/')
const siteURL = process.env.NUXT_SITE_URL

export default defineNuxtConfig({
  extends: ['docus'],
  modules: ['@scalar/nuxt'],
  app: { baseURL },
  appConfig: { header: { logo: { favicon: `${baseURL}favicon.svg` } } },
  site: { name: 'kivy-time', url: siteURL },
  runtimeConfig: { public: { docsOrigin: siteURL || '' } },
  // Static site: no server for the AI assistant or the MCP endpoint.
  docus: { assistant: { enabled: false } },
  mcp: { enabled: false },
  // Icons set in front-matter (docs.ts) aren't found by the scan; SSR reads the
  // installed sets instead of the Iconify API.
  icon: {
    serverBundle: 'local',
    clientBundle: { icons: ['lucide:book-open', 'lucide:pen', 'lucide:braces'] },
  },
  // The host origin comes from CI. Nuxt adds the application path.
  sitemap: { enabled: Boolean(siteURL) },
  robots: { robotsTxt: baseURL === '/' },
  content: { build: { markdown: { highlight: { langs: ['toml', 'rust', 'python', 'ini'] } } } },
  scalar: {
    content: JSON.parse(readFileSync(`${DOCS}/openapi.json`, 'utf8')),
    pathRouting: { basePath: '/api' }, // the default, /docs, is Docus' route
    metaData: { title: 'HTTP API - kivy-time' },
    // A plain reference: no Scalar toolbar, developer tools, AI agent,
    // telemetry or fonts from Scalar's CDN.
    showDeveloperTools: 'never',
    agent: { disabled: true },
    telemetry: false,
    withDefaultFonts: false,
  },
  // Directory indexes let a static host serve deep links directly.
  nitro: { prerender: { routes: ['/api'], autoSubfolderIndex: true, failOnError: true } },
  hooks: {
    'pages:resolved'(pages) {
      const meta = pages.find(page => page.name === 'scalar')?.meta
      if (meta?.configuration && baseURL !== '/') {
        // Nuxt matches /api inside the app. Scalar writes browser paths itself.
        meta.configuration = { ...meta.configuration, pathRouting: { basePath: `${baseURL}api` } }
      }
    },
    'content:file:beforeParse'({ file, collection }) {
      if (collection.name === 'docs' && file.id.endsWith('.md')) {
        file.body = toSite(basename(file.id), String(file.body))
      }
    },
  },
})
