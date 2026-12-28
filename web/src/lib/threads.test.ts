import { describe, expect, it } from 'vitest'
import type { Message } from './api'
import { groupThreads, mergeMessages, stateOf, threadsWithoutStart } from './threads'

let seq = 0
function message(kind: string, sender: string, extra: Partial<Message> = {}): Message {
  seq += 1
  return {
    seq,
    message_id: `m${seq}`,
    thread_id: 't1',
    sender_agent_id: sender,
    sender,
    recipient: null,
    kind,
    subject: kind === 'question' ? 'Rename the price field?' : '',
    body: '',
    created_at: '2026-01-01T00:00:00Z',
    attribution: { agent: 'synthetic', username: 'sam', hostname: 'laptop' },
    attachments: [],
    ...extra,
  }
}

describe('stateOf', () => {
  const question = message('question', 'api', { message_id: 't1' })
  it.each([
    [[question], 'Waiting'],
    [[question, message('ack', 'web')], 'Seen'],
    [[question, message('clarification', 'web')], 'Needs detail'],
    [[question, message('clarification', 'web'), message('answer', 'web')], 'Answered'],
    [[question, message('answer', 'web'), message('clarification', 'api')], 'Needs detail'],
    [[question, message('answer', 'api')], 'Waiting'],
    [[question, message('status', 'web', { subject: 'blocked' })], 'Blocked'],
    [[question, message('answer', 'web'), message('resolution', 'api')], 'Resolved'],
    [[message('status', 'web')], 'Note'],
    // The question was sent before this person joined.
    [[message('answer', 'web')], 'Answered'],
    [[message('answer', 'web'), message('resolution', 'api')], 'Resolved'],
    [[message('status', 'web', { subject: 'blocked' })], 'Blocked'],
    [[message('clarification', 'web')], 'Needs detail'],
  ])('derives %#', (messages, expected) => {
    expect(stateOf(messages)).toBe(expected)
  })
})

describe('groupThreads', () => {
  it('puts the conversation with the newest message first', () => {
    const threads = groupThreads([
      message('question', 'api', { thread_id: 'old' }),
      message('question', 'api', { thread_id: 'new', subject: 'Second' }),
      message('answer', 'web', { thread_id: 'old' }),
    ])
    expect(threads.map((thread) => thread.id)).toEqual(['old', 'new'])
    expect(threads[0]!.subject).toBe('Rename the price field?')
  })
})

describe('mergeMessages', () => {
  it('keeps one copy of each message, the later one, in order', () => {
    const first = message('question', 'api', { body: 'text' })
    const second = message('answer', 'web')
    const deleted = { ...first, body: '', retired: true }
    expect(mergeMessages([first], [second, deleted])).toEqual([deleted, second])
    expect(mergeMessages([second], [first])).toEqual([first, second])
  })
})

it('names a note by its own subject, and a conversation never by a status marker', () => {
  const note = message('status', 'api', { message_id: 'n', thread_id: 'n', subject: 'Deployed' })
  expect(groupThreads([note])[0]!.subject).toBe('Deployed')
  const later = message('status', 'api', { thread_id: 'gone', subject: 'blocked' })
  expect(groupThreads([later])[0]!.subject).toBe('No subject')
})

it('finds the conversations that began before the messages on the page', () => {
  const found = [
    message('question', 'api', { message_id: 'a', thread_id: 'a' }),
    message('answer', 'web', { thread_id: 'a' }),
    message('answer', 'web', { thread_id: 'b' }),
    message('resolution', 'api', { thread_id: 'b' }),
    message('answer', 'web', { thread_id: 'c' }),
  ]
  expect(threadsWithoutStart(found, new Set(['c']))).toEqual(['b'])
})
