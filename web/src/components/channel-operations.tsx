import { useState } from 'react'
import { Button } from '@/components/ui/button'
import { Field, Problem } from '@/components/ui/field'
import { api, ApiError, useAction, useData } from '@/lib/api'
import { stripBidi } from '@/lib/utils'

type LifecycleAction = 'archive' | 'restore' | 'purge'
type Work = LifecycleAction | 'trim'
type Preview = {
  action: Work
  ticket: string | null
  phrase: string | null
  expires: string | null
  impact: unknown
  operationId: string
}

const labels: Record<Work, string> = {
  archive: 'Archive channel',
  restore: 'Restore channel',
  purge: 'Purge channel',
  trim: 'Trim history',
}

function Controls({ channelId, onChanged }: { channelId: string; onChanged: () => void }) {
  const base = `/channels/${channelId}`
  const lifecycle = useData<{ phase: string; restore_deadline?: string | null }>(`${base}/lifecycle`)
  const retention = useData<{ last_trim_at?: string | null }>(`${base}/retention`)
  const action = useAction()
  const [age, setAge] = useState('90')
  const [preview, setPreview] = useState<Preview>()
  const [confirmation, setConfirmation] = useState('')
  const [notice, setNotice] = useState<string>()
  const [approvalId, setApprovalId] = useState<string>()
  const phase = lifecycle.data?.phase

  function clearPreview() {
    setPreview(undefined)
    setConfirmation('')
    setApprovalId(undefined)
    action.clear()
  }

  function inspect(work: Work) {
    clearPreview()
    setNotice(undefined)
    void action.run(async () => {
      if (work === 'trim') {
        const result = await api<{
          preview_id: string | null
          phrase: string | null
          expires_at: string | null
          counts: Record<string, number>
          reasons: Record<string, number>
          cutoff: string
        }>('POST', `${base}/retention/preview`, { scope: 'server', older_than_seconds: Number(age) * 86400 })
        setPreview({
          action: work, ticket: result.preview_id, phrase: result.phrase,
          expires: result.expires_at, operationId: crypto.randomUUID(),
          impact: { cutoff: result.cutoff, included: result.counts, excluded: result.reasons },
        })
      } else {
        const result = await api<{ ticket_id: string; phrase: string; expires_at: string; impact: unknown }>(
          'POST', `${base}/lifecycle/preview`, { action: work },
        )
        setPreview({
          action: work, ticket: result.ticket_id, phrase: result.phrase,
          expires: result.expires_at, operationId: crypto.randomUUID(), impact: result.impact,
        })
      }
    })
  }

  function apply() {
    if (!preview?.ticket || !preview.phrase || confirmation !== preview.phrase) return
    const trimming = preview.action === 'trim'
    void action.run(async () => {
      const ticket = trimming ? { preview_id: preview.ticket } : { ticket_id: preview.ticket }
      try {
        await api('POST', `${base}/${trimming ? 'retention/trim' : `lifecycle/${preview.action}`}`, {
          ...ticket, operation_id: preview.operationId, confirm: confirmation,
        })
      } catch (error) {
        if (error instanceof ApiError && error.approvalId) {
          setApprovalId(error.approvalId)
          return
        }
        throw error
      }
      clearPreview()
      setNotice(`${labels[preview.action]} accepted.`)
      void lifecycle.reload()
      void retention.reload()
      onChanged()
    })
  }

  const days = Number(age)
  return (
    <div className="grid gap-3 text-sm">
      {lifecycle.error && <Problem>{lifecycle.error}</Problem>}
      {phase && <p>Channel status {phase}</p>}
      {lifecycle.data?.restore_deadline && <p>Restore by {lifecycle.data.restore_deadline}</p>}
      {phase === 'open' && (
        <Button size="small" disabled={action.busy} onClick={() => inspect('archive')}>Preview archive</Button>
      )}
      {phase === 'archived' && (
        <div className="flex flex-wrap gap-2">
          <Button size="small" disabled={action.busy} onClick={() => inspect('restore')}>Preview restore</Button>
          <Button size="small" disabled={action.busy} onClick={() => inspect('purge')}>Preview purge</Button>
        </div>
      )}
      {retention.data && phase === 'open' && (
        <form className="grid gap-2" onSubmit={(event) => { event.preventDefault(); inspect('trim') }}>
          {retention.data.last_trim_at && <p>Last trimmed {retention.data.last_trim_at}</p>}
          <Field label="Trim history older than this many days" type="number" min="1" step="1"
            value={age} onChange={(event) => setAge(event.target.value)} required />
          <Button size="small" type="submit" disabled={action.busy || !Number.isSafeInteger(days * 86400) || days < 1}>
            Preview trim
          </Button>
        </form>
      )}
      {preview && (
        <form className="grid gap-2" onSubmit={(event) => { event.preventDefault(); apply() }}>
          <h3 className="font-semibold">{labels[preview.action]}</h3>
          <pre className="whitespace-pre-wrap break-words rounded bg-line p-2 text-xs">
            {stripBidi(JSON.stringify(preview.impact, null, 2))}
          </pre>
          {preview.expires && <p>Preview expires {preview.expires}</p>}
          {preview.action === 'purge' && preview.ticket && (
            <p>Ticket <code className="break-all">{preview.ticket}</code></p>
          )}
          {preview.phrase ? (
            <>
              <Field label="Confirmation" hint={<code>{preview.phrase}</code>} value={confirmation}
                onChange={(event) => setConfirmation(event.target.value)} />
              <Button size="small" type="submit" disabled={action.busy || confirmation !== preview.phrase}>
                {labels[preview.action]}
              </Button>
            </>
          ) : <p>No eligible threads to trim.</p>}
          {approvalId && (
            <p>
              <a className="underline" href={`/approve/${encodeURIComponent(approvalId)}`}
                target="_blank" rel="noopener">Open approval</a>, then return here to confirm.
            </p>
          )}
          <Button size="small" type="button" disabled={action.busy} onClick={clearPreview}>Cancel</Button>
        </form>
      )}
      {action.error && <Problem>{action.error}</Problem>}
      {notice && <p role="status">{notice}</p>}
    </div>
  )
}

export function ChannelOperations({ channelId, onChanged }: {
  channelId: string
  onChanged: () => void
}) {
  const [open, setOpen] = useState(false)
  return (
    <details className="grid gap-3 border-b border-edge px-5 py-4"
      onToggle={(event) => setOpen(event.currentTarget.open)}>
      <summary className="mb-2 cursor-pointer font-semibold">Channel lifecycle and retention</summary>
      {open && <Controls channelId={channelId} onChanged={onChanged} />}
    </details>
  )
}
