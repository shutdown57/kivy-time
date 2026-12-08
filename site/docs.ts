// docs/*.md stays GitHub-first; this maps it onto the site at build time.
// Grouping and order come from the Diátaxis tables in docs/README.md (a page
// listed twice goes under its first listing).
import { readFileSync } from 'node:fs'
import { fileURLToPath } from 'node:url'

export const DOCS = fileURLToPath(new URL('../docs', import.meta.url))
export const REPO = 'https://github.com/shutdown57/kivy-time'
const BRANCH = 'main'

type Page = { path: string, stem: string, title: string, description?: string }

const slug = (s: string) => s.toLowerCase().replace(/[^a-z0-9]+/g, '-').replace(/^-|-$/g, '')
const plain = (s: string) => s.replace(/\[([^\]]*)\]\([^)]*\)/g, '$1').replace(/`/g, '').trim()

/** `name.md` → its route, sort key and description, from docs/README.md. */
export function index(): Map<string, Page> {
  const title = (file: string) => plain(readFileSync(`${DOCS}/${file}`, 'utf8').match(/^# (.+)/)?.[1] ?? file)
  const map = new Map<string, Page>([['README.md', {
    path: '/docs',
    stem: '0.index',
    title: title('README.md'),
    description: 'Every page, grouped by what you need.',
  }]])
  let group = ''
  let g = 0
  let n = 0
  for (const line of readFileSync(`${DOCS}/README.md`, 'utf8').split('\n')) {
    const h = line.match(/^## (.+)/)
    if (h) {
      group = slug(h[1]!)
      g++
      n = 0
      continue
    }
    const row = line.match(/^\| \[[^\]]+\]\(([\w-]+)\.md\) \| (.+) \|$/)
    if (row && group && !map.has(`${row[1]}.md`)) {
      n++
      map.set(`${row[1]}.md`, {
        path: `/docs/${group}/${row[1]}`,
        stem: `${g}.${group}/${String(n).padStart(2, '0')}.${row[1]}`,
        title: title(`${row[1]}.md`),
        description: plain(row[2]!),
      })
    }
  }
  return map
}

/**
 * A GitHub heading anchor → the id MDC gives the same heading: github-slugger,
 * then repeated dashes collapsed, edge dashes dropped, a leading digit
 * prefixed with `_` (@nuxtjs/mdc runtime/parser/compiler.js).
 */
const anchor = (frag: string) =>
  frag && '#' + frag.slice(1).replace(/-+/g, '-').replace(/^-|-$/g, '').replace(/^(\d)/, '_$1')

/** A link target in docs/ → where it points on the site. */
function link(target: string, map: Map<string, Page>, from: string): string {
  if (/^[a-z]+:/i.test(target)) return target
  if (target.startsWith('#')) return anchor(target)
  const [file, frag = ''] = target.split(/(?=#)/) as [string, string?]
  const page = map.get(file)
  if (page) return page.path + anchor(frag)
  if (file === 'openapi.json') return '/api'
  if (file.startsWith('../')) {
    const rest = file.slice(3)
    return `${REPO}/${rest.endsWith('/') ? 'tree' : 'blob'}/${BRANCH}/${rest}${frag}`
  }
  throw new Error(`docs/${from}: no route for link "${target}"`)
}

/** One docs/ page as site content: front-matter, no H1, links rewritten. */
export function toSite(name: string, md: string, map = index()): string {
  const page = map.get(name)
  if (!page) throw new Error(`docs/${name} is not listed in docs/README.md`)
  const m = md.match(/^# (.+)\n([\s\S]*)$/)
  if (!m) throw new Error(`docs/${name} must start with an H1`)
  // Fenced code is left alone: a `](` inside it is not a link.
  const body = m[2]!
    .split(/(^```[\s\S]*?^```$)/m)
    .map((part, i) => {
      if (i % 2) {
        const mm = part.match(/^```mermaid\n([\s\S]*?)^```$/m)
        return mm ? `::mermaid\n---\ncode: |\n${mm[1]!.trimEnd().replace(/^/gm, '  ')}\n---\n::` : part
      }
      // A link whose text is just the file name (GitHub style) shows the title.
      return part.replace(/\[([^\]]*)\]\(([^)\s]+)\)/g, (_, text: string, t: string) => {
        const shown = /^[\w-]+\.md$/.test(text) && map.get(text) ? map.get(text)!.title : text
        return `[${shown}](${link(t, map, name)})`
      })
    })
    .join('')
  const fm = {
    title: plain(m[1]!),
    description: page.description,
    path: page.path,
    stem: page.stem,
    ...(name === 'README.md' && { navigation: { title: 'Overview', icon: 'i-lucide-book-open' } }),
    links: [{ label: 'Edit on GitHub', icon: 'i-lucide-pen', to: `${REPO}/edit/${BRANCH}/docs/${name}`, target: '_blank' }],
  }
  return `---\n${JSON.stringify(fm)}\n---\n${body}` // JSON is valid YAML
}
