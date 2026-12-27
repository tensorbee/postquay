import { useState, type ReactNode } from 'react'
import { Button } from '@/components/ui/button'
import { Field, Problem } from '@/components/ui/field'
import { useAction } from '@/lib/api'

/** What a password is for tells the browser whether to fill or suggest one. */
type Kind = 'new' | 'current'

export function PasswordField({
  kind,
  value,
  onChange,
  label = kind === 'new' ? 'New password' : 'Password',
  autoFocus,
}: {
  kind: Kind
  value: string
  onChange: (value: string) => void
  label?: string
  autoFocus?: boolean
}) {
  const [shown, setShown] = useState(false)
  return (
    <div className="grid gap-2">
      <Field
        label={label}
        type={shown ? 'text' : 'password'}
        autoComplete={`${kind}-password`}
        autoCapitalize="none"
        spellCheck={false}
        hint={
          kind === 'new' ? 'At least 12 characters. A few unrelated words work well.' : undefined
        }
        minLength={kind === 'new' ? 12 : undefined}
        value={value}
        onChange={(event) => onChange(event.target.value)}
        autoFocus={autoFocus}
        required
      />
      <label className="flex items-center gap-2 justify-self-start text-sm">
        <input
          type="checkbox"
          className="size-4 accent-ink"
          checked={shown}
          onChange={(event) => setShown(event.target.checked)}
        />
        Show password
      </label>
    </div>
  )
}

/** The name a password manager saves with the password. */
export function AccountName({ handle }: { handle: string }) {
  return (
    <input
      type="text"
      name="username"
      autoComplete="username"
      value={handle}
      readOnly
      hidden
      aria-hidden="true"
    />
  )
}

/** Anyone on the way can read what an unencrypted page sends. */
export function NotPrivate() {
  if (window.isSecureContext) return null
  return (
    <Problem>
      This address is not encrypted, so others on the network could read your password. Use an
      https:// address if you can.
    </Problem>
  )
}

/** One password and one button, for choosing a password or confirming with it. */
export function PasswordForm({
  kind,
  handle,
  action,
  label,
  onSubmit,
  children,
}: {
  kind: Kind
  handle: string
  action: string
  label?: string
  onSubmit: (password: string) => Promise<void>
  children?: ReactNode
}) {
  const [password, setPassword] = useState('')
  const { busy, error, run } = useAction()
  return (
    <form
      className="grid max-w-md gap-4"
      onSubmit={(event) => {
        event.preventDefault()
        void run(() => onSubmit(password)).then((worked) => {
          if (worked) setPassword('')
        })
      }}
    >
      <AccountName handle={handle} />
      <PasswordField kind={kind} label={label} value={password} onChange={setPassword} />
      <NotPrivate />
      <Problem>{error}</Problem>
      <div className="flex flex-wrap items-center gap-3">
        <Button type="submit" disabled={busy}>
          {action}
        </Button>
        {children}
      </div>
    </form>
  )
}
