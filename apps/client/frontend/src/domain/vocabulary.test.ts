import { describe, expect, test } from 'bun:test'

import { parseTagName, sameTagName } from './vocabulary'

describe('parseTagName', () => {
  test('trims and lowercases', () => {
    expect(parseTagName('  Work ')).toBe('work')
    expect(parseTagName('Project-X')).toBe('project-x')
  })

  test('rejects empty, system, and hierarchical names', () => {
    expect(parseTagName('   ')).toBeNull()
    expect(parseTagName('$seen')).toBeNull()
    expect(parseTagName('a/b')).toBeNull()
  })

  test('rejects whitespace and every RFC 8621 forbidden character', () => {
    expect(parseTagName('project x')).toBeNull()
    for (const bad of ['(', ')', '{', ']', '%', '*', '"', '\\']) {
      expect(parseTagName(`a${bad}b`)).toBeNull()
    }
  })

  test('rejects non-ASCII and control characters', () => {
    expect(parseTagName('café')).toBeNull()
    expect(parseTagName('a\tb')).toBeNull()
  })

  test('bounds the length at 255 characters', () => {
    expect(parseTagName('a'.repeat(255))).toBe('a'.repeat(255))
    expect(parseTagName('a'.repeat(256))).toBeNull()
  })
})

describe('sameTagName', () => {
  test('compares case-insensitively', () => {
    expect(sameTagName('Work', 'work')).toBe(true)
    expect(sameTagName('work', 'play')).toBe(false)
  })
})
