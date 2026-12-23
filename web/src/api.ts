// Typed client for the strixd management API.
//
// Field names mirror the Rust serde structs exactly:
// - DoctorReport / DoctorCheck: crates/strixd-sysfs/src/lib.rs
//   (`checks:[{name,id,status,severity,confidence,detail,evidence,
//   next_steps,fixable}]`, `ok`, `amd_card`); `status` serializes
//   as `pass`/`warn`/`fail`, `severity` as
//   `ok`/`warn`/`fail`/`critical`, `confidence` as
//   `high`/`medium`/`low` (S-18 diagnosis shape, additive over
//   the legacy name/status/detail fields).
// - TelemetrySnapshot: crates/strixd-sysfs/src/lib.rs (all fields
//   `Option<...>`, serialized as `null` when absent).
// - Slot / Recipe / Route / RunnerManifest: crates/strixd-core/src/lib.rs
//   (Engine kebab-case, SlotState snake_case, ArtifactTier snake_case;
//   optional Recipe/RunnerRelease fields are skipped when absent).
// - Downloads rows: `download_json` in crates/strixd-gateway/src/api.rs.
// - Error envelope `{error:{message,type,code}}`: `api_error` in api.rs.

import { type ApiError, apiErrorFromEnvelope, networkApiError } from "./lib/errors";

export type ChannelName = "nightly" | "verified";

interface DoctorFixStep {
  id: string;
  label: string;
  command: string | null;
  // Required stdin for `command`, present only on steps whose
  // command consumes input (e.g. the ttm `tee` step); omitted
  // otherwise.
  stdin?: string;
}

interface DoctorCheck {
  name: string;
  id: string;
  status: "pass" | "warn" | "fail";
  severity: "ok" | "warn" | "fail" | "critical";
  confidence: "high" | "medium" | "low";
  detail: string;
  evidence: string[];
  next_steps: DoctorFixStep[];
  fixable: boolean;
}

export interface DoctorReport {
  checks: DoctorCheck[];
  ok: boolean;
  amd_card: string | null;
}

type DoctorSeverity = "ok" | "warn" | "fail";

export interface TelemetrySnapshot {
  gpu_busy_percent: number | null;
  vram_used_bytes: number | null;
  gtt_used_bytes: number | null;
  edge_temp_millicelsius: number | null;
  vram_total_bytes: number | null;
  gtt_total_bytes: number | null;
  junction_temp_millicelsius: number | null;
  sclk_mhz: number | null;
}

export interface Slot {
  id: string;
  recipe_id: string;
  engine: string;
  state: string;
  pinned: boolean;
  estimated_ram_bytes: number;
  pid?: number;
  last_used_at_unix_ms: number;
  // S-05 additive: hung-but-accepting report; omitted (false)
  // for healthy Slots.
  stalled?: boolean;
}

// S-05: dead-Slot record retained by the watchdog (NOT a Slot).
// Unexported like `SlotLogs` above (no external consumer today).
interface SlotTombstone {
  slot_id: string;
  recipe_id?: string;
  pid?: number;
  last_error: string;
  died_at_ms: number;
  exit_code?: number;
  exit_signal?: number;
  exit_status?: string;
  flap_count: number;
}

// S-05: `GET /api/v1/slots` envelope.
interface SlotsListResponse {
  slots: Slot[];
  tombstones: SlotTombstone[];
}

interface SlotLogs {
  slot_id: string;
  lines: string[];
}

interface RecipeArtifact {
  kind: string;
  tier: string;
  source: string;
  revision?: string;
  sha256?: string;
}

interface RecipeMemory {
  estimated_ram_gib: number;
  min_host_ram_gib: number;
  context_assumption?: number;
  source?: "measured" | "vendor" | "estimated";
  measured_on?: string;
}

export interface Recipe {
  schema: string;
  id: string;
  name: string;
  engine: string;
  revision?: string;
  sha256?: string;
  memory: RecipeMemory;
  artifacts: RecipeArtifact[];
}

interface Route {
  alias: string;
  assignment_name: string;
  recipe_id?: string;
  legacy_recipe_ids_json?: string;
}

interface CreateRouteInput {
  alias: string;
  recipe_ids: string[];
  tune_ref?: string;
}

interface RunnerRelease {
  version?: string;
  url?: string;
  sha256?: string;
}

interface RunnerChannels {
  nightly: RunnerRelease | null;
  verified: RunnerRelease | null;
}

export interface RunnerEntry {
  id: string;
  engine: string;
  upstream_repo: string;
  configuration: string;
  recipe_dir: string;
  channels: RunnerChannels;
}

interface RocmBase {
  target: string;
  source_index: string;
  channels: RunnerChannels;
}

interface RunnerManifest {
  schema: string;
  rocm_base: RocmBase;
  runners: RunnerEntry[];
}

export interface DownloadRecord {
  id: string;
  recipe_id: string | null;
  source: string;
  dest_path: string;
  total_bytes: number | null;
  downloaded_bytes: number;
  sha256: string | null;
  state: string;
  created_at: number;
  updated_at: number;
}

// Chat / Prompt Library / Benchmark shapes mirror the store records
// (`crates/strixd-store/src/lib.rs`) as serialized by the handlers
// in `crates/strixd-gateway/src/api.rs` (`chat_json`, `message_json`,
// `prompt_json`, `benchmark_json`); nullable store columns are
// `null` on the wire.

export interface ChatRecord {
  id: string;
  title: string;
  route_alias: string | null;
  recipe_id: string | null;
  created_at: number;
  updated_at: number;
}

export interface ChatMessageRecord {
  id: string;
  chat_id: string;
  role: string;
  content: string;
  created_at: number;
}

export interface PromptRecord {
  id: string;
  title: string;
  body: string;
  system_prompt: string | null;
  created_at: number;
  updated_at: number;
}

export interface BenchmarkRecord {
  id: string;
  recipe_id: string | null;
  route: string | null;
  engine: string;
  ttft_ms: number | null;
  prefill_tok_s: number | null;
  decode_tok_s: number | null;
  peak_gtt_bytes: number | null;
  peak_vram_bytes: number | null;
  created_at: number;
  notes: string | null;
  report_json: string | null;
}

/// Canonical `strixd.verified-gate.v1` document returned by
/// `POST /api/v1/benchmarks/gate-report` (mirrors the sibling
/// `strixd-runners` validator contract).
export interface GateReport {
  schema: string;
  runner_id: string;
  result: "pass" | "fail";
  sha256: string;
  version: string;
  url?: string;
  hardware?: Record<string, unknown>;
  evaluated_at: string;
  metrics?: Record<string, unknown>;
}

interface CreateChatInput {
  title?: string;
  route_alias?: string;
  recipe_id?: string;
}

interface CreatePromptInput {
  title: string;
  body: string;
  system_prompt?: string;
}

interface UpdatePromptInput {
  title?: string;
  body?: string;
  system_prompt?: string;
}

interface CreateBenchmarkInput {
  engine: string;
  route?: string;
  recipe_id?: string;
  ttft_ms?: number;
  prefill_tok_s?: number;
  decode_tok_s?: number;
  peak_gtt_bytes?: number;
  peak_vram_bytes?: number;
  notes?: string;
  report_json?: unknown;
}

interface GateReportRequest {
  runner_id: string;
  version: string;
  sha256: string;
  url?: string;
  result: "pass" | "fail";
  hardware?: Record<string, unknown>;
  metrics?: Record<string, unknown>;
  engine?: string;
}

const TOKEN_KEY = "strixd-token";

function storedToken(): string | null {
  try {
    return localStorage.getItem(TOKEN_KEY);
  } catch {
    return null;
  }
}

export function hasStoredToken(): boolean {
  const token = storedToken();
  return token !== null && token.trim().length > 0;
}

/// Bearer-token shape accepted for storage: printable ASCII
/// without whitespace or control characters (API keys / UI tokens
/// are opaque and never need spaces or non-ASCII bytes). Anything
/// else is rejected rather than stored verbatim.
const TOKEN_PATTERN = /^[!-~]+$/;

export function isValidToken(token: string): boolean {
  const trimmed = token.trim();
  return trimmed.length > 0 && trimmed.length <= 4096 && TOKEN_PATTERN.test(trimmed);
}

export function saveToken(token: string): boolean {
  const trimmed = token.trim();
  if (!isValidToken(trimmed)) {
    return false;
  }
  try {
    localStorage.setItem(TOKEN_KEY, trimmed);
    return true;
  } catch {
    return false;
  }
}

export function clearToken(): void {
  try {
    localStorage.removeItem(TOKEN_KEY);
  } catch {
    return;
  }
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null;
}

/// Same-origin guard for API paths: every gateway request goes to a
/// relative `/api/v1/...` or `/v1/...` path on this origin. Anything
/// else (absolute URLs, protocol-relative hosts, backslashes) is
/// rejected before `fetch`, so user-influenced values can never steer
/// requests (with the bearer token) to a third-party origin.
export function assertSameOriginPath(path: string): void {
  const allowed =
    path === "/api/v1" || path.startsWith("/api/v1/") || path === "/v1" || path.startsWith("/v1/");
  if (!allowed || path.includes("\\") || path.includes("://")) {
    throw new Error(`Refusing non-gateway request path: ${path}`);
  }
}

type ApiKind =
  | "doctor"
  | "slots"
  | "slotPin"
  | "slotUnload"
  | "slotLogs"
  | "recipes"
  | "runners"
  | "routes"
  | "downloads"
  | "downloadCreate"
  | "chats"
  | "chatCreate"
  | "chatGet"
  | "chatUpdate"
  | "chatDelete"
  | "chatMessages"
  | "chatMessageCreate"
  | "prompts"
  | "promptCreate"
  | "promptGet"
  | "promptUpdate"
  | "promptDelete"
  | "benchmarks"
  | "benchmarkCreate"
  | "gateReport";

/// Closed endpoint dispatch: the fetch URL is derived ONLY from the
/// kind + encoded path segments below — never from a caller-supplied
/// path string — so request forgery via tainted input cannot occur
/// (segments are `encodeURIComponent`-escaped path components).

/// Builds the runners query here via `URLSearchParams`
/// (percent-encoded), never by interpolating a raw caller string.
function runnersPath(segments: string[]): string {
  const params = new URLSearchParams();
  const channel = segments[0] ?? "";
  const engine = segments[1] ?? "";
  if (channel.length > 0) {
    params.set("channel", channel);
  }
  if (engine.trim().length > 0) {
    params.set("engine", engine.trim());
  }
  const query = params.toString();
  return query.length > 0 ? `/api/v1/runners?${query}` : "/api/v1/runners";
}

/// Trusted origins for gateway requests: exactly this origin
/// (same-origin relative fetches only). Full-origin allowlist
/// validation (scheme + host + port) per tssecurity:S8476 guidance.
function trustedGatewayOrigin(): string {
  return window.location.origin;
}

function assertTrustedOrigin(url: URL): void {
  const trusted = [trustedGatewayOrigin()];
  if (!trusted.includes(url.origin)) {
    throw new Error(`Refusing request to untrusted origin: ${url.origin}`);
  }
}

async function request<T>(kind: ApiKind, segments: string[], init?: RequestInit): Promise<T> {
  const headers: Record<string, string> = {};
  if (init?.body !== undefined) {
    headers["Content-Type"] = "application/json";
  }
  const token = storedToken();
  if (token !== null && token.trim().length > 0) {
    headers.Authorization = `Bearer ${token.trim()}`;
  }
  const options: RequestInit = { ...init, headers };
  // Per-kind literal dispatch against the allowlisted origin:
  // every branch builds `new URL(<literal>[+encoded segment],
  // trustedOrigin)`, asserts the full origin is trusted, and
  // fetches THAT URL object — no caller string reaches `fetch`.
  const origin = trustedGatewayOrigin();
  const response = await (async (): Promise<Response> => {
    switch (kind) {
      case "doctor": {
        const url = new URL("/api/v1/doctor", origin);
        assertTrustedOrigin(url);
        return fetch(url, options);
      }
      case "slots": {
        const url = new URL("/api/v1/slots", origin);
        assertTrustedOrigin(url);
        return fetch(url, options);
      }
      case "slotPin": {
        const url = new URL(`/api/v1/slots/${encodeURIComponent(segments[0] ?? "")}/pin`, origin);
        assertTrustedOrigin(url);
        return fetch(url, options);
      }
      case "slotUnload": {
        const url = new URL(`/api/v1/slots/${encodeURIComponent(segments[0] ?? "")}`, origin);
        assertTrustedOrigin(url);
        return fetch(url, options);
      }
      case "slotLogs": {
        const url = new URL(`/api/v1/slots/${encodeURIComponent(segments[0] ?? "")}/logs`, origin);
        assertTrustedOrigin(url);
        return fetch(url, options);
      }
      case "recipes": {
        const url = new URL("/api/v1/recipes", origin);
        assertTrustedOrigin(url);
        return fetch(url, options);
      }
      case "runners": {
        const url = new URL(runnersPath(segments), origin);
        assertTrustedOrigin(url);
        return fetch(url, options);
      }
      case "routes": {
        const url = new URL("/api/v1/routes", origin);
        assertTrustedOrigin(url);
        return fetch(url, options);
      }
      case "downloads":
      case "downloadCreate": {
        const url = new URL("/api/v1/downloads", origin);
        assertTrustedOrigin(url);
        return fetch(url, options);
      }
      case "chats":
      case "chatCreate": {
        const url = new URL("/api/v1/chats", origin);
        assertTrustedOrigin(url);
        return fetch(url, options);
      }
      case "chatGet":
      case "chatUpdate":
      case "chatDelete": {
        const url = new URL(`/api/v1/chats/${encodeURIComponent(segments[0] ?? "")}`, origin);
        assertTrustedOrigin(url);
        return fetch(url, options);
      }
      case "chatMessages":
      case "chatMessageCreate": {
        const url = new URL(
          `/api/v1/chats/${encodeURIComponent(segments[0] ?? "")}/messages`,
          origin,
        );
        assertTrustedOrigin(url);
        return fetch(url, options);
      }
      case "prompts":
      case "promptCreate": {
        const url = new URL("/api/v1/prompts", origin);
        assertTrustedOrigin(url);
        return fetch(url, options);
      }
      case "promptGet":
      case "promptUpdate":
      case "promptDelete": {
        const url = new URL(`/api/v1/prompts/${encodeURIComponent(segments[0] ?? "")}`, origin);
        assertTrustedOrigin(url);
        return fetch(url, options);
      }
      case "benchmarks":
      case "benchmarkCreate": {
        const url = new URL("/api/v1/benchmarks", origin);
        assertTrustedOrigin(url);
        return fetch(url, options);
      }
      case "gateReport": {
        const url = new URL("/api/v1/benchmarks/gate-report", origin);
        assertTrustedOrigin(url);
        return fetch(url, options);
      }
    }
  })().catch((error: unknown) => {
    // The origin guards in the dispatch above throw plain
    // `Refusing …` errors before any fetch; preserve those verbatim.
    // A rejected fetch (network failure, no HTTP response) becomes
    // an `ApiError` with status 0 so `isApiError` stays uniform.
    if (error instanceof Error && error.message.startsWith("Refusing ")) {
      throw error;
    }
    throw networkApiError(error);
  });
  if (!response.ok) {
    let body: unknown = null;
    try {
      body = await response.json();
    } catch {
      body = null;
    }
    throw apiErrorFromEnvelope(response.status, body);
  }
  return (await response.json()) as T;
}

export function getDoctor(): Promise<DoctorReport> {
  return request<DoctorReport>("doctor", []);
}

export function getSlots(): Promise<SlotsListResponse> {
  return request<SlotsListResponse>("slots", []);
}

export function pinSlot(id: string, pinned: boolean): Promise<{ id: string; pinned: boolean }> {
  return request<{ id: string; pinned: boolean }>("slotPin", [id], {
    method: "POST",
    body: JSON.stringify({ pinned }),
  });
}

export function unloadSlot(id: string): Promise<{ id: string; unloaded: boolean }> {
  return request<{ id: string; unloaded: boolean }>("slotUnload", [id], {
    method: "DELETE",
  });
}

export function getSlotLogs(id: string): Promise<SlotLogs> {
  return request<SlotLogs>("slotLogs", [id]);
}

export function getRecipes(): Promise<Recipe[]> {
  return request<Recipe[]>("recipes", []);
}

export function getRunners(channel?: ChannelName, engine?: string): Promise<RunnerManifest> {
  return request<RunnerManifest>("runners", [channel ?? "", engine ?? ""]);
}

export function getRoutes(): Promise<Route[]> {
  return request<Route[]>("routes", []);
}

export function createRoute(route: CreateRouteInput): Promise<Route> {
  // One-release legacy shape: the API derives an implicit
  // Assignment (name := alias) from recipe_ids (S-25). Optional
  // tune_ref binds a Tune (S-26/S-27); omitted defaults to the
  // recipe's derived tune when present.
  const body: CreateRouteInput = { alias: route.alias, recipe_ids: route.recipe_ids };
  if (route.tune_ref !== undefined && route.tune_ref.trim().length > 0) {
    body.tune_ref = route.tune_ref.trim();
  }
  return request<Route>("routes", [], {
    method: "POST",
    body: JSON.stringify(body),
  });
}

export function getDownloads(): Promise<DownloadRecord[]> {
  return request<DownloadRecord[]>("downloads", []);
}

export function createChat(input: CreateChatInput): Promise<ChatRecord> {
  const body: CreateChatInput = {};
  if (input.title !== undefined) {
    body.title = input.title;
  }
  if (input.route_alias !== undefined) {
    body.route_alias = input.route_alias;
  }
  if (input.recipe_id !== undefined) {
    body.recipe_id = input.recipe_id;
  }
  return request<ChatRecord>("chatCreate", [], {
    method: "POST",
    body: JSON.stringify(body),
  });
}

export function listChats(): Promise<ChatRecord[]> {
  return request<ChatRecord[]>("chats", []);
}

export function updateChat(
  id: string,
  input: { title?: string; route_alias?: string; recipe_id?: string },
): Promise<ChatRecord> {
  return request<ChatRecord>("chatUpdate", [id], {
    method: "PUT",
    body: JSON.stringify(input),
  });
}

export function getChat(id: string): Promise<ChatRecord> {
  return request<ChatRecord>("chatGet", [id]);
}

export function listMessages(chatId: string): Promise<ChatMessageRecord[]> {
  return request<ChatMessageRecord[]>("chatMessages", [chatId]);
}

export function postMessage(
  chatId: string,
  role: string,
  content: string,
): Promise<ChatMessageRecord> {
  return request<ChatMessageRecord>("chatMessageCreate", [chatId], {
    method: "POST",
    body: JSON.stringify({ role, content }),
  });
}

export function deleteChat(id: string): Promise<{ id: string; deleted: boolean }> {
  return request<{ id: string; deleted: boolean }>("chatDelete", [id], {
    method: "DELETE",
  });
}

export function createPrompt(input: CreatePromptInput): Promise<PromptRecord> {
  return request<PromptRecord>("promptCreate", [], {
    method: "POST",
    body: JSON.stringify(input),
  });
}

export function listPrompts(): Promise<PromptRecord[]> {
  return request<PromptRecord[]>("prompts", []);
}

export function getPrompt(id: string): Promise<PromptRecord> {
  return request<PromptRecord>("promptGet", [id]);
}

export function updatePrompt(id: string, input: UpdatePromptInput): Promise<PromptRecord> {
  return request<PromptRecord>("promptUpdate", [id], {
    method: "PUT",
    body: JSON.stringify(input),
  });
}

export function deletePrompt(id: string): Promise<{ id: string; deleted: boolean }> {
  return request<{ id: string; deleted: boolean }>("promptDelete", [id], {
    method: "DELETE",
  });
}

export function listBenchmarks(): Promise<BenchmarkRecord[]> {
  return request<BenchmarkRecord[]>("benchmarks", []);
}

export function createBenchmark(input: CreateBenchmarkInput): Promise<BenchmarkRecord> {
  return request<BenchmarkRecord>("benchmarkCreate", [], {
    method: "POST",
    body: JSON.stringify(input),
  });
}

export function createGateReport(payload: GateReportRequest): Promise<GateReport> {
  return request<GateReport>("gateReport", [], {
    method: "POST",
    body: JSON.stringify(payload),
  });
}

export type DownloadTier = "model_dir" | "nvme_tier_dir";

export function createDownload(input: {
  source: string;
  tier: DownloadTier;
  sha256?: string;
  recipe_id?: string;
}): Promise<DownloadRecord> {
  return request<DownloadRecord>("downloadCreate", [], {
    method: "POST",
    body: JSON.stringify({
      source: input.source,
      tier: input.tier,
      ...(input.sha256 !== undefined ? { sha256: input.sha256 } : {}),
      ...(input.recipe_id !== undefined ? { recipe_id: input.recipe_id } : {}),
    }),
  });
}

/// Streams telemetry snapshots via authenticated `fetch` (the
/// bearer token rides in `Authorization`, which `EventSource`
/// cannot send). Parses SSE `data:` frames incrementally across
/// chunk boundaries; aborts cleanly on `signal` abort/unmount.
/// Malformed frames are skipped (last-good snapshot retained).
export async function streamTelemetry(
  signal: AbortSignal,
  onSnapshot: (snapshot: TelemetrySnapshot) => void,
): Promise<void> {
  assertSameOriginPath("/api/v1/telemetry/stream");
  const response = await fetch("/api/v1/telemetry/stream", {
    headers: completionOrAuthHeaders(),
    signal,
  });
  if (!response.ok) {
    throw new Error(`Telemetry request failed (${response.status})`);
  }
  if (response.body === null) {
    return;
  }
  const reader = response.body.getReader();
  const decoder = new TextDecoder();
  let buffer = "";
  for (;;) {
    const { done, value } = await reader.read();
    if (done) {
      break;
    }
    buffer += decoder.decode(value, { stream: true });
    const drained = drainTelemetryFrames(buffer, onSnapshot);
    buffer = drained.rest;
  }
}

/// Emits every complete SSE frame in `buffer` (snapshot per `data:`
/// payload, malformed frames skipped) and returns the partial tail.
function drainTelemetryFrames(
  buffer: string,
  onSnapshot: (snapshot: TelemetrySnapshot) => void,
): { rest: string } {
  let rest = buffer;
  let boundary = rest.indexOf("\n\n");
  while (boundary >= 0) {
    const frame = rest.slice(0, boundary);
    rest = rest.slice(boundary + 2);
    for (const line of frame.split("\n")) {
      emitTelemetryLine(line, onSnapshot);
    }
    boundary = rest.indexOf("\n\n");
  }
  return { rest };
}

function emitTelemetryLine(line: string, onSnapshot: (snapshot: TelemetrySnapshot) => void): void {
  if (!line.startsWith("data:")) {
    return;
  }
  const payload = line.slice(5).trim();
  if (payload.length === 0) {
    return;
  }
  try {
    onSnapshot(JSON.parse(payload) as TelemetrySnapshot);
  } catch {
    // Skip malformed frames; keep the last good snapshot.
  }
}

function completionOrAuthHeaders(): Record<string, string> {
  const headers: Record<string, string> = {};
  const token = storedToken();
  if (token !== null && token.trim().length > 0) {
    headers.Authorization = `Bearer ${token.trim()}`;
  }
  return headers;
}

// Pure formatting/filtering helpers used by the views (unit-tested).

export function formatBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes <= 0) {
    return "0 B";
  }
  const units = ["B", "KiB", "MiB", "GiB", "TiB"];
  let value = bytes;
  let unitIndex = 0;
  while (value >= 1024 && unitIndex < units.length - 1) {
    value /= 1024;
    unitIndex += 1;
  }
  if (unitIndex === 0) {
    return `${Math.round(value)} B`;
  }
  return `${value.toFixed(1)} ${units[unitIndex]}`;
}

export function formatTemp(millicelsius: number | null): string {
  if (millicelsius === null) {
    return "—";
  }
  return `${(millicelsius / 1000).toFixed(1)} °C`;
}

export function shortDigest(value: string | null | undefined): string {
  if (value === null || value === undefined || value.length === 0) {
    return "—";
  }
  if (value.length <= 12) {
    return value;
  }
  return `${value.slice(0, 12)}…`;
}

export function percentUsed(used: number | null, total: number | null): number | null {
  if (used === null || total === null || total <= 0) {
    return null;
  }
  const percent = (used / total) * 100;
  if (percent <= 0) {
    return 0;
  }
  if (percent >= 100) {
    return 100;
  }
  return Math.round(percent * 10) / 10;
}

export function doctorSeverity(report: DoctorReport): DoctorSeverity {
  if (!report.ok || report.checks.some((check) => check.status === "fail")) {
    return "fail";
  }
  if (report.checks.some((check) => check.status === "warn")) {
    return "warn";
  }
  return "ok";
}

export function failingChecks(report: DoctorReport): string[] {
  return report.checks.filter((check) => check.status === "fail").map((check) => check.name);
}

export function filterRunnersByChannel(
  entries: RunnerEntry[],
  channel: ChannelName,
): RunnerEntry[] {
  return entries.filter((entry) =>
    channel === "nightly" ? entry.channels.nightly !== null : entry.channels.verified !== null,
  );
}

export function parseRecipeIds(input: string): string[] {
  const seen = new Set<string>();
  const result: string[] = [];
  for (const part of input.split(",")) {
    const id = part.trim();
    if (id.length > 0 && !seen.has(id)) {
      seen.add(id);
      result.push(id);
    }
  }
  return result;
}

export function totalEstimatedBytes(slots: Slot[]): number {
  return slots.reduce((sum, slot) => sum + slot.estimated_ram_bytes, 0);
}

export function hasActiveDownloads(downloads: DownloadRecord[]): boolean {
  return downloads.some(
    (download) => download.state === "downloading" || download.state === "pending",
  );
}

// --- M11 pure helpers (unit-tested) ---

/// Token estimate via the documented heuristic: character count
/// (Unicode code points, matching the CLI bench) divided by 4,
/// rounded up. An estimate, never a tokenizer count.
export function estimateTokens(text: string): number {
  return Math.ceil(Array.from(text).length / 4);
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

/// Markdown export of a chat: a `# title` heading, a metadata
/// list, then one `## <role>` section per message, separated by
/// blank lines and terminated by a trailing newline.
export function exportChatMarkdown(chat: ChatRecord, messages: ChatMessageRecord[]): string {
  const header = [
    `# ${chat.title}`,
    "",
    `- Chat: ${chat.id}`,
    `- Route: ${chat.route_alias ?? "—"}`,
    `- Recipe: ${chat.recipe_id ?? "—"}`,
    `- Created: ${chat.created_at}`,
    `- Updated: ${chat.updated_at}`,
  ].join("\n");
  const body = messages.map((message) => `## ${message.role}\n\n${message.content}`).join("\n\n");
  return body.length > 0 ? `${header}\n\n${body}\n` : `${header}\n`;
}

/// JSON export of a chat: `{chat, messages}` pretty-printed.
export function exportChatJson(chat: ChatRecord, messages: ChatMessageRecord[]): string {
  return JSON.stringify({ chat, messages }, null, 2);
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

interface CompletionMessage {
  role: string;
  content: string;
}

/// Builds the `system` message applied to a chat run from a
/// Prompt Library entry: its `system_prompt` when set, else its
/// body; `null` when neither carries text.
export function buildSystemMessage(
  prompt: PromptRecord | null | undefined,
): CompletionMessage | null {
  if (prompt === null || prompt === undefined) {
    return null;
  }
  const fromSystem = prompt.system_prompt;
  const content =
    fromSystem !== undefined && fromSystem !== null && fromSystem.trim().length > 0
      ? fromSystem
      : prompt.body;
  if (content.trim().length === 0) {
    return null;
  }
  return { role: "system", content };
}

interface CompletionRequest {
  model: string;
  messages: CompletionMessage[];
  max_tokens?: number;
}

function completionHeaders(): Record<string, string> {
  const headers: Record<string, string> = { "Content-Type": "application/json" };
  const token = storedToken();
  if (token !== null && token.trim().length > 0) {
    headers.Authorization = `Bearer ${token.trim()}`;
  }
  return headers;
}

function postChatCompletion(
  body: Record<string, unknown>,
  signal?: AbortSignal,
): Promise<Response> {
  assertSameOriginPath("/v1/chat/completions");
  return fetch("/v1/chat/completions", {
    method: "POST",
    headers: completionHeaders(),
    body: JSON.stringify(body),
    signal,
  });
}

async function responseError(response: Response): Promise<ApiError> {
  let body: unknown = null;
  try {
    body = await response.json();
  } catch {
    // Keep the status-based message when the body is not JSON.
  }
  return apiErrorFromEnvelope(response.status, body, `Chat request failed (${response.status})`);
}

function completionContentFromJson(value: unknown): string {
  if (!isRecord(value) || !Array.isArray(value.choices)) {
    return "";
  }
  const first: unknown = value.choices[0];
  if (!isRecord(first) || !isRecord(first.message)) {
    return "";
  }
  return typeof first.message.content === "string" ? first.message.content : "";
}

async function readJsonCompletion(
  response: Response,
  onDelta: (delta: string) => void,
): Promise<string> {
  let value: unknown;
  try {
    value = (await response.json()) as unknown;
  } catch {
    throw new Error("Engine returned a response that is not valid JSON.");
  }
  const content = completionContentFromJson(value);
  if (content.length > 0) {
    onDelta(content);
  }
  return content;
}

async function readStreamedCompletion(
  response: Response,
  payload: CompletionRequest,
  options: StreamChatOptions,
): Promise<string> {
  const { signal, onDelta } = options;
  const body = response.body;
  if (body === null) {
    return readJsonCompletion(response, onDelta);
  }
  const reader = body.getReader();
  const decoder = new TextDecoder();
  const parser = new SseDeltaParser();
  let text = "";
  const append = (delta: string) => {
    if (delta.length > 0) {
      text += delta;
      onDelta(delta);
    }
  };
  try {
    for (;;) {
      const { done, value } = await reader.read();
      if (done) {
        break;
      }
      append(parser.push(decoder.decode(value, { stream: true })));
    }
  } catch (error) {
    if (signal?.aborted === true || text.length > 0) {
      throw error;
    }
    // Nothing was streamed yet: fall back to a non-stream
    // request so an Engine that cannot stream still answers.
    options.onFallback?.();
    const fallback = await postChatCompletion({ ...payload, stream: false }, signal);
    if (!fallback.ok) {
      throw await responseError(fallback);
    }
    return readJsonCompletion(fallback, onDelta);
  }
  append(parser.push(decoder.decode()));
  append(parser.flush());
  return text;
}

/// Streams a chat completion via `POST /v1/chat/completions`
/// with `stream: true`, invoking `onDelta` per content delta
/// and resolving to the full assembled text. When the response
/// is not an event stream (no body or a JSON content type) or
/// the stream fails before any content arrives, it falls back
/// to one non-stream request; a mid-stream failure after
/// content, or an abort, propagates instead.
interface StreamChatOptions {
  signal?: AbortSignal;
  onDelta: (delta: string) => void;
  /// Fired when the stream failed pre-content and the non-stream
  /// fallback request is about to start (callers resetting timers
  /// should restart their clock here so TTFT excludes the failed
  /// attempt).
  onFallback?: () => void;
}

export async function streamChatCompletion(
  payload: CompletionRequest,
  options: StreamChatOptions,
): Promise<string> {
  const { signal, onDelta } = options;
  const response = await postChatCompletion({ ...payload, stream: true }, signal);
  if (!response.ok) {
    throw await responseError(response);
  }
  const contentType = response.headers.get("content-type") ?? "";
  if (response.body === null || contentType.includes("application/json")) {
    return readJsonCompletion(response, onDelta);
  }
  return readStreamedCompletion(response, payload, options);
}
