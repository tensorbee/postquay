import { Button } from '@/components/ui/button'
import { Dialog } from '@/components/ui/dialog'
import { Problem } from '@/components/ui/field'

/** Ask before something that cannot be undone. */
export function Confirm({
  open,
  title,
  description,
  action,
  busy,
  error,
  onConfirm,
  onClose,
}: {
  open: boolean
  title: string
  description: string
  action: string
  busy: boolean
  error?: string
  onConfirm: () => void
  onClose: () => void
}) {
  return (
    <Dialog open={open} onClose={onClose} title={title} description={description}>
      <Problem>{error}</Problem>
      <div className="flex gap-3">
        <Button disabled={busy} onClick={onConfirm}>
          {action}
        </Button>
        <Button variant="outline" onClick={onClose}>
          Keep
        </Button>
      </div>
    </Dialog>
  )
}
