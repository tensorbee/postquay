import { cva, type VariantProps } from 'class-variance-authority'
import { Slot } from 'radix-ui'
import type { ComponentProps } from 'react'
import { cn } from '@/lib/utils'

const styles = cva(
  'inline-flex items-center justify-center gap-2 rounded-control font-semibold whitespace-nowrap transition-colors disabled:opacity-50',
  {
    variants: {
      variant: {
        solid: 'bg-ink text-white hover:bg-ink-deep',
        outline: 'border border-ink bg-white hover:bg-line',
        quiet: 'hover:bg-line',
      },
      size: { normal: 'h-10 px-4', small: 'h-8 px-3 text-sm' },
    },
    defaultVariants: { variant: 'solid', size: 'normal' },
  },
)

export function Button({
  className,
  variant,
  size,
  asChild,
  type = 'button',
  ...props
}: ComponentProps<'button'> & VariantProps<typeof styles> & { asChild?: boolean }) {
  const Element = asChild ? Slot.Root : 'button'
  return (
    <Element
      className={cn(styles({ variant, size }), className)}
      {...(asChild ? {} : { type })}
      {...props}
    />
  )
}
