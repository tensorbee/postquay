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
  if (!first) return 'Note'
  // Someone who joined later cannot read how the conversation began. What they
  // can read still says whether it was answered or resolved.
  const joinedLater = first.message_id !== first.thread_id
  if (!joinedLater && first.kind !== 'question') return 'Note'
  const asker = joinedLater ? undefined : first.sender_agent_id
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
  if (seen) return 'Seen'
  return joinedLater ? 'Note' : 'Waiting'
}

/** Conversations in `found` whose first message is missing, unless read before. */
export function threadsWithoutStart(found: Message[], known: Set<string>): string[] {
  const starts = new Set(found.map((message) => message.message_id))
  const threads = new Set(found.map((message) => message.thread_id))
  return [...threads].filter((thread) => !known.has(thread) && !starts.has(thread))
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

/** Do `work` for each item, at most `limit` at once. The results keep the order. */
export async function inBatches<T, R>(
  items: T[],
  limit: number,
  work: (item: T) => Promise<R>,
): Promise<R[]> {
  const results = new Array<R>(items.length)
  let next = 0
  const worker = async () => {
    while (next < items.length) {
      const index = next++
      results[index] = await work(items[index]!)
    }
  }
  await Promise.all(Array.from({ length: Math.min(limit, items.length) }, worker))
  return results
}

/**
 * Run `work` when asked, never twice at once. However often it is asked for in
 * the meantime, it runs one more time, which finds all that happened.
 */
export function coalesced(work: () => Promise<void>): () => void {
  let running = false
  let again = false
  const start = async () => {
    running = true
    try {
      do {
        again = false
        await work()
      } while (again)
    } finally {
      running = false
    }
  }
  return () => {
    if (running) again = true
    else void start()
  }
}
