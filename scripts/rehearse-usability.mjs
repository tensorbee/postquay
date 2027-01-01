// Disposable browser rehearsal. It serves the installed web build and synthetic data on loopback.
import assert from 'node:assert/strict'
import { spawn } from 'node:child_process'
import { once } from 'node:events'
import { mkdir, mkdtemp, readFile, rm, writeFile } from 'node:fs/promises'
import { createServer } from 'node:http'
import { resolve } from 'node:path'

const [directory, browser = '/usr/bin/google-chrome'] = process.argv.slice(2)
if (!directory) throw new Error('Pass a directory for the screenshots and measurement file.')
await mkdir(directory, { recursive: true })
const dist = resolve('web/dist')
const time = '2027-01-01T11:00:00Z'
const head = 'b'.repeat(40)
const project = 'clinical-validation-fleet'
const channel = { channel_id: 'synthetic-channel', name: 'validation evidence', display_name: null,
  visibility: 'team', history_policy: 'from_join', phase: 'open', state: 'open', generation: 1,
  unread: 0, can_admin: true }
const me = { account_id: 'synthetic-operator', organisation_id: 'synthetic-org',
  handle: 'fixture', has_password: true, has_passkey: false, name: 'Fixture operator',
  organisation: 'Example Operations', can_change: true, admin: true }
const review = { review_id: 'synthetic-review', repository: 'Synthetic validation repository',
  base: 'a'.repeat(40), head, pass: 2, status: 'clean' }
const fleet = {
  project, observed_at: time, can_manage: true, can_send: true,
  default_channel: { channel_id: channel.channel_id, name: channel.name },
  coordinator: { role: 'lead', status: 'offline', coordinator_revision: 2, offline_since: time },
  deputies: ['validator'],
  roles: [{ role: 'lead', status: 'offline', machine_name: 'synthetic-hub', harness: 'codex',
    repo: 'synthetic-hub-repo', branch: 'fixture', last_heartbeat_utc: time, resume_command: 'postquay run codex' },
  { role: 'validator', status: 'building', machine_name: 'synthetic-spoke', harness: 'claude-code',
    repo: 'synthetic-validation-repo', branch: 'fixture', last_heartbeat_utc: time,
    resume_command: 'postquay run claude', job: { label: 'Synthetic contract validation', stage: 'Tests', percent: 65 } }],
  topics: [], approvals: [{ request_id: 'fixture-approval', role: 'validator', action_class: 'publish',
    target: 'synthetic plan output', scope: 'staging fixture' }],
  locks: [{ key: 'branch:validation-fixture', holder_role: 'lead', status: 'holder_offline' }],
  decisions: { project: [{ decision_id: 'fixture-decision', decision: 'Keep the synthetic schema revision.' }], channel: [] },
}
const prefix = `/web/api/fleet/${project}`
const data = {
  '/web/api/state': { needs_setup: false, address_is_set: true, passkeys_work: false, version: '0', me },
  '/web/api/fleet': { projects: ['archive-fleet', project] },
  '/web/api/fleet/archive-fleet': { ...fleet, project: 'archive-fleet', approvals: [] },
  [prefix]: fleet,
  '/web/api/approvals': { approvals: [] },
  '/web/api/channels': { channels: [channel] },
  [`/web/api/channels/${channel.channel_id}`]: { ...channel, head_seq: 0, agents: [], reviews: [review] },
  [`/web/api/channels/${channel.channel_id}/messages`]: {
    messages: [], next_after_seq: 0, visible_from_seq: 1, head_seq: 0, retention_revision: 0, has_more: false,
  },
  [`/web/api/channels/${channel.channel_id}/reviews/${review.review_id}`]: {
    active_pass: 2, target: { revision: { head, base: review.base, scope: 'Verify the synthetic review revision.' } },
    findings: [], verdict: { result: 'clean', head, evidence: 'The synthetic checks passed.' },
  },
  '/web/api/action-approvals/fixture-approval': { expired: true, decision: null, request: {
    role: 'validator', project, action_class: 'publish', target: 'synthetic plan output',
    scope: 'staging fixture', artifact_digest: 'c'.repeat(64), reason: null, expires_at: time,
  } },
  '/web/api/people': { people: [] },
  '/web/api/computers': { computers: [] },
}
const types = { 'app.js': 'text/javascript', 'app.css': 'text/css', 'font.woff2': 'font/woff2' }
const sends = []
let previewCount = 0
let request
const mock = createServer(async (req, res) => {
  const { pathname } = new URL(req.url, 'http://127.0.0.1')
  const json = (value, status = 200) => res.writeHead(status, { 'content-type': 'application/json' }).end(JSON.stringify(value))
  if (req.method === 'POST') {
    let body = ''
    for await (const part of req) body += part
    const parsed = JSON.parse(body)
    if (pathname === `${prefix}/conversation`) {
      sends.push(parsed)
      request = { request_id: 'fixture-request', author: { name: 'Fixture operator' },
        subject: parsed.subject, body: parsed.body, saved_at: time, state: 'saved' }
      if (sends.length === 1) {
        return res.writeHead(200, { 'content-type': 'application/json' }).end('{')
      }
      return json({ request, replayed: true })
    }
    if (pathname === `${prefix}/instruction-preview`) {
      previewCount++
      return json({ project, audience: ['lead', 'validator'], mailboxes: 2, scope: parsed.destination,
        subject: parsed.subject, body: parsed.body, confirmation: { proof: 'fixture-proof', expires_at: 99 } })
    }
    return json({ error: { code: 'forbidden' } }, 403)
  }
  if (pathname === `${prefix}/conversation`) return json({ requests: request ? [request] : [], has_more: false })
  if (Object.hasOwn(data, pathname)) return json(data[pathname])
  if (pathname.startsWith('/web/api/')) return json({ error: { code: 'not_found' } }, 404)
  const asset = pathname.split('/').at(-1)
  if (Object.hasOwn(types, asset)) return res.writeHead(200, { 'content-type': types[asset] }).end(await readFile(resolve(dist, asset)))
  if (pathname.startsWith('/web/')) return res.writeHead(404).end()
  return res.writeHead(200, { 'content-type': 'text/html' }).end(await readFile(resolve(dist, 'index.html')))
})
mock.listen(0, '127.0.0.1')
await once(mock, 'listening')
const origin = `http://127.0.0.1:${mock.address().port}`
const profile = await mkdtemp('/tmp/postquay-usability-')
const chrome = spawn(browser, [
  '--headless', '--no-sandbox', '--no-first-run', '--no-default-browser-check', '--disable-background-networking',
  '--disable-component-update', '--disable-sync', '--disable-features=MediaRouter,OptimizationHints,Translate',
  '--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE localhost, EXCLUDE 127.0.0.1',
  '--proxy-server=http://127.0.0.1:9', '--remote-debugging-port=0', `--user-data-dir=${profile}`, 'about:blank',
], { stdio: 'ignore' })
const exited = once(chrome, 'exit')
const pause = () => new Promise(resolve => setTimeout(resolve, 25))
async function until(check) {
  const end = Date.now() + 12_000
  while (Date.now() < end) {
    try {
      const value = await check()
      if (value) return value
    } catch {}
    await pause()
  }
  throw new Error('The local browser rehearsal did not reach its expected state.')
}
try {
  const port = (await until(() => readFile(`${profile}/DevToolsActivePort`, 'utf8'))).split('\n')[0]
  const [tab] = await (await fetch(`http://127.0.0.1:${port}/json/list`)).json()
  const socket = new WebSocket(tab.webSocketDebuggerUrl)
  await once(socket, 'open')
  let sequence = 0
  const pending = new Map()
  socket.addEventListener('message', ({ data }) => {
    const reply = JSON.parse(data)
    const call = pending.get(reply.id)
    if (!call) return
    pending.delete(reply.id)
    if (reply.error) call.reject(new Error(reply.error.message))
    else call.resolve(reply.result)
  })
  const send = (method, params = {}) => new Promise((resolve, reject) => {
    pending.set(++sequence, { resolve, reject })
    socket.send(JSON.stringify({ id: sequence, method, params }))
  })
  const read = async (expression) => {
    const result = await send('Runtime.evaluate', { expression, returnByValue: true, awaitPromise: true })
    if (result.exceptionDetails) throw new Error(result.exceptionDetails.exception?.description ?? 'Browser evaluation failed')
    return result.result.value
  }
  const navigate = async (path) => {
    await send('Page.navigate', { url: origin + path })
    await until(() => read('document.querySelector("main") !== null'))
  }
  const contains = (text) => until(() => read(`document.body.innerText.includes(${JSON.stringify(text)})`))
  const click = (name, selector = 'button, summary, a') => until(() => read(`(() => {
    const item = Array.from(document.querySelectorAll(${JSON.stringify(selector)}))
      .find(element => element.getClientRects().length && element.textContent.trim() === ${JSON.stringify(name)});
    if (!item || item.disabled) return false;
    item.click();
    return true;
  })()`))
  const choose = (label, kind) => until(() => read(`(() => {
    const item = Array.from(document.querySelectorAll('label')).find(element => element.textContent.trim() === ${JSON.stringify(label)})?.querySelector(${JSON.stringify(kind)});
    if (!item) return false;
    item.click();
    return true;
  })()`))
  const type = async (label, value) => {
    await until(() => read(`(() => {
      const item = Array.from(document.querySelectorAll('label')).find(element => element.textContent.trim() === ${JSON.stringify(label)})?.querySelector('textarea');
      if (!item) return false;
      item.focus();
      return true;
    })()`))
    await send('Input.insertText', { text: value })
  }
  const viewport = (width, height = 900) => send('Emulation.setDeviceMetricsOverride', {
    width, height, deviceScaleFactor: 1, mobile: width < 480,
  })
  const capture = async (name) => {
    const screenshot = await send('Page.captureScreenshot', { format: 'png' })
    await writeFile(resolve(directory, `${name}.png`), Buffer.from(screenshot.data, 'base64'))
  }
  const measures = []
  const timed = async (journey, work) => {
    const began = performance.now()
    await work()
    measures.push({ journey, ms: Math.round(performance.now() - began), completed: true })
  }
  await viewport(1280)
  await navigate('/')
  await timed('Choose project, recover a status send, preview and cancel instruction', async () => {
    await click('Fleet')
    await until(() => read(`(() => {
      const select = document.querySelector('main select');
      if (!select) return false;
      select.value = ${JSON.stringify(project)};
      select.dispatchEvent(new Event('change', { bubbles: true }));
      return true;
    })()`))
    await until(() => read(`location.pathname === '/fleet/${project}'`))
    await click('Chat with coordinator')
    await click('Ask for status')
    try { await click('Retry request') } catch (error) { console.log(await read('document.body.innerText')); throw error }
    await contains('Waiting for coordinator')
    assert.deepEqual(sends[0], sends[1])
    await choose('Whole project', 'input[type=radio]')
    await type('Instruction message', 'Hold the synthetic validation until review.')
    await click('Preview instruction')
    await contains('Audience (2 mailboxes)')
    await click('Back to edit')
    assert.equal(previewCount, 1)
  })
  await capture('fleet-instruction-wide')
  await read("document.querySelector('main').scrollTop=0; window.scrollTo(0,0)")
  await capture('fleet-wide')
  await viewport(320)
  await contains('Waiting for coordinator')
  const dimensions = await read('({viewport:innerWidth, layout:document.documentElement.scrollWidth})')
  assert.deepEqual(dimensions, { viewport: 320, layout: 320 })
  await read("document.querySelector('main').scrollTop=0; window.scrollTo(0,0)")
  await capture('fleet-narrow')
  await viewport(1280)
  await timed('Find the exact revision and current verdict', async () => {
    await navigate(`/channels/${channel.channel_id}`)
    await contains('Clean · Pass 2')
    await contains(head)
    await click('Review evidence')
    await contains('The synthetic checks passed.')
  })
  await timed('Inspect an expired approval and its action scope', async () => {
    await navigate('/action-approval/fixture-approval')
    await contains('staging fixture')
    await contains('This request has expired.')
  })
  for (const [path, heading] of [['/people', 'People'], ['/computers', 'Computers']]) {
    await navigate(path)
    await contains(heading)
  }
  const result = { ...await send('Browser.getVersion'), dimensions, measures, sameRetry: true }
  await writeFile(resolve(directory, 'browser-measures.json'), JSON.stringify(result, null, 2) + '\n')
  socket.close()
  console.log(JSON.stringify(result))
} finally {
  chrome.kill()
  mock.closeAllConnections()
  mock.close()
  await exited.catch(() => {})
  await rm(profile, { recursive: true, force: true, maxRetries: 5 })
}
