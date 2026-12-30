import { useState } from 'react'
import { Copy } from '@/components/copy'
import { Page, Row, Rows, Section } from '@/components/layout'
import { useRecentSignIn } from '@/components/recent-sign-in'
import { Button } from '@/components/ui/button'
import { Confirm } from '@/components/confirm'
import { Dialog } from '@/components/ui/dialog'
import { Field, Problem, SelectField } from '@/components/ui/field'
import { ApiError, api, useAction, useData, type Me } from '@/lib/api'
import { ago, day, stripBidi } from '@/lib/utils'

interface Computer {
  device_id: string
  name: string
  platform: string | null
  last_seen_at: string
  mine: boolean
  person: string
}

interface Key {
  key_id: string
  person: string
  label: string
  expires_at: string
  last_used_at: string | null
  key?: string
}

/** All browsers a person signed in with a password or passkey are one entry. */
const isBrowser = (computer: Computer) => computer.platform === 'web'

export function Computers({ me }: { me: Me }) {
  const computers = useData<{ computers: Computer[] }>('/computers')
  const [link, setLink] = useState<string>()
  const [leaving, setLeaving] = useState<Computer>()
  const { recently, question } = useRecentSignIn(me)
  const { busy, error, late, run, clear } = useAction()
  return (
    <Page
      title="Computers"
      action={
        me.can_change ? (
          <Button
            disabled={busy}
            onClick={() =>
              void run(async () => {
                const made = await recently(() => api<{ link: string }>('POST', '/computers'))
                setLink(made.link)
              })
            }
          >
            Connect a computer
          </Button>
        ) : null
      }
    >
      {question}
      <Problem>{late ?? (leaving ? undefined : (error ?? computers.error))}</Problem>
      {computers.data ? (
        <Rows>
          {computers.data.computers.map((computer) => {
            const label = stripBidi(computer.name)
            return (
              <Row
                key={computer.device_id}
                title={label}
                detail={`${computer.mine ? 'Yours' : stripBidi(computer.person)}, last used ${ago(computer.last_seen_at)}`}
                action={
                  me.can_change ? (
                    <Button
                      variant="outline"
                      size="small"
                      aria-label={`${isBrowser(computer) ? 'Sign out' : 'Disconnect'} ${label}`}
                      onClick={() => {
                        clear()
                        setLeaving(computer)
                      }}
                    >
                      {isBrowser(computer) ? 'Sign out' : 'Disconnect'}
                    </Button>
                  ) : null
                }
              />
            )
          })}
        </Rows>
      ) : null}
      <Keys me={me} />

      <Dialog
        open={link !== undefined}
        onClose={() => {
          setLink(undefined)
          void computers.reload()
        }}
        title="Connect a computer"
        description="Paste one of these into a terminal on the other computer. It works once and lasts 1 day."
      >
        <Copy value={`curl -fsSL ${link} | sh`} label="Copy the install command" />
        <p>Already installed?</p>
        <Copy value={`postquay connect ${link}`} label="Copy the connect command" />
        <Button
          variant="outline"
          className="justify-self-start"
          onClick={() => {
            setLink(undefined)
            void computers.reload()
          }}
        >
          Done
        </Button>
      </Dialog>

      <Dialog
        open={leaving !== undefined}
        onClose={() => {
          clear()
          setLeaving(undefined)
        }}
        title={
          leaving && isBrowser(leaving)
            ? `Sign ${leaving.mine ? 'out' : `${stripBidi(leaving.person)} out`} of every browser?`
            : `Disconnect ${leaving ? stripBidi(leaving.name) : ''}?`
        }
        description={
          leaving && isBrowser(leaving)
            ? 'This ends every web session with a password or passkey. Signing in opens a new one.'
            : 'It stops working now. A new link connects it again.'
        }
      >
        <Problem>{error}</Problem>
        <div className="flex gap-3">
          <Button
            disabled={busy}
            onClick={() => {
              if (!leaving) return
              void run(async () => {
                await api('DELETE', `/computers/${leaving.device_id}`)
                // Another one may have been chosen since.
                setLeaving((now) => (now === leaving ? undefined : now))
                await computers.reload()
              }, `Disconnect ${stripBidi(leaving.name)}`)
            }}
          >
            {leaving && isBrowser(leaving) ? 'Sign out' : 'Disconnect'}
          </Button>
          <Button
            variant="outline"
            onClick={() => {
              clear()
              setLeaving(undefined)
            }}
          >
            Keep
          </Button>
        </div>
      </Dialog>
    </Page>
  )
}

/** Keys for scripts, which have nobody to click a link. */
function Keys({ me }: { me: Me }) {
  const keys = useData<{ keys: Key[] }>('/keys')
  const people = useData<{
    people: {
      account_id: string
      name: string
      state: string
      workload: boolean
    }[]
  }>('/people')
  const [adding, setAdding] = useState(false)
  const [made, setMade] = useState<Key>()
  const [ending, setEnding] = useState<Key>()
  const [label, setLabel] = useState('')
  const [account, setAccount] = useState(me.account_id)
  const [days, setDays] = useState('90')
  const { recently, question } = useRecentSignIn(me)
  const { busy, error, late, run, clear } = useAction()
  // A key acts as its owner, so nobody makes one for another person here.
  const workloads =
    people.data?.people.filter((person) => person.workload && person.state === 'active') ?? []
  const selectedAccount =
    account === me.account_id || workloads.some((person) => person.account_id === account)
      ? account
      : me.account_id
  if (!me.admin && !keys.data?.keys.length && !keys.error) return null
  return (
    <Section
      title="Script keys"
      description={
        me.admin
          ? 'For CI jobs and scripts that call the server directly. People do not need one.'
          : 'Scripts that act as you. Turn off any you do not recognise.'
      }
      action={
        me.admin && me.can_change ? (
          <Button
            variant="outline"
            onClick={() => {
              clear()
              setLabel('')
              setAccount(me.account_id)
              setMade(undefined)
              setAdding(true)
            }}
          >
            Create key
          </Button>
        ) : null
      }
    >
      <Problem>{late ?? (adding || ending ? undefined : (error ?? keys.error))}</Problem>
      {keys.data?.keys.length ? (
        <Rows>
          {keys.data.keys.map((key) => {
            const label = stripBidi(key.label)
            return (
              <Row
                key={key.key_id}
                title={label}
                detail={`${stripBidi(key.person)}, ${key.last_used_at ? `last used ${ago(key.last_used_at)}` : 'never used'}, expires ${day(key.expires_at)}`}
                action={
                  me.can_change ? (
                    <Button
                      variant="outline"
                      size="small"
                      disabled={busy}
                      aria-label={`Turn off ${label}`}
                      onClick={() => {
                        clear()
                        setEnding(key)
                      }}
                    >
                      Turn off
                    </Button>
                  ) : null
                }
              />
            )
          })}
        </Rows>
      ) : null}
      <Confirm
        open={ending !== undefined}
        title={`Turn off ${ending ? stripBidi(ending.label) : ''}?`}
        description="Scripts that use this key stop working now. It cannot be turned on again."
        action="Turn off"
        busy={busy}
        error={error}
        onClose={() => {
          clear()
          setEnding(undefined)
        }}
        onConfirm={() => {
          if (!ending) return
          void run(async () => {
            await api('DELETE', `/keys/${ending.key_id}`)
            setEnding((now) => (now === ending ? undefined : now))
            await keys.reload()
          }, `Turn off ${stripBidi(ending.label)}`)
        }}
      />
      <Dialog
        open={adding}
        onClose={() => {
          clear()
          setAdding(false)
        }}
        title={made ? 'Copy the key now' : 'Create key'}
        description={
          made
            ? 'It is not shown again.'
            : workloads.length
              ? 'The key acts as the member you choose.'
              : 'The key acts as you.'
        }
      >
        {made?.key ? (
          <>
            <Copy value={made.key} label="Copy the key" />
            <Button
              variant="outline"
              className="justify-self-start"
              onClick={() => setAdding(false)}
            >
              Done
            </Button>
          </>
        ) : (
          <form
            className="grid gap-5"
            onSubmit={(event) => {
              event.preventDefault()
              void run(async () => {
                const key = await recently(async () => {
                  try {
                    return await api<Key>('POST', '/keys', {
                      account_id: selectedAccount,
                      label,
                      days: Number(days),
                    })
                  } catch (cause) {
                    if (
                      cause instanceof ApiError &&
                      cause.code === 'account_disabled' &&
                      selectedAccount !== me.account_id
                    ) {
                      const target = people.data?.people.find(
                        (person) => person.account_id === selectedAccount,
                      )
                      throw new Error(
                        `${target ? stripBidi(target.name) : 'That account'} is turned off. Turn them on before making a key.`,
                      )
                    }
                    throw cause
                  }
                })
                // Its only showing, also when the dialog was closed meanwhile.
                setMade(key)
                setEnding(undefined)
                setAdding(true)
                await keys.reload()
              }, 'Create key')
            }}
          >
            <Field
              label="What is it for?"
              placeholder="nightly build"
              value={label}
              onChange={(event) => setLabel(event.target.value)}
              maxLength={64}
              required
              autoFocus
            />
            {workloads.length ? (
              <SelectField
                label="Acts as"
                value={selectedAccount}
                onChange={(event) => setAccount(event.target.value)}
              >
                <option value={me.account_id}>{stripBidi(me.name)}</option>
                {workloads.map((person) => (
                  <option key={person.account_id} value={person.account_id}>
                    {stripBidi(person.name)}
                  </option>
                ))}
              </SelectField>
            ) : null}
            <SelectField
              label="Works for"
              value={days}
              onChange={(event) => setDays(event.target.value)}
            >
              <option value="30">30 days</option>
              <option value="90">90 days</option>
              <option value="365">1 year</option>
            </SelectField>
            <Problem>{error}</Problem>
            <Button type="submit" disabled={busy} className="justify-self-start">
              Create key
            </Button>
          </form>
        )}
      </Dialog>
      {question}
    </Section>
  )
}
