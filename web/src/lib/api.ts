import { useCallback, useEffect, useRef, useState } from 'react'
import { isStale, token, tracked } from './session'

export class ApiError extends Error {
  constructor(
    readonly code: string,
    message: string,
    readonly approvalId?: string,
  ) {
    super(message)
  }
}

/** Plain words for the refusals a person can act on. */
const MESSAGES: Record<string, string> = {
  invite_not_found: 'This link is not valid. Check that you copied all of it.',
  invite_expired: 'This link expired. Ask for a new one.',
  invite_consumed: 'This link was already used. Ask for a new one.',
  member_exists: 'Someone here already has that name.',
  member_removed: 'Someone with that name was removed.',
  member_ambiguous:
    'Several people with that name were removed. Whoever runs the server can bring one back with postquay server invite.',
  last_admin: 'There must be at least one administrator.',
  passkey_required: 'Sign in again to do this.',
  wrong_password: 'That name or password is not right. After several wrong tries, wait 15 minutes.',
  weak_password:
    'Choose a password of at least 12 characters that is not your name or a common one.',
  too_many_attempts: 'Too many wrong tries. Wait 15 minutes, then try again.',
  account_disabled: 'Your access is turned off. Ask an administrator.',
  forbidden: 'You are not allowed to do that.',
  invalid_payload: 'Something in the form is not right. Check it and try again.',
  not_found: 'That no longer exists.',
}

/** What a page says instead of acting for somebody it does not show. */
const CHANGED =
  'The sign-in changed in another tab. Check who you are signed in as, then try again.'

const OFFLINE = 'The server did not answer. Check your connection.'

/** The change may be made without anybody hearing of it. */
const UNKNOWN =
  'The server did not answer in time, so this may have been done. Reload the page and check before you try again.'

/** In milliseconds. A read that takes longer keeps the next ones waiting. */
const LONGEST_READ = 30_000

export async function api<T = void>(method: string, path: string, body?: unknown): Promise<T> {
  if (isStale(path)) throw new ApiError('identity_changed', CHANGED)
  let response: Response
  try {
    response = await tracked(method, path, () =>
      fetch(`/web/api${path}`, {
        method,
        headers: {
          ...(body === undefined ? {} : { 'content-type': 'application/json' }),
          ...(method === 'GET' ? {} : { 'x-postquay-csrf': token() }),
        },
        body: body === undefined ? undefined : JSON.stringify(body),
        // Reading can start again. Whether a change was made is worth the wait.
        signal: method === 'GET' ? AbortSignal.timeout(LONGEST_READ) : undefined,
      }),
    )
  } catch {
    throw new ApiError('offline', method === 'GET' ? OFFLINE : UNKNOWN)
  }
  // Another tab may have signed in while the server was answering. What it said
  // is then about that person. A change was still refused, or made for this one.
  if ((method === 'GET' || !response.ok) && isStale(path)) {
    throw new ApiError('identity_changed', CHANGED)
  }
  if (response.status === 204) return undefined as T
  const value = await response.json().catch(() => null)
  if (!response.ok) {
    const code: string = value?.error?.code ?? 'unknown'
    if (code === 'unknown' && method !== 'GET' && [408, 502, 504].includes(response.status)) {
      throw new ApiError(code, UNKNOWN)
    }
    if (code === 'sign_in_required') window.dispatchEvent(new Event(SIGNED_OUT))
    throw new ApiError(
      code,
      MESSAGES[code] ?? value?.error?.description ?? 'The server could not do that.',
      code === 'approval_required' && typeof value?.approval_id === 'string'
        ? value.approval_id
        : undefined,
    )
  }
  // The connection broke within the answer.
  if (value === null) throw new ApiError('offline', method === 'GET' ? OFFLINE : UNKNOWN)
  return value as T
}

/** Sent when the server ended this browser's session, so the app asks to sign in. */
export const SIGNED_OUT = 'postquay:signed-out'

export function messageOf(error: unknown): string {
  return error instanceof Error ? error.message : 'Something went wrong.'
}

/** The server said this person may not see it, rather than failing to answer. */
export function isWithdrawn(error: unknown): boolean {
  return error instanceof ApiError && ['not_found', 'forbidden', 'passkey_required'].includes(error.code)
}

/**
 * Load one path and keep the last good answer while reloading. A lost connection
 * leaves it on the page. Losing the right to see it does not.
 */
export function useData<T>(path: string) {
  const [data, setData] = useState<T>()
  const [error, setError] = useState<string>()
  /** The server said no, rather than nothing. */
  const [refused, setRefused] = useState(false)
  const current = useRef(path)
  current.current = path
  const request = useRef(0)
  const reload = useCallback(async () => {
    const id = ++request.current
    try {
      const value = await api<T>('GET', path)
      if (current.current === path && request.current === id) {
        setData(value)
        setError(undefined)
        setRefused(false)
      }
    } catch (cause) {
      if (current.current !== path || request.current !== id) return
      setError(messageOf(cause))
      setRefused(isWithdrawn(cause))
      if (isWithdrawn(cause)) setData(undefined)
    }
  }, [path])
  useEffect(() => {
    setData(undefined)
    void reload()
  }, [reload])
  /** Show what an action answered, so that it does not depend on another request. */
  const replace = useCallback((value: T) => {
    ++request.current
    setData(value)
    setError(undefined)
    setRefused(false)
  }, [])
  return { data, error, refused, reload, replace }
}

/** Run one action at a time and keep its error for the form that started it. */
export function useAction() {
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string>()
  // What went wrong after its form was closed. The page itself shows it.
  const [late, setLate] = useState<string>()
  const form = useRef(0)
  /** `what` names the action where its form is no longer there to do that. */
  const run = useCallback(async (work: () => Promise<void>, what?: string) => {
    const mine = form.current
    setBusy(true)
    setError(undefined)
    setLate(undefined)
    try {
      await work()
      return true
    } catch (cause) {
      const message = messageOf(cause)
      if (form.current === mine) setError(message)
      else setLate(what ? `${what}: ${message}` : message)
      return false
    } finally {
      setBusy(false)
    }
  }, [])
  /** A form opens or closes. It gets no error of the one before it. */
  const clear = useCallback(() => {
    form.current += 1
    setError(undefined)
  }, [])
  return { busy, error, late, run, clear }
}

export interface Me {
  account_id: string
  name: string
  /** The short name that goes with the password. */
  handle: string
  has_password: boolean
  has_passkey: boolean
  organisation_id: string
  organisation: string
  admin: boolean
  can_change: boolean
}

export interface ServerState {
  needs_setup: boolean
  address: string
  address_is_set: boolean
  passkeys_work: boolean
  version: string
  me: Me | null
}

export interface Invite {
  organisation: string
  name: string
  handle: string
  purpose: 'person' | 'computer' | 'passkey'
  expires_at: string
  connects: boolean
  /** It can still set up a passkey or password. */
  adds_passkey: boolean
}

export interface Channel {
  channel_id: string
  name: string
  display_name: string
  phase: string
  visibility: string
}

export interface ChannelDetail extends Channel {
  head_seq: number
  agents: { name: string; person: string; state: string }[]
  reviews?: ReviewQueueEntry[]
  reviews_next_after?: string | null
}

export interface ReviewQueueEntry {
  review_id: string
  thread_id: string | null
  repository: string
  pass: number
  base: string
  head: string
  blocked_reason?: string | null
  status: 'review_requested' | 'changes_requested' | 'awaiting_re_review' | 'blocked' | 'clean'
}

export interface Attachment {
  file_id: number
  name: string
  size_bytes: number
}

export interface Message {
  seq: number
  message_id: string
  thread_id: string
  sender_agent_id: string
  sender: string
  recipient: string | null
  kind: string
  subject: string
  body: string
  created_at: string
  /** Who wrote it, as recorded when it was sent. */
  attribution: { agent: string; username: string; hostname: string }
  attachments: Attachment[]
  retired?: boolean
}

export interface MessagePage {
  messages: Message[]
  next_after_seq: number
  visible_from_seq: number
  head_seq: number
  /** Goes up when the text of messages is deleted. */
  retention_revision: number
  has_more: boolean
}

export interface Approval {
  approval_id: string
  person: string
  action: string
  summary: Record<string, string | number | null>
  expires_at: string
  /** By the clock of the server. */
  expired: boolean
  approved: boolean
  used: boolean
}
