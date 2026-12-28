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

export const GATE_OUTCOMES = [
  "ok",
  "failed",
  "oom",
  "hang",
  "skipped-contended",
  "unknown",
] as const;

export type GateOutcome = (typeof GATE_OUTCOMES)[number];

interface GateCorrectness {
  prompt: string;
  passed: boolean;
  budget_tokens: number;
}

export interface GateEvidenceFields {
  outcome?: GateOutcome;
  lane?: string;
  device?: string;
  workload?: Record<string, unknown>;
  correctness?: GateCorrectness;
  runner_image_digest?: string;
}

interface GateValidationInput
  extends Omit<GateEvidenceFields, "outcome" | "workload" | "correctness"> {
  runner_id: string;
  version: string;
  sha256: string;
  url?: string;
  result: string;
  hardware?: unknown;
  metrics?: unknown;
  outcome?: string;
  workload?: unknown;
  correctness?: unknown;
}

function isPlainObject(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function isLowercaseSha256(value: unknown): value is string {
  return typeof value === "string" && /^[0-9a-f]{64}$/.test(value);
}

function isGateOutcome(value: string): value is GateOutcome {
  return (GATE_OUTCOMES as readonly string[]).includes(value);
}

function validateEvidenceShapes(input: GateValidationInput, errors: string[]): void {
  if (input.outcome !== undefined && !isGateOutcome(input.outcome)) {
    errors.push(`Outcome must be one of ${GATE_OUTCOMES.join("|")}.`);
  }
  if (input.lane?.trim().length === 0) {
    errors.push("Lane must be non-empty when present.");
  }
  if (input.device?.trim().length === 0) {
    errors.push("Device must be non-empty when present.");
  }
  if (input.workload !== undefined && !isPlainObject(input.workload)) {
    errors.push("Workload must be an object when present.");
  }
  if (input.correctness !== undefined && !isPlainObject(input.correctness)) {
    errors.push("Correctness must be an object when present.");
  }
  if (input.runner_image_digest !== undefined && !isLowercaseSha256(input.runner_image_digest)) {
    errors.push("runner_image_digest must be 64 lowercase hex characters.");
  }
}

function validatePassOutcome(outcome: string | undefined, errors: string[]): void {
  if (outcome === undefined) {
    errors.push('Outcome is required for pass gate reports and must be "ok".');
    return;
  }
  if (isGateOutcome(outcome) && outcome !== "ok") {
    errors.push('Pass gate reports require outcome "ok".');
  }
}

function validatePassDigest(input: GateValidationInput, errors: string[]): void {
  const digest = input.runner_image_digest;
  if (digest === undefined) {
    errors.push("runner_image_digest is required for pass gate reports.");
    return;
  }
  if (isLowercaseSha256(digest) && digest !== input.sha256) {
    errors.push("runner_image_digest must equal sha256 for pass gate reports.");
  }
}

function validatePassCorrectness(correctness: unknown, errors: string[]): void {
  if (!isPlainObject(correctness)) {
    return;
  }
  const { prompt, passed, budget_tokens: budgetTokens } = correctness;
  if (typeof prompt !== "string" || prompt.trim().length === 0) {
    errors.push("Correctness prompt must be non-empty for pass gate reports.");
  }
  if (passed !== true) {
    errors.push("Correctness passed must be true for pass gate reports.");
  }
  if (typeof budgetTokens !== "number" || !Number.isInteger(budgetTokens) || budgetTokens <= 0) {
    errors.push("Correctness budget_tokens must be a positive integer for pass gate reports.");
  }
}

function validatePassEvidence(input: GateValidationInput, errors: string[]): void {
  validatePassOutcome(input.outcome, errors);
  validatePassDigest(input, errors);
  if (input.lane === undefined) {
    errors.push("Lane is required for pass gate reports.");
  }
  if (input.device === undefined) {
    errors.push("Device is required for pass gate reports.");
  }
  if (input.workload === undefined) {
    errors.push("Workload object is required for pass gate reports.");
  }
  if (input.correctness === undefined) {
    errors.push("Correctness block is required for pass gate reports.");
  } else {
    validatePassCorrectness(input.correctness, errors);
  }
}

/// Client-side mirror of the gate-report validation the gateway
/// and the sibling `strixd-runners` validator enforce (including
/// the S-38 promotion evidence requirements for `pass`); returns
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
  if (input.hardware !== undefined && !isPlainObject(input.hardware)) {
    errors.push("Hardware must be an object when present.");
  }
  if (input.metrics !== undefined && !isPlainObject(input.metrics)) {
    errors.push("Metrics must be an object when present.");
  }
  validateEvidenceShapes(input, errors);
  if (input.result === "pass") {
    validatePassEvidence(input, errors);
  }
  return errors;
}
