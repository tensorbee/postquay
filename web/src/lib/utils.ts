import { clsx, type ClassValue } from 'clsx'
import { twMerge } from 'tailwind-merge'

export function cn(...inputs: ClassValue[]) {
  return twMerge(clsx(inputs))
}

const relative = new Intl.RelativeTimeFormat('en', { numeric: 'auto' })

/** "5 minutes ago", or the date once it is more than a week old. */
export function ago(value: string, now = Date.now()): string {
  const seconds = Math.round((new Date(value).getTime() - now) / 1000)
  const size = Math.abs(seconds)
  if (size < 60) return 'just now'
  if (size < 3600) return relative.format(Math.round(seconds / 60), 'minute')
  if (size < 86_400) return relative.format(Math.round(seconds / 3600), 'hour')
  if (size < 604_800) return relative.format(Math.round(seconds / 86_400), 'day')
  return day(value)
}

export function day(value: string): string {
  return new Date(value).toLocaleDateString('en', {
    day: 'numeric',
    month: 'short',
    year: 'numeric',
  })
}

export function clock(value: string): string {
  const time = new Date(value)
  return time.toLocaleString('en', {
    day: 'numeric',
    month: 'short',
    year: time.getFullYear() === new Date().getFullYear() ? undefined : 'numeric',
    hour: '2-digit',
    minute: '2-digit',
  })
}

/** Strip Unicode bidi controls that can spoof filenames or device labels. */
export function stripBidi(text: string | null | undefined): string {
  return (text ?? '').replace(/[\u200e\u200f\u202a-\u202e\u2066-\u2069]/g, '')
}

/** Characters that change the direction of text can hide the real ending of a file name. */
export function fileName(name: string): string {
  return stripBidi(name)
}

export function fileSize(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`
  if (bytes < 1024 * 1024) return `${Math.round(bytes / 1024)} KB`
  return `${(bytes / 1024 / 1024).toFixed(1)} MB`
}
