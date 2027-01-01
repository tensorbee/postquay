import {
  type RefObject,
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
} from 'react'
import { Link } from '@/components/link'
import { ChannelOperations } from '@/components/channel-operations'
import { SharedTasks } from '@/components/shared-tasks'
import { ReviewEvidence } from '@/components/review-evidence'
import { Button } from '@/components/ui/button'
import { Page } from '@/components/layout'
import { Problem } from '@/components/ui/field'
import {
  api,
  ApiError,
  isWithdrawn,
  messageOf,
  useData,
  type Channel,
  type ChannelDetail,
  type Message,
  type MessagePage,
  type ReviewQueueEntry,
} from '@/lib/api'
import { useLive } from '@/lib/live'
import { useTitle } from '@/lib/router'
import { stripBidi } from '@/lib/utils'
import {
  coalesced,
  groupThreads,
  inBatches,
  mergeMessages,
  threadsWithoutStart,
  type Thread,
} from '@/lib/threads'
import { ago, clock, cn, fileName, fileSize } from '@/lib/utils'

const WINDOW = 200
/** Conversations whose beginning is fetched at the same time. */
const THREADS_AT_ONCE = 4

/** Messages were deleted while they were being read, page by page. */
class Trimmed extends Error {}

/** Load the newest messages, follow new ones, and page backwards on request. */
function useMessages(channel: ChannelDetail | undefined) {
  const [messages, setMessages] = useState<Message[]>([])
  const [range, setRange] = useState({ from: 0, floor: 1 })
  const [error, setError] = useState<string>()
  const [busy, setBusy] = useState(false)
  const [ready, setReady] = useState(false)
  // Where the next reading starts, and the oldest place already shown.
  const next = useRef(0)
  const from = useRef(0)
  const revision = useRef(0)
  /** Whether the newest messages of this channel were loaded once. */
  const loaded = useRef(false)
  const id = channel?.channel_id

  // One reading at a time, so two answers can never arrive in the wrong order.
  const queue = useRef(Promise.resolve())
  const inTurn = useCallback((work: () => Promise<void>) => {
    queue.current = queue.current.then(work).then(
      () => setError(undefined),
      (cause) => {
        setError(messageOf(cause))
        if (isWithdrawn(cause)) setMessages([])
      },
    )
    return queue.current
  }, [])

  // Set once the person went to another channel. What is still being read for
  // this one stops at its next page.
  const left = useRef(false)
  useEffect(() => {
    left.current = false
    return () => {
      left.current = true
    }
  }, [])

  // All pages must be from before a deletion or all from after it. A mixture
  // would keep the deleted text and look up to date.
  const readPages = useCallback(
    async (channelId: string, after: number, until = Infinity, thread = '', revision?: number) => {
      const found: Message[] = []
      for (;;) {
        if (left.current) throw new Error('This channel is no longer shown.')
        const page = await api<MessagePage>(
          'GET',
          `/channels/${channelId}/messages?after_seq=${after}${thread && `&thread_id=${thread}`}`,
        )
        revision ??= page.retention_revision
        if (page.retention_revision !== revision) throw new Trimmed()
        found.push(...page.messages.filter((message) => message.seq <= until))
        after = page.next_after_seq
        if (!page.has_more || after >= until) {
          return { found, after, floor: page.visible_from_seq, revision }
        }
      }
    },
    [],
  )

  // Conversations read from their first message. A long one may have started
  // before the messages on the page, and its question gives it title and state.
  const whole = useRef(new Set<string>())
  const read = useCallback(
    async (channelId: string, after: number, until = Infinity) => {
      for (;;) {
        try {
          const reading = await readPages(channelId, after, until)
          const started = threadsWithoutStart(reading.found, whole.current)
          const rest = await inBatches(started, THREADS_AT_ONCE, (thread) =>
            readPages(channelId, 0, Infinity, thread, reading.revision).then(
              ({ found }) => found,
              (cause) => {
                if (cause instanceof ApiError && cause.code === 'content_unavailable') return []
                throw cause
              },
            ),
          )
          for (const message of reading.found) whole.current.add(message.thread_id)
          return { ...reading, found: mergeMessages(rest.flat(), reading.found) }
        } catch (cause) {
          if (!(cause instanceof Trimmed)) throw cause
        }
      }
    },
    [readPages],
  )

  const load = useCallback(
    async (channelId: string, wanted: () => boolean = () => true) => {
      const start = from.current
      whole.current.clear()
      const reading = await read(channelId, start)
      if (!wanted()) return
      loaded.current = true
      setReady(true)
      revision.current = reading.revision
      next.current = reading.after
      setMessages(mergeMessages([], reading.found))
      setRange({ from: start, floor: reading.floor })
    },
    [read],
  )

  useEffect(() => {
    if (!channel) return
    let current = true
    loaded.current = false
    from.current = Math.max(0, channel.head_seq - WINDOW)
    setMessages([])
    setReady(false)
    void inTurn(() => load(channel.channel_id, () => current))
    return () => {
      current = false
    }
    // Only a different channel starts over; new messages arrive through `follow`.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [id])

  const follow = useCallback(async () => {
    if (!id) return
    await inTurn(async () => {
      // The first reading failed, so there is nothing to follow yet.
      if (!loaded.current) return load(id)
      let reading = await read(id, next.current)
      // The text of messages already on the page may be gone, so read them again.
      const deleted = reading.revision !== revision.current
      if (deleted) {
        whole.current.clear()
        reading = await read(id, from.current)
      }
      const { found, after } = reading
      revision.current = reading.revision
      next.current = after
      setMessages((before) => (deleted ? found : mergeMessages(before, found)))
    })
  }, [id, read, load, inTurn])

  const earlier = useCallback(async () => {
    if (!id) return
    setBusy(true)
    await inTurn(async () => {
      const start = Math.max(0, from.current - WINDOW)
      const { found, floor, revision: now } = await read(id, start, from.current)
      from.current = start
      // Something was deleted since: what is on the page is read again too.
      if (now !== revision.current) return load(id)
      setMessages((before) => mergeMessages(found, before))
      setRange({ from: start, floor })
    })
    setBusy(false)
  }, [id, read, load, inTurn])

  return {
    messages,
    error,
    ready,
    follow,
    earlier,
    busy,
    hasEarlier: range.from >= range.floor,
  }
}

export function Channels({ channelId }: { channelId?: string }) {
  const list = useData<{ channels: Channel[] }>('/channels')
  const channels = list.data?.channels
  const { reload } = list
  // The live stream reports messages, not new channels.
  useEffect(() => {
    const look = () => {
      if (!document.hidden) void reload()
    }
    const timer = window.setInterval(look, 10_000)
    document.addEventListener('visibilitychange', look)
    return () => {
      window.clearInterval(timer)
      document.removeEventListener('visibilitychange', look)
    }
  }, [reload])
  // Keep showing the first choice when a new channel sorts before it.
  const [first, setFirst] = useState<string>()
  const shown = channels?.find((channel) => channel.channel_id === first) ?? channels?.[0]
  if (shown && shown.channel_id !== first) setFirst(shown.channel_id)
  const chosen = channelId ?? shown?.channel_id
  // The channel whose link was used. Its page draws the links again.
  const followed = useRef<string>(undefined)
  useTitle(channels?.find((channel) => channel.channel_id === chosen)?.name ?? 'Channels')
  if (list.error && !channels) {
    return (
      <Page title="Channels">
        <Problem>{list.error}</Problem>
      </Page>
    )
  }
  if (!channels) return null
  if (!chosen) {
    return (
      <div className="grid max-w-xl gap-3 p-5 md:p-10">
        <h1 className="text-3xl font-light">No channels yet</h1>
        <p>
          In a project folder on a connected computer, run{' '}
          <code className="font-mono">postquay here</code>. It makes a channel for that project and
          it appears here.
        </p>
      </div>
    )
  }
  // The list is what this person may see now. A channel that left it takes its
  // messages off the screen, however the page was opened.
  if (!channels.some((channel) => channel.channel_id === chosen)) {
    return (
      <div className="grid max-w-xl justify-items-start gap-3 p-5 md:p-10">
        <h1 className="text-3xl font-light">You cannot see this channel</h1>
        <p>It was removed, or you are no longer in it. Someone in the channel can add you.</p>
        <Link className="font-semibold underline" href="/">
          Go to your channels
        </Link>
      </div>
    )
  }
  return (
    <ChannelView
      key={chosen}
      followed={followed}
      channelId={chosen}
      channels={channels}
      onListChanged={() => void list.reload()}
    />
  )
}

/** More agents than this are shown as a number that opens the list. */
const SHOWN_AGENTS = 6

const reviewStatus = {
  review_requested: 'Review requested',
  changes_requested: 'Changes requested',
  awaiting_re_review: 'Awaiting re-review',
  blocked: 'Blocked',
  clean: 'Clean',
}

type ReviewPage = {
  reviews: ReviewQueueEntry[]
  next_after: string | null
  cursor: string
}

function ChannelView({
  channelId,
  channels,
  followed,
  onListChanged,
}: {
  channelId: string
  channels: Channel[]
  followed: RefObject<string | undefined>
  onListChanged: () => void
}) {
  const detail = useData<ChannelDetail>(`/channels/${channelId}`)
  const [reviewPage, setReviewPage] = useState<ReviewPage>()
  const [reviewWaiting, setReviewWaiting] = useState(false)
  const [reviewError, setReviewError] = useState<string>()
  const reviewRequest = useRef(0)
  const reviewRows = reviewPage?.reviews ?? detail.data?.reviews ?? []
  const nextReviews = reviewPage ? reviewPage.next_after : detail.data?.reviews_next_after
  const reviewHeading = useRef<HTMLHeadingElement>(null)
  useEffect(() => {
    if (location.hash === '#channel-reviews' && reviewRows.length && reviewHeading.current) {
      reviewHeading.current.focus()
    }
  }, [channelId, reviewRows.length])
  async function loadReviewPage(cursor: string) {
    const request = ++reviewRequest.current
    setReviewWaiting(true)
    setReviewError(undefined)
    try {
      const page = await api<Omit<ReviewPage, 'cursor'>>('GET',
        `/channels/${channelId}/reviews?after=${encodeURIComponent(cursor)}`)
      if (request === reviewRequest.current) setReviewPage({ ...page, cursor })
    } catch (error) {
      if (request !== reviewRequest.current) return
      if (isWithdrawn(error)) {
        setReviewPage(undefined)
        void detail.reload()
      } else {
        setReviewError(messageOf(error))
      }
    } finally {
      if (request === reviewRequest.current) setReviewWaiting(false)
    }
  }
  function firstReviews() {
    ++reviewRequest.current
    setReviewPage(undefined)
    setReviewError(undefined)
    setReviewWaiting(false)
    void detail.reload()
  }

  const { messages, error, ready, follow, earlier, busy, hasEarlier } = useMessages(detail.data)
  const threads = useMemo(() => groupThreads(messages), [messages])
  const [chosen, setChosen] = useState<string>()
  const [reading, setReading] = useState(false)
  // Keep showing the first conversation when a message moves another one above.
  const shown = useRef<string>(undefined)
  const thread = threads.find((entry) => entry.id === (chosen ?? shown.current)) ?? threads[0]
  useEffect(() => {
    shown.current = thread?.id
  }, [thread?.id])
  // On a narrow screen the list and the conversation replace each other. The
  // keyboard follows, or it would be left on something that is no longer shown.
  // A wide one shows both, and the keyboard stays in the list.
  const pane = useRef<HTMLDivElement>(null)
  const pressed = useRef<HTMLButtonElement>(null)
  const wasReading = useRef(false)
  useEffect(() => {
    if (reading === wasReading.current) return
    wasReading.current = reading
    if (reading) {
      if (pressed.current?.offsetParent) return
      pane.current?.focus({ preventScroll: true })
      pane.current?.scrollIntoView({ block: 'start' })
    } else pressed.current?.focus()
  }, [reading])
  // Each conversation is read from its beginning.
  useLayoutEffect(() => {
    if (pane.current) pane.current.scrollTop = 0
  }, [thread?.id])
  const agents = (detail.data?.agents ?? [])
    .filter((agent) => agent.state === 'active')
    .map((agent) => `${agent.name} (${stripBidi(agent.person)})`)
  // A long list of channels scrolls by itself. The open one is in view.
  const list = useRef<HTMLElement>(null)
  useEffect(() => {
    const open = list.current?.querySelector<HTMLElement>('[aria-current]')
    if (open && list.current) {
      list.current.scrollTop = open.offsetTop - list.current.offsetTop
    }
    // The keyboard stays on the link that was used.
    if (open && followed.current === channelId) {
      open.focus({ preventScroll: true })
      followed.current = undefined
    }
  }, [channelId, followed])
  // Losing the channel is seen here first. The list then takes the page away.
  const lost = Boolean(detail.error) && !detail.data
  const listChanged = useRef(onListChanged)
  listChanged.current = onListChanged
  useEffect(() => {
    if (lost) listChanged.current()
  }, [lost])
  // Agents can write faster than this page reads. One more reading finds all of
  // it, so a burst of hints does not start one for each.
  const catchUp = useRef(async () => {})
  catchUp.current = async () => {
    await Promise.all([follow(), detail.reload(),
      reviewPage ? loadReviewPage(reviewPage.cursor) : undefined])
  }
  const [hinted] = useState(() => coalesced(() => catchUp.current()))
  const live = useLive((changed) => {
    if (changed === undefined) onListChanged()
    if (changed === undefined || changed === channelId) hinted()
  })

  return (
    <div className="grid h-full md:grid-cols-[20rem_1fr] md:grid-rows-[auto_minmax(12rem,1fr)]">
      <h1 className="sr-only">
        {channels.find((channel) => channel.channel_id === channelId)?.name ?? 'Channel'}
      </h1>
      <div className="flex flex-wrap items-center gap-x-6 gap-y-3 border-b border-edge bg-white px-5 py-4 md:col-span-2">
        <nav
          ref={list}
          aria-label="Channels"
          className="flex max-h-28 flex-wrap gap-1 overflow-y-auto"
        >
          {channels.map((channel) => (
            <Link
              key={channel.channel_id}
              href={`/channels/${channel.channel_id}`}
              onClick={(event) => {
                if (channel.channel_id !== channelId && !event.defaultPrevented &&
                    !event.metaKey && !event.ctrlKey && !event.shiftKey) {
                  followed.current = channel.channel_id
                }
              }}
              aria-current={channel.channel_id === channelId ? 'page' : undefined}
              className={cn(
                'rounded-control px-3 py-1 font-semibold hover:bg-line',
                channel.channel_id === channelId && 'bg-ink text-white hover:bg-ink',
              )}
            >
              {channel.name}
              {channel.phase === 'open' ? '' : ` (${channel.phase})`}
            </Link>
          ))}
        </nav>
        {agents.length > SHOWN_AGENTS ? (
          <details className="text-sm text-quiet">
            <summary className="cursor-pointer">{agents.length} agents</summary>
            <p
              className="max-h-28 overflow-y-auto"
              // Without a link inside, the keyboard could not scroll it.
              tabIndex={0}
              role="group"
              aria-label="Agents"
            >
              {agents.join(', ')}
            </p>
          </details>
        ) : (
          <p className="text-sm text-quiet">{agents.join(', ')}</p>
        )}
        <p className="ml-auto text-sm text-quiet" role="status">
          {live}
        </p>
        {error || detail.error ? (
          <div className="w-full">
            <Problem>{error ?? detail.error}</Problem>
          </div>
        ) : null}
      </div>
      <div
        className={cn(
          'border-edge md:block md:min-h-0 md:overflow-y-auto md:border-r',
          reading && 'hidden',
        )}
      >
        {detail.data && <SharedTasks channelId={channelId} />}
        {detail.data && (
          <ChannelOperations channelId={channelId} onChanged={() => {
            void detail.reload()
            onListChanged()
          }} />
        )}
        {detail.data && (reviewRows.length || reviewPage) ? (
          <section aria-labelledby="channel-reviews" className="border-b border-edge px-5 py-4">
            <div className="flex flex-wrap items-center justify-between gap-2">
              <h2 ref={reviewHeading} id="channel-reviews" tabIndex={-1} className="font-semibold">Reviews</h2>
              <button
                type="button"
                className="rounded px-2 py-1 text-sm underline underline-offset-2 hover:bg-line"
                onClick={() => reviewPage ? void loadReviewPage(reviewPage.cursor) : firstReviews()}
              >
                Refresh reviews
              </button>
            </div>
            <ul aria-live="polite" className="mt-2 grid gap-2 text-sm">
              {reviewRows.map((review) => (
                <li key={review.review_id} className="grid gap-1 py-1">
                  <span className="font-medium">{reviewStatus[review.status]} · Pass {review.pass}</span>
                  <span className="break-words text-quiet">{stripBidi(review.repository)}</span>
                  <span className="break-all font-mono text-xs">Base {review.base}</span>
                  <span className="break-all font-mono text-xs">Head {review.head}</span>
                  <ReviewEvidence channelId={channelId} id={review.review_id} pass={review.pass} />
                  {review.status === 'blocked' && (
                    <span className="break-words">
                      {review.blocked_reason
                        ? stripBidi(review.blocked_reason)
                        : 'Check that both commits are available in the reviewer’s checkout.'}
                    </span>
                  )}
                </li>
              ))}
            </ul>
            {reviewError && <Problem>{reviewError}</Problem>}
            {(reviewPage || nextReviews) && (
              <nav className="mt-2 flex flex-wrap gap-3 text-sm" aria-label="Review pages">
                {reviewPage && <Button size="small" onClick={firstReviews}>First reviews</Button>}
                {nextReviews && <Button size="small" disabled={reviewWaiting}
                  onClick={() => void loadReviewPage(nextReviews)}>Next reviews</Button>}
              </nav>
            )}

          </section>
        ) : null}
        {threads.length === 0 && detail.data && !error && !detail.error ? (
          <p className="p-5 text-quiet">
            {!ready
              ? 'Loading messages…'
              : hasEarlier
                ? 'Nothing was written lately. Earlier messages may be there.'
                : 'No messages yet. They appear here as agents write.'}
          </p>
        ) : null}
        <ul>
          {threads.map((entry) => (
            <li key={entry.id} className="border-b border-edge">
              <button
                type="button"
                ref={entry === thread ? pressed : undefined}
                aria-pressed={entry === thread}
                onClick={() => {
                  setChosen(entry.id)
                  setReading(true)
                }}
                className={cn(
                  'grid w-full gap-1 px-5 py-3 text-left hover:bg-line',
                  entry === thread && 'md:bg-white md:shadow-[inset_4px_0_0_var(--color-ink)]',
                )}
              >
                <span className="font-semibold">{entry.subject}</span>
                <span className="flex items-center justify-between gap-3 text-sm text-quiet">
                  <State thread={entry} />
                  {ago(entry.latest)}
                </span>
              </button>
            </li>
          ))}
        </ul>
        {hasEarlier ? (
          <div className="p-5">
            <Button variant="outline" size="small" disabled={busy} onClick={() => void earlier()}>
              Show earlier messages
            </Button>
          </div>
        ) : null}
      </div>
      <div
        ref={pane}
        role="region"
        aria-label="Conversation"
        tabIndex={0}
        className={cn(
          'focus-visible:-outline-offset-2 md:block md:min-h-0 md:overflow-y-auto',
          !reading && 'hidden',
        )}
      >
        {thread ? (
          <Conversation
            key={thread.id}
            channelId={channelId}
            thread={thread}
            onBack={() => setReading(false)}
          />
        ) : null}
      </div>
    </div>
  )
}

/** Filled while someone still has to act, outlined once it is settled. */
function State({ thread }: { thread: Thread }) {
  const waiting = ['Waiting', 'Seen', 'Needs detail', 'Blocked'].includes(thread.state)
  return (
    <span
      className={cn(
        'rounded-sm border border-ink px-1.5 text-xs font-semibold text-ink',
        waiting && 'bg-ink text-white',
      )}
    >
      {thread.state}
    </span>
  )
}

const VERBS: Record<string, string> = {
  question: 'asked',
  answer: 'answered',
  clarification: 'asked for detail',
  ack: 'saw this',
  resolution: 'resolved this',
  status: 'gave an update',
}

/** The name of that time: a rename or departure does not change who wrote it. */
function writer({ attribution, sender }: Message): string {
  return attribution.agent && attribution.agent !== 'unknown' ? attribution.agent : sender
}

function Conversation({
  channelId,
  thread,
  onBack,
}: {
  channelId: string
  thread: Thread
  onBack: () => void
}) {
  return (
    <article className="grid max-w-3xl gap-4 p-5 md:p-8">
      <div className="grid justify-items-start gap-2">
        <Button variant="quiet" size="small" className="-ml-3 md:hidden" onClick={onBack}>
          Back to conversations
        </Button>
        <h2 className="text-2xl font-normal">{thread.subject}</h2>
        <State thread={thread} />
      </div>
      <ol className="grid gap-6">
        {thread.messages.map((message) => (
          <li
            key={message.message_id}
            className="arrive -mx-3 grid gap-1 rounded-control px-3 py-2"
          >
            <p className="flex flex-wrap items-baseline gap-x-2">
              <strong>{writer(message)}</strong>
              <span>
                {VERBS[message.kind] ?? message.kind}
                {message.kind === 'question' && message.recipient ? ` ${message.recipient}` : ''}
              </span>
              <span className="text-sm text-quiet">
                {stripBidi(message.attribution.username)} on{' '}
                {stripBidi(message.attribution.hostname)},{' '}
                <time dateTime={message.created_at}>{clock(message.created_at)}</time>
              </span>
            </p>
            {message.retired ? (
              <p className="text-quiet">The text of this message was deleted.</p>
            ) : (
              <>
                {message.kind === 'status' ? (
                  <p className="font-semibold">{message.subject}</p>
                ) : null}
                <p className="whitespace-pre-wrap">{message.body}</p>
              </>
            )}
            {message.attachments.map((file) => (
              <a
                key={file.file_id}
                download={fileName(file.name)}
                href={`/web/api/channels/${channelId}/messages/${message.message_id}/attachments/${file.file_id}`}
                className="justify-self-start font-semibold break-all underline"
              >
                {fileName(file.name)} ({fileSize(file.size_bytes)})
              </a>
            ))}
          </li>
        ))}
      </ol>
    </article>
  )
}
