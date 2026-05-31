// Codegraff node-graph mark, drawn in the current accent color (theme-adaptive).
export function BrandMark({ className }: { className?: string }) {
  return (
    <svg
      viewBox="0 0 512 512"
      className={className}
      fill="none"
      role="img"
      aria-label="Codegraff"
    >
      <path
        d="M160 348 300 250 360 140"
        stroke="currentColor"
        strokeWidth={26}
        strokeLinecap="round"
        strokeLinejoin="round"
      />
      <circle cx="160" cy="348" r="42" fill="currentColor" />
      <circle cx="300" cy="250" r="46" fill="currentColor" />
      <circle cx="360" cy="140" r="42" fill="currentColor" />
    </svg>
  );
}
