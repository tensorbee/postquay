import { useRef, useState, type ReactNode } from 'react'
import { PasswordForm } from '@/components/password'
import { Button } from '@/components/ui/button'
import { Dialog } from '@/components/ui/dialog'
import { Problem } from '@/components/ui/field'
import { api, ApiError, useAction, type Me, type ServerState } from '@/lib/api'
import { signWithPasskey } from '@/lib/passkeys'
import { IDENTITY_CHANGED } from '@/lib/session'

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

function PasskeyInstead({ me, onDone }: { me: Me; onDone: () => void }) {
  const { busy, error, run } = useAction()
  return (
    <div className="mt-4 grid gap-2">
      <Problem>{error}</Problem>
      <Button
        variant="outline"
        disabled={busy}
        onClick={() =>
          run(async () => {
            await usePasskey(me)
            onDone()
          })
        }
      >
        Use a passkey instead
      </Button>
    </div>
  )
}

interface Question {
  answer: Promise<void>
  answered: () => void
  refused: (cause: Error) => void
}

/**
 * What gives somebody a way in needs a sign-in from the last few minutes.
 * `recently` does the work, and where the server wants one it asks and does the
 * work again. The page must show `question`.
 */
export function useRecentSignIn(me: Me): {
  recently: <T>(work: () => Promise<T>) => Promise<T>
  question: ReactNode
} {
  const [asked, setAsked] = useState<Question>()
  const open = useRef<Question>(undefined)
  /** Two actions that need an answer at the same time wait for the same one. */
  const ask = () => {
    if (!open.current) {
      let answered = () => {}
      let refused: Question['refused'] = () => {}
      const answer = new Promise<void>((yes, no) => {
        answered = yes
        refused = no
      })
      open.current = { answer, answered, refused }
      setAsked(open.current)
    }
    return open.current.answer
  }
  /** An answer that comes late closes only the question it belongs to. */
  const close = (question?: Question) => {
    if (open.current !== question) return
    open.current = undefined
    setAsked(undefined)
  }
  const recently = async <T,>(work: () => Promise<T>): Promise<T> => {
    try {
      return await work()
    } catch (cause) {
      if (!(cause instanceof ApiError) || cause.code !== 'passkey_required') throw cause
    }
    if (me.has_password) {
      await ask()
    } else {
      await usePasskey(me)
    }
    return await work()
  }
  const question = (
    <Dialog
      open={asked !== undefined}
      onClose={() => {
        asked?.refused(new Error('Nothing was changed. Confirm that it is you to go on.'))
        close(asked)
      }}
      title="Confirm it is you"
      description="You signed in a while ago. Confirm that it is you to go on."
    >
      <PasswordForm
        kind="current"
        handle={me.handle}
        action="Continue"
        onSubmit={async (password) => {
          await api('POST', '/password/confirm', { password })
          close(asked)
          asked?.answered()
        }}
      />
      {me.has_passkey && 'PublicKeyCredential' in window ? (
        <PasskeyInstead
          me={me}
          onDone={() => {
            close(asked)
            asked?.answered()
          }}
        />
      ) : null}
    </Dialog>
  )
  return { recently, question }
}
