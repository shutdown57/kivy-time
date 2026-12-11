export default defineNuxtPlugin(() => {
  const { app, public: { docsOrigin } } = useRuntimeConfig()
  if (!docsOrigin) return

  const route = useRoute()
  const error = useError()
  useHead(() => {
    if (error.value) return {}
    const path = route.path.replace(/^\/|\/$/g, '')
    const href = `${docsOrigin}${app.baseURL}${path ? `${path}/` : ''}`
    return { link: [{ rel: 'canonical', href }] }
  })
})
