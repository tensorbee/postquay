import { useEffect, useRef, useState } from 'react'

const FIRST_WAIT = 1_000
const LONGEST_WAIT = 30_000

export type Connection = 'Connecting' | 'Live' | 'Reconnecting'

/** Follow changes. The callback gets a channel, or nothing for "reload all". */
export function useLive(onChange: (channelId?: string) => void): Connection {
  const [connection, setConnection] = useState<Connection>('Connecting')
  const callback = useRef(onChange)
  callback.current = onChange
  useEffect(() => {
    let source: EventSource
    let timer: number | undefined
    let wait = FIRST_WAIT
    let seen = false
    const open = () => {
      source = new EventSource('/web/api/live')
      source.onopen = () => {
        wait = FIRST_WAIT
        setConnection('Live')
        // Anything sent while the connection was down is picked up here.
        if (seen) callback.current()
        seen = true
      }
      source.onerror = () => {
        setConnection('Reconnecting')
        seen = true
        // The browser retries a lost connection by itself, but gives up for good
        // when the server answers with an error, for example while restarting.
        if (source.readyState !== EventSource.CLOSED) return
        timer = window.setTimeout(() => {
          // Also finds out whether this browser was signed out.
          callback.current()
          open()
        }, wait)
        wait = Math.min(wait * 2, LONGEST_WAIT)
      }
      source.addEventListener('channel', (event) => {
        callback.current(JSON.parse(event.data).channel_id)
      })
      source.addEventListener('reload', () => callback.current())
    }
    open()
    return () => {
      window.clearTimeout(timer)
      source.close()
    }
  }, [])
  return connection
}
