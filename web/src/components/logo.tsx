export function Logo({ className }: { className?: string }) {
  return (
    <svg viewBox="0 0 50 40" className={className} role="img" aria-label="Postquay">
      <path
        fill="currentColor"
        shapeRendering="crispEdges"
        d="M0 0h50v10h-50zM0 10h10v10h-10zM20 10h10v10h-10zM40 10h10v10h-10zM0 20h50v10h-50zM0 30h10v10h-10zM40 30h10v10h-10z"
      />
    </svg>
  )
}
