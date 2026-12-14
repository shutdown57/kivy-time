// Scalar (/api) keeps its own colour mode (localStorage `colorMode`, body
// classes `dark-mode`/`light-mode`, dark by default), so in light mode the
// reference stayed dark under a light Docus header. Follow Docus' mode instead.
export default defineNuxtPlugin(() => {
  const mode = useColorMode()
  watch(() => mode.value, (value) => {
    const dark = value === 'dark'
    localStorage.setItem('colorMode', dark ? 'dark' : 'light')
    document.body.classList.toggle('dark-mode', dark)
    document.body.classList.toggle('light-mode', !dark)
  }, { immediate: true })
})
