import { useEffect, useRef, useState } from 'react'
import { Copy } from '@/components/copy'
import { NotPrivate, PasswordField, PasswordForm } from '@/components/password'
import { Welcome } from '@/components/layout'
import { Button } from '@/components/ui/button'
import { Field, Problem } from '@/components/ui/field'
import { api, ApiError, messageOf, useAction, type Invite, type ServerState } from '@/lib/api'
import { createPasskey, deviceName, signWithPasskey, type CreateOptions } from '@/lib/passkeys'
import { go } from '@/lib/router'
import { day, stripBidi } from '@/lib/utils'

/** The secret after `#` is read once and then removed from the address bar. */
function takeFragment(): string {
  const value = location.hash.slice(1)
  if (value) history.replaceState(null, '', location.pathname)
  return value
}

export function Setup({ state }: { state: ServerState }) {
  const [code, setCode] = useState(takeFragment)
  const [organisation, setOrganisation] = useState('')
  const [name, setName] = useState('')
  const [address, setAddress] = useState(state.address_is_set ? state.address : location.origin)
  const { busy, error, run, clear } = useAction()
  const [step, setStep] = useState(code ? 0 : -1)
  /** A problem belongs to the question it was about. */
  const goTo = (next: number) => {
    clear()
    setStep(next)
  }
  const questions = [
    {
      label: 'What is your organisation called?',
      value: organisation,
      set: setOrganisation,
      hint: 'Your team sees this name.',
      maxLength: 128,
    },
    {
      label: 'What is your name?',
      value: name,
      set: setName,
      hint: 'You become the first administrator.',
      maxLength: 64,
    },
    {
      label: 'What address will people use?',
      value: address,
      set: setAddress,
      hint: 'Links and passkeys work only at this address, so use the final one.',
      maxLength: 200,
    },
  ].slice(0, state.address_is_set ? 2 : 3)
  const question = questions[step]

  if (!question) {
    return (
      <Welcome title="Set up this server">
        <p>
          Paste the setup code from the terminal where the server started, or run{' '}
          <code className="font-mono">postquay server setup</code> there instead.
        </p>
        <form
          className="grid gap-5"
          onSubmit={(event) => {
            event.preventDefault()
            setCode(code.trim().split('#').pop() ?? '')
            goTo(0)
          }}
        >
          <Field
            label="Setup code"
            required
            value={code}
            onChange={(event) => setCode(event.target.value)}
          />
          <Problem>{error}</Problem>
          <Button type="submit" className="justify-self-start">
            Continue
          </Button>
        </form>
      </Welcome>
    )
  }
  const last = step === questions.length - 1
  return (
    <Welcome title="Set up this server">
      <form
        className="grid gap-5"
        onSubmit={(event) => {
          event.preventDefault()
          if (!last) {
            goTo(step + 1)
            return
          }
          void run(async () => {
            const made = await api<{ link: string }>('POST', '/setup', {
              code,
              organisation,
              name,
              address,
            }).catch((cause) => {
              if (!(cause instanceof ApiError) || cause.code !== 'invite_not_found') throw cause
              // The answers stay; only the code has to be entered again.
              setStep(-1)
              throw new Error('That setup code is not right. Copy it again from the terminal.')
            })
            location.assign(made.link)
          })
        }}
      >
        <Field
          key={step}
          label={question.label}
          hint={question.hint}
          maxLength={question.maxLength}
          value={question.value}
          onChange={(event) => question.set(event.target.value)}
          required
          autoFocus
        />
        <Problem>{error}</Problem>
        <div className="flex items-center gap-3">
          <Button type="submit" disabled={busy}>
            {last ? 'Finish setup' : 'Next'}
          </Button>
          {step > 0 ? (
            <Button variant="quiet" onClick={() => goTo(step - 1)}>
              Back
            </Button>
          ) : null}
          <span className="ml-auto text-sm text-quiet">
            Question {step + 1} of {questions.length}
          </span>
        </div>
      </form>
    </Welcome>
  )
}

/** The server accepts changes only from its own saved address. */
function ElsewhereNotice({ state }: { state: ServerState }) {
  return (
    <Problem>
      Open this page at{' '}
      <a className="font-semibold underline" href={state.address + location.pathname}>
        {state.address}
      </a>
      . Signing in works only there.
    </Problem>
  )
}

function isElsewhere(state: ServerState): boolean {
  return state.address_is_set && location.origin !== state.address
}

function passkeysHere(state: ServerState): boolean {
  return state.passkeys_work && location.origin === state.address
}

/** An invite link. It can connect a computer and set up signing in, each once. */
export function Join({
  code,
  state,
  onSignedIn,
}: {
  code: string
  state: ServerState
  onSignedIn: () => Promise<void>
}) {
  const [invite, setInvite] = useState<Invite>()
  const [problem, setProblem] = useState<unknown>()
  const [tries, setTries] = useState(0)
  const { busy, error, run } = useAction()
  const elsewhere = isElsewhere(state)
  useEffect(() => {
    if (elsewhere) return
    api<Invite>('POST', '/invite', { invite: code }).then(setInvite, setProblem)
  }, [code, elsewhere, tries])
  if (elsewhere) {
    return (
      <Welcome title="This link opens at another address">
        <ElsewhereNotice state={state} />
      </Welcome>
    )
  }
  if (problem) {
    const refused =
      problem instanceof ApiError &&
      /^(invite_|not_found|invalid_payload|account_disabled)/.test(problem.code)
    return (
      <Welcome title={refused ? 'This link does not work' : 'This link could not be checked'}>
        <Problem>{messageOf(problem)}</Problem>
        {refused ? null : (
          <Button
            className="justify-self-start"
            onClick={() => {
              setProblem(undefined)
              setTries(tries + 1)
            }}
          >
            Try again
          </Button>
        )}
      </Welcome>
    )
  }
  if (!invite) return null
  const link = `${state.address}/join/${code}`
  const signedIn = async () => {
    await onSignedIn()
    go('/', true)
  }
  const titles = {
    person: `${stripBidi(invite.name)}, join ${stripBidi(invite.organisation)}`,
    computer: 'Connect another computer',
    passkey: 'Choose a new way to sign in',
  }
  return (
    <Welcome title={titles[invite.purpose]}>
      {invite.purpose !== 'passkey' ? (
        <section className="grid gap-3">
          <h2 className="text-xl font-medium">Connect your computer</h2>
          {invite.connects ? (
            <>
              <p>
                Paste this into a terminal. It installs Postquay if needed and asks how to set up
                the folder you are in.
              </p>
              <Copy value={`curl -fsSL ${link} | sh`} label="Copy the install command" />
              <p>Already installed? Use this instead:</p>
              <Copy value={`postquay connect ${link}`} label="Copy the connect command" />
            </>
          ) : (
            <p>
              This link can no longer connect a computer. To connect one, sign in, open Computers
              and choose Connect a computer.
            </p>
          )}
        </section>
      ) : null}
      {invite.purpose !== 'computer' ? (
        <section className="grid gap-3">
          {invite.purpose === 'person' ? (
            <h2 className="text-xl font-medium">Choose a password</h2>
          ) : null}
          {invite.adds_passkey ? (
            <>
              <p>
                You sign in to this web app as <strong>{invite.handle}</strong>.
                {invite.purpose === 'passkey'
                  ? ' Your old password and passkeys stop working.'
                  : ' Do this and connect your computer within 15 minutes of each other.'}
              </p>
              {isElsewhere(state) ? (
                <ElsewhereNotice state={state} />
              ) : (
                <PasswordForm
                  kind="new"
                  label="Password"
                  handle={invite.handle}
                  action="Save password"
                  onSubmit={async (password) => {
                    await api('POST', '/join/password', { code, password })
                    await signedIn()
                  }}
                />
              )}
              <Problem>{error}</Problem>
              {passkeysHere(state) ? (
                <>
                  <p>Or use your fingerprint, face or device PIN, with no password to remember.</p>
                  <Button
                    className="justify-self-start"
                    variant="outline"
                    disabled={busy}
                    onClick={() =>
                      void run(async () => {
                        const options = await api<CreateOptions>('POST', '/join/start', { code })
                        await api('POST', '/join', {
                          code,
                          label: deviceName(),
                          passkey: await createPasskey(options),
                        })
                        await signedIn()
                      })
                    }
                  >
                    Create a passkey instead
                  </Button>
                </>
              ) : null}
            </>
          ) : (
            <p>
              This link can no longer set up signing in. If you already did,{' '}
              <a className="font-semibold underline" href="/sign-in">
                sign in
              </a>
              . If not, ask whoever runs the server for a reset link. They make it there with{' '}
              <code className="font-mono">postquay server reset {invite.handle}</code>.
            </p>
          )}
        </section>
      ) : null}
      <p className="text-sm text-quiet">This link stops working on {day(invite.expires_at)}.</p>
    </Welcome>
  )
}

interface Organisation {
  organisation_id: string
  name: string
}

export function SignIn({
  state,
  onSignedIn,
}: {
  state: ServerState
  onSignedIn: () => Promise<void>
}) {
  const { busy, error, run } = useAction()
  const started = useRef(false)
  const [opening, setOpening] = useState(false)
  const next = () => {
    // Only this app's own pages, so a crafted link cannot send anyone elsewhere.
    const wanted = new URLSearchParams(location.search).get('next') ?? ''
    const own = /^\/[a-z0-9]/.test(wanted) ? wanted : '/'
    go(location.pathname === '/sign-in' ? own : location.pathname, true)
  }
  useEffect(() => {
    if (started.current) return
    started.current = true
    const code = takeFragment()
    if (!code) return
    setOpening(true)
    void run(async () => {
      await api('POST', '/link', { code })
      await onSignedIn()
      next()
    }).finally(() => setOpening(false))
  })
  const [name, setName] = useState('')
  const [password, setPassword] = useState('')
  const [organisations, setOrganisations] = useState<Organisation[]>([])
  const enter = (organisation_id?: string) =>
    void run(async () => {
      const answer = await api<{ organisations: Organisation[] } | undefined>(
        'POST',
        '/sign-in/password',
        { name, password, organisation_id },
      )
      if (answer) {
        setOrganisations(answer.organisations)
        return
      }
      await onSignedIn()
      next()
    })
  return (
    <Welcome title={opening ? 'Opening' : 'Sign in'}>
      {opening ? null : isElsewhere(state) ? (
        <ElsewhereNotice state={state} />
      ) : organisations.length ? (
        <>
          <p>Your password opens more than one organisation. Which one?</p>
          <Problem>{error}</Problem>
          <div className="flex flex-wrap gap-3">
            {organisations.map((entry) => (
              <Button
                key={entry.organisation_id}
                variant="outline"
                // The name of an organisation can be long.
                className="h-auto min-h-10 max-w-full py-2 text-left whitespace-normal"
                disabled={busy}
                onClick={() => enter(entry.organisation_id)}
              >
                {stripBidi(entry.name)}
              </Button>
            ))}
          </div>
        </>
      ) : (
        <>
          <form
            className="grid gap-5"
            onSubmit={(event) => {
              event.preventDefault()
              enter()
            }}
          >
            <Field
              label="Name"
              autoComplete="username"
              autoCapitalize="none"
              spellCheck={false}
              maxLength={64}
              value={name}
              onChange={(event) => setName(event.target.value)}
              required
            />
            <PasswordField kind="current" value={password} onChange={setPassword} />
            <NotPrivate />
            <Problem>{error}</Problem>
            <Button type="submit" disabled={busy} className="justify-self-start">
              Sign in
            </Button>
          </form>
          {passkeysHere(state) ? (
            <Button
              variant="outline"
              className="justify-self-start"
              disabled={busy}
              onClick={() =>
                void run(async () => {
                  const options = await api<{
                    challenge: string
                    site: string
                  }>('POST', '/sign-in/start')
                  await api('POST', '/sign-in', await signWithPasskey(options))
                  await onSignedIn()
                  next()
                })
              }
            >
              Sign in with passkey
            </Button>
          ) : null}
          <p className="text-quiet">
            On a connected computer you can also run{' '}
            <code className="font-mono text-ink">postquay web</code>. If you forgot your password,
            ask an administrator for a reset link.
          </p>
        </>
      )}
    </Welcome>
  )
}
