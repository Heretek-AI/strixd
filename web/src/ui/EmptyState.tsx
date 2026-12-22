import type { ReactNode } from "react";

/// Shared empty state (S-23, issue #48): existing zinc panel/border
/// language, centered. `filtered` marks the variant where a list is
/// empty because an active filter/channel selection matched nothing
/// — the caller owns the "No … matches …" wording in `title`; the
/// flag is exposed as a data attribute for styling/tests.
export function EmptyState({
  title,
  detail,
  action,
  filtered = false,
  className,
}: {
  title: string;
  detail?: string;
  action?: ReactNode;
  filtered?: boolean;
  className?: string;
}) {
  return (
    <div
      data-empty-filtered={filtered ? "true" : undefined}
      className={`rounded-lg border border-dashed border-zinc-800 bg-zinc-900/50 px-4 py-8 text-center ${className ?? ""}`}
    >
      <p className="text-sm font-medium text-zinc-200">{title}</p>
      {detail !== undefined ? <p className="mt-1 text-sm text-zinc-400">{detail}</p> : null}
      {action !== undefined ? <div className="mt-3">{action}</div> : null}
    </div>
  );
}
