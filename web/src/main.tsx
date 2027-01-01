import { setNonce } from 'get-nonce'
import { StrictMode, useCallback, useEffect, useState } from 'react'
import { createRoot } from 'react-dom/client'
import './app.css'
import { Frame, Page, Welcome } from './components/layout'
import type { ChatDraft } from './components/coordinator-chat'
import { Link } from './components/link'
import { Button } from './components/ui/button'
import { Problem } from './components/ui/field'
import {
  api,
  messageOf,
  SIGNED_OUT,
  useData,
  type Approval,
  type Me,
  type ServerState,
} from './lib/api'
import { describe } from './lib/approvals'
import { usePath } from './lib/router'
import { changedElsewhere, identify, IDENTITY_CHANGED } from './lib/session'
import { stripBidi } from './lib/utils'
import { Approve } from './pages/approve'
import { ActionApprove } from './pages/action-approve'
import { Fleet } from './pages/fleet'
import { Channels } from './pages/channels'
import { Computers } from './pages/computers'
import { People } from './pages/people'
import { Settings } from './pages/settings'
import { Join, Setup, SignIn } from './pages/welcome'

// Lets the dialog library add its one scroll-lock style under the strict policy.
const nonce = document.querySelector<HTMLMetaElement>('meta[name=csp-nonce]')?.content
if (nonce) setNonce(nonce)

export function App() {
  const path = usePath()
  const [state, setState] = useState<ServerState>()
  const [error, setError] = useState<string>()
  // Counts sign-ins from other tabs. Each one starts every page and form afresh.
  const [visit, setVisit] = useState(0)
  const refresh = useCallback(async () => {
    try {
      const now = await identify(() => api<ServerState>('GET', '/state'))
      setState(now)
      setError(undefined)
      return now
    } catch (cause) {
      setError(messageOf(cause))
      return undefined
    }
  }, [])
  const signedIn = useCallback(async () => {
    if (!(await refresh())) {
      throw new Error('You are signed in, but the page could not be loaded. Reload it.')
    }
  }, [refresh])
  useEffect(() => {
    void refresh()
    let asking = false
    const changed = async () => {
      if (asking) return
      asking = true
      if (await refresh()) setVisit((before) => before + 1)
      // Better no page than one that names a person it no longer acts for.
      else setState(undefined)
      asking = false
    }
    const look = () => {
      if (changedElsewhere()) void changed()
    }
    // The same after a sign-out.
    const signedOut = async () => {
      if (!(await refresh())) setState(undefined)
    }
    window.addEventListener(SIGNED_OUT, signedOut)
    window.addEventListener(IDENTITY_CHANGED, changed)
    window.addEventListener('focus', look)
    document.addEventListener('visibilitychange', look)
    return () => {
      window.removeEventListener(SIGNED_OUT, signedOut)
      window.removeEventListener(IDENTITY_CHANGED, changed)
      window.removeEventListener('focus', look)
      document.removeEventListener('visibilitychange', look)
    }
  }, [refresh])

  if (!state) {
    return error ? (
      <Welcome title="The server did not answer">
        <Problem>{error}</Problem>
        <Button onClick={() => void refresh()}>Try again</Button>
      </Welcome>
    ) : null
  }
  if (state.needs_setup) return <Setup state={state} />
  const join = /^\/join\/([^/]+)$/.exec(path)?.[1]
  if (join) return <Join code={join} state={state} onSignedIn={signedIn} />
  // A command-line session may look around, but `/sign-in` always offers the
  // password or passkey that lets a person change things.
  if (!state.me || path === '/sign-in') return <SignIn state={state} onSignedIn={signedIn} />
  return (
    <SignedIn
      // Nothing typed for one person is kept for another, whatever found out.
      key={`${visit} ${identityOf(state.me)}`}
      me={state.me}
      state={state}
      path={path}
      switched={visit > 0}
      onChanged={async () => {
        const now = await refresh()
        if (now?.me && identityOf(now.me) !== identityOf(state.me)) {
          setVisit((before) => before + 1)
        }
      }}
    />
  )
}

function identityOf(me: Me | null): string {
  return me ? `${me.account_id} ${me.organisation_id}` : ''
}

export function SignedIn({
  me,
  state,
  path,
  switched,
  onChanged,
}: {
  me: Me
  state: ServerState
  path: string
  /** Another tab changed the sign-in, which reset this page. */
  switched: boolean
  onChanged: () => Promise<void>
}) {
  const waiting = useData<{ approvals: Approval[] }>('/approvals')
  const { reload } = waiting
  const [told, setTold] = useState(!switched)
  const [chatDrafts, setChatDrafts] = useState<Record<string, ChatDraft>>({})
  useEffect(() => {
    const again = () => void reload()
    window.addEventListener('focus', again)
    return () => window.removeEventListener('focus', again)
  }, [reload])
  useEffect(() => void reload(), [path, reload])

  const approval = /^\/approve\/([^/]+)$/.exec(path)?.[1]
  const actionApproval = /^\/action-approval\/([^/]+)$/.exec(path)?.[1]
  const fleet = /^\/fleet\/([^/]+)$/.exec(path)?.[1]
  const channel = /^\/channels\/([^/]+)$/.exec(path)?.[1]
  const pages: Record<string, () => React.ReactNode> = {
    '/people': () => <People me={me} onChanged={onChanged} />,
    '/computers': () => <Computers me={me} />,
    '/settings': () => <Settings me={me} state={state} onChanged={onChanged} />,
    '/': () => <Channels />,
    '/fleet': () => <Fleet me={me} chatDrafts={chatDrafts} setChatDrafts={setChatDrafts} />,
    '/setup': () => (
      <Page title="This server is already set up">
        <Link className="font-semibold underline" href="/">
          Go to channels
        </Link>
      </Page>
    ),
  }
  const first = approval ? undefined : waiting.data?.approvals[0]
  return (
    <Frame
      me={me}
      path={path}
      banner={
        <>
          {told ? null : (
            <p
              role="status"
              className="flex flex-wrap items-center justify-between gap-3 border-b border-edge bg-white px-5 py-3"
            >
              The sign-in changed in another tab. You are now {stripBidi(me.name)} at{' '}
              {stripBidi(me.organisation)}.
              <Button variant="outline" size="small" onClick={() => setTold(true)}>
                OK
              </Button>
            </p>
          )}
          {first ? (
            <p className="flex flex-wrap items-center justify-between gap-3 border-b border-edge bg-white px-5 py-3 font-semibold">
              {describe(first).title} is waiting for you.
              <Link className="underline" href={`/approve/${first.approval_id}`}>
                Review it
              </Link>
            </p>
          ) : null}
          {me.can_change ? null : (
            <p className="flex flex-wrap items-center justify-between gap-3 border-b border-edge bg-white px-5 py-3">
              You can look around. To change anything, sign in with your password or passkey.
              <Link className="font-semibold underline" href={`/sign-in?next=${path}`}>
                Sign in
              </Link>
            </p>
          )}
        </>
      }
    >
      {approval ? (
        <Approve key={approval} id={approval} me={me} state={state} />
      ) : actionApproval ? (
        <ActionApprove key={actionApproval} id={actionApproval} me={me} state={state} />
      ) : fleet ? (
        <Fleet key={fleet} project={fleet} me={me} chatDrafts={chatDrafts} setChatDrafts={setChatDrafts} />
      ) : channel ? (
        <Channels channelId={channel} />
      ) : (
        (pages[path] ?? (() => <Page title="This page does not exist">{null}</Page>))()
      )}
    </Frame>
  )
}

const root = document.getElementById('root')
if (root) {
  createRoot(root).render(
    <StrictMode>
      <App />
    </StrictMode>,
  )
}
