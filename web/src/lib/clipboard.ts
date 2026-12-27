/**
 * Copy the text shown in `shown`. Browsers offer the clipboard only to https
 * pages, and a server on a private network may use plain http. There the text is
 * selected and copied the older way. False means that it is only selected.
 */
export async function copyFrom(shown: HTMLElement, value: string): Promise<boolean> {
  try {
    await navigator.clipboard.writeText(value)
    return true
  } catch {
    window.getSelection()?.selectAllChildren(shown)
    return document.execCommand('copy')
  }
}
