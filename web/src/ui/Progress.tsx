/// Shared indeterminate-free progress bar (S-47): determinate
/// `percent` (null renders at 0, matching `aria-valuenow`
/// fallback) rendered as a sharp hairline cogitator gauge.
export function Progress({
  label,
  percent,
  className,
}: {
  label: string;
  percent: number | null;
  className?: string;
}) {
  const value = percent ?? 0;
  return (
    <div
      className={`h-2 overflow-hidden rounded-sm border border-line bg-raised ${className ?? ""}`}
      role="progressbar"
      aria-label={label}
      aria-valuemin={0}
      aria-valuemax={100}
      aria-valuenow={value}
    >
      <div
        className="h-full bg-info-fill transition-[width] duration-200"
        style={{ width: `${value}%` }}
      />
    </div>
  );
}
