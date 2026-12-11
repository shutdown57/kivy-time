export default defineNuxtPlugin((nuxtApp) => {
  const { app, public: { docsOrigin, agentDiscovery } } = useRuntimeConfig()
  if (!docsOrigin) return

  const siteBase = `${docsOrigin}${app.baseURL}`
  const rawPrefix = agentDiscovery?.rawPrefix || '/raw'
  // Docus advertises .md URLs that require server-side negotiation. The static
  // build already contains their Markdown files under the raw prefix.
  injectHead(nuxtApp).hooks.hook('tags:resolve', ({ tags }) => {
    for (const { tag, props } of tags) {
      if (tag !== 'link' || props.rel !== 'alternate' || props.type !== 'text/markdown') continue
      if (typeof props.href !== 'string' || !props.href.startsWith(siteBase)) continue
      const path = props.href.slice(siteBase.length)
      if (path === 'docs.md' || (path.startsWith('docs/') && path.endsWith('.md'))) {
        props.href = `${siteBase}${rawPrefix.slice(1)}/${path}`
      }
    }
  })

  const route = useRoute()
  const error = useError()
  useHead(() => {
    if (error.value) return {}
    const path = route.path.replace(/^\/|\/$/g, '')
    const href = `${siteBase}${path ? `${path}/` : ''}`
    return { link: [{ rel: 'canonical', href }] }
  })
})
