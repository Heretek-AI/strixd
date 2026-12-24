// Benchmark timing summary and gate-report payload validation.
// Verbatim moves from api.ts (S-51); behaviour-identical.

import { estimateTokens } from "./token";

interface BenchmarkTimingInput {
  startedAtMs: number;
  firstTokenAtMs: number | null;
  endedAtMs: number;
  outputText: string;
}

interface BenchmarkTimingSummary {
  ttftMs: number;
  totalMs: number;
  decodeMs: number;
  estTokens: number;
  decodeTokS: number | null;
}

/// Partitions a streamed run into time-to-first-token (request
/// start to the first delta, or the whole run when no token ever
/// arrived) and the remaining decode window, then derives output
/// tokens/second from the chars/4 estimate over that decode
/// window (`null` when the window is empty). Prefill is not
/// separated: TTFT already includes queueing and prefill, so no
/// prefill rate is claimed from it.
export function summarizeBenchmark(input: BenchmarkTimingInput): BenchmarkTimingSummary {
  const totalMs = Math.max(0, input.endedAtMs - input.startedAtMs);
  const rawTtft =
    input.firstTokenAtMs === null ? totalMs : Math.max(0, input.firstTokenAtMs - input.startedAtMs);
  const ttftMs = Math.min(rawTtft, totalMs);
  const decodeMs = Math.max(0, totalMs - ttftMs);
  const estTokens = estimateTokens(input.outputText);
  const decodeTokS = decodeMs > 0 ? estTokens / (decodeMs / 1000) : null;
  return { ttftMs, totalMs, decodeMs, estTokens, decodeTokS };
}

function isValidHttpsUrl(value: string): boolean {
  if (/\s/.test(value)) {
    return false;
  }
  if (!value.startsWith("https://")) {
    return false;
  }
  const rest = value.slice("https://".length);
  const authority = rest.split(/[/?#]/)[0] ?? "";
  const host = authority.startsWith("[")
    ? (authority.slice(1).split("]")[0] ?? "")
    : (authority.split(":")[0] ?? "");
  return host.length > 0;
}

interface GateValidationInput {
  runner_id: string;
  version: string;
  sha256: string;
  url?: string;
  result: string;
  hardware?: unknown;
  metrics?: unknown;
}

/// Client-side mirror of the gate-report validation the gateway
/// (and the sibling `strixd-runners` validator) enforce; returns
/// one message per violation, empty when the payload is valid.
export function validateGateReportPayload(input: GateValidationInput): string[] {
  const errors: string[] = [];
  if (input.runner_id.length === 0 || /\s/.test(input.runner_id)) {
    errors.push("Runner id must be non-empty without whitespace.");
  }
  if (input.version.length === 0 || /\s/.test(input.version)) {
    errors.push("Version must be non-empty without whitespace.");
  }
  if (!/^[0-9a-f]{64}$/.test(input.sha256)) {
    errors.push("SHA-256 must be 64 lowercase hex characters.");
  }
  if (input.result !== "pass" && input.result !== "fail") {
    errors.push('Result must be "pass" or "fail".');
  }
  if (input.url !== undefined && !isValidHttpsUrl(input.url)) {
    errors.push("URL must be a valid https URL with a non-empty host.");
  }
  if (
    input.hardware !== undefined &&
    (typeof input.hardware !== "object" || input.hardware === null || Array.isArray(input.hardware))
  ) {
    errors.push("Hardware must be an object when present.");
  }
  if (
    input.metrics !== undefined &&
    (typeof input.metrics !== "object" || input.metrics === null || Array.isArray(input.metrics))
  ) {
    errors.push("Metrics must be an object when present.");
  }
  return errors;
}
