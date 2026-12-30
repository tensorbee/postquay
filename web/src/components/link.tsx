import type { ComponentProps } from 'react'
import { go } from '@/lib/router'

/** A normal link that changes page without reloading the app. */
export function Link({ href, onClick, ...props }: ComponentProps<'a'> & { href: string }) {
  return (
    <a
      href={href}
      onClick={(event) => {
        onClick?.(event)
        if (event.defaultPrevented || event.metaKey || event.ctrlKey || event.shiftKey) return
        event.preventDefault()
        go(href)
      }}
      {...props}
    />
  )
}
