import { DropdownMenu } from 'radix-ui'
import type { ReactNode } from 'react'
import { Button } from './button'

export function Menu({ label, children }: { label: string; children: ReactNode }) {
  return (
    <DropdownMenu.Root>
      <DropdownMenu.Trigger asChild>
        <Button variant="outline" size="small" aria-label={label}>
          Change
        </Button>
      </DropdownMenu.Trigger>
      <DropdownMenu.Portal>
        <DropdownMenu.Content
          align="end"
          sideOffset={4}
          className="min-w-52 rounded-control border border-ink bg-white p-1"
        >
          {children}
        </DropdownMenu.Content>
      </DropdownMenu.Portal>
    </DropdownMenu.Root>
  )
}

export function MenuItem({ onSelect, children }: { onSelect: () => void; children: ReactNode }) {
  return (
    <DropdownMenu.Item
      onSelect={onSelect}
      className="cursor-pointer rounded-sm px-3 py-2 outline-none data-highlighted:bg-line"
    >
      {children}
    </DropdownMenu.Item>
  )
}
