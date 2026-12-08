<script setup lang="ts">
// Renders a ```mermaid fence from docs/ (turned into ::mermaid by docs.ts).
const props = defineProps<{ code: string }>()
const id = `mermaid-${useId().replace(/[^\w-]/g, '')}`
const svg = ref('')
const colorMode = useColorMode()

async function draw() {
  const { default: mermaid } = await import('mermaid')
  mermaid.initialize({ startOnLoad: false, theme: colorMode.value === 'dark' ? 'dark' : 'default' })
  svg.value = (await mermaid.render(id, props.code)).svg
}

onMounted(draw)
watch(() => colorMode.value, draw)
</script>

<template>
  <div v-if="svg" class="my-6 flex justify-center overflow-x-auto" role="img" aria-label="Diagram" v-html="svg" />
  <pre v-else><code>{{ code }}</code></pre>
</template>
