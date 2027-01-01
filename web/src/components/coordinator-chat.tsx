import { useEffect, useRef, useState } from 'react'
import { Button } from '@/components/ui/button'
import { Problem } from '@/components/ui/field'
import { ApiError, api, isWithdrawn, useAction, useData } from '@/lib/api'
import { hasGuardedContent } from '@/lib/content-guard'
import { stripBidi } from '@/lib/utils'

const BODY_LIMIT = 8192
const STATUS_REQUEST = 'What is the current project status? Include blockers and work that needs an operator.'

type Actor = { name: string; role?: string }
type Evidence = { author: Actor; recorded_at: string; body: string }
type Request = {
  request_id: string
  author: Actor
  subject: string
  body: string
  saved_at: string
  state: 'saved' | 'acknowledged' | 'replied'
  acknowledged?: Evidence
  reply?: Evidence
}
type Conversation = { requests: Request[]; has_more: boolean }
type Send = { operation_id: string; subject: string; body: string }
export type ChatDraft = { body: string; attempt?: Send }

function Time({ value }: { value: string }) {
  return <time dateTime={value}>{new Date(value).toLocaleString()}</time>
}

function authorName(author: Actor): string {
  return stripBidi(author.role ? `${author.name} (${author.role})` : author.name)
}

function RequestItem({ item }: { item: Request }) {
  return (
    <li className="grid min-w-0 gap-2 rounded-control border border-edge bg-white p-3">
      <h3 className="font-semibold [overflow-wrap:anywhere]">{stripBidi(item.subject) || 'Request'}</h3>
      <p className="text-sm">Saved by {authorName(item.author)} · <Time value={item.saved_at} /></p>
      <p className="whitespace-pre-wrap [overflow-wrap:anywhere]">{stripBidi(item.body)}</p>
      <p className="text-sm">
        {item.state === 'saved' ? 'Waiting for coordinator' : item.state === 'acknowledged' ? 'Acknowledged' : 'Replied'}
      </p>
      {item.acknowledged ? (
        <p className="text-sm">
          Acknowledged by {authorName(item.acknowledged.author)} · <Time value={item.acknowledged.recorded_at} />
        </p>
      ) : null}
      {item.reply ? (
        <div className="grid min-w-0 gap-1 border-t border-edge pt-2">
          <p className="font-semibold">Reply from {authorName(item.reply.author)} · <Time value={item.reply.recorded_at} /></p>
          <p className="whitespace-pre-wrap [overflow-wrap:anywhere]">{stripBidi(item.reply.body)}</p>
        </div>
      ) : null}
    </li>
  )
}

export function CoordinatorChat({
  path, project, coordinator, open, draft, changeDraft,
}: {
  path: string
  project: string
  coordinator: { role: string; status: string } | null
  open: boolean
  draft?: ChatDraft
  changeDraft: (update: (current?: ChatDraft) => ChatDraft | undefined) => void
}) {
  const endpoint = `${path}/conversation`
  const { data, error, refused, reload, replace } = useData<Conversation>(endpoint)
  const { busy, error: sendError, run } = useAction()
  const body = draft?.body ?? ''
  const attempt = draft?.attempt
  const [status, setStatus] = useState('')
  const editor = useRef<HTMLTextAreaElement>(null)
  const sending = useRef(false)
  const observed = useRef<Map<string, Request['state']>>(undefined)

  useEffect(() => {
    if (refused) changeDraft(() => undefined)
  }, [refused, changeDraft])

  useEffect(() => {
    if (!data) return
    const earlier = observed.current
    observed.current = new Map(data.requests.map(item => [item.request_id, item.state]))
    const updated = data.requests.find(item => {
      const before = earlier?.get(item.request_id)
      return before && before !== item.state && item.state !== 'saved'
    })
    if (updated) setStatus(updated.state === 'replied' ? 'Coordinator reply received.' : 'Coordinator acknowledged a request.')
  }, [data])

  useEffect(() => {
    if (!open) return
    editor.current?.focus()
    const timer = window.setInterval(() => {
      if (document.visibilityState === 'visible') void reload()
    }, 5_000)
    return () => window.clearInterval(timer)
  }, [open, reload])

  const oversized = new TextEncoder().encode(body).length > BODY_LIMIT
  const guarded = hasGuardedContent(body)
  const submit = (body: string, subject: string) => {
    if (sending.current) return
    const request = attempt ?? { operation_id: crypto.randomUUID(), subject, body }
    if (!request.body.trim() || oversized || guarded) return
    changeDraft(() => ({ body: request.body, attempt: request }))
    const settle = (next?: ChatDraft) => changeDraft(current =>
      current?.attempt?.operation_id === request.operation_id ? next : current)
    setStatus('')
    sending.current = true
    void run(async () => {
      try {
        const answer = await api<{ request: Request }>('POST', endpoint, request)
        const earlier = data?.requests.filter(item => item.request_id !== answer.request.request_id) ?? []
        replace({ requests: [answer.request, ...earlier], has_more: data?.has_more ?? false })
        settle()
        setStatus('Request saved.')
        void reload()
      } catch (cause) {
        if (cause instanceof ApiError && ['offline', 'unknown'].includes(cause.code)) {
          throw new Error('The server did not confirm the send. Retry this request to check whether it was saved.')
        }
        settle(isWithdrawn(cause) ? undefined : { body: request.body })
        throw cause
      } finally {
        sending.current = false
      }
    })
  }

  return (
    <section id="coordinator-chat" aria-labelledby="coordinator-chat-heading"
      className="grid min-w-0 gap-4 rounded-control border border-edge bg-raise p-4">
      <div>
        <h2 id="coordinator-chat-heading" className="font-semibold">Chat with coordinator</h2>
        <p className="[overflow-wrap:anywhere]">{stripBidi(project)} · {
          coordinator ? `${stripBidi(coordinator.role)} · ${stripBidi(coordinator.status)}` : 'No coordinator configured'
        }</p>
      </div>
      <Problem>{error}</Problem>
      {!refused ? (
        <form className="grid gap-3" onSubmit={(event) => {
          event.preventDefault()
          submit(body, 'Operator request')
        }}>
          <label className="grid gap-2">
            Message to the project coordinator
            <textarea ref={editor} value={body} onChange={(event) => {
              const value = event.target.value
              changeDraft(() => value ? { body: value } : undefined)
            }}
              readOnly={busy || !!attempt} rows={4} aria-describedby={guarded || oversized ? 'coordinator-draft-problem' : undefined}
              className="w-full min-w-0 rounded-control border border-quiet bg-white p-2" />
          </label>
          {guarded || oversized ? (
            <p id="coordinator-draft-problem" role="alert">
              {guarded ? 'Remove sensitive content before sending.' : 'Shorten the message before sending.'}
            </p>
          ) : null}
          <div className="flex flex-wrap items-center gap-2">
            <Button type="submit" disabled={busy || !body.trim() || guarded || oversized}>
              {attempt ? 'Retry request' : 'Send to coordinator'}
            </Button>
            <Button type="button" disabled={busy || !!attempt || !!body.trim()}
              onClick={() => submit(STATUS_REQUEST, 'Project status')}>Ask for status</Button>
          </div>
          <Problem>{sendError ?? (attempt && !busy ? 'Retry this request to recover its original send.' : undefined)}</Problem>
        </form>
      ) : null}
      <div aria-live="polite" aria-atomic="true">{status}</div>
      {data ? (
        data.requests.length ? <ul className="grid min-w-0 gap-3" aria-label="Coordinator requests">
          {data.requests.map(item => <RequestItem key={item.request_id} item={item} />)}
        </ul> : <p>No requests yet.</p>
      ) : !error ? <p role="status">Loading conversation…</p> : null}
      {data?.has_more ? <p>Showing the most recent requests.</p> : null}
    </section>
  )
}
