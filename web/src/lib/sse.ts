// SSE delta extraction for streamed chat completions.
// Verbatim moves from api.ts (S-51); behaviour-identical.

export function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null;
}

function deltaFromSseLine(line: string): string {
  const cleaned = line.endsWith("\r") ? line.slice(0, -1) : line;
  if (!cleaned.startsWith("data:")) {
    return "";
  }
  const payload = cleaned.slice("data:".length).trim();
  if (payload.length === 0 || payload === "[DONE]") {
    return "";
  }
  let value: unknown;
  try {
    value = JSON.parse(payload) as unknown;
  } catch {
    // Malformed data lines are ignored (resilient to partial or
    // non-JSON frames); explicit error payloads below still fail.
    return "";
  }
  if (
    isRecord(value) &&
    isRecord(value.error) &&
    typeof value.error.message === "string" &&
    value.error.message.length > 0
  ) {
    throw new Error(value.error.message);
  }
  if (!isRecord(value) || !Array.isArray(value.choices)) {
    return "";
  }
  const first: unknown = value.choices[0];
  if (!isRecord(first) || !isRecord(first.delta)) {
    return "";
  }
  return typeof first.delta.content === "string" ? first.delta.content : "";
}

/// Incremental `SSE` delta extractor for streamed chat
/// completions: `push` accepts arbitrary chunk boundaries (a
/// `data:` line may be split across reads) and returns the delta
/// text completed by that chunk; `flush` drains a final line
/// that never received its newline. `[DONE]`, non-`data:` lines,
/// and malformed JSON payloads are ignored.
export class SseDeltaParser {
  private buffer = "";

  push(chunk: string): string {
    this.buffer += chunk;
    const lines = this.buffer.split("\n");
    this.buffer = lines.pop() ?? "";
    return lines.map((line) => deltaFromSseLine(line)).join("");
  }

  flush(): string {
    const line = this.buffer;
    this.buffer = "";
    return deltaFromSseLine(line);
  }
}
