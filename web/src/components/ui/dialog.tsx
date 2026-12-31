import { Dialog as Radix } from 'radix-ui'
import { useLayoutEffect, useRef, type ReactNode } from 'react'

/** The last place of the keyboard. A button that is switched off while it works loses it. */
let last: Element | null = null
document.addEventListener('focusin', (event) => {
  if (event.target instanceof Element) last = event.target
})

/** Where the keyboard was. An entry of a menu goes away with it, its button stays. */
function placeNow(): Element | null {
  const place = document.activeElement === document.body ? last : document.activeElement
  const menu = place?.closest('[role=menu]')
  return menu ? document.getElementById(menu.getAttribute('aria-labelledby') ?? '') : place
}

export function Dialog({
  open,
  onClose,
  title,
  description,
  children,
}: {
  open: boolean
  onClose: () => void
  title: string
  description?: ReactNode
  children: ReactNode
}) {
  const before = useRef<Element | null>(null)
  useLayoutEffect(() => {
    if (open) before.current = placeNow()
  }, [open])
  /**
   * Radix returns only to a button of its own. For one that is gone or switched
   * off, it is the dialog under this one, or else the page heading.
   */
  const goBack = (event: Event) => {
    event.preventDefault()
    if (before.current instanceof HTMLElement) before.current.focus()
    if (document.activeElement !== before.current) {
      const others = [...document.querySelectorAll<HTMLElement>('[role=dialog]')]
      const under = others.filter((dialog) => dialog !== event.target).pop()
      const place = under ?? document.querySelector('h1')
      place?.setAttribute('tabindex', '-1')
      place?.focus()
    }
  }
  return (
    <Radix.Root open={open} onOpenChange={(next) => next || onClose()}>
      <Radix.Portal>
        <Radix.Overlay className="fixed inset-0 bg-text/50" />
        <Radix.Content
          onCloseAutoFocus={goBack}
          // Radix links the description by itself; without one, say so.
          {...(description ? {} : { 'aria-describedby': undefined })}
          className="fixed top-1/2 left-1/2 grid max-h-[90dvh] w-[min(30rem,calc(100vw-2rem))] -translate-x-1/2 -translate-y-1/2 gap-5 overflow-y-auto rounded-control bg-white p-6"
        >
          <div className="grid gap-1">
            <Radix.Title className="text-xl font-medium">{title}</Radix.Title>
            {description ? (
              <Radix.Description className="text-quiet">{description}</Radix.Description>
            ) : null}
          </div>
          {children}
        </Radix.Content>
      </Radix.Portal>
    </Radix.Root>
  )
}
