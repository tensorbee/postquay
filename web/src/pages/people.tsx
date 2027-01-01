import { useState } from 'react'
import { Copy } from '@/components/copy'
import { Page, Row, Rows } from '@/components/layout'
import { useRecentSignIn } from '@/components/recent-sign-in'
import { Button } from '@/components/ui/button'
import { Dialog } from '@/components/ui/dialog'
import { Field, Problem } from '@/components/ui/field'
import { Menu, MenuItem } from '@/components/ui/menu'
import { api, ApiError, useAction, useData, type Me } from '@/lib/api'
import { stripBidi } from '@/lib/utils'

interface Person {
  account_id: string
  handle: string
  name: string
  role: 'admin' | 'member'
  state: 'active' | 'disabled'
  has_computer: boolean
  can_sign_in: boolean
  workload: boolean
}

type NewPerson = { name: string; admin: boolean }

type Open =
  | { kind: 'add' }
  | { kind: 'link'; title: string; description: string; link: string }
  | { kind: 'returning'; person: NewPerson }
  | { kind: 'remove'; person: Person }
  | { kind: 'step-down'; person: Person }

function detail(person: Person): string {
  const parts = [
    person.workload
      ? person.role === 'admin'
        ? 'Workload administrator'
        : 'Workload'
      : person.role === 'admin'
        ? 'Administrator'
        : 'Member',
  ]
  if (person.state === 'disabled') parts.push('turned off')
  else if (!person.has_computer && !person.can_sign_in) parts.push('has not joined yet')
  else if (!person.has_computer) parts.push('no computer connected')
  return parts.join(', ')
}

export function People({ me, onChanged }: { me: Me; onChanged: () => Promise<void> }) {
  const people = useData<{ people: Person[] }>('/people')
  const [open, setOpen] = useState<Open>()
  const [name, setName] = useState('')
  const [admin, setAdmin] = useState(false)
  const { recently, question } = useRecentSignIn(me)
  const { busy, error, late, run, clear } = useAction()
  // Each dialog starts without the error of the one before it.
  const show = (next?: Open) => {
    clear()
    setOpen(next)
  }
  const manage = me.admin && me.can_change
  const act = (what: string, work: () => Promise<void>) =>
    void run(async () => {
      await work()
      await people.reload()
    }, what)
  const change = (person: Person, body: object) =>
    act(`Change ${stripBidi(person.name)}`, () =>
      recently(() => api('PATCH', `/people/${person.account_id}`, body)),
    )
  const link = (person: Person, purpose: 'person' | 'passkey') =>
    act(`Make a link for ${stripBidi(person.name)}`, async () => {
      const made = await recently(async () => {
        try {
          return await api<{ link: string }>('POST', `/people/${person.account_id}/link`, {
            purpose,
          })
        } catch (cause) {
          if (cause instanceof ApiError && cause.code === 'account_disabled') {
            throw new Error(
              `${stripBidi(person.name)} is turned off. Turn them on before making a link.`,
            )
          }
          throw cause
        }
      })
      setOpen({
        kind: 'link',
        title: `Send this link to ${stripBidi(person.name)}`,
        description:
          purpose === 'passkey'
            ? 'They choose a new password or passkey, and the old ones stop working. It works once and lasts 1 day.'
            : 'It works once and lasts 7 days. Any earlier link stops working.',
        link: made.link,
      })
    })
  // The answer may come late, when the form is about somebody else.
  const add = (person: NewPerson, returning?: 'restore' | 'new') =>
    act(`Add ${stripBidi(person.name)}`, async () => {
      try {
        const made = await recently(() =>
          api<{ link: string }>('POST', '/people', { ...person, returning }),
        )
        setOpen({
          kind: 'link',
          title: `Send this link to ${stripBidi(person.name)}`,
          description: 'It works once and lasts 7 days.',
          link: made.link,
        })
      } catch (cause) {
        if (!(cause instanceof ApiError) || cause.code !== 'member_removed') throw cause
        setOpen({ kind: 'returning', person })
      }
    })

  return (
    <Page
      title="People"
      action={
        manage ? (
          <Button
            onClick={() => {
              setName('')
              setAdmin(false)
              show({ kind: 'add' })
            }}
          >
            Add person
          </Button>
        ) : null
      }
    >
      <Problem>{late ?? (open ? people.error : (error ?? people.error))}</Problem>
      {people.data ? (
        <Rows>
          {people.data.people.map((person) => {
            const label = stripBidi(person.name)
            return (
              <Row
                key={person.account_id}
                title={label}
                detail={detail(person)}
                action={
                  manage ? (
                    <Menu label={`Change ${label}`}>
                    {person.state === 'active' &&
                    (person.workload || !(person.has_computer || person.can_sign_in)) ? (
                      <MenuItem onSelect={() => link(person, 'person')}>
                        Make a new join link
                      </MenuItem>
                    ) : null}
                    {person.state === 'active' && (person.workload || person.can_sign_in) ? (
                      <MenuItem onSelect={() => link(person, 'passkey')}>Reset sign-in</MenuItem>
                    ) : null}
                    <MenuItem
                      onSelect={() => {
                        if (person.account_id === me.account_id && person.role === 'admin') {
                          show({ kind: 'step-down', person })
                          return
                        }
                        change(person, {
                          role: person.role === 'admin' ? 'member' : 'admin',
                        })
                      }}
                    >
                      {person.role === 'admin' ? 'Make a member' : 'Make an administrator'}
                    </MenuItem>
                    {person.account_id === me.account_id ? null : (
                      <>
                        <MenuItem
                          onSelect={() =>
                            change(person, {
                              state: person.state === 'active' ? 'disabled' : 'active',
                            })
                          }
                        >
                          {person.state === 'active' ? 'Turn off' : 'Turn on'}
                        </MenuItem>
                        <MenuItem onSelect={() => show({ kind: 'remove', person })}>
                          Remove
                        </MenuItem>
                      </>
                    )}
                  </Menu>
                ) : null
              }
            />
            )
          })}
        </Rows>
      ) : null}

      <Dialog
        open={open?.kind === 'add'}
        onClose={() => show()}
        title="Add person"
        description="You get a link to send them."
      >
        <form
          className="grid gap-5"
          onSubmit={(event) => {
            event.preventDefault()
            add({ name: name.trim(), admin })
          }}
        >
          <Field
            label="Name"
            value={name}
            onChange={(event) => setName(event.target.value)}
            maxLength={64}
            required
            autoFocus
          />
          <label className="flex items-center gap-2">
            <input
              type="checkbox"
              className="size-4 accent-ink"
              checked={admin}
              onChange={(event) => setAdmin(event.target.checked)}
            />
            Can manage people and settings
          </label>
          <Problem>{error}</Problem>
          <div className="flex flex-wrap gap-2">
            <Button type="submit" disabled={busy}>Add person</Button>
            <Button variant="outline" disabled={busy} onClick={() => show()}>Cancel</Button>
          </div>
        </form>
      </Dialog>

      <Dialog
        open={open?.kind === 'link'}
        onClose={() => show()}
        title={open?.kind === 'link' ? open.title : ''}
        description={open?.kind === 'link' ? open.description : ''}
      >
        {open?.kind === 'link' ? <Copy value={open.link} label="Copy the link" /> : null}
        <Button variant="outline" className="justify-self-start" onClick={() => show()}>
          Done
        </Button>
      </Dialog>

      <Dialog
        open={open?.kind === 'returning'}
        onClose={() => show()}
        title={`Is this the same ${open?.kind === 'returning' ? stripBidi(open.person.name) : ''}?`}
        description="Someone with that name was removed from here. Bringing them back also gives back their history and their private channels."
      >
        <Problem>{error}</Problem>
        <div className="flex flex-wrap gap-3">
          <Button
            disabled={busy}
            onClick={() => open?.kind === 'returning' && add(open.person, 'new')}
          >
            Someone new
          </Button>
          <Button
            variant="outline"
            disabled={busy}
            onClick={() => open?.kind === 'returning' && add(open.person, 'restore')}
          >
            Bring them back
          </Button>
        </div>
      </Dialog>

      <Dialog
        open={open?.kind === 'step-down'}
        onClose={() => show()}
        title="Make yourself a member?"
        description="You can no longer add people or change settings here. Only another administrator can undo this."
      >
        <Problem>{error}</Problem>
        <div className="flex gap-3">
          <Button
            disabled={busy}
            onClick={() => {
              if (open?.kind !== 'step-down') return
              const { person } = open
              act(`Change ${stripBidi(person.name)}`, async () => {
                await api('PATCH', `/people/${person.account_id}`, {
                  role: 'member',
                })
                setOpen((now) => (now === open ? undefined : now))
                await onChanged()
              })
            }}
          >
            Make me a member
          </Button>
          <Button variant="outline" onClick={() => show()}>
            Stay administrator
          </Button>
        </div>
      </Dialog>

      <Dialog
        open={open?.kind === 'remove'}
        onClose={() => show()}
        title={open?.kind === 'remove' ? `Remove ${stripBidi(open.person.name)}?` : ''}
        description="Their computers, keys, password and passkeys stop working now. Their messages stay."
      >
        <Problem>{error}</Problem>
        <div className="flex gap-3">
          <Button
            disabled={busy}
            onClick={() => {
              if (open?.kind !== 'remove') return
              const { person } = open
              act(`Remove ${stripBidi(person.name)}`, async () => {
                await api('DELETE', `/people/${person.account_id}`)
                // Another dialog may have been opened since.
                setOpen((now) => (now === open ? undefined : now))
              })
            }}
          >
            Remove
          </Button>
          <Button variant="outline" onClick={() => show()}>
            Keep
          </Button>
        </div>
      </Dialog>
      {question}
    </Page>
  )
}
