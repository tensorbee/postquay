import { useCallback, useEffect, useRef, useState, type Dispatch, type SetStateAction } from 'react'
import { ProjectInstruction } from '@/components/project-instruction'
import { CoordinatorChat, type ChatDraft } from '@/components/coordinator-chat'
import { Copy } from '@/components/copy'
import { Link } from '@/components/link'
import { Page } from '@/components/layout'
import { Button } from '@/components/ui/button'
import { Field, Problem } from '@/components/ui/field'
import { api, useAction, useData, type Me } from '@/lib/api'
import { hasGuardedContent } from '@/lib/content-guard'
import { go } from '@/lib/router'
import { stripBidi } from '@/lib/utils'

type Role = {
  role: string
  status: string
  machine_name: string
  harness: string
  repo: string
  branch: string | null
  last_heartbeat_utc: string
  resume_command: string
  job?: { label: string; stage: string | null; percent: number | null }
}
type View = {
  project: string
  observed_at?: string
  default_channel?: { channel_id: string; agent?: string | null } | null
  can_manage: boolean
  can_send: boolean
  coordinator: { role: string; status: string; coordinator_revision: number; offline_since: string | null } | null
  deputies: string[]
  roles: Role[]
  topics: string[]
  decisions: { project: { decision_id: string; decision: string }[]; channel: { decision_id: string; decision: string }[] }
  approvals: { request_id: string; role: string; action_class: string; target: string; scope: string }[]
  locks: { key: string; holder_role: string; status: string }[]
}
type SearchHit = { kind: string; id: string; title: string; snippet: string; channel_id: string | null }

type ChatDrafts = Record<string, ChatDraft>
type SetChatDrafts = Dispatch<SetStateAction<ChatDrafts>>

export function Fleet({ project, me, chatDrafts, setChatDrafts }: {
  project?: string; me: Me; chatDrafts?: ChatDrafts; setChatDrafts?: SetChatDrafts
}) {
  const [localDrafts, setLocalDrafts] = useState<ChatDrafts>({})
  const { data, error } = useData<{ projects: string[] }>('/fleet')
  const selected = project ?? data?.projects[0]
  return (
    <Page title={selected ? stripBidi(selected) : 'Fleet'}>
      <Problem>{error}</Problem>
      {data?.projects.length ? (
        <label className="grid max-w-sm gap-2">
          Switch project
          <select value={selected ?? ''} className="w-full min-w-0 rounded-control border border-quiet bg-white p-2"
            onChange={(event) => go(`/fleet/${encodeURIComponent(event.target.value)}`)}>
            {data.projects.map((name) => <option key={name} value={name}>{stripBidi(name)}</option>)}
          </select>
        </label>
      ) : data ? <p>No fleet projects are available.</p> : null}
      {selected ? <FleetProject key={selected} project={selected} me={me}
        draft={(chatDrafts ?? localDrafts)[`/fleet/${encodeURIComponent(selected)}`]}
        setChatDrafts={setChatDrafts ?? setLocalDrafts} /> : null}
    </Page>
  )
}

function FleetProject({ project, me, draft, setChatDrafts }: {
  project: string; me: Me; draft?: ChatDraft; setChatDrafts: SetChatDrafts
}) {
  const path = `/fleet/${encodeURIComponent(project)}`
  const { data, error, refused, reload } = useData<View>(path)
  const promotion = useAction()
  const [chatOpen, setChatOpen] = useState<boolean | null>(null)
  const chatSection = useRef<HTMLDivElement>(null)
  const changeDraft = useCallback((update: (current?: ChatDraft) => ChatDraft | undefined) => {
    setChatDrafts(previous => {
      const next = update(previous[path])
      if (next === previous[path]) return previous
      const drafts = { ...previous }
      if (next) drafts[path] = next
      else delete drafts[path]
      return drafts
    })
  }, [path, setChatDrafts])
  useEffect(() => {
    if (refused || (data && !data.can_send) || !me.can_change) changeDraft(() => undefined)
  }, [refused, data, me.can_change, changeDraft])
  useEffect(() => {
    const timer = window.setInterval(() => {
      if (document.visibilityState === 'visible') void reload()
    }, 5_000)
    return () => window.clearInterval(timer)
  }, [reload])
  if (!data) return <Problem>{error}</Problem>
  const { coordinator } = data
  const canManage = me.can_change && data.can_manage
  const deputies = data.roles.filter((role) => data.deputies.includes(role.role) && ['active', 'building'].includes(role.status))
  return (
    <div className="grid min-w-0 gap-7">
      <Problem>{error ?? promotion.error}</Problem>
      <nav aria-label="Project navigation" className="flex flex-wrap items-center gap-x-5 gap-y-2 text-sm [&>a]:py-0.5">
        {me.can_change && data.can_send ? <a className="font-medium underline underline-offset-2"
          href="#project-conversation" onClick={(event) => {
            event.preventDefault()
            if (chatOpen) chatSection.current?.querySelector('textarea')?.focus()
            else setChatOpen(true)
          }}>Coordinator chat</a> : null}
        <a className="font-medium underline underline-offset-2" href="#project-work">Pending work</a>
        <a className="font-medium underline underline-offset-2" href="#project-roles">Role health</a>
        <a className="font-medium underline underline-offset-2" href="#project-settings">Project settings</a>
      </nav>
      <section id="coordinator-health" tabIndex={-1} aria-label="Coordinator health" className="grid gap-3 rounded-control border border-edge bg-raise p-4">
        <h2 className="font-semibold">Coordinator</h2>
        {coordinator ? (
          <>
            <p role="status">{stripBidi(coordinator.role)} · {stripBidi(coordinator.status)}</p>
            {coordinator.status === 'offline' && canManage ? (
              <div className="flex flex-wrap gap-2">
                {deputies.map((deputy) => (
                  <Button key={deputy.role} disabled={promotion.busy} onClick={() => void promotion.run(async () => {
                    await api('POST', `${path}/promote`, {
                      role: deputy.role, expected_revision: coordinator.coordinator_revision,
                    })
                    await reload()
                  })}>Promote {stripBidi(deputy.role)}</Button>
                ))}
              </div>
            ) : null}
          </>
        ) : <p>No coordinator configured.</p>}
      </section>
      {me.can_change && data.can_send ? (
        <div id="project-conversation" ref={chatSection} tabIndex={-1} className="grid min-w-0 gap-3">
          <Button className="justify-self-start" aria-expanded={!!chatOpen}
            aria-controls={chatOpen ? 'coordinator-chat' : undefined}
            onClick={() => setChatOpen(!chatOpen)}>
            {chatOpen ? 'Hide coordinator chat' : 'Chat with coordinator'}
          </Button>
          {chatOpen !== null ? (
            <div hidden={!chatOpen}>
              <CoordinatorChat path={path} project={project} coordinator={coordinator} open={chatOpen}
                draft={draft} changeDraft={changeDraft} />
            </div>
          ) : null}
        </div>
      ) : null}
      <details className="min-w-0 rounded-control border border-edge p-4">
        <summary className="cursor-pointer font-semibold">Project status</summary>
        {data.observed_at ? <p className="mt-2">Observed <time dateTime={data.observed_at}>
          {new Date(data.observed_at).toLocaleString()}
        </time> from fleet records.</p> : null}
        <p>{data.roles.length} registered roles · {data.locks.length} recorded locks{canManage ? ` · ${data.approvals.length} pending approvals` : null}</p>
        {data.roles.filter(role => role.job).map(role => (
          <p className="[overflow-wrap:anywhere]" key={role.role}>{stripBidi(role.role)} · {stripBidi(role.job?.label ?? '')}</p>
        ))}
      </details>
      <section id="project-work" tabIndex={-1} aria-labelledby="project-work-heading"
        className="grid gap-2 rounded-control border border-edge bg-white p-4">
        <h2 id="project-work-heading" className="font-semibold">Pending work</h2>
        {data.default_channel && data.default_channel.agent !== null ? (
          <Link className="w-fit font-medium underline underline-offset-2"
            href={`/channels/${encodeURIComponent(data.default_channel.channel_id)}#channel-reviews`}>
            Review evidence
          </Link>
        ) : null}
        {data.approvals.length ? <ul className="grid gap-2">
          {data.approvals.map((item) => <li key={item.request_id} className="break-words">
            <Link className="font-medium underline" href={`/action-approval/${item.request_id}`}>
              {stripBidi(item.action_class)} · {stripBidi(item.target)}
            </Link>{' '}<span className="text-quiet">{stripBidi(item.role)} · {stripBidi(item.scope)}</span>
          </li>)}
        </ul> : <p className="text-quiet">No pending approvals.</p>}
      </section>
      {me.can_change && data.can_send ? <ProjectInstruction path={path} project={project} roles={data.roles} /> : null}
      <section id="project-roles" tabIndex={-1} aria-labelledby="project-roles-heading" className="grid gap-3">
        <h2 id="project-roles-heading" className="font-semibold">Role health</h2>
        <div className="grid min-w-0 gap-3 sm:grid-cols-2 2xl:grid-cols-3">
          {data.roles.map((role) => <RoleCard key={role.role} role={role} />)}
        </div>
        {data.roles.length === 0 ? <p>No roles registered.</p> : null}
      </section>
      <section id="project-settings" tabIndex={-1} aria-labelledby="project-settings-heading"
        className="grid min-w-0 gap-4 border-t border-edge pt-5">
        <h2 id="project-settings-heading" className="font-semibold">Project settings</h2>
        <a className="w-fit font-medium underline underline-offset-2" href="#coordinator-health">Coordinator recovery</a>
        <section aria-label="Pinned decisions" className="grid gap-3">
          <h3 className="font-semibold">Pinned decisions</h3>
          {data.decisions.project.length || data.decisions.channel.length ? <ul className="grid gap-2">
            {[...data.decisions.project, ...data.decisions.channel].map((item) => (
              <li key={item.decision_id} className="break-words">{stripBidi(item.decision)}</li>
            ))}
          </ul> : <p className="text-quiet">No visible pinned decisions.</p>}
        </section>
        <section aria-label="Allocation locks" className="grid gap-3">
          <h3 className="font-semibold">Allocation locks</h3>
          {data.locks.length ? <ul className="grid gap-2">
            {data.locks.map((lock) => <li key={lock.key} className="break-words">
              <code>{stripBidi(lock.key)}</code>{' '}· {stripBidi(lock.holder_role)} · {stripBidi(lock.status)}
            </li>)}
          </ul> : <p className="text-quiet">No locks held.</p>}
        </section>
        <FleetSearch path={path} />
      </section>
    </div>
  )
}

function RoleCard({ role }: { role: Role }) {
  return (
    <article className="grid min-w-0 gap-3 rounded-control border border-edge bg-white p-4">
      <h3 className="break-words font-semibold">{stripBidi(role.role)} <span className="text-quiet">· {stripBidi(role.status)}</span></h3>
      <dl className="grid min-w-0 grid-cols-[auto_minmax(0,1fr)] gap-x-3 gap-y-1 text-sm break-words">
        <dt>Machine</dt><dd>{stripBidi(role.machine_name)}</dd>
        <dt>Harness</dt><dd>{stripBidi(role.harness)}</dd>
        <dt>Repository</dt><dd>{stripBidi(role.repo)}</dd>
        {role.branch ? <><dt>Branch</dt><dd>{stripBidi(role.branch)}</dd></> : null}
        <dt>Heartbeat</dt><dd>{stripBidi(role.last_heartbeat_utc)}</dd>
        {role.job ? <>
          <dt>Job</dt><dd>{stripBidi(role.job.label)}{role.job.stage ? ` · ${stripBidi(role.job.stage)}` : ''}</dd>
          {role.job.percent !== null ? <><dt>Progress</dt><dd>{role.job.percent}%</dd></> : null}
        </> : null}
      </dl>
      {role.resume_command ? <Copy value={stripBidi(role.resume_command)} label={`Copy resume command for ${stripBidi(role.role)}`} /> : null}
    </article>
  )
}

function FleetSearch({ path }: { path: string }) {
  const [query, setQuery] = useState('')
  const [hits, setHits] = useState<SearchHit[]>()
  const { busy, error, run } = useAction()
  return (
    <section aria-label="Search fleet history" className="grid min-w-0 gap-3">
      <h2 className="font-semibold">Search</h2>
      <form className="flex max-w-xl flex-wrap items-end gap-2" onSubmit={(event) => {
        event.preventDefault()
        setHits(undefined)
        void run(async () => {
          if (hasGuardedContent(query)) throw new Error('The query contains content refused by the pre-send policy.')
          const answer = await api<{ hits: SearchHit[] }>('GET', `${path}/search?query=${encodeURIComponent(query)}`)
          setHits(answer.hits)
        })
      }}>
        <div className="min-w-0 flex-1 basis-44"><Field label="Search fleet history" required maxLength={256}
          value={query} onChange={(event) => setQuery(event.target.value)} /></div>
        <Button type="submit" disabled={busy}>Search</Button>
      </form>
      <Problem>{error}</Problem>
      {hits ? hits.length ? <ul className="grid min-w-0 gap-2">
        {hits.map((hit) => <li key={`${hit.kind}:${hit.id}`} className="break-words">
          {hit.channel_id ? <Link className="font-medium underline" href={`/channels/${hit.channel_id}`}>{stripBidi(hit.title)}</Link> : <strong>{stripBidi(hit.title)}</strong>}
          <p>{stripBidi(hit.snippet)}</p>
        </li>)}
      </ul> : <p role="status">No results.</p> : null}
    </section>
  )
}
