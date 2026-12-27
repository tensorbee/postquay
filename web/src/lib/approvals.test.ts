import { describe as group, expect, it } from 'vitest'
import type { Approval } from './api'
import { describe, duration } from './approvals'

group('duration', () => {
  it.each([
    [86_400, '1 day'],
    [7_776_000, '90 days'],
    [21_600, '6 hours'],
    [90, '90 seconds'],
    [5_400, '90 minutes'],
  ])('%i seconds is %s', (seconds, expected) => {
    expect(duration(seconds)).toBe(expected)
  })
})

group('an approval', () => {
  it('says how often, how much and for how long a standing deletion runs', () => {
    const { effect } = describe({
      action: 'retention_policy',
      summary: {
        channel: 'checkout',
        min_age_seconds: 2_592_000,
        interval_seconds: 21_600,
        max_batch_threads: 50,
        max_batch_bytes: 1_048_576,
        expires_at: '2027-01-26T12:00:00.000Z',
      },
    } as unknown as Approval)
    expect(effect).toContain('every 6 hours and deletes at most 50 conversations')
    expect(effect).toMatch(/stops on .*2027/)
  })
})
