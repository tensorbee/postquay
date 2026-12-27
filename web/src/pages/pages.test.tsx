// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react'
import axe from 'axe-core'
import { afterEach, beforeEach, expect, test, vi } from 'vitest'
import type { Me, ServerState } from '@/lib/api'
import { Channels } from './channels'
import { Settings } from './settings'
import { Setup } from './welcome'

/** What the server answers, by method and path without the query. */
let answers: Record<string, () => unknown>
const asked: string[] = []

class Refusal {
  constructor(
    readonly status: number,
    readonly code: string,
  ) {}
}

const me: Me = {
  account_id: 'a1',
  name: 'Alex',
  handle: 'alex',
  has_password: true,
  has_passkey: false,
  organisation_id: 'o1',
  organisation: 'Synthetic',
  admin: false,
  can_change: true,
}
const state: ServerState = {
  needs_setup: false,
  address: location.origin,
  address_is_set: true,
  passkeys_work: false,
  version: '0',
  me,
}

class Feed {
  static last: Feed
  readyState = 1
  onopen?: () => void
  onerror?: () => void
  listeners = new Map<string, (event: { data: string }) => void>()
  constructor() {
    Feed.last = this
  }
  addEventListener(name: string, listener: (event: { data: string }) => void) {
    this.listeners.set(name, listener)
  }
  close() {}
}

beforeEach(() => {
  asked.length = 0
  answers = {}
  vi.stubGlobal('EventSource', Feed)
  vi.stubGlobal('fetch', async (url: string, { method }: { method: string }) => {
    const path = url.replace('/web/api', '')
    asked.push(`${method} ${path}`)
    const answer = answers[`${method} ${path.split('?')[0]}`]?.()
    if (answer instanceof Refusal) {
      return Response.json({ error: { code: answer.code } }, { status: answer.status })
    }
    return answer === undefined ? new Response(null, { status: 204 }) : Response.json(answer)
  })
})
afterEach(cleanup)

/** Colours need a real browser; everything else is checked here. */
async function isAccessible() {
  const { violations } = await axe.run(document.body, {
    rules: { 'color-contrast': { enabled: false }, region: { enabled: false } },
  })
  expect(violations.map(({ id, nodes }) => [id, nodes[0]?.html])).toEqual([])
}

const type = (label: string, value: string) =>
  fireEvent.change(screen.getByLabelText(label), { target: { value } })
const press = (name: string) => fireEvent.click(screen.getByRole('button', { name }))

test('a wrong setup code is not held against the next one', async () => {
  answers['POST /setup'] = () => new Refusal(404, 'invite_not_found')
  render(<Setup state={{ ...state, needs_setup: true, me: null }} />)
  await isAccessible()
  type('Setup code', 'wrong')
  press('Continue')
  type('What is your organisation called?', 'Synthetic')
  press('Next')
  type('What is your name?', 'Alex')
  press('Finish setup')
  await screen.findByText(/setup code is not right/)
  type('Setup code', 'right')
  press('Continue')
  expect(screen.queryByText(/setup code is not right/)).toBeNull()
  // The answers are still there.
  expect(screen.getByDisplayValue('Synthetic')).toBeTruthy()
  await isAccessible()
})

test('a password dialog opens without the problem of the last time', async () => {
  answers['GET /passkeys'] = () => ({ passkeys: [] })
  answers['GET /activity'] = () => ({ activity: [] })
  answers['POST /password'] = () => new Refusal(403, 'wrong_password')
  render(<Settings me={me} state={state} onChanged={async () => {}} />)
  press('Change password')
  type('Current password', 'synthetic-old-words')
  type('New password', 'synthetic-new-words')
  press('Save password')
  await screen.findByText(/password is not right/)
  await isAccessible()
  fireEvent.keyDown(screen.getByRole('dialog'), { key: 'Escape' })
  await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull())
  press('Change password')
  expect(screen.queryByText(/password is not right/)).toBeNull()
})

test('a channel that failed to load starts with its newest messages', async () => {
  const channel = { channel_id: 'c1', name: 'checkout', display_name: 'checkout', phase: 'open', visibility: 'team' }
  let works = false
  answers['GET /channels'] = () => ({ channels: [channel] })
  answers['GET /channels/c1'] = () => ({ ...channel, head_seq: 5000, agents: [] })
  answers['GET /channels/c1/messages'] = () =>
    works
      ? { messages: [], next_after_seq: 5000, visible_from_seq: 1, head_seq: 5000, retention_revision: 3, has_more: false }
      : new Refusal(503, 'service_unavailable')
  render(<Channels />)
  const reads = () => asked.filter((path) => path.includes('/messages'))
  await waitFor(() => expect(reads()).toHaveLength(1))
  works = true
  Feed.last.listeners.get('channel')?.({ data: '{"channel_id":"c1"}' })
  await waitFor(() => expect(reads()).toHaveLength(2))
  Feed.last.listeners.get('channel')?.({ data: '{"channel_id":"c1"}' })
  await waitFor(() => expect(reads()).toHaveLength(3))
  expect(reads().map((path) => path.split('=')[1])).toEqual(['4800', '4800', '5000'])
  await isAccessible()
})

test('a list of channels that failed to load still has a heading', async () => {
  answers['GET /channels'] = () => new Refusal(500, 'internal_error')
  render(<Channels />)
  await screen.findByRole('alert')
  expect(screen.getByRole('heading', { level: 1 }).textContent).toBe('Channels')
  await isAccessible()
})
