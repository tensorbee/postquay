import { expect, it } from 'vitest'
import { fileName } from './utils'

it('shows the real ending of a file name', () => {
  expect(fileName('report\u202efdp.sh\u202c')).toBe('reportfdp.sh')
  expect(fileName('تقرير 1.pdf')).toBe('تقرير 1.pdf')
})
