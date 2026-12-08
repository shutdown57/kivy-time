export default defineAppConfig({
  // Docus' edit link assumes site/content/; each page carries its own
  // "Edit on GitHub" link to docs/<page>.md instead.
  github: false,
  socials: { github: 'https://github.com/shutdown57/kivy-time' },
  header: { title: 'kivy-time', logo: { favicon: '/favicon.svg' } },
  toc: { bottom: { links: [{ icon: 'i-lucide-braces', label: 'HTTP API reference', to: '/api' }] } },
})
