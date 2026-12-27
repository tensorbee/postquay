import { useState } from 'react'
import { Page, Row, Rows, Section } from '@/components/layout'
import { Button } from '@/components/ui/button'
import { Field, Problem } from '@/components/ui/field'
import { api, ApiError, useAction, useData, type Me, type ServerState } from '@/lib/api'
import { createPasskey, deviceName, signWithPasskey, type CreateOptions } from '@/lib/passkeys'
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

/** Adding a passkey needs one that was used in the last few minutes. */
async function startPasskey(): Promise<CreateOptions> {
  try {
    return await api<CreateOptions>('POST', '/passkeys/start')
  } catch (cause) {
    if (!(cause instanceof ApiError) || cause.code !== 'passkey_required') throw cause
  }
  const options = await api<{ challenge: string; site: string }>('POST', '/sign-in/start')
  await api('POST', '/sign-in', await signWithPasskey(options))
  return api<CreateOptions>('POST', '/passkeys/start')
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
  const [name, setName] = useState(me.organisation)
  const [saved, setSaved] = useState(false)
  const keys = useAction()
  const organisation = useAction()
  const leave = useAction()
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
      <Section
        title="Your passkeys"
        description="Add one on each device you sign in from."
        action={
          me.can_change ? (
            <Button
              variant="outline"
              disabled={keys.busy}
              onClick={() =>
                void keys.run(async () => {
                  const options = await startPasskey()
                  await api('POST', '/passkeys', {
                    label: deviceName(),
                    passkey: await createPasskey(options),
                  })
                  await passkeys.reload()
                })
              }
            >
              Add passkey
            </Button>
          ) : null
        }
      >
        <Problem>{keys.error ?? passkeys.error}</Problem>
        {passkeys.data?.passkeys.length ? (
          <Rows>
            {passkeys.data.passkeys.map((passkey) => (
              <Row
                key={passkey.passkey_id}
                title={passkey.label}
                detail={`Added ${day(passkey.created_at)}, ${passkey.last_used_at ? `last used ${ago(passkey.last_used_at)}` : 'not used yet'}`}
                action={
                  me.can_change && passkeys.data!.passkeys.length > 1 ? (
                    <Button
                      variant="outline"
                      size="small"
                      disabled={keys.busy}
                      aria-label={`Remove ${passkey.label}`}
                      onClick={() =>
                        void keys.run(async () => {
                          await api('DELETE', `/passkeys/${passkey.passkey_id}`)
                          await passkeys.reload()
                        })
                      }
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
    passkey_reset: 'replaced their passkeys',
    action_approve: `approved a deletion for ${who}`,
    organisation_rename: 'renamed the organisation',
  }
  return sentences[action] ?? action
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
