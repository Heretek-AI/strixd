import type { ReactNode } from "react";

/// Semantic table primitive (W4-06, S-70 slice; Hal0 ListGrid idea
/// as a real `<table>` — no-table ban and `--cols` machinery
/// rejected per #86 evidence). Two densities cover the shipped
/// surfaces without visual change:
///
/// - `default`: bordered wrapper (`overflow-x-auto rounded-lg
///   border`), header row on `bg-surface`, `px-4 py-2` cells —
///   Benchmarks, Routes, API keys.
/// - `compact`: borderless chart-data table (`py-1 pr-2` cells,
///   bottom-borders) — UsagePanel throughput table. Requires a
///   `caption` (sr-only accepted) so the numbers stay named
///   without the chart image.
///
/// Headers always render `scope="col"`. Cell content is typed
/// `ReactNode` per column via the `render` callback; row identity
/// is the caller's `keyOf` (routes key by alias, comparison rows
/// by label, usage rows by bucket start — `id` is not universal).
/// `headerClassName` styles only the `<th>`; `cellClassName`
/// styles only body `<td>`s, so body text colors never leak
/// into headers. `framed={false}` drops wrapper/border chrome
/// for tables already inside a panel (side-by-side comparison).

type TableDensity = "default" | "compact";

interface TableColumn<T> {
  /** Stable column identity (React key); callers keep it textual. */
  key: string;
  header: ReactNode;
  headerClassName?: string;
  cellClassName?: string;
  render: (row: T) => ReactNode;
}

const DEFAULT_CELL_SHARED = "px-4 py-2";

export function Table<T>({
  caption,
  columns,
  rows,
  keyOf,
  density = "default",
  framed = true,
  className = "",
  wrapperClassName = "",
}: {
  caption?: string;
  columns: TableColumn<T>[];
  rows: readonly T[];
  keyOf: (row: T) => string;
  density?: TableDensity;
  framed?: boolean;
  className?: string;
  wrapperClassName?: string;
}) {
  if (density === "compact") {
    return (
      <table className={`w-full text-left text-xs text-fg-2 ${className}`}>
        {caption !== undefined ? <caption className="sr-only">{caption}</caption> : null}
        <thead>
          <tr className="border-b border-line text-fg-3">
            {columns.map((column) => (
              <th
                key={column.key}
                scope="col"
                className={`py-1 pr-2 font-normal ${column.headerClassName ?? ""}`}
              >
                {column.header}
              </th>
            ))}
          </tr>
        </thead>
        <tbody>
          {rows.map((row) => (
            <tr key={keyOf(row)} className="border-b border-line/60">
              {columns.map((column) => (
                <td key={column.key} className={`py-1 pr-2 ${column.cellClassName ?? ""}`}>
                  {column.render(row)}
                </td>
              ))}
            </tr>
          ))}
        </tbody>
      </table>
    );
  }
  const table = (
    <table className={`w-full text-left text-sm ${className}`}>
      {caption !== undefined ? <caption className="sr-only">{caption}</caption> : null}
      <thead className={framed ? "bg-surface text-mute" : "text-mute"}>
        <tr>
          {columns.map((column) => (
            <th
              key={column.key}
              scope="col"
              className={`${DEFAULT_CELL_SHARED} font-medium ${column.headerClassName ?? ""}`}
            >
              {column.header}
            </th>
          ))}
        </tr>
      </thead>
      <tbody>
        {rows.map((row) => (
          <tr key={keyOf(row)} className="border-t border-line">
            {columns.map((column) => (
              <td
                key={column.key}
                className={`${DEFAULT_CELL_SHARED} ${column.cellClassName ?? ""}`}
              >
                {column.render(row)}
              </td>
            ))}
          </tr>
        ))}
      </tbody>
    </table>
  );
  if (!framed) {
    return <div className={`overflow-x-auto ${wrapperClassName}`}>{table}</div>;
  }
  return (
    <div className={`overflow-x-auto rounded-lg border border-line ${wrapperClassName}`}>
      {table}
    </div>
  );
}
