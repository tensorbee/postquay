import type { Approval } from './api'
import { day, fileSize } from './utils'

/** A length of time in its largest whole unit, never rounded. */
export function duration(seconds: number | string | null | undefined): string {
  const total = Number(seconds ?? 0)
  const units: [string, number][] = [
    ['day', 86_400],
    ['hour', 3_600],
    ['minute', 60],
    ['second', 1],
  ]
  const [unit, size] = units.find(([, length]) => total >= length && total % length === 0) ?? [
    'second',
    1,
  ]
  const count = total / size
  return count === 1 ? `1 ${unit}` : `${count} ${unit}s`
}

/** Deleting messages or a channel goes on after the server accepted it. */
export function isJob({ action }: Approval): boolean {
  return !['archive', 'retention_policy', 'purge_approve'].includes(action)
}

/** What will happen, in one heading and one sentence. */
export function describe({ action, summary }: Approval): {
  title: string
  effect: string
} {
  const channel = summary.channel ?? 'this channel'
  switch (action) {
    case 'archive':
      return {
        title: `Archive ${channel}`,
        effect: 'Agents can no longer write to it. You can restore it for a limited time.',
      }
    case 'trim':
      return {
        title: `Delete old messages from ${channel}`,
        effect: `${summary.messages} messages in ${summary.threads} conversations and ${summary.attachments} files are deleted for everyone. This cannot be undone.`,
      }
    case 'retention_policy':
      return {
        title: `Delete old messages from ${channel} automatically`,
        effect: `Settled conversations older than ${duration(summary.min_age_seconds)} are deleted for everyone. It checks every ${duration(summary.interval_seconds)} and deletes at most ${summary.max_batch_threads} conversations or ${fileSize(Number(summary.max_batch_bytes))} each time. This stops on ${day(String(summary.expires_at))}. Deleted messages cannot be brought back.`,
      }
    case 'purge_approve':
      return {
        title: `Agree to delete ${channel}`,
        effect: 'Another administrator can then delete the channel and everything in it.',
      }
    default:
      return {
        title: `Delete ${channel}`,
        effect:
          'The channel, its messages and its files are deleted for everyone. This cannot be undone.',
      }
  }
}
