import { expect, it } from 'vitest'
import { clock, fileName, stripBidi } from './utils'

it('shows the real ending of a file name', () => {
  expect(fileName('report\u202efdp.sh\u202c')).toBe('reportfdp.sh')
  expect(fileName('تقرير 1.pdf')).toBe('تقرير 1.pdf')
  expect(stripBidi(null)).toBe('')
  expect(stripBidi(undefined)).toBe('')
})

it('names the year of an old message only', () => {
  const now = new Date()
  expect(clock(now.toISOString())).not.toContain(String(now.getFullYear()))
  expect(clock('2020-06-15T12:00:00Z')).toContain('2020')
})
