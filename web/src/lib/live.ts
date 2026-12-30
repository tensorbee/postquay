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
    let source: EventSource | undefined
    let timer: number | undefined
    let wait = FIRST_WAIT
    const open = () => {
      const current = new EventSource('/web/api/live')
      source = current
      current.onopen = () => {
        wait = FIRST_WAIT
        setConnection('Live')
        // Anything sent before this connection is picked up here, also what came
        // between the first reading of the page and now.
        callback.current()
      }
      current.onerror = () => {
        setConnection('Reconnecting')
        // The browser retries a lost connection by itself, but gives up for good
        // when the server answers with an error, for example while restarting.
        if (current.readyState !== EventSource.CLOSED) return
        timer = window.setTimeout(() => {
          // Also finds out whether this browser was signed out.
          callback.current()
          open()
        }, wait)
        wait = Math.min(wait * 2, LONGEST_WAIT)
      }
      current.addEventListener('channel', (event) => {
        callback.current(JSON.parse(event.data).channel_id)
      })
      current.addEventListener('reload', () => callback.current())
    }
    // Browsers allow only a few connections to one server at a time, and a page
    // that nobody sees would keep one. It reads everything again when shown.
    const close = () => {
      window.clearTimeout(timer)
      source?.close()
      source = undefined
    }
    const shownOrHidden = () => {
      if (document.hidden) {
        close()
        setConnection('Connecting')
      } else if (!source) open()
    }
    if (!document.hidden) open()
    document.addEventListener('visibilitychange', shownOrHidden)
    return () => {
      document.removeEventListener('visibilitychange', shownOrHidden)
      close()
    }
  }, [])
  return connection
}
