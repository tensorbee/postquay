import { useState } from 'react'
import { Button } from '@/components/ui/button'
import { Problem } from '@/components/ui/field'
import { useData } from '@/lib/api'
import { stripBidi } from '@/lib/utils'

type TaskPage = {
  events: {
    order: number
    task_id: string
    recorded_at: string
    record: { kind: string; title?: string; text: string }
  }[]
  next_after: number
  has_more: boolean
}

function SharedTaskPage({ channelId }: { channelId: string }) {
  const [after, setAfter] = useState(0)
  const [selected, setSelected] = useState<string>()
  const task = selected ? `&task_id=${encodeURIComponent(selected)}` : ''
  const { data, error, reload } = useData<TaskPage>(`/channels/${channelId}/tasks?after=${after}${task}`)
  return (
    <div className="grid gap-2 text-sm">
      <div className="flex flex-wrap gap-2">
        <Button size="small" onClick={() => void reload()}>Refresh tasks</Button>
        {selected && (
          <Button size="small" onClick={() => { setSelected(undefined); setAfter(0) }}>All shared tasks</Button>
        )}
      </div>
      {error && <Problem>{error}</Problem>}
      {data?.events.length === 0 && <p>No shared task updates.</p>}
      {data && (
        <ul className="divide-y divide-edge">
          {data.events.map(({ order, task_id, recorded_at, record }) => (
            <li className="grid gap-1 break-words py-2" key={order}>
              <div className="flex flex-wrap items-center gap-2">
                <span className="font-semibold">{stripBidi(record.title ?? record.kind)}</span>
                <time className="text-quiet">{recorded_at}</time>
              </div>
              <p className="whitespace-pre-wrap">{stripBidi(record.text)}</p>
              {!selected && (
                <button type="button" className="w-fit underline underline-offset-2"
                  onClick={() => { setSelected(task_id); setAfter(0) }}>
                  Show task {task_id.slice(0, 8)}
                </button>
              )}
            </li>
          ))}
        </ul>
      )}
      <nav className="flex gap-2" aria-label="Shared task pages">
        {after > 0 && <Button size="small" onClick={() => setAfter(0)}>First updates</Button>}
        {data?.has_more && <Button size="small" onClick={() => setAfter(data.next_after)}>Next updates</Button>}
      </nav>
    </div>
  )
}

export function SharedTasks({ channelId }: { channelId: string }) {
  const [open, setOpen] = useState(false)
  return (
    <details className="border-b border-edge px-5 py-4" onToggle={(event) => setOpen(event.currentTarget.open)}>
      <summary className="mb-2 cursor-pointer font-semibold">Shared tasks</summary>
      {open && <SharedTaskPage channelId={channelId} />}
    </details>
  )
}
