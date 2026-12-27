/// Clipboard helper with a legacy fallback (MB-06/F-M2-11): uses the
/// async Clipboard API when available, otherwise a hidden textarea +
/// `document.execCommand("copy")` so copy buttons still work on
/// insecure origins / embedded webviews. Returns whether the copy
/// succeeded; callers only show "Copied" on success.
export async function copyText(text: string): Promise<boolean> {
  if (typeof navigator !== "undefined" && navigator.clipboard?.writeText !== undefined) {
    try {
      await navigator.clipboard.writeText(text);
      return true;
    } catch {
      // fall through to the legacy path
    }
  }
  if (typeof document === "undefined") {
    return false;
  }
  const area = document.createElement("textarea");
  area.value = text;
  area.setAttribute("readonly", "");
  area.style.position = "fixed";
  area.style.opacity = "0";
  document.body.appendChild(area);
  let copied = false;
  try {
    area.focus();
    area.select();
    copied = typeof document.execCommand === "function" && document.execCommand("copy");
  } catch {
    copied = false;
  } finally {
    area.remove();
  }
  return copied;
}
