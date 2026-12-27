import { Label } from 'radix-ui'
import { useId, type ComponentProps, type ReactNode } from 'react'
import { cn } from '@/lib/utils'

const control = 'h-10 w-full rounded-control border border-quiet bg-white px-3'

export function Field({
  label,
  hint,
  className,
  ...props
}: ComponentProps<'input'> & { label: string; hint?: ReactNode }) {
  const id = useId()
  return (
    <div className="grid gap-1.5">
      <Label.Root htmlFor={id} className="font-semibold">
        {label}
      </Label.Root>
      <input
        id={id}
        aria-describedby={hint ? `${id}-hint` : undefined}
        autoComplete="off"
        className={cn(control, className)}
        {...props}
      />
      {hint ? (
        <p id={`${id}-hint`} className="text-sm text-quiet">
          {hint}
        </p>
      ) : null}
    </div>
  )
}

export function SelectField({
  label,
  children,
  ...props
}: ComponentProps<'select'> & { label: string }) {
  const id = useId()
  return (
    <div className="grid gap-1.5">
      <Label.Root htmlFor={id} className="font-semibold">
        {label}
      </Label.Root>
      <select id={id} className={control} {...props}>
        {children}
      </select>
    </div>
  )
}

export function Problem({ children }: { children?: ReactNode }) {
  if (!children) return null
  return (
    <p role="alert" className="border-l-4 border-ink bg-line px-3 py-2">
      {children}
    </p>
  )
}
