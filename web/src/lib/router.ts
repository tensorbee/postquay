import { useEffect, useSyncExternalStore } from 'react'

const listeners = new Set<() => void>()

function notify() {
  for (const listener of listeners) listener()
}

window.addEventListener('popstate', notify)

export function go(path: string, replace = false) {
  history[replace ? 'replaceState' : 'pushState'](null, '', path)
  notify()
}

export function usePath(): string {
  return useSyncExternalStore(
    (listener) => {
      listeners.add(listener)
      return () => listeners.delete(listener)
    },
    () => location.pathname,
  )
}

/** Name the browser tab after what it shows. */
export function useTitle(title: string | undefined) {
  useEffect(() => {
    document.title = title ? `${title} - Postquay` : 'Postquay'
  }, [title])
}
