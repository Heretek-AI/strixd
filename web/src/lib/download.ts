/// Triggers a browser download of `text` as `filename` with an
/// explicit MIME type. Shared by the logs, benchmark-report, and
/// diagnostics exports (moved from the pruned ChatView, #255).
export function downloadText(filename: string, text: string, mimeType: string): void {
  const blob = new Blob([text], { type: mimeType });
  const url = URL.createObjectURL(blob);
  const anchor = document.createElement("a");
  anchor.href = url;
  anchor.download = filename;
  anchor.click();
  URL.revokeObjectURL(url);
}
