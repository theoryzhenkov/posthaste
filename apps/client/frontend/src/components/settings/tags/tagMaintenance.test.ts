import { describe, expect, test } from 'bun:test'

import type { TagAppearance } from '@/gen'
import { dropTagAppearance, migrateTagAppearance } from './tagMaintenance'

const entry = (name: string): TagAppearance => ({ name }) as TagAppearance

describe('tag appearance matching is case-insensitive', () => {
  test('a rename transfers a legacy mixed-case entry', () => {
    const next = migrateTagAppearance([entry('Work')], 'work', 'office')

    expect(next?.map((e) => e.name)).toEqual(['office'])
  })

  test('a merge into a mixed-case destination drops the source entry', () => {
    const next = migrateTagAppearance(
      [entry('Work'), entry('Office')],
      'work',
      'office',
    )

    expect(next?.map((e) => e.name)).toEqual(['Office'])
  })

  test('a delete drops a legacy mixed-case entry', () => {
    expect(dropTagAppearance([entry('Work')], 'work')).toEqual([])
    expect(dropTagAppearance([entry('Work')], 'play')).toBeNull()
  })
})
