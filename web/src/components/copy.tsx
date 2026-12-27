import { useEffect, useState } from 'react'
import { Button } from './ui/button'

/** A value to paste elsewhere, with the button that copies it. */
export function Copy({ value, label }: { value: string; label: string }) {
  const [copied, setCopied] = useState(false)
  useEffect(() => {
    if (!copied) return
    const timer = setTimeout(() => setCopied(false), 2000)
    return () => clearTimeout(timer)
  }, [copied])
  return (
    <div className="flex flex-wrap items-stretch gap-2">
      <code className="min-w-0 flex-1 basis-60 rounded-control bg-line px-3 py-2 font-mono text-sm break-all select-all">
        {value}
      </code>
      <Button
        aria-label={label}
        onClick={() => {
          void navigator.clipboard.writeText(value).then(() => setCopied(true))
        }}
      >
        <span aria-live="polite">{copied ? 'Copied' : 'Copy'}</span>
      </Button>
    </div>
  )
}
