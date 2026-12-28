import { Confirm } from '@/components/confirm'
import { useState } from 'react'
import { Page, Row, Rows, Section } from '@/components/layout'
import { AccountName, PasswordField, PasswordForm } from '@/components/password'
import { Button } from '@/components/ui/button'
import { Dialog } from '@/components/ui/dialog'
import { Field, Problem } from '@/components/ui/field'
import { api, ApiError, useAction, useData, type Me, type ServerState } from '@/lib/api'
import { createPasskey, deviceName, signWithPasskey, type CreateOptions } from '@/lib/passkeys'
import { IDENTITY_CHANGED } from '@/lib/session'
import { ago, clock, day } from '@/lib/utils'

interface Passkey {
  passkey_id: string
  label: string
  created_at: string
  last_used_at: string | null
}

interface Activity {
  action: string
  actor: string | null
  person: string | null
  computer: string | null
  at: string
}

function signInAgain(cause: unknown): boolean {
  return cause instanceof ApiError && cause.code === 'passkey_required'
}

/** Prove with a passkey that the person this page shows is still here. */
async function usePasskey(me: Me) {
  const options = await api<{ challenge: string; site: string }>('POST', '/sign-in/start')
  await api('POST', '/sign-in', await signWithPasskey(options))
  // The browser offers every passkey it has, also another person's.
  const now = await api<ServerState>('GET', '/state').then(
    (state) => state.me,
    () => undefined,
  )
  if (now === undefined) {
    // Nobody knows for whom this page would act now, so it loads again.
    window.dispatchEvent(new Event(IDENTITY_CHANGED))
    throw new Error('The server did not say who is signed in. Try again.')
  }
  if (now?.account_id !== me.account_id || now.organisation_id !== me.organisation_id) {
    window.dispatchEvent(new Event(IDENTITY_CHANGED))
    throw new Error('That passkey belongs to someone else, who is now signed in.')
  }
}

export function Settings({
  me,
  state,
  onChanged,
}: {
  me: Me
  state: ServerState
  onChanged: () => Promise<void>
}) {
  const passkeys = useData<{ passkeys: Passkey[] }>('/passkeys')
  const [removing, setRemoving] = useState<Passkey>()
  const [name, setName] = useState(me.organisation)
  const [saved, setSaved] = useState(false)
  const keys = useAction()
  const organisation = useAction()
  const leave = useAction()
  const [asking, setAsking] = useState(false)
  /** Adding a passkey needs a sign-in from the last few minutes. */
  const addPasskey = async () => {
    let options: CreateOptions
    try {
      options = await api<CreateOptions>('POST', '/passkeys/start')
    } catch (cause) {
      if (!signInAgain(cause)) throw cause
      if (me.has_password) {
        setAsking(true)
        return
      }
      await usePasskey(me)
      options = await api<CreateOptions>('POST', '/passkeys/start')
    }
    await api('POST', '/passkeys', {
      label: deviceName(),
      passkey: await createPasskey(options),
    })
    await Promise.all([passkeys.reload(), onChanged()])
  }
  return (
    <Page
      title="Settings"
      action={
        <Button
          variant="outline"
          disabled={leave.busy}
          onClick={() =>
            void leave.run(async () => {
              await api('POST', '/sign-out')
              await onChanged()
            })
          }
        >
          Sign out
        </Button>
      }
    >
      <Problem>{leave.error}</Problem>
      <PasswordSection me={me} onChanged={onChanged} />
      <Section
        title="Your passkeys"
        description="A passkey signs you in with your fingerprint, face or device PIN. Add one on each device."
        action={
          me.can_change && state.passkeys_work ? (
            <Button
              variant="outline"
              disabled={keys.busy}
              onClick={() => void keys.run(addPasskey)}
            >
              Add passkey
            </Button>
          ) : null
        }
      >
        <Problem>{keys.late ?? (removing ? undefined : (keys.error ?? passkeys.error))}</Problem>
        <Confirm
          open={removing !== undefined}
          title={`Remove ${removing?.label ?? ''}?`}
          description="It no longer signs you in, and every browser it signed in is signed out now."
          action="Remove"
          busy={keys.busy}
          error={keys.error}
          onClose={() => {
            keys.clear()
            setRemoving(undefined)
          }}
          onConfirm={() => {
            if (!removing) return
            void keys.run(async () => {
              await api('DELETE', `/passkeys/${removing.passkey_id}`)
              setRemoving((now) => (now === removing ? undefined : now))
              await Promise.all([passkeys.reload(), onChanged()])
            }, `Remove ${removing.label}`)
          }}
        />
        {state.passkeys_work ? null : (
          <p className="text-quiet">Passkeys need an https:// address with a name, not a number.</p>
        )}
        <Dialog
          open={asking}
          onClose={() => setAsking(false)}
          title="Confirm it is you"
          description="You signed in a while ago. Enter your password to add a passkey."
        >
          <PasswordForm
            kind="current"
            handle={me.handle}
            action="Continue"
            onSubmit={async (password) => {
              await api('POST', '/password/confirm', { password })
              setAsking(false)
              void keys.run(addPasskey)
            }}
          />
        </Dialog>
        {passkeys.data?.passkeys.length ? (
          <Rows>
            {passkeys.data.passkeys.map((passkey) => (
              <Row
                key={passkey.passkey_id}
                title={passkey.label}
                detail={`Added ${day(passkey.created_at)}, ${passkey.last_used_at ? `last used ${ago(passkey.last_used_at)}` : 'not used yet'}`}
                action={
                  me.can_change && (me.has_password || passkeys.data!.passkeys.length > 1) ? (
                    <Button
                      variant="outline"
                      size="small"
                      disabled={keys.busy}
                      aria-label={`Remove ${passkey.label}`}
                      onClick={() => {
                        keys.clear()
                        setRemoving(passkey)
                      }}
                    >
                      Remove
                    </Button>
                  ) : null
                }
              />
            ))}
          </Rows>
        ) : null}
      </Section>

      {me.admin ? (
        <Section title="Organisation">
          <form
            className="grid max-w-md gap-4"
            onSubmit={(event) => {
              event.preventDefault()
              setSaved(false)
              void organisation.run(async () => {
                await api('PATCH', '/organisation', { name })
                await onChanged()
                setSaved(true)
              })
            }}
          >
            <Field
              label="Name"
              value={name}
              maxLength={128}
              required
              disabled={!me.can_change}
              onChange={(event) => setName(event.target.value)}
            />
            <Problem>{organisation.error}</Problem>
            {me.can_change ? (
              <div className="flex items-center gap-3">
                <Button type="submit" disabled={organisation.busy}>
                  Save name
                </Button>
                <span role="status">{saved ? 'Saved' : ''}</span>
              </div>
            ) : null}
          </form>
          <p className="text-quiet">
            People use {state.address}. This server runs Postquay {state.version}.
          </p>
        </Section>
      ) : null}
      <ActivityLog everyone={me.admin} />
    </Page>
  )
}

/** One plain sentence for each recorded action. */
function sentence({ action, person, computer }: Activity): string {
  const who = person ?? 'someone'
  const what = computer ?? 'a computer'
  const sentences: Record<string, string> = {
    bootstrap_admin: `set up the server for ${who}`,
    member_add: `added ${who}`,
    role_change: `changed what ${who} can do`,
    member_disable: `turned off ${who}`,
    member_enable: `turned on ${who}`,
    member_remove: `removed ${who}`,
    device_grant: `connected ${what}`,
    device_revoke: `disconnected ${what}`,
    invite_create: `made a link for ${who}`,
    key_create: `made a script key for ${who}`,
    passkey_add: 'added a passkey',
    passkey_remove: 'removed a passkey',
    passkey_reset: `reset how ${who} signs in`,
    password_set: 'chose a password',
    password_change: 'changed their password',
    action_approve: `approved a deletion for ${who}`,
    organisation_rename: 'renamed the organisation',
  }
  return sentences[action] ?? action
}

function PasswordSection({ me, onChanged }: { me: Me; onChanged: () => Promise<void> }) {
  const [open, setOpen] = useState(false)
  const [current, setCurrent] = useState('')
  const [password, setPassword] = useState('')
  const [saved, setSaved] = useState(false)
  const { busy, error, late, run, clear } = useAction()
  const verb = me.has_password ? 'Change password' : 'Set a password'
  const save = async () => {
    const send = () =>
      api('POST', '/password', me.has_password ? { current, password } : { password })
    try {
      await send()
    } catch (cause) {
      if (me.has_password || !signInAgain(cause)) throw cause
      await usePasskey(me)
      await send()
    }
    setOpen(false)
    setSaved(true)
    await onChanged()
  }
  return (
    <Section
      title="Your password"
      description={
        me.has_password
          ? `You sign in as ${me.handle}.`
          : `You have no password. With one, you can sign in as ${me.handle} on any device.`
      }
      action={
        me.can_change ? (
          <Button
            variant="outline"
            onClick={() => {
              setCurrent('')
              setPassword('')
              setSaved(false)
              clear()
              setOpen(true)
            }}
          >
            {verb}
          </Button>
        ) : null
      }
    >
      <Problem>{late}</Problem>
      <p role="status">{saved ? 'Password saved. Your other browsers were signed out.' : ''}</p>
      <Dialog
        open={open}
        onClose={() => {
          clear()
          setOpen(false)
        }}
        title={verb}
        description="This signs out your other browsers. Your computers stay connected."
      >
        <form
          className="grid gap-5"
          onSubmit={(event) => {
            event.preventDefault()
            void run(save, verb)
          }}
        >
          <AccountName handle={me.handle} />
          {me.has_password ? (
            <PasswordField
              kind="current"
              label="Current password"
              value={current}
              onChange={setCurrent}
            />
          ) : null}
          <PasswordField kind="new" value={password} onChange={setPassword} />
          <Problem>{error}</Problem>
          <Button type="submit" disabled={busy} className="justify-self-start">
            Save password
          </Button>
        </form>
      </Dialog>
    </Section>
  )
}

function ActivityLog({ everyone }: { everyone: boolean }) {
  const log = useData<{ activity: Activity[] }>('/activity')
  return (
    <Section
      title="Activity"
      description={
        everyone
          ? 'The last 100 changes to people, computers and keys.'
          : 'The last 100 changes to your account, by you or an administrator.'
      }
    >
      <Problem>{log.error}</Problem>
      {log.data ? (
        <ol className="grid gap-2">
          {log.data.activity.map((entry, index) => (
            <li key={index} className="flex flex-wrap justify-between gap-x-6">
              <span>
                <strong>{entry.actor ?? 'The server operator'}</strong> {sentence(entry)}
              </span>
              <time dateTime={entry.at} className="text-sm text-quiet">
                {clock(entry.at)}
              </time>
            </li>
          ))}
        </ol>
      ) : null}
    </Section>
  )
}
