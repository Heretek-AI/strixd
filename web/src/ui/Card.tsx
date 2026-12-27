import type { HTMLAttributes } from "react";

/// Shared panel primitive (S-47): Heretek dataslate panel with hairline
/// iron borders and four sharp corner ticks.
export function Card({ className, children, ...rest }: HTMLAttributes<HTMLDivElement>) {
  return (
    <div
      className={`slate rounded-sm border border-line bg-surface p-4 ${className ?? ""}`}
      {...rest}
    >
      {children}
    </div>
  );
}
