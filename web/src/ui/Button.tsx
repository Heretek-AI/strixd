import type { ButtonHTMLAttributes } from "react";

type ButtonVariant = "primary" | "ghost" | "danger";

const VARIANT_CLASSES: Record<ButtonVariant, string> = {
  primary: "bg-inverse text-inverse-fg font-medium hover:opacity-90",
  ghost: "bg-raised text-fg-2 hover:bg-hover",
  danger: "bg-err-deep text-err-3 font-medium hover:bg-err-hover",
};

/// Shared button primitive (S-47): token-based variants mirroring
/// the classes the views repeated inline. `pending` marks the
/// in-flight state (`aria-busy` + disabled) for async actions.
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
      className={`rounded-md px-3 py-1.5 text-sm disabled:opacity-50 ${VARIANT_CLASSES[variant]} ${className ?? ""}`}
      {...rest}
    >
      {children}
    </button>
  );
}
