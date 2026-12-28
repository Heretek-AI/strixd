import type { ButtonHTMLAttributes } from "react";

type ButtonVariant = "primary" | "ghost" | "danger";

const VARIANT_CLASSES: Record<ButtonVariant, string> = {
  primary:
    "border border-blood bg-inverse text-inverse-fg font-mono text-xs uppercase tracking-[0.12em] font-medium hover:bg-err-hover transition-colors",
  ghost:
    "border border-line bg-raised text-fg-2 font-mono text-xs uppercase tracking-[0.12em] hover:border-line-strong hover:bg-hover hover:text-fg transition-colors",
  danger:
    "border border-err-line bg-err-deep text-err-3 font-mono text-xs uppercase tracking-[0.12em] font-medium hover:bg-err-hover transition-colors",
};

/// Shared button primitive (S-47): sharp Blood & Steel action variants.
/// `pending` marks the in-flight state (`aria-busy` + disabled) for async actions.
export function Button({
  variant = "primary",
  pending = false,
  disabled,
  className,
  type = "button",
  children,
  ...rest
}: ButtonHTMLAttributes<HTMLButtonElement> & {
  variant?: ButtonVariant;
  pending?: boolean;
}) {
  return (
    <button
      type={type}
      disabled={disabled || pending}
      aria-busy={pending || undefined}
      className={`min-h-11 rounded-sm px-3 py-1.5 disabled:opacity-50 ${VARIANT_CLASSES[variant]} ${className ?? ""}`}
      {...rest}
    >
      {children}
    </button>
  );
}
