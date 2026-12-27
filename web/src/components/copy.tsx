import { useEffect, useRef, useState } from 'react'
import { copyFrom } from '@/lib/clipboard'
import { Button } from './ui/button'

/** A value to paste elsewhere, with the button that copies it. */
export function Copy({ value, label }: { value: string; label: string }) {
  const [done, setDone] = useState<'Copied' | 'Selected'>()
  const shown = useRef<HTMLElement>(null)
  useEffect(() => {
    if (!done) return
    const timer = setTimeout(() => setDone(undefined), 2000)
    return () => clearTimeout(timer)
  }, [done])
  return (
    <div className="flex flex-wrap items-stretch gap-2">
      <code
        ref={shown}
        className="min-w-0 flex-1 basis-60 rounded-control bg-line px-3 py-2 font-mono text-sm break-all select-all">
        {value}
      </code>
      <Button
        aria-label={label}
        onClick={() => {
          void copyFrom(shown.current!, value).then((copied) =>
            setDone(copied ? 'Copied' : 'Selected'),
          )
        }}
      >
        <span aria-live="polite">{done ?? 'Copy'}</span>
      </Button>
    </div>
  )
}
