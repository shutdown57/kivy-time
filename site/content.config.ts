import { join } from 'node:path'
import { useNuxt } from '@nuxt/kit'
import { defineCollection, defineContentConfig, z } from '@nuxt/content'

// Replaces Docus' `docs` collection (the project layer wins): pages come
// straight from ../docs, mapped by the hook in nuxt.config.ts.
export default defineContentConfig({
  collections: {
    docs: defineCollection({
      type: 'page',
      source: { cwd: join(useNuxt().options.rootDir, '../docs'), include: '*.md', prefix: '/docs' },
      schema: z.object({
        links: z.array(z.object({
          label: z.string(),
          icon: z.string(),
          to: z.string(),
          target: z.string().optional(),
        })).optional(),
      }),
    }),
  },
})
