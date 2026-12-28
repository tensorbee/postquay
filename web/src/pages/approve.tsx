import { Link } from '@/components/link'
import { Page } from '@/components/layout'
import { Button } from '@/components/ui/button'
import { Problem } from '@/components/ui/field'
import { PasswordForm } from '@/components/password'
import { api, useAction, useData, type Approval, type Me, type ServerState } from '@/lib/api'
import { describe, isJob } from '@/lib/approvals'
import { signWithPasskey } from '@/lib/passkeys'

export function Approve({ id, me, state }: { id: string; me: Me; state: ServerState }) {
  const approval = useData<Approval>(`/approvals/${id}`)
  const { busy, error, run } = useAction()
  if (!approval.data) {
    return approval.error ? (
      <Page title={approval.refused ? 'Nothing to approve' : 'This request could not be loaded'}>
        <Problem>{approval.error}</Problem>
        {approval.refused ? null : (
          <Button className="justify-self-start" onClick={() => void approval.reload()}>
            Try again
          </Button>
        )}
      </Page>
    ) : null
  }
  const { title, effect } = describe(approval.data)
  const expired = new Date(approval.data.expires_at).getTime() < Date.now()
  if (approval.data.used || expired) {
    return (
      <Page title={title}>
        <p>
          {approval.data.used
            ? isJob(approval.data)
              ? 'This was approved and the deletion was started. The command that asked for it shows when it is done.'
              : 'This was approved and has been done.'
            : 'This request expired. Run the command again to ask again.'}
        </p>
      </Page>
    )
  }
  if (approval.data.approved) {
    return (
      <Page title={title}>
        <p className="text-lg font-semibold">Approved.</p>
        <p>Run the same command again within 10 minutes to finish.</p>
      </Page>
    )
  }
  return (
    <Page title={`${title}?`}>
      <p className="max-w-xl text-lg">{effect}</p>
      <p className="max-w-xl text-quiet">
        A command on one of your computers asked for this. If it was not you, close this page and
        nothing happens.
      </p>
      <Problem>{error}</Problem>
      {me.can_change ? (
        <>
          {me.has_password ? (
            <PasswordForm
              kind="current"
              handle={me.handle}
              label="Your password"
              action="Approve"
              onSubmit={async (password) => {
                approval.replace(await api<Approval>('POST', `/approvals/${id}`, { password }))
              }}
            />
          ) : null}
          {me.has_passkey && state.passkeys_work ? (
            <Button
              className="justify-self-start"
              variant={me.has_password ? 'outline' : undefined}
              disabled={busy}
              onClick={() =>
                void run(async () => {
                  const options = await api<{ challenge: string; site: string }>(
                    'POST',
                    `/approvals/${id}/start`,
                  )
                  const proof = await signWithPasskey(options)
                  approval.replace(await api<Approval>('POST', `/approvals/${id}`, proof))
                })
              }
            >
              Approve with passkey
            </Button>
          ) : null}
        </>
      ) : (
        <Problem>
          Only you can approve this, not a program on your computer.{' '}
          <Link className="font-semibold underline" href={`/sign-in?next=/approve/${id}`}>
            Sign in
          </Link>
        </Problem>
      )}
    </Page>
  )
}
