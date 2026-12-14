<script setup lang="ts">
// Horizontal bar chart for the home page. One bar per series in each row,
// a zero baseline, the value at each bar's tip, and a table view for screen
// readers and copy/paste. Colours are the dataviz skill's validated slots 1–2.
const props = defineProps<{
  title: string
  unit: string
  series: string[]
  rows: { label: string, values: (number | null)[] }[]
}>()

const max = computed(() => Math.max(...props.rows.flatMap(r => r.values.filter((v): v is number => v != null))))
const fmt = (v: number) => (v >= 1 ? `${v.toFixed(2)}M` : `${Math.round(v * 1000)}k`)
const width = (v: number) => `${(v / max.value) * 100}%`
</script>

<template>
  <figure class="bench not-prose my-6 text-left">
    <figcaption class="mb-3 flex flex-wrap items-baseline justify-between gap-x-4 gap-y-1">
      <span class="font-semibold text-highlighted">{{ title }}</span>
      <span v-if="series.length > 1" class="flex gap-4 text-sm text-muted">
        <span v-for="(s, i) in series" :key="s" class="flex items-center gap-1.5">
          <span class="swatch" :class="`s${i + 1}`" aria-hidden="true" />{{ s }}
        </span>
      </span>
    </figcaption>
    <div aria-hidden="true" class="space-y-3">
      <div v-for="row in rows" :key="row.label" class="grid grid-cols-1 items-center gap-x-3 gap-y-1 sm:grid-cols-[minmax(6rem,11rem)_1fr]">
        <span class="text-sm text-muted">{{ row.label }}</span>
        <div class="space-y-[2px]">
          <template v-for="(v, i) in row.values" :key="i">
            <div v-if="v != null" class="flex items-center gap-2">
              <div class="bar" :class="`s${i + 1}`" :style="{ width: width(v) }" :title="`${row.label}, ${series[i]}: ${fmt(v)} ${unit}`" />
              <span class="text-xs tabular-nums text-default">{{ fmt(v) }}</span>
            </div>
          </template>
        </div>
      </div>
    </div>
    <p class="mt-2 text-xs text-muted">{{ unit }}, more is better</p>
    <details class="mt-2 text-sm">
      <summary class="cursor-pointer text-muted">Table view</summary>
      <table class="mt-2 w-full text-left tabular-nums">
        <caption class="sr-only">{{ title }} ({{ unit }})</caption>
        <thead>
          <tr><th scope="col" class="py-1 pr-4" /><th v-for="s in series" :key="s" scope="col" class="py-1 pr-4">{{ s }}</th></tr>
        </thead>
        <tbody>
          <tr v-for="row in rows" :key="row.label">
            <th scope="row" class="py-1 pr-4 font-normal">{{ row.label }}</th>
            <td v-for="(v, i) in row.values" :key="i" class="py-1 pr-4">{{ v == null ? '–' : `${fmt(v)} ${unit}` }}</td>
          </tr>
        </tbody>
      </table>
    </details>
  </figure>
</template>

<style>
.bench { --s1: #257de0; --s2: #f47230; }
.dark .bench { --s1: #338ced; --s2: #e76624; }
.bench .bar { height: 14px; min-width: 2px; border-radius: 0 4px 4px 0; }
.bench .swatch { width: 10px; height: 10px; border-radius: 2px; }
.bench .s1 { background: var(--s1); }
.bench .s2 { background: var(--s2); }
</style>
