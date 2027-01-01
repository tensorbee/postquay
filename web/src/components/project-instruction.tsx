import { useEffect, useRef, useState } from 'react'
import { Button } from '@/components/ui/button'
import { Field, Problem } from '@/components/ui/field'
import { ApiError, api, useAction } from '@/lib/api'
import { hasGuardedContent } from '@/lib/content-guard'
import { stripBidi } from '@/lib/utils'

type Audience = { kind: 'broadcast' } | { kind: 'roles'; names: string[] }
type Instruction = { operation_id: string; destination: Audience; subject: string; body: string }
type Preview = {
  project: string
  audience: string[]
  mailboxes: number
  scope: Audience
  subject: string
  body: string
  confirmation: { proof: string; expires_at: number }
}
type Receipt = { project: string; audience: string[]; sent: number; message_ids: string[] }

export function ProjectInstruction({ path, project, roles }: {
  path: string
  project: string
  roles: { role: string; status: string }[]
}) {
  const [wholeProject, setWholeProject] = useState(false)
  const [selected, setSelected] = useState<string[]>([])
  const [subject, setSubject] = useState('')
  const [body, setBody] = useState('')
  const [preview, setPreview] = useState<{ request: Instruction; result: Preview }>()
  const [receipt, setReceipt] = useState<Receipt>()
  const { busy, error, run, clear } = useAction()
  const guarded = hasGuardedContent(subject) || hasGuardedContent(body)
  const heading = useRef<HTMLHeadingElement>(null)
  const editor = useRef<HTMLTextAreaElement>(null)
  const returnToEditor = useRef(false)
  useEffect(() => {
    if (preview) heading.current?.focus()
  }, [preview])
  useEffect(() => {
    if (!preview && returnToEditor.current && !busy) {
      returnToEditor.current = false
      editor.current?.focus()
    }
  }, [preview, busy])

  return (
    <section aria-labelledby="instruction-heading" className="grid min-w-0 gap-3 rounded-control border border-edge bg-white p-4">
      <h2 id="instruction-heading" className="font-semibold">Send project instruction</h2>
      <p className="text-sm [overflow-wrap:anywhere]">{stripBidi(project)}</p>
      {preview ? (
        <div className="grid min-w-0 gap-3" aria-labelledby="instruction-preview-heading">
          <h3 ref={heading} id="instruction-preview-heading" tabIndex={-1} className="font-semibold">Review the instruction</h3>
          <p>Project {stripBidi(preview.result.project)} · {preview.result.scope.kind === 'broadcast' ? 'Whole project' : 'Selected roles'}</p>
          <p className="[overflow-wrap:anywhere]">
            Audience ({preview.result.mailboxes} {preview.result.mailboxes === 1 ? 'mailbox' : 'mailboxes'}) · {preview.result.audience.map(stripBidi).join(', ')}
          </p>
          {preview.result.subject ? <p className="font-semibold [overflow-wrap:anywhere]">{stripBidi(preview.result.subject)}</p> : null}
          <p className="whitespace-pre-wrap [overflow-wrap:anywhere]">{stripBidi(preview.result.body)}</p>
          <div className="flex flex-wrap gap-2">
            <Button disabled={busy} onClick={() => void run(async () => {
              try {
                const result = await api<Receipt>('POST', `${path}/instruction-confirm`, {
                  request: preview.request,
                  confirmation: preview.result.confirmation,
                })
                setReceipt(result)
                setPreview(undefined)
                setSubject('')
                setBody('')
              } catch (cause) {
                if (cause instanceof ApiError && cause.code === 'stale_preview') {
                  returnToEditor.current = true
                  setPreview(undefined)
                  throw new Error('The preview expired or the audience changed. Review a new preview before sending.')
                }
                if (cause instanceof ApiError && ['offline', 'unknown'].includes(cause.code)) {
                  throw new Error('The server did not confirm the send. Use Confirm and send again to recover this receipt.')
                }
                throw cause
              }
            })}>Confirm and send</Button>
            <Button disabled={busy} variant="outline" onClick={() => {
              returnToEditor.current = true
              setPreview(undefined)
              clear()
            }}>Back to edit</Button>
          </div>
        </div>
      ) : (
        <form className="grid min-w-0 max-w-xl gap-3" onSubmit={(event) => {
          event.preventDefault()
          void run(async () => {
            if (guarded) throw new Error('Remove sensitive content before previewing.')
            const request: Instruction = {
              operation_id: crypto.randomUUID(),
              destination: wholeProject ? { kind: 'broadcast' } : { kind: 'roles', names: [...selected].sort() },
              subject,
              body,
            }
            setReceipt(undefined)
            const result = await api<Preview>('POST', `${path}/instruction-preview`, request)
            setPreview({ request, result })
          })
        }}>
          <fieldset disabled={busy} className="grid min-w-0 gap-2">
            <legend className="font-semibold">Audience</legend>
            <label className="flex items-center gap-2">
              <input type="radio" name="instruction-scope" checked={!wholeProject} onChange={() => setWholeProject(false)} />
              Selected roles
            </label>
            <label className="flex items-center gap-2">
              <input type="radio" name="instruction-scope" checked={wholeProject} onChange={() => setWholeProject(true)} />
              Whole project
            </label>
            {!wholeProject ? roles.map(({ role }) => (
              <label className="flex min-w-0 items-center gap-2 pl-4 [overflow-wrap:anywhere]" key={role}>
                <input type="checkbox" checked={selected.includes(role)} onChange={(event) => {
                  setSelected(event.target.checked ? [...selected, role] : selected.filter(name => name !== role))
                }} />
                {stripBidi(role)}
              </label>
            )) : null}
          </fieldset>
          <Field label="Instruction subject" disabled={busy} value={subject} onChange={(event) => setSubject(event.target.value)} />
          <label className="grid gap-2">
            Instruction message
            <textarea ref={editor} className="w-full min-w-0 rounded-control border border-quiet p-2"
              rows={4} disabled={busy} value={body} onChange={(event) => setBody(event.target.value)} />
          </label>
          <Button type="submit" className="justify-self-start" disabled={busy || !body.trim() || (!wholeProject && !selected.length)}>
            Preview instruction
          </Button>
        </form>
      )}
      <Problem>{error}</Problem>
      {receipt ? (
        <div aria-live="polite" className="grid min-w-0 gap-2">
          <p className="[overflow-wrap:anywhere]">Sent to {receipt.sent} {receipt.sent === 1 ? 'mailbox' : 'mailboxes'} · {receipt.audience.map(stripBidi).join(', ')}</p>
          <details>
            <summary>Delivery receipt</summary>
            <p>Project {stripBidi(receipt.project)}</p>
            <ul aria-label="Committed message IDs">
              {receipt.message_ids.map(id => <li key={id} className="[overflow-wrap:anywhere]">{id}</li>)}
            </ul>
          </details>
        </div>
      ) : null}
    </section>
  )
}
