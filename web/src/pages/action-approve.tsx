import { useRef, useState } from 'react'
import { Link } from '@/components/link'
import { Page } from '@/components/layout'
import { PasswordForm } from '@/components/password'
import { Button } from '@/components/ui/button'
import { Problem } from '@/components/ui/field'
import { ApiError, api, useAction, useData, type Me, type ServerState } from '@/lib/api'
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
  const [passwordPending, setPasswordPending] = useState(false)
  const [noLongerAvailable, setNoLongerAvailable] = useState(false)
  const { busy, error, run, clear } = useAction()
  const firstChoice = useRef<HTMLInputElement>(null)
  if (!approval.data) {
    return approval.error ? (
      <Page title="Approval request unavailable"><Problem>{approval.error}</Problem></Page>
    ) : null
  }
  const { request, decision, expired } = approval.data
  const result = decided ?? decision
  const label = choice === 'rejected' ? 'Reject' : 'Approve'
  const pending = busy || passwordPending
  const recover = async (work: () => Promise<void>) => {
    try {
      await work()
    } catch (cause) {
      if (!(cause instanceof ApiError) || cause.code !== 'stale_preview') throw cause
      setNoLongerAvailable(true)
      await approval.reload()
    }
  }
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
        <dt>Expires</dt><dd><time dateTime={request.expires_at}>{new Date(request.expires_at).toLocaleString()}</time></dd>
        {request.reason ? <><dt>Reason</dt><dd>{stripBidi(request.reason)}</dd></> : null}
      </dl>
      <Problem>{error}</Problem>
      {result ? (
        <p role="status" className="font-semibold">{result.result === 'approved' ? 'Approved' : 'Rejected'}</p>
      ) : expired || noLongerAvailable ? (
        <div>
          <p role="status">{expired ? 'This request has expired.' : 'This request is no longer available for this decision.'} Ask the requesting role for a fresh request in the project.</p>
          <Link className="font-semibold underline" href={`/fleet/${encodeURIComponent(request.project)}`}>Return to project</Link>
        </div>
      ) : me.can_change ? (
        <>
          <fieldset className="flex flex-wrap gap-4" disabled={pending}>
            <legend className="mb-2 font-semibold">Decision</legend>
            <label><input ref={firstChoice} type="radio" name="decision" checked={choice === 'approved'} onChange={() => setChoice('approved')} /> Approve</label>
            <label><input type="radio" name="decision" checked={choice === 'rejected'} onChange={() => setChoice('rejected')} /> Reject</label>
          </fieldset>
          {choice && me.has_password ? (
            <PasswordForm key={choice} kind="current" handle={me.handle} label="Your password" action={label}
              onSubmit={async (password) => {
                setPasswordPending(true)
                try {
                  await recover(() => submit({ password }))
                } finally {
                  setPasswordPending(false)
                }
              }}
            />
          ) : null}
          {choice && me.has_passkey && state.passkeys_work ? (
            <Button variant="outline" className="justify-self-start" disabled={pending} onClick={() => void run(() => recover(async () => {
              const options = await api<{ challenge: string; site: string }>('POST', `${path}/start`, { decision: choice })
              await submit(await signWithPasskey(options))
            }))}>{label} with passkey</Button>
          ) : null}
          {choice ? <Button variant="outline" className="justify-self-start" disabled={pending} onClick={() => {
            setChoice(null)
            clear()
            firstChoice.current?.focus()
          }}>Cancel decision</Button> : null}
        </>
      ) : (
        <Problem><Link className="font-semibold underline" href={`/sign-in?next=/action-approval/${encodeURIComponent(id)}`}>Sign in to decide</Link></Problem>
      )}
    </Page>
  )
}
