/**
 * Every tab of one browser shares its sign-in. A page must not act for whoever
 * another tab signed in since, so it keeps the token of the sign-in it was
 * loaded with and sends only that one. The server refuses it for anyone else.
 */

/** Sent when this page no longer shows the person who is signed in. */
export const IDENTITY_CHANGED = 'postquay:identity-changed'

/** The token this page was loaded with. Nothing while no one is signed in. */
let held: string | undefined
/** Requests of this page that start or end a sign-in and have not finished. */
let changing = 0

/** The requests whose answer brings a new sign-in, or ends it. */
const OWN_CHANGE =
  /^\/(link|join(\/password)?|sign-in(\/password)?|password\/confirm|passkeys|sign-out)$/
/** Requests that do not need a sign-in. */
const WITHOUT_SIGN_IN = /^\/(state|invite|sign-in|link|join|setup)(\/|$)/

function current(): string {
  const found = new Map(document.cookie.split('; ').map((pair) => pair.split('=') as [string, string]))
  // Only the server can set the first one. The plain one is for local use, and
  // on a real address another site of the same domain could have left it.
  return found.get('__Host-postquay-csrf') ?? found.get('postquay-csrf') ?? ''
}

/** Whether another tab changed who is signed in since this page was loaded. */
export function changedElsewhere(): boolean {
  return changing === 0 && held !== undefined && current() !== held
}

/** The token to send with a change. */
export function token(): string {
  return held ?? current()
}

/** Tell the app when `path` can no longer be answered for the person shown. */
export function isStale(path: string): boolean {
  if (WITHOUT_SIGN_IN.test(path) || !changedElsewhere()) return false
  window.dispatchEvent(new Event(IDENTITY_CHANGED))
  return true
}

/** Run one request, and keep the new token when it is this page that signs in. */
export async function tracked(method: string, path: string, send: () => Promise<Response>) {
  if (method === 'GET' || !OWN_CHANGE.test(path)) return send()
  changing += 1
  try {
    const answer = await send()
    // The server changes the sign-in only with this answer. After any other, a
    // new token is another tab's.
    if (held !== undefined && answer.status === 204) held = current()
    return answer
  } finally {
    changing -= 1
  }
}

/** Ask who is signed in, and hold on to exactly that sign-in. */
export async function identify<T extends { me: unknown }>(ask: () => Promise<T>): Promise<T> {
  for (;;) {
    const before = current()
    const state = await ask()
    // Another tab signed in while the server was answering.
    if (current() !== before) continue
    held = state.me ? before : undefined
    return state
  }
}
