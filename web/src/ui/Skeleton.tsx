import type { ReactNode } from "react";

/// One pulsing placeholder block (S-23, issue #48). The pulse is an
/// `animate-pulse` animation, which the global reduced-motion block
/// in index.css freezes to a static block for motion-sensitive users.
export function SkeletonBlock({ className }: { className?: string }) {
  return (
    <div aria-hidden="true" className={`animate-pulse rounded-md bg-zinc-800 ${className ?? ""}`} />
  );
}

/// Pending region (S-23): reserves the loaded layout's box with
/// skeleton blocks shaped like the content they stand in for (no
/// layout shift when data arrives) and announces loading to
/// assistive tech via role="status" + sr-only text. Error states do
/// NOT use this — QueryError stays the error path.
export function SkeletonRegion({
  label,
  className,
  children,
}: {
  label: string;
  className?: string;
  children: ReactNode;
}) {
  return (
    <div role="status" aria-busy="true" aria-label={label} className={className}>
      <span className="sr-only">{label}</span>
      {children}
    </div>
  );
}
