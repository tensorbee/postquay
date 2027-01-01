import { useState } from 'react'
import { Link } from '@/components/link'
import { Page } from '@/components/layout'
import { PasswordForm } from '@/components/password'
import { Button } from '@/components/ui/button'
import { Problem } from '@/components/ui/field'
import { api, useAction, useData, type Me, type ServerState } from '@/lib/api'
import { signWithPasskey } from '@/lib/passkeys'
import { stripBidi } from '@/lib/utils'

type Choice = 'approved' | 'rejected'
type SignedDecision = { result: Choice }
type ActionApproval = {
  request: {
    project: string
    role: string
    action_class: string
    target: string
    scope: string
    artifact_digest: string
    reason: string | null
    expires_at: string
  }
  expired: boolean
  decision: SignedDecision | null
}

export function ActionApprove({ id, me, state }: { id: string; me: Me; state: ServerState }) {
  const path = `/action-approvals/${encodeURIComponent(id)}`
  const approval = useData<ActionApproval>(path)
  const [choice, setChoice] = useState<Choice | null>(null)
  const [decided, setDecided] = useState<SignedDecision | null>(null)
  const { busy, error, run } = useAction()
  if (!approval.data) {
    return approval.error ? (
      <Page title="Approval request unavailable"><Problem>{approval.error}</Problem></Page>
    ) : null
  }
  const { request, decision, expired } = approval.data
  const result = decided ?? decision
  const label = choice === 'rejected' ? 'Reject' : 'Approve'
  const submit = async (proof: unknown) => {
    setDecided(await api<SignedDecision>('POST', path, { decision: choice, proof }))
  }
  return (
    <Page title="Action approval">
      <dl className="grid max-w-xl grid-cols-[minmax(6rem,auto)_minmax(0,1fr)] gap-x-4 gap-y-2 break-words">
        <dt>Project</dt><dd>{stripBidi(request.project)}</dd>
        <dt>Requesting role</dt><dd>{stripBidi(request.role)}</dd>
        <dt>Action</dt><dd>{stripBidi(request.action_class)}</dd>
        <dt>Target</dt><dd>{stripBidi(request.target)}</dd>
        <dt>Scope</dt><dd>{stripBidi(request.scope)}</dd>
        <dt>Plan digest</dt><dd className="break-all font-mono">{request.artifact_digest}</dd>
        {request.reason ? <><dt>Reason</dt><dd>{stripBidi(request.reason)}</dd></> : null}
      </dl>
      <Problem>{error}</Problem>
      {result ? (
        <p role="status" className="font-semibold">{result.result === 'approved' ? 'Approved' : 'Rejected'}</p>
      ) : expired ? (
        <p role="status">This request has expired.</p>
      ) : me.can_change ? (
        <>
          <fieldset className="flex flex-wrap gap-4" disabled={busy}>
            <legend className="mb-2 font-semibold">Decision</legend>
            <label><input type="radio" name="decision" checked={choice === 'approved'} onChange={() => setChoice('approved')} /> Approve</label>
            <label><input type="radio" name="decision" checked={choice === 'rejected'} onChange={() => setChoice('rejected')} /> Reject</label>
          </fieldset>
          {choice && me.has_password ? (
            <PasswordForm key={choice} kind="current" handle={me.handle} label="Your password" action={label}
              onSubmit={async (password) => submit({ password })}
            />
          ) : null}
          {choice && me.has_passkey && state.passkeys_work ? (
            <Button variant="outline" className="justify-self-start" disabled={busy} onClick={() => void run(async () => {
              const options = await api<{ challenge: string; site: string }>('POST', `${path}/start`, { decision: choice })
              await submit(await signWithPasskey(options))
            })}>{label} with passkey</Button>
          ) : null}
        </>
      ) : (
        <Problem><Link className="font-semibold underline" href={`/sign-in?next=/action-approval/${encodeURIComponent(id)}`}>Sign in to decide</Link></Problem>
      )}
    </Page>
  )
}
