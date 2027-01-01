// @vitest-environment jsdom
import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react'
import axe from 'axe-core'
import { afterEach, beforeEach, expect, test, vi } from 'vitest'
import { Frame } from '@/components/layout'
import type { Me, ServerState } from '@/lib/api'
import { App, SignedIn } from '../main'
import { Approve } from './approve'
import { ActionApprove } from './action-approve'
import { Channels } from './channels'
import { Computers } from './computers'
import { Fleet } from './fleet'
import { People } from './people'
import { Settings } from './settings'
import { Join, Setup, SignIn } from './welcome'

/** What the server answers, by method and path without the query. */
let answers: Record<string, () => unknown>
const asked: string[] = []
/** The bodies of the same requests. */
const sent: string[] = []

class Refusal {
  constructor(
    readonly status: number,
    readonly code: string,
    readonly approvalId?: string,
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
  sent.length = 0
  answers = {}
  history.replaceState(null, '', '/')
  vi.stubGlobal('scrollTo', vi.fn())
  vi.stubGlobal('EventSource', Feed)
  vi.stubGlobal(
    'fetch',
    async (url: string, { method, body }: { method: string; body?: string }) => {
      const path = url.replace('/web/api', '')
      if (/[?&][^=]+=(?:NaN|undefined)(?:&|$)/.test(path)) {
        throw new Error(`invalid query parameter in test request: ${method} ${path}`)
      }
      asked.push(`${method} ${path}`)
      if (body !== undefined) sent.push(String(body))
      const answer = await answers[`${method} ${path.split('?')[0]}`]?.()
      if (answer instanceof Refusal) {
        return Response.json(
          { error: { code: answer.code }, approval_id: answer.approvalId },
          { status: answer.status },
        )
      }
      return answer === undefined ? new Response(null, { status: 204 }) : Response.json(answer)
    },
  )
})
afterEach(() => {
  cleanup()
  vi.restoreAllMocks()
  vi.unstubAllGlobals()
  history.replaceState(null, '', '/')
})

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

test('the keyboard returns to where it was when a dialog closes', async () => {
  answers['GET /passkeys'] = () => ({ passkeys: [] })
  answers['GET /activity'] = () => ({ activity: [] })
  render(<Settings me={me} state={state} onChanged={async () => {}} />)
  const button = screen.getByRole('button', { name: 'Change password' })
  const openAndClose = async () => {
    fireEvent.click(button)
    const dialog = await screen.findByRole('dialog')
    await waitFor(() => expect(dialog.contains(document.activeElement)).toBe(true))
    fireEvent.keyDown(dialog, { key: 'Escape' })
    await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull())
  }
  button.focus()
  await openAndClose()
  await waitFor(() => expect(document.activeElement).toBe(button))
  // A browser takes the keyboard from a button that is switched off while it works.
  button.blur()
  await openAndClose()
  await waitFor(() => expect(document.activeElement).toBe(button))
  // Whatever opened it may be gone by then.
  button.blur()
  const gone = document.body.appendChild(document.createElement('button'))
  gone.focus()
  fireEvent.click(button)
  await screen.findByRole('dialog')
  gone.remove()
  fireEvent.keyDown(screen.getByRole('dialog'), { key: 'Escape' })
  await waitFor(() => expect(document.activeElement?.tagName).toBe('H1'))
})

test('a server that did not answer is not taken for a refusal', async () => {
  let broken = true
  answers['POST /invite'] = () =>
    broken ? new Refusal(500, 'internal_error') : new Refusal(404, 'invite_not_found')
  render(<Join code="synthetic" state={{ ...state, me: null }} onSignedIn={async () => {}} />)
  await screen.findByRole('heading', { name: 'This link could not be checked' })
  broken = false
  press('Try again')
  await screen.findByRole('heading', { name: 'This link does not work' })
  cleanup()
  answers['POST /invite'] = () => new Refusal(403, 'account_disabled')
  render(<Join code="synthetic" state={{ ...state, me: null }} onSignedIn={async () => {}} />)
  await screen.findByRole('heading', { name: 'This link does not work' })
  expect(screen.getByText('Your access is turned off. Ask an administrator.')).toBeTruthy()
  cleanup()
  answers['GET /approvals/p1'] = () => new Refusal(500, 'internal_error')
  render(<Approve id="p1" me={me} state={state} />)
  await screen.findByRole('heading', { name: 'This request could not be loaded' })
  answers['GET /approvals/p1'] = () => new Refusal(404, 'not_found')
  press('Try again')
  await screen.findByRole('heading', { name: 'Nothing to approve' })
})

test('a used join link names somebody who can help', async () => {
  answers['POST /invite'] = () => ({
    organisation: 'Synthetic',
    name: 'Sam',
    handle: 'sam',
    purpose: 'person',
    expires_at: '2026-01-08T00:00:00Z',
    connects: false,
    adds_passkey: false,
  })
  render(<Join code="synthetic" state={{ ...state, me: null }} onSignedIn={async () => {}} />)
  // No administrator can make a link for a person who has a computer and no sign-in.
  await screen.findByText(/whoever runs the server/)
  expect(screen.getByText('postquay server reset sam')).toBeTruthy()
  await isAccessible()
})

test('a channel that failed to load starts with its newest messages', async () => {
  const channel = {
    channel_id: 'c1',
    name: 'checkout',
    display_name: 'checkout',
    phase: 'open',
    visibility: 'team',
  }
  let works = false
  answers['GET /channels'] = () => ({ channels: [channel] })
  answers['GET /channels/c1'] = () => ({
    ...channel,
    head_seq: 5000,
    agents: [],
  })
  answers['GET /channels/c1/messages'] = () =>
    works
      ? {
          messages: [],
          next_after_seq: 5000,
          visible_from_seq: 1,
          head_seq: 5000,
          retention_revision: 3,
          has_more: false,
        }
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

const channel = {
  channel_id: 'c1',
  name: 'checkout',
  display_name: 'checkout',
  phase: 'open',
  visibility: 'team',
}
const hint = () => Feed.last.listeners.get('channel')?.({ data: '{"channel_id":"c1"}' })
// jsdom lays nothing out, so it has no such function.
Element.prototype.scrollIntoView = () => {}

const written = (seq: number, body: string) => ({
  seq,
  message_id: `m${seq}`,
  thread_id: `m${seq}`,
  sender_agent_id: 'g1',
  sender: 'web',
  recipient: null,
  kind: 'status',
  subject: `Synthetic ${seq}`,
  body,
  created_at: '2026-01-01T00:00:00Z',
  attribution: { agent: 'web', username: 'alex', hostname: 'synthetic' },
  attachments: [],
})

test('the keyboard stays on the channel link that was used', async () => {
  const other = { ...channel, channel_id: 'c2', name: 'search', display_name: 'search' }
  answers['GET /channels'] = () => ({ channels: [channel, other] })
  for (const one of [channel, other]) {
    answers[`GET /channels/${one.channel_id}`] = () => ({ ...one, head_seq: 0, agents: [] })
    answers[`GET /channels/${one.channel_id}/messages`] = () => ({
      messages: [],
      next_after_seq: 0,
      visible_from_seq: 1,
      head_seq: 0,
      retention_revision: 0,
      has_more: false,
    })
  }
  const { rerender } = render(<Channels channelId="c1" />)
  const link = await screen.findByRole('link', { name: 'search' })
  expect(document.activeElement).toBe(document.body)
  link.focus()
  fireEvent.click(link)
  // Two background list refreshes can remount the old view before the route settles.
  answers['GET /channels'] = () => ({ channels: [other] })
  fireEvent(document, new Event('visibilitychange'))
  await screen.findByRole('heading', { name: 'You cannot see this channel' })
  answers['GET /channels'] = () => ({
    channels: [{ ...channel, name: 'updated checkout' }, other],
  })
  fireEvent(document, new Event('visibilitychange'))
  await screen.findByRole('link', { name: 'updated checkout' })
  rerender(<Channels channelId="c2" />)
  const open = screen.getByRole('link', { name: 'search' })
  expect(open.getAttribute('aria-current')).toBe('page')
  expect(document.activeElement).toBe(open)
  // Another way to a channel does not move it there.
  open.blur()
  rerender(<Channels channelId="c1" />)
  expect(document.activeElement).toBe(document.body)
})

test('refreshing the review queue updates the pass in the same row', async () => {
  answers['GET /channels'] = () => ({ channels: [channel] })
  const detail = (pass: number) => ({
    ...channel,
    head_seq: 0,
    agents: [],
    reviews: [{
      review_id: 'review-one',
      thread_id: 'thread-one',
      repository: 'Synthetic repository',
      base: 'a'.repeat(40),
      head: (pass === 1 ? 'b' : 'c').repeat(40),
      pass,
      status: pass === 1 ? 'changes_requested' : pass === 2 ? 'clean' : 'blocked',
      blocked_reason: pass === 3 ? 'The base commit is unavailable.' : null,
    }],
  })
  answers['GET /channels/c1'] = () => detail(1)
  answers['GET /channels/c1/messages'] = () => ({
    messages: [], next_after_seq: 0, visible_from_seq: 1,
    head_seq: 0, retention_revision: 0, has_more: false,
  })
  render(<Channels channelId="c1" />)
  await screen.findByText('Changes requested · Pass 1')
  answers['GET /channels/c1/reviews/review-one'] = () => ({
    active_pass: 1,
    target: { revision: { scope: 'Verify the synthetic revision' } },
    findings: [],
    verdict: null,
  })
  fireEvent.click(screen.getByText('Review evidence'))
  expect(await screen.findByText('Verify the synthetic revision')).toBeTruthy()
  expect(asked).toContain('GET /channels/c1/reviews/review-one?pass=1')
  const refresh = screen.getByRole('button', { name: 'Refresh reviews' })
  let finishEarlier!: (value: ReturnType<typeof detail>) => void
  const earlier = new Promise<ReturnType<typeof detail>>((resolve) => {
    finishEarlier = resolve
  })
  answers['GET /channels/c1'] = () => earlier
  fireEvent.click(refresh)
  answers['GET /channels/c1'] = () => detail(2)
  fireEvent.click(refresh)
  await screen.findByText('Clean · Pass 2')
  await act(async () => finishEarlier(detail(1)))
  expect(screen.getAllByText('Synthetic repository')).toHaveLength(1)
  expect(screen.queryByText('Changes requested · Pass 1')).toBeNull()
  expect(screen.getByText(`Base ${'a'.repeat(40)}`)).toBeTruthy()
  answers['GET /channels/c1'] = () => detail(3)
  fireEvent.click(refresh)
  await screen.findByText('Blocked · Pass 3')
  expect(screen.getByText('The base commit is unavailable.')).toBeTruthy()
})

test('the lifecycle form keeps the exact ticket and operation across approval', async () => {
  answers['GET /channels'] = () => ({ channels: [channel] })
  answers['GET /channels/c1'] = () => ({ ...channel, head_seq: 0, agents: [] })
  answers['GET /channels/c1/messages'] = () => ({
    messages: [], next_after_seq: 0, visible_from_seq: 1,
    head_seq: 0, retention_revision: 0, has_more: false,
  })
  let phase = 'open'
  answers['GET /channels/c1/lifecycle'] = () => ({ phase })
  answers['GET /channels/c1/retention'] = () => ({ last_trim_at: null })
  answers['POST /channels/c1/lifecycle/preview'] = () => ({
    ticket_id: 'fixture-ticket', phrase: 'ARCHIVE fixture 01234567',
    expires_at: '2027-01-01T00:00:00Z', impact: { messages: 3 },
  })
  answers['POST /channels/c1/lifecycle/archive'] = () => new Refusal(403, 'approval_required', 'fixture-approval')
  render(<Channels channelId="c1" />)
  fireEvent.click(await screen.findByText('Channel lifecycle and retention'))
  fireEvent.click(await screen.findByRole('button', { name: 'Preview archive' }))
  const submit = await screen.findByRole<HTMLButtonElement>('button', { name: 'Archive channel' })
  expect(submit.disabled).toBe(true)
  fireEvent.change(screen.getByLabelText('Confirmation'), { target: { value: 'ARCHIVE fixture 01234567' } })
  fireEvent.click(submit)
  const approval = await screen.findByRole('link', { name: 'Open approval' })
  expect(approval.getAttribute('href')).toBe('/approve/fixture-approval')
  answers['POST /channels/c1/lifecycle/archive'] = () => {
    phase = 'archived'
    return { state: 'archived' }
  }
  fireEvent.click(submit)
  expect(await screen.findByText('Channel status archived')).toBeTruthy()
  const mutations = sent.map((body) => JSON.parse(body)).filter((body) => body.ticket_id === 'fixture-ticket')
  expect(mutations).toHaveLength(2)
  expect(mutations[0].operation_id).toBeTruthy()
  expect(mutations[1]).toEqual(mutations[0])
})

test('the shared review queue can open older pages and return to the first', async () => {
  answers['GET /channels'] = () => ({ channels: [channel] })
  const review = {
    review_id: 'first', repository: 'Latest repository', pass: 1,
    base: 'a'.repeat(40), head: 'b'.repeat(40), status: 'review_requested',
  }
  answers['GET /channels/c1'] = () => ({
    ...channel, head_seq: 0, agents: [], reviews: [review], reviews_next_after: 'older',
  })
  answers['GET /channels/c1/reviews'] = () => ({
    reviews: [{ ...review, review_id: 'older', repository: 'Older repository' }],
    next_after: null,
  })
  answers['GET /channels/c1/messages'] = () => ({
    messages: [], next_after_seq: 0, visible_from_seq: 1,
    head_seq: 0, retention_revision: 0, has_more: false,
  })
  render(<Channels channelId="c1" />)
  fireEvent.click(await screen.findByRole('button', { name: 'Next reviews' }))
  await screen.findByText('Older repository')
  expect(screen.queryByRole('button', { name: 'Next reviews' })).toBeNull()
  expect(asked).toContain('GET /channels/c1/reviews?after=older')
  fireEvent.click(screen.getByRole('button', { name: 'First reviews' }))
  await screen.findByText('Latest repository')
  expect(screen.queryByText('Older repository')).toBeNull()
})

test('a message keeps the name its agent had when it wrote', async () => {
  answers['GET /channels'] = () => ({ channels: [channel] })
  answers['GET /channels/c1'] = () => ({ ...channel, head_seq: 1, agents: [] })
  answers['GET /channels/c1/messages'] = () => ({
    messages: [{ ...written(1, 'kept words'), sender: 'renamed-since' }],
    next_after_seq: 1,
    visible_from_seq: 1,
    head_seq: 1,
    retention_revision: 0,
    has_more: false,
  })
  render(<Channels />)
  await screen.findByText('kept words')
  expect(screen.queryByText('web')).not.toBeNull()
  expect(screen.queryByText('renamed-since')).toBeNull()
})

test('a deletion between two pages leaves nothing of the first one', async () => {
  answers['GET /channels'] = () => ({ channels: [channel] })
  answers['GET /channels/c1'] = () => ({ ...channel, head_seq: 2, agents: [] })
  let reads = 0
  answers['GET /channels/c1/messages'] = () => {
    reads += 1
    const more = asked[asked.length - 1]!.includes('after_seq=0')
    return {
      messages: more
        ? [written(1, reads === 1 ? 'deleted words' : '')]
        : [written(2, 'kept words')],
      next_after_seq: more ? 1 : 2,
      visible_from_seq: 1,
      head_seq: 2,
      retention_revision: reads === 1 ? 0 : 1,
      has_more: more,
    }
  }
  render(<Channels />)
  await screen.findByText(/kept words/)
  fireEvent.click(screen.getByRole('button', { name: /Synthetic 1/ }))
  expect(screen.queryByText(/deleted words/)).toBeNull()
  expect(reads).toBe(4)
})

test('a channel is called empty only when its messages were read', async () => {
  answers['GET /channels'] = () => ({ channels: [channel] })
  answers['GET /channels/c1'] = () => ({ ...channel, head_seq: 0, agents: [] })
  const page = {
    messages: [],
    next_after_seq: 0,
    visible_from_seq: 1,
    head_seq: 0,
    retention_revision: 0,
    has_more: false,
  }
  let answer: (value: unknown) => void = () => {}
  answers['GET /channels/c1/messages'] = () => new Promise((done) => (answer = done))
  render(<Channels />)
  await screen.findByText('Loading messages…')
  await waitFor(() => expect(asked.some((path) => path.includes('/messages'))).toBe(true))
  expect(screen.queryByText(/No messages yet/)).toBeNull()
  answer(new Refusal(500, 'internal_error'))
  await screen.findByRole('alert')
  expect(screen.queryByText(/No messages yet|Loading/)).toBeNull()
  answers['GET /channels/c1/messages'] = () => page
  act(() => hint())
  await screen.findByText(/No messages yet/)
})

test('a channel whose newest entries are no messages is not called empty', async () => {
  answers['GET /channels'] = () => ({ channels: [channel] })
  answers['GET /channels/c1'] = () => ({ ...channel, head_seq: 5000, agents: [] })
  answers['GET /channels/c1/messages'] = () => ({
    messages: [],
    next_after_seq: 5000,
    visible_from_seq: 1,
    head_seq: 5000,
    retention_revision: 0,
    has_more: false,
  })
  render(<Channels />)
  await screen.findByText(/Nothing was written lately/)
  await screen.findByRole('button', { name: 'Show earlier messages' })
  expect(screen.queryByText(/No messages yet/)).toBeNull()
})

test('an approval that was given is shown without asking the server again', async () => {
  const waiting = {
    approval_id: 'p1',
    person: 'Alex',
    action: 'trim',
    summary: {},
    // The clock of this computer is years ahead.
    expires_at: '2001-01-01T00:00:00Z',
    expired: false,
    approved: false,
    used: false,
  }
  answers['GET /approvals/p1'] = () => waiting
  answers['POST /approvals/p1'] = () => {
    // The connection is lost right after the answer.
    answers['GET /approvals/p1'] = () => new Refusal(503, 'service_unavailable')
    return { ...waiting, approved: true }
  }
  render(<Approve id="p1" me={me} state={state} />)
  fireEvent.change(await screen.findByLabelText('Your password'), {
    target: { value: 'synthetic password' },
  })
  press('Approve')
  await screen.findByText('Approved.')
})

test('a request that expired says so and has no form', async () => {
  answers['GET /approvals/p1'] = () => ({
    approval_id: 'p1',
    person: 'Alex',
    action: 'trim',
    summary: {},
    expires_at: '2099-01-01T00:00:00Z',
    expired: true,
    approved: false,
    used: false,
  })
  render(<Approve id="p1" me={me} state={state} />)
  await screen.findByText(/This request expired/)
  expect(screen.queryByRole('button', { name: 'Approve' })).toBeNull()
})

test.each([
  ['wide', true],
  ['narrow', false],
])('on a %s screen the keyboard goes where the reader is', async (_name, both) => {
  // A button that is not shown has no parent to be placed in.
  const shown = vi
    .spyOn(HTMLElement.prototype, 'offsetParent', 'get')
    .mockImplementation(() => (both ? document.body : null))
  answers['GET /channels'] = () => ({ channels: [channel] })
  answers['GET /channels/c1'] = () => ({ ...channel, head_seq: 2, agents: [] })
  answers['GET /channels/c1/messages'] = () => ({
    messages: [written(1, 'first words'), written(2, 'second words')],
    next_after_seq: 2,
    visible_from_seq: 1,
    head_seq: 2,
    retention_revision: 0,
    has_more: false,
  })
  render(<Channels />)
  await screen.findByText('second words')
  const entry = screen.getByRole('button', { name: /Synthetic 1/ })
  entry.focus()
  fireEvent.click(entry)
  await screen.findByText('first words')
  const pane = screen.getByRole('region', { name: 'Conversation' })
  expect(document.activeElement).toBe(both ? entry : pane)
  shown.mockRestore()
})

test('a refresh error stays visible while reading a conversation on mobile', async () => {
  answers['GET /channels'] = () => ({ channels: [channel] })
  answers['GET /channels/c1'] = () => ({ ...channel, head_seq: 1, agents: [] })
  answers['GET /channels/c1/messages'] = () => ({
    messages: [written(1, 'saved message')],
    next_after_seq: 1, visible_from_seq: 1, head_seq: 1, retention_revision: 0, has_more: false,
  })
  render(<Channels />)
  fireEvent.click(await screen.findByRole('button', { name: /Synthetic 1/ }))
  await screen.findByText('saved message')
  answers['GET /channels/c1/messages'] = () => new Refusal(503, 'service_unavailable')
  hint()
  const alert = await screen.findByRole('alert')
  const navigation = screen.getByRole('navigation', { name: 'Channels' })
  expect(navigation.parentElement?.contains(alert)).toBe(true)
  expect(screen.getByText('saved message')).toBeTruthy()
})

test('a page catches up when it connects, and once for a burst of hints', async () => {
  answers['GET /channels'] = () => ({ channels: [channel] })
  answers['GET /channels/c1'] = () => ({ ...channel, head_seq: 1, agents: [] })
  let found = [written(1, 'first words')]
  let hold: Promise<void> | undefined
  answers['GET /channels/c1/messages'] = () => {
    const page = {
      messages: found,
      next_after_seq: found[found.length - 1]!.seq,
      visible_from_seq: 1,
      head_seq: 2,
      retention_revision: 0,
      has_more: false,
    }
    return hold ? hold.then(() => page) : page
  }
  render(<Channels />)
  await screen.findByText(/first words/)
  // Sent after the messages were read and before the live connection was there.
  found = [written(2, 'second words')]
  Feed.last.onopen?.()
  await screen.findByRole('button', { name: /Synthetic 2/ })
  // What somebody is reading stays, although the new one is now the first.
  expect(screen.getByText(/first words/)).toBeTruthy()
  expect(screen.queryByText(/second words/)).toBeNull()

  const reads = () => asked.filter((path) => path.includes('/messages')).length
  await waitFor(() => expect(reads()).toBe(2))
  let release = () => {}
  hold = new Promise((done) => (release = done))
  for (let count = 0; count < 20; count += 1) hint()
  await waitFor(() => expect(reads()).toBe(3))
  hold = undefined
  release()
  await waitFor(() => expect(reads()).toBe(4))
  await new Promise((done) => setTimeout(done, 50))
  expect(reads()).toBe(4)
})

test('a refusal that comes late does not appear in the next dialog', async () => {
  const computer = (name: string) => ({
    device_id: name,
    name,
    platform: null,
    last_seen_at: '2026-01-01T00:00:00Z',
    mine: true,
    person: 'Alex',
  })
  answers['GET /computers'] = () => ({
    computers: [computer('north'), computer('south')],
  })
  answers['GET /keys'] = () => ({ keys: [] })
  answers['GET /people'] = () => ({ people: [] })
  let refuse = () => {}
  answers['DELETE /computers/north'] = () =>
    new Promise((done) => (refuse = () => done(new Refusal(403, 'forbidden'))))
  render(<Computers me={me} />)
  await screen.findByText('north')
  press('Disconnect north')
  press('Disconnect')
  fireEvent.keyDown(screen.getByRole('dialog'), { key: 'Escape' })
  await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull())
  press('Disconnect south')
  refuse()
  const told = await screen.findByText(/Disconnect north: You are not allowed/)
  expect(screen.getByRole('dialog').contains(told)).toBe(false)
})

test('script keys that could not be read are not taken for none (WT58-003)', async () => {
  answers['GET /computers'] = () => ({ computers: [] })
  answers['GET /people'] = () => ({ people: [] })
  answers['GET /keys'] = () => new Refusal(500, 'internal_error')
  const failed = render(<Computers me={me} />)
  expect((await screen.findByRole('alert')).textContent).not.toBe('')
  expect(screen.getByRole('heading', { name: 'Script keys' })).toBeTruthy()
  await isAccessible()
  failed.unmount()

  // Someone who has none still sees nothing about them.
  answers['GET /keys'] = () => ({ keys: [] })
  render(<Computers me={me} />)
  await waitFor(() => expect(asked.filter((path) => path === 'GET /keys')).toHaveLength(2))
  await act(async () => {})
  expect(screen.queryByText('Script keys')).toBeNull()
})

test('a form is not kept for another person, whoever finds out first', async () => {
  history.replaceState(null, '', '/settings')
  const admin = { ...me, admin: true }
  const other = {
    ...admin,
    account_id: 'b1',
    organisation_id: 'o2',
    organisation: 'Elsewhere',
  }
  let now = admin
  answers['GET /state'] = () => ({ ...state, me: now })
  answers['GET /approvals'] = () => ({ approvals: [] })
  answers['GET /passkeys'] = () => ({ passkeys: [] })
  answers['GET /activity'] = () => ({ activity: [] })
  // Another tab signs in while the server answers this one.
  answers['PATCH /organisation'] = () => void (now = other)
  render(<App />)
  fireEvent.change(await screen.findByDisplayValue('Synthetic'), {
    target: { value: 'Synthetic Tools' },
  })
  press('Save name')
  await screen.findByDisplayValue('Elsewhere')
  expect(screen.queryByDisplayValue('Synthetic Tools')).toBeNull()
  await screen.findByText(/sign-in changed in another tab/)
})

test.each([
  ['trim', /deletion was started/],
  ['archive', /has been done/],
])('a used approval for %s says what is known', async (action, words) => {
  answers['GET /approvals/p1'] = () => ({
    approval_id: 'p1',
    person: 'Alex',
    action,
    summary: {},
    expires_at: '2099-01-01T00:00:00Z',
    expired: false,
    approved: true,
    used: true,
  })
  render(<Approve id="p1" me={me} state={state} />)
  await screen.findByText(words)
})

test('what cannot be undone is asked first and says what stops', async () => {
  answers['GET /computers'] = () => ({
    computers: [
      {
        device_id: 'd1',
        name: 'Web browser',
        platform: 'web',
        last_seen_at: '2026-01-01T00:00:00Z',
        mine: true,
        person: 'Alex',
      },
    ],
  })
  answers['GET /keys'] = () => ({
    keys: [
      {
        key_id: 'k1',
        person: 'Alex',
        label: 'nightly build',
        expires_at: '2099-01-01T00:00:00Z',
        last_used_at: null,
      },
    ],
  })
  answers['GET /people'] = () => ({ people: [] })
  answers['DELETE /keys/k1'] = () => ({})
  render(<Computers me={me} />)
  fireEvent.click(await screen.findByRole('button', { name: 'Turn off nightly build' }))
  await screen.findByRole('dialog', { name: 'Turn off nightly build?' })
  expect(asked).not.toContain('DELETE /keys/k1')
  await isAccessible()
  press('Turn off')
  await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull())
  expect(asked).toContain('DELETE /keys/k1')
  answers['DELETE /computers/d1'] = () => ({})
  fireEvent.click(screen.getByRole('button', { name: 'Sign out Web browser' }))
  await screen.findByText(/ends every web session/)
  await isAccessible()
  expect(asked).not.toContain('DELETE /computers/d1')
  press('Sign out')
  await waitFor(() => expect(asked).toContain('DELETE /computers/d1'))
})

test('an administrator is asked before giving up their own rights', async () => {
  let admin = true
  answers['GET /state'] = () => ({ ...state, me: { ...me, admin } })
  answers['GET /people'] = () => ({
    people: [
      {
        account_id: 'a1',
        handle: 'alex',
        name: 'Alex',
        role: admin ? 'admin' : 'member',
        state: 'active',
        has_computer: true,
        can_sign_in: true,
        workload: false,
      },
    ],
  })
  answers['GET /approvals'] = () => ({ approvals: [] })
  answers['PATCH /people/a1'] = () => {
    admin = false
    return {}
  }
  history.pushState(null, '', '/people')
  render(<App />)
  fireEvent.keyDown(await screen.findByRole('button', { name: 'Change Alex' }), { key: 'Enter' })
  fireEvent.click(await screen.findByRole('menuitem', { name: 'Make a member' }))
  await screen.findByRole('dialog', { name: 'Make yourself a member?' })
  expect(asked).not.toContain('PATCH /people/a1')
  await isAccessible()
  press('Make me a member')
  // The page then offers nothing that would be refused.
  await waitFor(() => expect(screen.queryByRole('button', { name: 'Add person' })).toBeNull())
  expect(sent.map((body) => JSON.parse(body))).toEqual([{ role: 'member' }])
  expect(screen.queryByRole('dialog')).toBeNull()
  history.pushState(null, '', '/')
})

test('a person is removed only after the question', async () => {
  answers['GET /state'] = () => ({ ...state, me: { ...me, admin: true } })
  answers['GET /people'] = () => ({
    people: [
      {
        account_id: 'a2',
        handle: 'sam',
        name: 'Sam',
        role: 'member',
        state: 'active',
        has_computer: true,
        can_sign_in: true,
        workload: false,
      },
    ],
  })
  answers['GET /approvals'] = () => ({ approvals: [] })
  answers['DELETE /people/a2'] = () => ({})
  history.pushState(null, '', '/people')
  render(<App />)
  fireEvent.keyDown(await screen.findByRole('button', { name: 'Change Sam' }), { key: 'Enter' })
  fireEvent.click(await screen.findByRole('menuitem', { name: /^Remove/ }))
  await screen.findByRole('dialog', { name: 'Remove Sam?' })
  expect(asked).not.toContain('DELETE /people/a2')
  press('Remove')
  await waitFor(() => expect(asked).toContain('DELETE /people/a2'))
  history.pushState(null, '', '/')
})

test('many agents are a number that opens the list', async () => {
  answers['GET /channels'] = () => ({ channels: [channel] })
  answers['GET /channels/c1'] = () => ({
    ...channel,
    head_seq: 0,
    agents: Array.from({ length: 40 }, (_, index) => ({
      agent_id: `g${index}`,
      name: `agent-${index}`,
      person: 'Alex',
      state: 'active',
    })),
  })
  answers['GET /channels/c1/messages'] = () => ({ messages: [] })
  render(<Channels />)
  fireEvent.click(await screen.findByText('40 agents'))
  expect(screen.getByRole('group', { name: 'Agents' }).textContent).toContain('agent-39 (Alex)')
  await isAccessible()
})

test('a page that nobody sees gives its connection back', async () => {
  answers['GET /channels'] = () => ({ channels: [channel] })
  answers['GET /channels/c1'] = () => ({ ...channel, head_seq: 0, agents: [] })
  answers['GET /channels/c1/messages'] = () => ({
    messages: [],
    next_after_seq: 0,
    visible_from_seq: 1,
    head_seq: 0,
    retention_revision: 0,
    has_more: false,
  })
  const before = Feed.last
  render(<Channels />)
  await waitFor(() => expect(Feed.last).not.toBe(before))
  const first = Feed.last
  const closed = vi.spyOn(first, 'close')
  act(() => first.onopen?.())
  await screen.findByText('Live')
  const hidden = vi.spyOn(document, 'hidden', 'get').mockReturnValue(true)
  fireEvent(document, new Event('visibilitychange'))
  expect(closed).toHaveBeenCalled()
  hidden.mockReturnValue(false)
  fireEvent(document, new Event('visibilitychange'))
  expect(Feed.last).not.toBe(first)
  expect(screen.queryByText('Live')).toBeNull()
  hidden.mockRestore()
})

test('a passkey that could not be removed is named after its dialog was closed', async () => {
  const passkey = {
    passkey_id: 'p1',
    label: 'Old phone',
    created_at: '2026-01-01T00:00:00Z',
  }
  answers['GET /passkeys'] = () => ({ passkeys: [passkey] })
  answers['GET /activity'] = () => ({ activity: [] })
  let refuse = () => {}
  answers['DELETE /passkeys/p1'] = () =>
    new Promise((done) => (refuse = () => done(new Refusal(403, 'forbidden'))))
  render(<Settings me={me} state={state} onChanged={async () => {}} />)
  await screen.findByText('Old phone')
  press('Remove Old phone')
  press('Remove')
  fireEvent.keyDown(screen.getByRole('dialog'), { key: 'Escape' })
  await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull())
  refuse()
  await screen.findByText(/Remove Old phone: You are not allowed/)
})

test('a new key is shown although its dialog was closed', async () => {
  const key = {
    key_id: 'k1',
    label: 'nightly',
    person: 'Alex',
    last_used_at: null,
    expires_at: '2027-01-01T00:00:00Z',
  }
  answers['GET /computers'] = () => ({ computers: [] })
  answers['GET /keys'] = () => ({ keys: [] })
  answers['GET /people'] = () => ({ people: [] })
  let made = () => {}
  answers['POST /keys'] = () =>
    new Promise((done) => (made = () => done({ ...key, key: 'synthetic-key' })))
  render(<Computers me={{ ...me, admin: true }} />)
  await screen.findByText('Script keys')
  press('Create key')
  fireEvent.change(screen.getByLabelText('What is it for?'), {
    target: { value: 'nightly' },
  })
  fireEvent.submit(screen.getByRole('dialog').querySelector('form')!)
  await waitFor(() => expect(asked).toContain('POST /keys'))
  fireEvent.keyDown(screen.getByRole('dialog'), { key: 'Escape' })
  await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull())
  made()
  await screen.findByText('Copy the key now')
})

test('a link or key after an old sign-in asks for the password first', async () => {
  let recent = false
  const guarded = (answer: object) => () => (recent ? answer : new Refusal(403, 'passkey_required'))
  answers['GET /computers'] = () => ({ computers: [] })
  answers['GET /keys'] = () => ({ keys: [] })
  answers['GET /people'] = () => ({ people: [] })
  answers['POST /password/confirm'] = () => {
    recent = true
    return {}
  }
  answers['POST /computers'] = guarded({
    link: 'https://example.test/join/synthetic',
  })
  answers['POST /keys'] = guarded({
    key_id: 'k1',
    label: 'nightly',
    person: 'Alex',
    last_used_at: null,
    expires_at: '2027-01-01T00:00:00Z',
    key: 'synthetic-key',
  })
  render(<Computers me={{ ...me, admin: true, has_password: true }} />)
  const confirm = async () => {
    await screen.findByText('Confirm it is you')
    fireEvent.change(screen.getByLabelText('Password'), {
      target: { value: 'synthetic words' },
    })
    press('Continue')
  }
  press('Connect a computer')
  await confirm()
  await screen.findByText(/postquay connect https:/)
  press('Done')

  recent = false
  await screen.findByText('Script keys')
  press('Create key')
  fireEvent.change(screen.getByLabelText('What is it for?'), {
    target: { value: 'nightly' },
  })
  fireEvent.submit(screen.getByRole('dialog').querySelector('form')!)
  await screen.findByText('Confirm it is you')
  await isAccessible()
  fireEvent.keyDown(screen.getByLabelText('Password'), { key: 'Escape' })
  await screen.findByText(/Nothing was changed/)
  fireEvent.submit(screen.getByRole('dialog').querySelector('form')!)
  await confirm()
  await screen.findByText('Copy the key now')
})

test('a passkey may confirm it as well, where there is one', async () => {
  answers['GET /computers'] = () => ({ computers: [] })
  answers['POST /computers'] = () => new Refusal(403, 'passkey_required')
  answers['POST /sign-in/start'] = () => new Refusal(429, 'too_many_attempts')
  vi.stubGlobal('PublicKeyCredential', class {})
  const { unmount } = render(<Computers me={{ ...me, has_passkey: true }} />)
  press('Connect a computer')
  fireEvent.click(await screen.findByRole('button', { name: 'Use a passkey instead' }))
  await waitFor(() => expect(asked).toContain('POST /sign-in/start'))
  await isAccessible()
  unmount()
  render(<Computers me={me} />)
  press('Connect a computer')
  await screen.findByText('Confirm it is you')
  expect(screen.queryByText('Use a passkey instead')).toBeNull()
})

test('making an administrator after an old sign-in asks who is there', async () => {
  answers['GET /people'] = () => ({
    people: [
      {
        account_id: 'a2',
        handle: 'ravi',
        name: 'Ravi',
        role: 'member',
        state: 'active',
        has_computer: true,
        can_sign_in: true,
        workload: false,
      },
    ],
  })
  answers['PATCH /people/a2'] = () => new Refusal(403, 'passkey_required')
  render(<People me={{ ...me, admin: true }} onChanged={async () => {}} />)
  const menu = await screen.findByRole('button', { name: 'Change Ravi' })
  fireEvent.keyDown(menu, { key: 'Enter' })
  fireEvent.click(await screen.findByRole('menuitem', { name: /administrator/ }))
  await screen.findByText('Confirm it is you')
  expect(sent.map((body) => JSON.parse(body))).toEqual([{ role: 'admin' }])
})

test('a question over a dialog gives the keyboard back to that dialog', async () => {
  answers['GET /people'] = () => ({ people: [] })
  answers['POST /people'] = () => new Refusal(403, 'passkey_required')
  render(<People me={{ ...me, admin: true }} onChanged={async () => {}} />)
  fireEvent.click(await screen.findByRole('button', { name: 'Add person' }))
  fireEvent.change(await screen.findByLabelText('Name'), { target: { value: 'Maya' } })
  // The button is switched off while it works, so it cannot take the keyboard back.
  const submit = screen.getByRole('dialog').querySelector<HTMLElement>('[type=submit]')!
  submit.focus()
  fireEvent.click(submit)
  await screen.findByText('Confirm it is you')
  answers['POST /people'] = () => new Promise(() => {})
  answers['POST /password/confirm'] = () => ({})
  fireEvent.change(screen.getByLabelText('Password'), { target: { value: 'synthetic words' } })
  fireEvent.submit(screen.getByLabelText('Password').closest('form')!)
  await waitFor(() => expect(screen.queryByText('Confirm it is you')).toBeNull())
  await waitFor(() =>
    expect(screen.getByRole('dialog').contains(document.activeElement)).toBe(true),
  )
})

test('two actions that need the same proof both go on after it', async () => {
  answers['GET /people'] = () => ({
    people: ['ravi', 'maya'].map((handle) => ({
      account_id: handle,
      handle,
      name: handle,
      role: 'member',
      state: 'active',
      has_computer: true,
      can_sign_in: true,
      workload: false,
    })),
  })
  let recent = false
  const change = () => (recent ? undefined : new Refusal(403, 'passkey_required'))
  answers['PATCH /people/ravi'] = change
  answers['PATCH /people/maya'] = change
  answers['POST /password/confirm'] = () => {
    recent = true
  }
  render(<People me={{ ...me, admin: true }} onChanged={async () => {}} />)
  // The second is chosen before the first is refused.
  let refuse = () => {}
  answers['PATCH /people/ravi'] = async () => {
    if (recent) return undefined
    await new Promise<void>((go) => (refuse = go))
    return new Refusal(403, 'passkey_required')
  }
  for (const name of ['ravi', 'maya']) {
    const menu = await screen.findByRole('button', { name: `Change ${name}` })
    fireEvent.keyDown(menu, { key: 'Enter' })
    fireEvent.click(await screen.findByRole('menuitem', { name: /administrator/ }))
  }
  await screen.findByText('Confirm it is you')
  refuse()
  await waitFor(() => expect(asked).toContain('PATCH /people/maya'))
  await new Promise((later) => setTimeout(later, 20))
  asked.length = 0
  fireEvent.change(screen.getByLabelText('Password'), { target: { value: 'synthetic password' } })
  fireEvent.submit(screen.getByRole('dialog').querySelector('form')!)
  await waitFor(() => {
    expect(asked).toContain('PATCH /people/ravi')
    expect(asked).toContain('PATCH /people/maya')
  })
})

test('a proof that comes late leaves the next question open', async () => {
  answers['GET /computers'] = () => ({ computers: [] })
  answers['POST /computers'] = () => new Refusal(403, 'passkey_required')
  let prove = () => {}
  answers['POST /password/confirm'] = () => new Promise<void>((go) => (prove = go))
  render(<Computers me={me} />)
  press('Connect a computer')
  fireEvent.change(await screen.findByLabelText('Password'), { target: { value: 'synthetic one' } })
  fireEvent.submit(screen.getByRole('dialog').querySelector('form')!)
  await waitFor(() => expect(asked).toContain('POST /password/confirm'))
  fireEvent.keyDown(screen.getByLabelText('Password'), { key: 'Escape' })
  await screen.findByText(/Nothing was changed/)
  press('Connect a computer')
  await screen.findByText('Confirm it is you')
  prove()
  await new Promise((later) => setTimeout(later, 20))
  expect(screen.queryByText('Confirm it is you')).not.toBeNull()
})

test('a page that cannot learn whom it acts for stops showing the last person', async () => {
  answers['GET /state'] = () => state
  answers['GET /approvals'] = () => ({ approvals: [] })
  answers['GET /channels'] = () => ({ channels: [] })
  render(<App />)
  await screen.findByRole('navigation')
  answers['GET /state'] = () => new Refusal(500, 'internal')
  act(() => void window.dispatchEvent(new Event('postquay:identity-changed')))
  await screen.findByText('The server did not answer')
  expect(screen.queryByRole('navigation')).toBeNull()
  answers['GET /state'] = () => state
  press('Try again')
  await screen.findByRole('navigation')
})

test('a sign-in whose page cannot be loaded says so', async () => {
  answers['GET /state'] = () => ({ ...state, me: null })
  render(<App />)
  await screen.findByLabelText('Password')
  answers['GET /state'] = () => new Refusal(500, 'internal')
  type('Name', 'Alex')
  type('Password', 'synthetic password')
  press('Sign in')
  await screen.findByText(/You are signed in, but the page could not be loaded/)
})

test('nothing of a person is left after a sign-out when the server does not answer', async () => {
  answers['GET /state'] = () => state
  answers['GET /approvals'] = () => ({ approvals: [] })
  answers['GET /channels'] = () => ({ channels: [] })
  answers['GET /activity'] = () => ({ activity: [] })
  history.replaceState(null, '', '/settings')
  render(<App />)
  await screen.findByRole('navigation')
  answers['GET /state'] = () => new Refusal(500, 'internal')
  press('Sign out')
  await screen.findByText('The server did not answer')
  expect(asked).toContain('POST /sign-out')
  expect(screen.queryByRole('navigation')).toBeNull()
  history.replaceState(null, '', '/')
})

test('each conversation and each page opens at its beginning', async () => {
  answers['GET /state'] = () => state
  answers['GET /approvals'] = () => ({ approvals: [] })
  answers['GET /channels'] = () => ({ channels: [channel] })
  answers['GET /channels/c1'] = () => ({ ...channel, head_seq: 2, agents: [] })
  answers['GET /channels/c1/messages'] = () => ({
    messages: [written(1, 'first words'), written(2, 'second words')],
    next_after_seq: 2,
    visible_from_seq: 1,
    head_seq: 2,
    retention_revision: 0,
    has_more: false,
  })
  answers['GET /people'] = () => ({ people: [] })
  render(<App />)
  await screen.findByText('second words')
  const pane = screen.getByRole('region', { name: 'Conversation' })
  pane.scrollTop = 500
  fireEvent.click(screen.getByRole('button', { name: /Synthetic 1/ }))
  await screen.findByText('first words')
  expect(pane.scrollTop).toBe(0)
  const main = screen.getByRole('main')
  main.scrollTop = 500
  fireEvent.click(screen.getByRole('link', { name: 'People' }))
  await screen.findByRole('heading', { name: 'People' })
  expect(main.scrollTop).toBe(0)
  history.replaceState(null, '', '/')
})

test('a late answer about a removed person asks about that person', async () => {
  answers['GET /people'] = () => ({ people: [] })
  let answer = () => {}
  answers['POST /people'] = async () => {
    await new Promise<void>((go) => (answer = go))
    return new Refusal(409, 'member_removed')
  }
  render(<People me={{ ...me, admin: true }} onChanged={async () => {}} />)
  press('Add person')
  fireEvent.change(await screen.findByLabelText('Name'), { target: { value: 'Sam' } })
  fireEvent.submit(screen.getByRole('dialog').querySelector('form')!)
  await waitFor(() => expect(asked).toContain('POST /people'))
  fireEvent.keyDown(screen.getByLabelText('Name'), { key: 'Escape' })
  await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull())
  press('Add person')
  fireEvent.change(await screen.findByLabelText('Name'), { target: { value: 'Maya' } })
  answer()
  await screen.findByRole('dialog', { name: 'Is this the same Sam?' })
  answers['POST /people'] = () => ({ link: 'https://comms.example.test/join/CODE' })
  press('Someone new')
  await screen.findByRole('dialog', { name: 'Send this link to Sam' })
  expect(sent.filter((body) => body.includes('"name":"Sam"'))).toHaveLength(2)
})

test('disabled people are not offered join or reset links and concurrent disable names them', async () => {
  answers['GET /people'] = () => ({
    people: [
      {
        account_id: 'a-off',
        handle: 'maya',
        name: 'Maya',
        role: 'member',
        state: 'disabled',
        has_computer: false,
        can_sign_in: true,
        workload: false,
      },
      {
        account_id: 'a-off-new',
        handle: 'lee',
        name: 'Lee',
        role: 'member',
        state: 'disabled',
        has_computer: false,
        can_sign_in: false,
        workload: false,
      },
      {
        account_id: 'a-on',
        handle: 'sam',
        name: 'Sam',
        role: 'member',
        state: 'active',
        has_computer: false,
        can_sign_in: true,
        workload: false,
      },
    ],
  })
  answers['POST /people/a-on/link'] = () => new Refusal(403, 'account_disabled')
  render(<People me={{ ...me, admin: true }} onChanged={async () => {}} />)
  await screen.findByText('Maya')
  fireEvent.keyDown(screen.getByRole('button', { name: 'Change Maya' }), { key: 'Enter' })
  await screen.findByRole('menuitem', { name: 'Turn on' })
  expect(screen.queryByRole('menuitem', { name: 'Make a new join link' })).toBeNull()
  expect(screen.queryByRole('menuitem', { name: 'Reset sign-in' })).toBeNull()
  fireEvent.keyDown(screen.getByRole('menu'), { key: 'Escape' })
  // Lee has neither computer nor sign-in so an active account would get "Make a new join link".
  fireEvent.keyDown(screen.getByRole('button', { name: 'Change Lee' }), { key: 'Enter' })
  await screen.findByRole('menuitem', { name: 'Turn on' })
  expect(screen.queryByRole('menuitem', { name: 'Make a new join link' })).toBeNull()
  expect(screen.queryByRole('menuitem', { name: 'Reset sign-in' })).toBeNull()
  fireEvent.keyDown(screen.getByRole('menu'), { key: 'Escape' })
  fireEvent.keyDown(screen.getByRole('button', { name: 'Change Sam' }), { key: 'Enter' })
  fireEvent.click(await screen.findByRole('menuitem', { name: 'Reset sign-in' }))
  await screen.findByText(/Sam is turned off\. Turn them on before making a link\./)
})

test('settings password dialog warns on an unencrypted connection', async () => {
  vi.stubGlobal('isSecureContext', false)
  answers['GET /passkeys'] = () => ({ passkeys: [] })
  answers['GET /activity'] = () => ({ activity: [] })
  render(<Settings me={me} state={state} onChanged={async () => {}} />)
  press('Change password')
  await screen.findByText(/This address is not encrypted/)
})

test('computers create key names a disabled workload and resets selection on reopen', async () => {
  answers['GET /computers'] = () => ({ computers: [] })
  answers['GET /keys'] = () => ({ keys: [] })
  answers['GET /people'] = () => ({
    people: [
      { account_id: 'w-ci', name: 'CI runner', state: 'active', workload: true },
    ],
  })
  answers['POST /keys'] = () => new Refusal(403, 'account_disabled')
  render(<Computers me={{ ...me, admin: true }} />)
  await screen.findByText('Script keys')
  press('Create key')
  fireEvent.change(screen.getByLabelText('What is it for?'), { target: { value: 'nightly' } })
  fireEvent.change(screen.getByLabelText('Acts as'), { target: { value: 'w-ci' } })
  fireEvent.click(screen.getByRole('button', { name: 'Create key' }))
  await screen.findByText(/CI runner is turned off\. Turn them on before making a key\./)
  // Closing and reopening resets Acts as back to me.account_id.
  fireEvent.keyDown(screen.getByRole('dialog'), { key: 'Escape' })
  press('Create key')
  expect((screen.getByLabelText('Acts as') as HTMLSelectElement).value).toBe(me.account_id)
})

test('frame resets both main and window scroll positions on route change', () => {
  const scrollTo = vi.fn()
  vi.stubGlobal('scrollTo', scrollTo)
  const { rerender } = render(
    <Frame me={me} path="/people">
      <div>People</div>
    </Frame>,
  )
  expect(scrollTo).toHaveBeenCalledWith(0, 0)
  scrollTo.mockClear()
  rerender(
    <Frame me={me} path="/computers">
      <div>Computers</div>
    </Frame>,
  )
  expect(scrollTo).toHaveBeenCalledWith(0, 0)
})

test('passkey re-authentication account_disabled is not misattributed to active target', async () => {
  vi.stubGlobal('PublicKeyCredential', {})
  vi.stubGlobal('navigator', {
    credentials: {
      get: vi.fn(async () => ({
        id: 'cred-1',
        rawId: new Uint8Array([1, 2]).buffer,
        type: 'public-key',
        response: {
          authenticatorData: new Uint8Array([3]).buffer,
          clientDataJSON: new Uint8Array([4]).buffer,
          signature: new Uint8Array([5]).buffer,
        },
      })),
    },
  })
  const passkeyAdmin: Me = { ...me, admin: true, has_password: false }
  answers['GET /people'] = () => ({
    people: [
      {
        account_id: 'a-on',
        handle: 'sam',
        name: 'Sam',
        role: 'member',
        state: 'active',
        has_computer: true,
        can_sign_in: true,
        workload: false,
      },
      {
        account_id: 'w-ci',
        name: 'CI runner',
        state: 'active',
        workload: true,
      },
    ],
  })
  answers['POST /people/a-on/link'] = () => new Refusal(403, 'passkey_required')
  answers['POST /sign-in/start'] = () => ({ challenge: 'AQID', site: 'localhost' })
  answers['POST /sign-in'] = () => new Refusal(403, 'account_disabled')
  const { unmount } = render(<People me={passkeyAdmin} onChanged={async () => {}} />)
  await screen.findByText('Sam')
  fireEvent.keyDown(screen.getByRole('button', { name: 'Change Sam' }), { key: 'Enter' })
  fireEvent.click(await screen.findByRole('menuitem', { name: 'Reset sign-in' }))
  await screen.findByText(/Your access is turned off\. Ask an administrator\./)
  expect(screen.queryByText(/Sam is turned off/)).toBeNull()
  unmount()

  answers['GET /computers'] = () => ({ computers: [] })
  answers['GET /keys'] = () => ({ keys: [] })
  answers['POST /keys'] = () => new Refusal(403, 'passkey_required')
  render(<Computers me={passkeyAdmin} />)
  await screen.findByText('Script keys')
  press('Create key')
  fireEvent.change(screen.getByLabelText('What is it for?'), { target: { value: 'nightly' } })
  fireEvent.change(screen.getByLabelText('Acts as'), { target: { value: 'w-ci' } })
  fireEvent.click(screen.getByRole('button', { name: 'Create key' }))
  await screen.findByText(/Your access is turned off\. Ask an administrator\./)
  expect(screen.queryByText(/CI runner is turned off/)).toBeNull()
})

test('people page shows administrator privilege for workload accounts (WT38-01)', async () => {
  answers['GET /people'] = () => ({
    people: [
      {
        account_id: 'w-admin',
        handle: 'ci-admin',
        name: 'CI admin',
        role: 'admin',
        state: 'active',
        has_computer: true,
        can_sign_in: false,
        workload: true,
      },
      {
        account_id: 'w-member',
        handle: 'ci-bot',
        name: 'CI bot',
        role: 'member',
        state: 'active',
        has_computer: true,
        can_sign_in: false,
        workload: true,
      },
    ],
  })
  render(<People me={me} onChanged={async () => {}} />)
  await screen.findByText('CI admin')
  expect(screen.getByText('Workload administrator')).toBeTruthy()
  expect(screen.getByText('Workload')).toBeTruthy()
})

test('Computers and Settings Activity strip Unicode bidi controls from computer labels', async () => {
  const me: Me = {
    account_id: 'a',
    handle: 'alex',
    name: 'Alex',
    organisation_id: 'o',
    organisation: 'Acme',
    admin: true,
    can_change: true,
    has_passkey: true,
    has_password: true,
  }
  const serverState = {
    needs_setup: false,
    passkeys_work: true,
    address: location.origin,
    address_is_set: true,
    version: '0.1.0',
    me,
  }
  answers['GET /computers'] = () => ({
    computers: [
      {
        device_id: 'd-bidi',
        name: 'laptop\u202etxt',
        person: 'Alex',
        mine: true,
        platform: 'linux',
        last_seen_at: '2026-01-01T00:00:00Z',
      },
    ],
  })
  answers['GET /keys'] = () => ({ keys: [] })
  answers['GET /people'] = () => ({ people: [] })
  answers['GET /passkeys'] = () => ({ passkeys: [] })
  answers['GET /activity'] = () => ({
    activity: [
      {
        action: 'device_grant',
        actor: 'Alex',
        person: 'Alex',
        computer: 'box\u2066spoof',
        at: '2026-01-01T00:00:00Z',
      },
    ],
  })
  const first = render(<Computers me={me} />)
  await screen.findByText('laptoptxt')
  expect(screen.queryByText(/laptop\u202etxt/)).toBeNull()
  first.unmount()

  render(<Settings me={me} state={serverState} onChanged={async () => {}} />)
  await screen.findByText(/connected boxspoof/)
  expect(screen.queryByText(/box\u2066spoof/)).toBeNull()
})

test('WT47-001: script key, passkey, person, org, and attribution labels strip bidi controls', async () => {
  const me: Me = {
    account_id: 'a',
    handle: 'alex',
    name: 'Alex\u202eAdmin',
    organisation_id: 'o',
    organisation: 'Acme\u2066Corp',
    admin: true,
    can_change: true,
    has_passkey: true,
    has_password: true,
  }
  const serverState = {
    needs_setup: false,
    passkeys_work: true,
    address: location.origin,
    address_is_set: true,
    version: '0.1.0',
    me,
  }
  answers['GET /computers'] = () => ({ computers: [] })
  answers['GET /keys'] = () => ({
    keys: [
      {
        key_id: 'k-bidi',
        person: 'Bot\u202eOwner',
        label: 'build\u202etxt',
        created_at: '2026-01-01T00:00:00Z',
        expires_at: '2027-01-01T00:00:00Z',
        last_used_at: null,
      },
    ],
  })
  answers['GET /people'] = () => ({
    people: [
      {
        account_id: 'p-bidi',
        handle: 'sam',
        name: 'Sam\u202eLee',
        role: 'member',
        state: 'active',
        has_computer: false,
        can_sign_in: false,
        workload: false,
      },
      {
        account_id: 'w-bidi',
        handle: 'bot',
        name: 'Build\u202eBot',
        role: 'member',
        state: 'active',
        has_computer: false,
        can_sign_in: false,
        workload: true,
      },
    ],
  })
  answers['GET /passkeys'] = () => ({
    passkeys: [
      {
        passkey_id: 'pk-bidi',
        label: 'Key\u202efob',
        created_at: '2026-01-01T00:00:00Z',
        last_used_at: null,
      },
    ],
  })
  answers['GET /activity'] = () => ({
    activity: [
      {
        action: 'member_add',
        actor: 'Boss\u202eOne',
        person: 'New\u2066Hire',
        computer: null,
        at: '2026-01-01T00:00:00Z',
      },
    ],
  })
  answers['GET /channels'] = () => ({
    channels: [
      {
        channel_id: 'c-bidi',
        name: 'ops',
        display_name: 'ops',
        phase: 'open',
        role: 'admin',
        visibility: 'private',
      },
    ],
  })
  answers['GET /channels/c-bidi'] = () => ({
    channel_id: 'c-bidi',
    name: 'ops',
    display_name: 'ops',
    phase: 'open',
    role: 'admin',
    visibility: 'private',
    head_seq: 1,
    agents: [
      {
        name: 'agent-1',
        person: 'Roster\u202eOwner',
        state: 'active',
      },
    ],
  })
  answers['GET /channels/c-bidi/messages'] = () => ({
    messages: [
      {
        message_id: 'm-1',
        seq: 1,
        thread_id: 'm-1',
        parent_id: null,
        sender_agent_id: 'ag-1',
        sender: 'agent-1',
        recipient: null,
        kind: 'question',
        subject: 'Hello',
        body: 'World',
        created_at: '2026-01-01T00:00:00Z',
        retired: false,
        attribution: {
          agent: 'agent-1',
          username: 'Sender\u202eName',
          hostname: 'host\u2066box',
        },
        attachments: [],
      },
    ],
    next_after_seq: 1,
    has_more: false,
    visible_from_seq: 1,
    head_seq: 1,
    retention_revision: 0,
  })
  answers['GET /approvals'] = () => ({ approvals: [] })
  answers['POST /invite'] = () => ({
    purpose: 'person',
    name: 'Invitee\u202eOne',
    handle: 'invitee',
    organisation: 'Invite\u2066Org',
    connects: true,
    adds_passkey: true,
    expires_at: '2027-01-01T00:00:00Z',
  })
  answers['POST /sign-in/password'] = () => ({
    organisations: [
      { organisation_id: 'o-1', name: 'Picker\u202eOrg' },
      { organisation_id: 'o-2', name: 'Other\u2066Org' },
    ],
  })
  answers['POST /keys'] = () => new Refusal(403, 'account_disabled')

  // TESTA48-001: Frame renders stripped me.organisation and me.name.
  const v0 = render(
    <Frame me={me} path="/">
      <div>Body</div>
    </Frame>,
  )
  expect(screen.getByText('AcmeCorp')).toBeTruthy()
  expect(screen.getByText('Signed in as AlexAdmin')).toBeTruthy()
  expect(screen.queryByText(/Acme\u2066Corp/)).toBeNull()
  expect(screen.queryByText(/Alex\u202eAdmin/)).toBeNull()
  v0.unmount()

  // WT48-001 / 4SS48-001: SignedIn cross-tab switch banner strips me.name and me.organisation.
  const vBanner = render(
    <SignedIn me={me} state={serverState} path="/settings" switched={true} onChanged={async () => {}} />,
  )
  await screen.findByText(/You are now AlexAdmin at AcmeCorp\./)
  expect(screen.queryByText(/Alex\u202eAdmin/)).toBeNull()
  expect(screen.queryByText(/Acme\u2066Corp/)).toBeNull()
  vBanner.unmount()

  // Computers: key label, owner, workload Acts-as <option>, and disabled-account error.
  const v1 = render(<Computers me={me} />)
  await screen.findByText('buildtxt')
  await screen.findByText(/BotOwner/)
  expect(screen.queryByText(/build\u202etxt/)).toBeNull()
  fireEvent.click(screen.getByRole('button', { name: 'Create key' }))
  const actsAs = await screen.findByLabelText('Acts as')
  expect(actsAs.textContent).toContain('AlexAdmin')
  expect(actsAs.textContent).toContain('BuildBot')
  expect(actsAs.textContent).not.toContain('\u202e')
  fireEvent.change(screen.getByLabelText('What is it for?'), { target: { value: 'nightly' } })
  fireEvent.change(actsAs, { target: { value: 'w-bidi' } })
  const submitButtons = screen.getAllByRole('button', { name: 'Create key' })
  fireEvent.click(submitButtons[submitButtons.length - 1]!)
  await screen.findByText(/BuildBot is turned off\./)
  expect(screen.queryByText(/Build\u202eBot/)).toBeNull()
  v1.unmount()

  const v2 = render(<People me={me} onChanged={async () => {}} />)
  await screen.findByText('SamLee')
  expect(screen.queryByText(/Sam\u202eLee/)).toBeNull()
  v2.unmount()

  const v3 = render(<Settings me={me} state={serverState} onChanged={async () => {}} />)
  await screen.findByText('Keyfob')
  await screen.findByText('BossOne')
  await screen.findByText(/added NewHire/)
  expect(screen.queryByText(/Key\u202efob/)).toBeNull()
  v3.unmount()

  // Channels: active agents roster and message attribution strip bidi controls.
  window.history.replaceState(null, '', '/channels/c-bidi')
  const v4 = render(<Channels channelId="c-bidi" />)
  await screen.findByText(/agent-1 \(RosterOwner\)/)
  const threadBtn = await screen.findByRole('button', { name: /Hello/ })
  expect(asked).toContain('GET /channels/c-bidi/messages?after_seq=0')
  expect(asked.some((req) => req.includes('NaN') || req.includes('undefined'))).toBe(false)
  expect(screen.queryByText(/Roster\u202eOwner/)).toBeNull()
  fireEvent.click(threadBtn)
  await screen.findByText(/SenderName on hostbox/)
  expect(screen.queryByText(/Sender\u202eName/)).toBeNull()
  v4.unmount()

  // Welcome Join: heading strips invite.name and invite.organisation.
  const v5 = render(<Join code="bidi-code" state={serverState} onSignedIn={async () => {}} />)
  await screen.findByRole('heading', { name: 'InviteeOne, join InviteOrg' })
  expect(screen.queryByText(/Invitee\u202eOne/)).toBeNull()
  expect(screen.queryByText(/Invite\u2066Org/)).toBeNull()
  v5.unmount()

  // Welcome SignIn: multi-organisation picker strips entry.name.
  const v6 = render(<SignIn state={serverState} onSignedIn={async () => {}} />)
  fireEvent.change(screen.getByLabelText('Name'), { target: { value: 'alex' } })
  fireEvent.change(screen.getByLabelText('Password'), { target: { value: 'a synthetic pass phrase' } })
  fireEvent.click(screen.getByRole('button', { name: 'Sign in' }))
  await screen.findByRole('button', { name: 'PickerOrg' })
  await screen.findByRole('button', { name: 'OtherOrg' })
  expect(screen.queryByText(/Picker\u202eOrg/)).toBeNull()
  expect(screen.queryByText(/Other\u2066Org/)).toBeNull()
  v6.unmount()
})


test.each([
  ['Approve', 'approved', 'Approved'],
  ['Reject', 'rejected', 'Rejected'],
] as const)('action review binds the chosen result to fresh password proof', async (choice, result, status) => {
  answers['GET /action-approvals/fixture'] = () => ({
    request: {
      project: 'synthetic fleet',
      role: 'build',
      action_class: 'deployment',
      target: 'fixture',
      scope: 'production',
      artifact_digest: 'a'.repeat(64),
      reason: 'Synthetic approval fixture',
      expires_at: '2001-01-01T00:00:00Z',
    },
    expired: false,
    decision: null,
  })
  answers['POST /action-approvals/fixture'] = () => ({ result })
  render(<ActionApprove id="fixture" me={me} state={state} />)
  await screen.findByText('production')
  expect(screen.queryByLabelText('Your password')).toBeNull()
  fireEvent.click(screen.getByRole('radio', { name: choice }))
  fireEvent.change(await screen.findByLabelText('Your password'), {
    target: { value: 'discarded fixture proof' },
  })
  press('Cancel decision')
  expect(screen.queryByLabelText('Your password')).toBeNull()
  expect(document.activeElement).toBe(screen.getByRole('radio', { name: 'Approve' }))
  expect(asked).not.toContain('POST /action-approvals/fixture')
  fireEvent.click(screen.getByRole('radio', { name: choice }))
  expect(screen.getByLabelText<HTMLInputElement>('Your password').value).toBe('')
  fireEvent.change(await screen.findByLabelText('Your password'), {
    target: { value: 'synthetic password' },
  })
  press(choice)
  expect((await screen.findByRole('status')).textContent).toBe(status)
  expect(JSON.parse(sent.at(-1)!)).toEqual({
    decision: result,
    proof: { password: 'synthetic password' },
  })
})


test('fleet cockpit exposes scoped controls and preserves guardrails in the send form', async () => {
  const project = {
    project: 'fixture',
    can_manage: true,
    can_send: true,
    coordinator: { role: 'lead', status: 'offline', coordinator_revision: 2, offline_since: null },
    deputies: ['build'],
    roles: [{
      role: 'build', status: 'building', machine_name: 'fixture\u202e-host', harness: 'codex',
      repo: 'app', branch: 'feature', last_heartbeat_utc: '2026-01-01T00:00:00Z',
      resume_command: 'postquay run codex', job: { label: 'Build fixture', stage: 'Test', percent: 60 },
    }],
    topics: ['release'],
    approvals: [{ request_id: 'approval-1', role: 'build', action_class: 'deploy', target: 'fixture target', scope: 'staging' }],
    decisions: { project: [{ decision_id: 'd1', decision: 'Keep the fixture.' }], channel: [] },
    locks: [{ key: 'branch:main', holder_role: 'build', status: 'held' }],
  }
  answers['GET /fleet'] = () => ({ projects: ['fixture'] })
  answers['GET /fleet/fixture'] = () => project
  answers['POST /fleet/fixture/promote'] = () => ({})
  answers['POST /fleet/fixture/instruction-preview'] = () => ({
    project: 'fixture', audience: ['build'], mailboxes: 1, scope: {kind:'roles',names:['build']},
    subject: '', body: 'Synthetic reminder', confirmation: { proof: 'synthetic-preview', expires_at: 30 },
  })
  answers['POST /fleet/fixture/instruction-confirm'] = () => ({
    project: 'fixture', audience: ['build'], sent: 1, message_ids: ['receipt-1'],
  })
  answers['GET /fleet/fixture/search'] = () => ({ hits: [{kind:'message', id:'m1', title:'Fixture thread', snippet:'The fixture was found.', channel_id:'c1'}] })
  render(<Fleet me={me} />)
  await screen.findByText('fixture-host')
  expect(screen.getByText('Build fixture · Test')).toBeTruthy()
  expect(screen.getByRole('button', { name: 'Copy resume command for build' })).toBeTruthy()
  expect(screen.getByRole('link', { name: 'deploy · fixture target' }).getAttribute('href')).toBe('/action-approval/approval-1')
  expect(screen.getByText('Keep the fixture.')).toBeTruthy()
  expect(screen.getByText('branch:main')).toBeTruthy()
  press('Promote build')
  await waitFor(() => expect(asked).toContain('POST /fleet/fixture/promote'))
  expect(JSON.parse(sent[0]!)).toEqual({ role: 'build', expected_revision: 2 })

  fireEvent.click(screen.getByRole('checkbox', { name: 'build' }))
  const body = screen.getByLabelText('Instruction message')
  fireEvent.change(body, { target: { value: `AKIA${'T'.repeat(16)}` } })
  press('Preview instruction')
  await screen.findByText('Remove sensitive content before previewing.')
  expect(asked).not.toContain('POST /fleet/fixture/instruction-preview')
  fireEvent.change(body, { target: { value: 'Synthetic reminder' } })
  press('Preview instruction')
  expect(await screen.findByText('Audience (1 mailbox) · build')).toBeTruthy()
  expect(asked).not.toContain('POST /fleet/fixture/instruction-confirm')
  expect(document.activeElement).toBe(screen.getByRole('heading', { name: 'Review the instruction' }))
  press('Back to edit')
  expect(asked).not.toContain('POST /fleet/fixture/instruction-confirm')
  expect(document.activeElement).toBe(screen.getByLabelText('Instruction message'))
  press('Preview instruction')
  await screen.findByText('Audience (1 mailbox) · build')
  const confirmed = answers['POST /fleet/fixture/instruction-confirm']!
  answers['POST /fleet/fixture/instruction-confirm'] = () => new Refusal(409, 'stale_preview')
  press('Confirm and send')
  await screen.findByText('The preview expired or the audience changed. Review a new preview before sending.')
  const restored = screen.getByLabelText<HTMLTextAreaElement>('Instruction message')
  expect(document.activeElement).toBe(restored)
  expect(restored.value).toBe('Synthetic reminder')
  answers['POST /fleet/fixture/instruction-confirm'] = confirmed
  press('Preview instruction')
  await screen.findByText('Audience (1 mailbox) · build')
  press('Confirm and send')
  await screen.findByText('Sent to 1 mailbox · build')
  expect(JSON.parse(sent.at(-1)!)).toMatchObject({
    request: { destination: { kind: 'roles', names: ['build'] }, body: 'Synthetic reminder' },
    confirmation: { proof: 'synthetic-preview' },
  })
  fireEvent.change(screen.getByRole('textbox', { name: 'Search fleet history' }), { target: { value: 'fixture' } })
  press('Search')
  expect((await screen.findByRole('link', { name: 'Fixture thread' })).getAttribute('href')).toBe('/channels/c1')
  await isAccessible()
  cleanup()
  render(<Fleet me={{ ...me, can_change: false }} />)
  await screen.findByText('fixture-host')
  expect(screen.queryByRole('button', { name: 'Promote build' })).toBeNull()
  expect(screen.queryByRole('button', { name: 'Preview instruction' })).toBeNull()
  expect(screen.getByRole('button', { name: 'Search' })).toBeTruthy()
})

test('coordinator chat keeps an uncertain request and shows real acknowledgement and reply', async () => {
  history.replaceState(null, '', '/fleet/fixture')
  const time = '2026-01-01T00:00:00Z'
  const project = {
    project: 'fixture', observed_at: time, can_manage: true, can_send: true,
    coordinator: { role: 'lead', status: 'offline', coordinator_revision: 2, offline_since: time },
    roles: [], topics: [], deputies: [], approvals: [], locks: [],
    decisions: { project: [], channel: [] },
  }
  const request = {
    request_id: 'request-1', author: { name: 'Operator' }, subject: 'Project status',
    body: 'What is the current project status? Include blockers and work that needs an operator.',
    saved_at: time, state: 'saved',
  }
  let delivered = false
  answers['GET /state'] = () => state
  answers['GET /fleet'] = () => ({ projects: ['fixture', 'other'] })
  answers['GET /fleet/fixture'] = () => project
  answers['GET /fleet/other'] = () => ({ ...project, project: 'other', coordinator: { ...project.coordinator, role: 'other-lead' } })
  answers['GET /fleet/other/conversation'] = () => ({ requests: [], has_more: false })
  answers['GET /fleet/fixture/conversation'] = () => ({
    requests: delivered ? [{
      ...request, state: 'replied',
      acknowledged: { author: { name: 'Previous lead', role: 'lead' }, recorded_at: time, body: '' },
      reply: { author: { name: 'Current member\u202e', role: 'deputy' }, recorded_at: time, body: 'Fixture is blocked on a review.' },
    }] : [request],
    has_more: false,
  })
  answers['POST /fleet/fixture/conversation'] = () => {
    if (!delivered) {
      delivered = true
      throw new TypeError('connection dropped after commit')
    }
    return { request, replayed: true }
  }
  render(<App />)
  fireEvent.click(await screen.findByRole('button', { name: 'Chat with coordinator' }))
  const composer = screen.getByRole('textbox', { name: 'Message to the project coordinator' }) as HTMLTextAreaElement
  expect(document.activeElement).toBe(composer)
  expect(await screen.findByText('Waiting for coordinator')).toBeTruthy()
  fireEvent.change(composer, { target: { value: `AKIA${'Q'.repeat(16)}` } })
  expect(screen.getByRole<HTMLButtonElement>('button', { name: 'Send to coordinator' }).disabled).toBe(true)
  expect(asked).not.toContain('POST /fleet/fixture/conversation')
  fireEvent.change(composer, { target: { value: '' } })
  press('Ask for status')
  expect(await screen.findByRole('button', { name: 'Retry request' })).toBeTruthy()
  expect(composer.readOnly).toBe(true)
  expect(composer.value).toBe(request.body)
  press('Hide coordinator chat')
  press('Chat with coordinator')
  expect(composer.value).toBe(request.body)
  fireEvent.change(screen.getByRole('combobox', { name: 'Switch project' }), { target: { value: 'other' } })
  fireEvent.click(await screen.findByRole('button', { name: 'Chat with coordinator' }))
  const other = screen.getByRole<HTMLTextAreaElement>('textbox', { name: 'Message to the project coordinator' })
  expect(other.value).toBe('')
  expect(screen.getByText('other · other-lead · offline')).toBeTruthy()
  fireEvent.change(other, { target: { value: 'Draft for the other coordinator' } })
  fireEvent.change(await screen.findByRole('combobox', { name: 'Switch project' }), { target: { value: 'fixture' } })
  fireEvent.click(await screen.findByRole('button', { name: 'Chat with coordinator' }))
  expect(screen.getByRole<HTMLTextAreaElement>('textbox', { name: 'Message to the project coordinator' }).value).toBe(request.body)
  press('Retry request')
  expect(await screen.findByText('Fixture is blocked on a review.')).toBeTruthy()
  expect(screen.getByText('Acknowledged by Previous lead (lead)', { exact: false })).toBeTruthy()
  expect(screen.getByText('Reply from Current member (deputy)', { exact: false })).toBeTruthy()
  expect(JSON.parse(sent[0]!)).toEqual(JSON.parse(sent[1]!))
  expect(screen.getByText('from fleet records.', { exact: false })).toBeTruthy()
  await isAccessible()
})

test('project navigation opens channel review evidence and returns to the selected project', async () => {
  history.replaceState(null, '', '/fleet/selected')
  answers['GET /state'] = () => state
  answers['GET /fleet'] = () => ({ projects: ['other', 'selected'] })
  answers['GET /fleet/selected'] = () => ({
    project: 'selected', default_channel: { channel_id: 'c1', agent: 'fixture-role' },
    can_manage: true, can_send: true, coordinator: null, roles: [], topics: [],
    deputies: [], approvals: [], locks: [], decisions: { project: [], channel: [] },
  })
  answers['GET /channels'] = () => ({ channels: [channel] })
  answers['GET /channels/c1'] = () => ({
    ...channel, agents: [], head_seq: 0,
    reviews: [{
      review_id: 'project-review', repository: 'Selected repository', pass: 1,
      base: 'a'.repeat(40), head: 'b'.repeat(40), status: 'review_requested',
    }],
  })
  answers['GET /channels/c1/messages'] = () => ({
    messages: [], next_after_seq: 0, visible_from_seq: 1,
    head_seq: 0, retention_revision: 0, has_more: false,
  })
  render(<App />)
  expect(await screen.findByRole('heading', { name: 'selected', level: 1 })).toBeTruthy()
  expect((await screen.findByRole<HTMLSelectElement>('combobox', { name: 'Switch project' })).value).toBe('selected')
  expect(await screen.findByRole('navigation', { name: 'Project navigation' })).toBeTruthy()
  fireEvent.click(screen.getByRole('link', { name: 'Review evidence' }))
  const reviews = await screen.findByRole('heading', { name: 'Reviews' })
  expect(document.activeElement).toBe(reviews)
  expect(location.pathname + location.hash).toBe('/channels/c1#channel-reviews')
  history.back()
  expect(await screen.findByRole('heading', { name: 'selected', level: 1 })).toBeTruthy()
  expect((await screen.findByRole<HTMLSelectElement>('combobox', { name: 'Switch project' })).value).toBe('selected')
})
