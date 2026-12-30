import { Confirm } from '@/components/confirm'
import { useState } from 'react'
import { Page, Row, Rows, Section } from '@/components/layout'
import { AccountName, NotPrivate, PasswordField } from '@/components/password'
import { useRecentSignIn } from '@/components/recent-sign-in'
import { Button } from '@/components/ui/button'
import { Dialog } from '@/components/ui/dialog'
import { Field, Problem } from '@/components/ui/field'
import { api, SIGNED_OUT, useAction, useData, type Me, type ServerState } from '@/lib/api'
import { createPasskey, deviceName, type CreateOptions } from '@/lib/passkeys'
import { ago, clock, day, stripBidi } from '@/lib/utils'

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
  const { recently, question } = useRecentSignIn(me)
  const addPasskey = async () => {
    const options = await recently(() => api<CreateOptions>('POST', '/passkeys/start'))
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
              window.dispatchEvent(new Event(SIGNED_OUT))
            })
          }
        >
          Sign out
        </Button>
      }
    >
      <Problem>{leave.error}</Problem>
      {question}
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
          title={`Remove ${removing ? stripBidi(removing.label) : ''}?`}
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
            }, `Remove ${stripBidi(removing.label)}`)
          }}
        />
        {state.passkeys_work ? null : (
          <p className="text-quiet">Passkeys need an https:// address with a name, not a number.</p>
        )}
        {passkeys.data?.passkeys.length ? (
          <Rows>
            {passkeys.data.passkeys.map((passkey) => {
              const label = stripBidi(passkey.label)
              return (
                <Row
                  key={passkey.passkey_id}
                  title={label}
                  detail={`Added ${day(passkey.created_at)}, ${passkey.last_used_at ? `last used ${ago(passkey.last_used_at)}` : 'not used yet'}`}
                  action={
                    me.can_change && (me.has_password || passkeys.data!.passkeys.length > 1) ? (
                      <Button
                        variant="outline"
                        size="small"
                        disabled={keys.busy}
                        aria-label={`Remove ${label}`}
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
              )
            })}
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
  const who = person ? stripBidi(person) : 'someone'
  const what = computer ? stripBidi(computer) : 'a computer'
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
    action_approve: `approved a request from ${who}`,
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
  const { recently, question } = useRecentSignIn(me)
  const verb = me.has_password ? 'Change password' : 'Set a password'
  const save = async () => {
    await recently(() =>
      api('POST', '/password', me.has_password ? { current, password } : { password }),
    )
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
      {question}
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
          <NotPrivate />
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
                <strong>{entry.actor ? stripBidi(entry.actor) : 'The server operator'}</strong>{' '}
                {sentence(entry)}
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
