import { afterEach, expect, test, vi } from 'vitest'
import { copyFrom } from './clipboard'

afterEach(() => vi.unstubAllGlobals())

test('on a plain http page the shown text is selected and copied', async () => {
  const selectAllChildren = vi.fn()
  const execCommand = vi.fn(() => true)
  vi.stubGlobal('navigator', {})
  vi.stubGlobal('window', { getSelection: () => ({ selectAllChildren }) })
  vi.stubGlobal('document', { execCommand })
  const shown = {} as HTMLElement
  expect(await copyFrom(shown, 'text')).toBe(true)
  expect(selectAllChildren).toHaveBeenCalledWith(shown)
  execCommand.mockReturnValue(false)
  expect(await copyFrom(shown, 'text')).toBe(false)
})
