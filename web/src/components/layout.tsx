import { useLayoutEffect, useRef, type ReactNode } from 'react'
import type { Me } from '@/lib/api'
import { useTitle } from '@/lib/router'
import { cn, stripBidi } from '@/lib/utils'
import { Link } from './link'
import { Logo } from './logo'
import { PoweredBy } from './powered-by'

/** Pages shown before someone has signed in. */
export function Welcome({ title, children }: { title: string; children: ReactNode }) {
  useTitle(title)
  return (
    <div className="grid min-h-dvh md:grid-cols-[minmax(16rem,2fr)_3fr]">
      <div className="flex flex-col items-start justify-between gap-6 border-edge bg-raise p-6 text-ink max-md:border-b md:border-r md:p-10">
        <Logo className="w-14 md:w-32" />
        <PoweredBy className="max-md:hidden" />
      </div>
      <main className="p-6 md:p-10 lg:px-20">
        <div className="grid max-w-lg gap-6">
          <h1 className="text-3xl font-light md:text-4xl">{title}</h1>
          {children}
          <PoweredBy className="mt-4 md:hidden" />
        </div>
      </main>
    </div>
  )
}

const places = [
  {
    href: '/',
    label: 'Channels',
    matches: (path: string) => path === '/' || path.startsWith('/channels'),
  },
  {
    href: '/fleet',
    label: 'Fleet',
    matches: (path: string) => path === '/fleet' || path.startsWith('/fleet/'),
  },
  {
    href: '/people',
    label: 'People',
    matches: (path: string) => path === '/people',
  },
  {
    href: '/computers',
    label: 'Computers',
    matches: (path: string) => path === '/computers',
  },
  {
    href: '/settings',
    label: 'Settings',
    matches: (path: string) => path === '/settings',
  },
]

/** The signed-in frame: one warm bar and the page. */
export function Frame({
  me,
  path,
  banner,
  children,
}: {
  me: Me
  path: string
  banner?: ReactNode
  children: ReactNode
}) {
  // Every page is read from its beginning, on wide viewports (inside main)
  // and on narrow viewports (< 768px) where the window itself scrolls.
  const main = useRef<HTMLElement>(null)
  useLayoutEffect(() => {
    if (main.current) main.current.scrollTop = 0
    if (typeof window !== 'undefined') {
      document.documentElement.scrollTop = 0
      document.body.scrollTop = 0
      window.scrollTo?.(0, 0)
    }
  }, [path])
  return (
    <div className="flex min-h-dvh flex-col md:h-dvh md:flex-row">
      <a href="#main-content"
        className="sr-only focus:not-sr-only focus:fixed focus:top-3 focus:left-3 focus:z-10 focus:rounded-control focus:bg-white focus:px-3 focus:py-2"
        onClick={(event) => {
          event.preventDefault()
          main.current?.focus()
        }}>Skip to main content</a>
      <header className="flex shrink-0 flex-col gap-4 border-edge bg-raise p-4 max-md:border-b md:w-56 md:gap-8 md:border-r md:p-6">
        <Link href="/" className="flex items-center gap-3">
          <Logo className="w-8 shrink-0 text-ink" />
          <span className="leading-tight font-semibold">{stripBidi(me.organisation)}</span>
        </Link>
        <nav aria-label="Main" className="-mx-2 flex flex-wrap gap-1 md:flex-col">
          {places.map((place) => {
            const here = place.matches(path)
            return (
              <Link
                key={place.href}
                href={place.href}
                aria-current={here ? 'page' : undefined}
                className={cn(
                  'rounded-control px-2 py-1.5 font-medium whitespace-nowrap hover:bg-line',
                  here && 'bg-ink text-white hover:bg-ink',
                )}
              >
                {place.label}
              </Link>
            )
          })}
        </nav>
        <div className="hidden gap-3 md:mt-auto md:grid">
          <p className="text-sm text-quiet">Signed in as {stripBidi(me.name)}</p>
          <PoweredBy />
        </div>
      </header>
      <div className="flex min-w-0 flex-1 flex-col md:overflow-hidden">
        {banner}
        <main id="main-content" tabIndex={-1} ref={main} className="min-h-0 flex-1 md:overflow-y-auto">
          {children}
          <PoweredBy className="mx-5 mb-6 md:hidden" />
        </main>
      </div>
    </div>
  )
}

export function Page({
  title,
  action,
  children,
}: {
  title: string
  action?: ReactNode
  children: ReactNode
}) {
  useTitle(title)
  return (
    <div className="grid max-w-4xl gap-8 p-5 md:p-10">
      <div className="flex flex-wrap items-center justify-between gap-4">
        <h1 className="min-w-0 text-3xl font-light [overflow-wrap:anywhere]">{title}</h1>
        {action}
      </div>
      {children}
    </div>
  )
}

export function Section({
  title,
  description,
  action,
  children,
}: {
  title: string
  description?: ReactNode
  action?: ReactNode
  children?: ReactNode
}) {
  return (
    <section className="grid gap-4">
      <div className="flex flex-wrap items-end justify-between gap-3">
        <div className="grid max-w-xl gap-1">
          <h2 className="text-xl font-medium">{title}</h2>
          {description ? <p className="text-quiet">{description}</p> : null}
        </div>
        {action}
      </div>
      {children}
    </section>
  )
}

export function Rows({ children }: { children: ReactNode }) {
  return <ul className="divide-y divide-edge border-y border-edge bg-white">{children}</ul>
}

export function Row({
  title,
  detail,
  action,
}: {
  title: ReactNode
  detail: ReactNode
  action?: ReactNode
}) {
  return (
    <li className="flex flex-wrap items-center justify-between gap-x-6 gap-y-2 px-4 py-3">
      <div className="min-w-0">
        <p className="font-semibold">{title}</p>
        <p className="text-sm text-quiet">{detail}</p>
      </div>
      {action}
    </li>
  )
}
