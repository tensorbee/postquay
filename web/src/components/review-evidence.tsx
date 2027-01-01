import { useState } from 'react'
import { Problem } from '@/components/ui/field'
import { useData } from '@/lib/api'
import { stripBidi } from '@/lib/utils'

type ReviewEvidence = {
  active_pass: number
  target: { revision: { head?: string; scope: string; checks?: string[] } }
  findings: {
    finding_id: string
    state: string
    details: { summary: string; path?: string; line?: number }
    assessment?: { evidence: string } | null
  }[]
  verdict: { result: string; head: string; evidence: string } | null
  task_reference?: string
}

function EvidencePass({ path, pass }: { path: string; pass: number }) {
  const { data, error } = useData<ReviewEvidence>(path)
  if (error) return <Problem>{error}</Problem>
  if (!data) return <p role="status">Loading review evidence…</p>
  const head = data.target.revision.head ?? data.verdict?.head
  return (
    <div className="grid gap-2 break-words">
      {head ? <p>Pass {pass} · Revision <code className="[overflow-wrap:anywhere]">{stripBidi(head)}</code></p> : null}
      <p className="whitespace-pre-wrap">{stripBidi(data.target.revision.scope)}</p>
      {!!data.target.revision.checks?.length && (
        <ul aria-label="Requester checks" className="list-disc pl-5">
          {data.target.revision.checks.map((check, index) => <li key={index}>{stripBidi(check)}</li>)}
        </ul>
      )}
      {data.findings.length > 0 && (
        <ul aria-label="Findings" className="list-disc pl-5">
          {data.findings.map((finding) => (
            <li key={finding.finding_id}>
              {stripBidi(finding.details.summary)} ({stripBidi(finding.state)})
              {finding.details.path && (
                <p className="font-mono text-xs">
                  {stripBidi(finding.details.path)}{finding.details.line ? ` line ${finding.details.line}` : ''}
                </p>
              )}
              {finding.assessment && <p>{stripBidi(finding.assessment.evidence)}</p>}
            </li>
          ))}
        </ul>
      )}
      {data.verdict && (
        <div>
          <p>Verdict · {stripBidi(data.verdict.result)}</p>
          <p className="whitespace-pre-wrap">{stripBidi(data.verdict.evidence)}</p>
        </div>
      )}
      {data.task_reference === 'unavailable' && <p>Linked task unavailable.</p>}
    </div>
  )
}

export function ReviewEvidence({ channelId, id, pass }: { channelId: string; id: string; pass: number }) {
  const [open, setOpen] = useState(false)
  return (
    <details onToggle={(event) => setOpen(event.currentTarget.open)}>
      <summary className="w-fit cursor-pointer underline underline-offset-2">Review evidence</summary>
      {open && <EvidencePass key={pass} pass={pass} path={`/channels/${channelId}/reviews/${id}?pass=${pass}`} />}
    </details>
  )
}
