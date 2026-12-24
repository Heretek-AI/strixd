import type { HTMLAttributes } from "react";

/// Shared panel primitive (S-47): the rounded bordered surface
/// container the views repeated inline.
export function Card({ className, children, ...rest }: HTMLAttributes<HTMLDivElement>) {
  return (
    <div className={`rounded-lg border border-line bg-surface p-4 ${className ?? ""}`} {...rest}>
      {children}
    </div>
  );
}
