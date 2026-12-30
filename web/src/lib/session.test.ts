import { beforeEach, expect, test, vi } from 'vitest'

/** One tab of a browser whose cookie other tabs may replace. */
const browser = { cookie: '' }
const heard = vi.fn()
const fetched = vi.fn()
let lib: typeof import('./api') & typeof import('./session')

const reply = (status: number, value?: unknown) => ({
  ok: status < 400,
  status,
  json: () => Promise.resolve(value),
})
const signIn = (token: string) => {
  browser.cookie = `theme=x; __Host-postquay-csrf=${token}`
}
const sent = () => fetched.mock.lastCall?.[1].headers['x-postquay-csrf']

beforeEach(async () => {
  vi.resetModules()
  heard.mockReset()
  fetched.mockReset().mockResolvedValue(reply(204))
  vi.stubGlobal('document', browser)
  vi.stubGlobal('window', { dispatchEvent: (event: Event) => heard(event.type) })
  vi.stubGlobal('fetch', fetched)
  lib = { ...(await import('./session')), ...(await import('./api')) }
  signIn('alex')
  await lib.identify(() => Promise.resolve({ me: {} }))
})

test('a form is never sent for whoever another tab signed in', async () => {
  await lib.api('POST', '/people', { name: 'Sam' })
  expect(sent()).toBe('alex')
  signIn('robin')
  expect(lib.changedElsewhere()).toBe(true)
  const sending = lib.api('POST', '/people', { name: 'Sam' })
  await expect(sending).rejects.toMatchObject({ code: 'identity_changed' })
  expect(fetched).toHaveBeenCalledTimes(1)
  expect(heard).toHaveBeenCalledWith(lib.IDENTITY_CHANGED)

  // Once the page shows the other person, it acts for them.
  await lib.identify(() => Promise.resolve({ me: {} }))
  await lib.api('POST', '/people', { name: 'Sam' })
  expect(sent()).toBe('robin')
})

test('a sign-in while the server is answering discards the answer', async () => {
  fetched.mockImplementation(async () => {
    signIn('robin')
    return reply(200, { people: ['of robin'] })
  })
  await expect(lib.api('GET', '/people')).rejects.toMatchObject({ code: 'identity_changed' })
  // The request itself carried the first token, which the server refuses for the other person.
  signIn('alex')
  fetched.mockImplementation(async () => {
    signIn('robin')
    return reply(403, { error: { code: 'forbidden' } })
  })
  const refused = lib.api('POST', '/people', {})
  await expect(refused).rejects.toMatchObject({ code: 'identity_changed' })
  expect(sent()).toBe('alex')
})

test.each([
  '/link',
  '/join',
  '/join/password',
  '/sign-in',
  '/sign-in/password',
  '/password/confirm',
  '/passkeys',
])('%s on the page itself is not another tab', async (path) => {
  let finish = () => {}
  fetched.mockImplementationOnce(() => {
    signIn('alex-again')
    return new Promise((resolve) => (finish = () => resolve(reply(204))))
  })
  const signing = lib.api('POST', path, {})
  // The window regains focus and reads something while that is under way.
  expect(lib.changedElsewhere()).toBe(false)
  await lib.api('GET', '/approvals')
  finish()
  await signing
  expect(lib.changedElsewhere()).toBe(false)
  await lib.api('POST', '/passkeys', {})
  expect(sent()).toBe('alex-again')
  expect(heard).not.toHaveBeenCalled()
})

test.each([
  [401, { error: { code: 'wrong_password' } }],
  [500, null],
  [200, { organisations: [] }],
  [200, { signed_in: false }],
])(
  'an answer of %s that changes no sign-in never adopts the one of another tab',
  async (status, body) => {
    fetched.mockImplementationOnce(async () => {
      signIn('robin')
      return reply(status, body)
    })
    await lib.api('POST', '/sign-in/password', {}).catch(() => undefined)
    expect(lib.token()).toBe('alex')
    expect(lib.changedElsewhere()).toBe(true)
  },
)

test('the token only the server can set comes first', async () => {
  browser.cookie = 'postquay-csrf=planted; __Host-postquay-csrf=alex'
  expect(lib.changedElsewhere()).toBe(false)
  browser.cookie = 'postquay-csrf=local'
  await lib.identify(() => Promise.resolve({ me: {} }))
  expect(lib.token()).toBe('local')
})

test('who is signed in is asked again when it changes during the question', async () => {
  const ask = vi.fn(async () => {
    const me = { name: ask.mock.calls.length === 1 ? 'alex' : 'robin' }
    signIn('robin')
    return { me }
  })
  expect(await lib.identify(ask)).toEqual({ me: { name: 'robin' } })
  expect(ask).toHaveBeenCalledTimes(2)
})

test('only a refusal takes loaded content away, a lost connection does not', () => {
  const error = (code: string) => new lib.ApiError(code, '')
  expect(['not_found', 'forbidden'].map((code) => lib.isWithdrawn(error(code)))).toEqual([
    true,
    true,
  ])
  expect(['offline', 'unknown'].map((code) => lib.isWithdrawn(error(code)))).toEqual([false, false])
})

test('a change that was cut off is not called a failure', async () => {
  const told = (method: string) =>
    lib.api(method, '/people').then(
      () => '',
      (cause) => lib.messageOf(cause),
    )
  for (const status of [408, 502, 504]) {
    fetched.mockResolvedValue(reply(status))
    expect(await told('POST')).toContain('may have been done')
    expect(await told('GET')).not.toContain('may have been done')
  }
  fetched.mockRejectedValue(new TypeError('synthetic'))
  expect(await told('POST')).toContain('may have been done')
  expect(await told('GET')).toBe('The server did not answer. Check your connection.')
  // The answer began and broke off.
  fetched.mockResolvedValue({ ok: true, status: 200, json: () => Promise.reject(new TypeError()) })
  expect(await told('POST')).toContain('may have been done')
  expect(await told('GET')).toBe('The server did not answer. Check your connection.')
  // The server itself says that nothing was done.
  fetched.mockResolvedValue(reply(500, { error: { code: 'internal_error' } }))
  expect(await told('POST')).not.toContain('may have been done')
})
