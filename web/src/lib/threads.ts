import type { Message } from './api'

export type ThreadState =
  'Waiting' | 'Seen' | 'Needs detail' | 'Blocked' | 'Answered' | 'Resolved' | 'Note'

export interface Thread {
  id: string
  subject: string
  messages: Message[]
  state: ThreadState
  latest: string
}

/** Put two readings of a channel together. The later reading of a message wins. */
export function mergeMessages(before: Message[], found: Message[]): Message[] {
  const all = new Map(before.map((message) => [message.message_id, message]))
  for (const message of found) all.set(message.message_id, message)
  return [...all.values()].sort((a, b) => a.seq - b.seq)
}

/** The same rules as `derive_state` in src/threads.rs, in reader's words. */
export function stateOf(messages: Message[]): ThreadState {
  const first = messages[0]
  if (!first || first.kind !== 'question') return 'Note'
  const asker = first.sender_agent_id
  let clarification = -1
  let answer = -1
  let seen = false
  let status = ''
  for (const [index, message] of messages.entries()) {
    const byAsker = message.sender_agent_id === asker
    if (message.kind === 'resolution') return 'Resolved'
    if (message.kind === 'status') status = message.subject
    if (message.kind === 'clarification') clarification = index
    if (message.kind === 'answer' && !byAsker) answer = index
    if (message.kind === 'ack' && !byAsker) seen = true
  }
  if (status === 'blocked') return 'Blocked'
  if (answer > clarification) return 'Answered'
  if (clarification >= 0) return 'Needs detail'
  return seen ? 'Seen' : 'Waiting'
}

/** Group messages by conversation, most recent conversation first. */
export function groupThreads(messages: Message[]): Thread[] {
  const groups = new Map<string, Message[]>()
  for (const message of messages) {
    const group = groups.get(message.thread_id)
    if (group) group.push(message)
    else groups.set(message.thread_id, [message])
  }
  return [...groups]
    .map(([id, group]) => {
      const last = group[group.length - 1]!
      // A note on its own is named by its own subject. A status inside a
      // conversation is not: its subject is a marker such as "blocked".
      const titled = group.find(
        (message) => message.subject && (message.kind !== 'status' || message.message_id === id),
      )
      return {
        id,
        subject: titled?.subject ?? (group[0]!.retired ? 'Deleted conversation' : 'No subject'),
        messages: group,
        state: stateOf(group),
        latest: last.created_at,
      }
    })
    .sort((a, b) => b.messages[b.messages.length - 1]!.seq - a.messages[a.messages.length - 1]!.seq)
}
