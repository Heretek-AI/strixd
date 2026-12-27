import type { ReactNode } from "react";

type BannerTone = "err" | "warn" | "info" | "ok";

const TONE_CLASSES: Record<BannerTone, string> = {
  err: "border-err-line border-l-2 border-l-err-fill bg-err-subtle/60 text-err-2",
  warn: "border-warn-line border-l-2 border-l-warn-fill bg-warn-subtle/60 text-warn-fg",
  info: "border-line border-l-2 border-l-blood bg-info-subtle/60 text-fg-2",
  ok: "border-line border-l-2 border-l-ok-fill bg-ok-subtle/60 text-ok",
};

/// Shared alert banner (S-47): tone-styled panel; errors use
/// `role="alert"`, other tones `role="status"`.
export function Banner({
  tone = "info",
  className,
  children,
}: {
  tone?: BannerTone;
  className?: string;
  children: ReactNode;
}) {
  return (
    <div
      role={tone === "err" ? "alert" : "status"}
      className={`rounded-sm border p-4 text-sm ${TONE_CLASSES[tone]} ${className ?? ""}`}
    >
      {children}
    </div>
  );
}
