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

import { notifyUnauthorized } from "./lib/authEvents";
import { type CompletionMessage, completionContentFromJson } from "./lib/chatStream";
import { type ApiError, apiErrorFromEnvelope, networkApiError } from "./lib/errors";
import { isRecord, SseDeltaParser } from "./lib/sse";
import { storedToken } from "./lib/token";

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

export interface AuthStatus {
  bind_loopback: boolean;
  auth_required: boolean;
  presented_tier: string;
}

export interface MemoryStatus {
  configured_max_bytes: number;
  configured_reserve_bytes: number;
  configured_allocatable_bytes: number;
  live_pool_bytes: number | null;
  effective_allocatable_bytes: number;
  estimated_used_bytes: number;
  live_used_bytes: number | null;
  live_total_bytes: number | null;
  host_ram_gib: number | null;
  headroom_bytes: number;
  /// MB-08: promised-but-unwritten slot bytes (estimated promise minus live used).
  outstanding_promised_bytes?: number | null;
  /// MB-08: host memory guard status (null when no host snapshot was injected).
  host_guard?: {
    gpu_usable_free_bytes: number | null;
    order9_free_bytes: number | null;
    reserve_bytes: number;
    buddy_margin_bytes: number;
    gpu_usable_after_reserve_bytes: number | null;
    contiguous_after_margin_bytes: number | null;
    ok: boolean | null;
  } | null;
}

export interface RecipeFit {
  recipe_id: string;
  verdict: "fits" | "tight" | "exceeds" | "unknown";
  reason: string;
  need_bytes: number;
  free_bytes: number | null;
  allocatable_bytes: number;
  memory_source?: "measured" | "vendor" | "estimated";
  measured_on?: string | null;
  context_advisory: { reason: string; over_envelope: boolean } | null;
  /// MB-08: demand-mapped KV bytes derived from context_assumption (null without).
  demand_bytes?: number | null;
  /// MB-08: present when GET fit is called with ?sessions=N.
  session_fit?: {
    sessions: number;
    session_bytes: number;
    demand_bytes: number;
    capacity_bytes: number;
    kind: "fits" | "shared" | "refused";
    full_sessions: number;
    cap_bytes: number;
  } | null;
}

interface ConnectSnippet {
  id: string;
  label: string;
  language: string;
  text: string;
}

export interface ConnectEndpoints {
  models: string;
  chat_completions: string;
  responses: string;
  messages: string;
  embeddings: string;
  rerank: string;
  audio_speech?: string;
  audio_transcriptions?: string;
  audio_translations?: string;
  images_generations?: string;
  images_edits?: string;
  systemone?: string;
  classify?: string;
}

export interface ConnectRoute {
  alias: string;
  assignment_name: string;
  recipe_id: string | null;
  engine: string | null;
  task: string | null;
  openai_base_url: string;
  anthropic_base_url: string;
  endpoints: ConnectEndpoints;
  snippets: ConnectSnippet[];
}

interface ConnectResponse {
  base_url: string;
  endpoints: ConnectEndpoints;
  routes: ConnectRoute[];
}

export interface StartupModel {
  model: string;
  primary?: boolean;
}

interface StartupOutcome {
  model: string;
  primary: boolean;
  status: "pending" | "loaded" | "failed";
  error: string | null;
}

interface StartupModelsResponse {
  models: StartupModel[];
  outcomes: StartupOutcome[];
}

interface StartupModelsUpdateResponse {
  models: StartupModel[];
  requires_restart: boolean;
}

interface ScanRoot {
  path: string;
  exists: boolean;
}

interface ScanCompanion {
  name: string;
  path: string;
  role: string;
  size_bytes: number;
  shard_total: number | null;
  shards_present: number | null;
  actionable: boolean;
  reason: string | null;
}

interface ScanEntry {
  name: string;
  path: string;
  role: string;
  size_bytes: number;
  shard_total: number | null;
  shards_present: number | null;
  actionable: boolean;
  reason: string | null;
  companions: ScanCompanion[];
}

interface ScanError {
  path: string;
  message: string;
}

interface LocalModelScan {
  scan_roots: ScanRoot[];
  entries: ScanEntry[];
  errors: ScanError[];
}

interface SettingsStatus {
  config_path: string | null;
  config_readable: boolean;
  running_port: number;
  configured_port: number | null;
  restart_required: boolean;
  secrets: {
    ui_token_set: boolean;
    api_key_set: boolean;
  };
  auth: {
    bind_loopback: boolean;
    auth_required: boolean;
  };
}

export type DoctorSeverity = "ok" | "warn" | "fail";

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

// S-77: crash-loop breaker snapshot for one Slot id (rides the
// slots DTO per entry; `breaker: null` on the wire = no recorded
// load failures for that id, i.e. unknown — never healthy-by-default).
export interface SlotBreakerState {
  slot_id: string;
  failures: number;
  parked: boolean;
  retry_after_secs: number | null;
  last_failure_ms: number;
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
  // S-37 DTO enrichment: in-flight count; `null` = degraded/
  // unknown, never a fabricated zero.
  users?: number | null;
  // S-77: why a persisted `failed` Slot failed (e.g.
  // `daemon_restart`); absent on live Slots.
  failure_reason?: string;
  // S-77: crash-loop breaker state for this id; `null` = no
  // recorded failures (unknown), absent on pre-S-77 gateways.
  breaker?: SlotBreakerState | null;
}

// S-05: dead-Slot record retained by the watchdog (NOT a Slot).
// Exported since S-77: the Dashboard renders tombstones and the
// diagnostics bundle carries them.
export interface SlotTombstone {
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

// W2-05: `GET /api/v1/usage` rollup. Token sums cover
// upstream-reported rows only; `upstream_count`/`unknown_count`
// split the window by token provenance (S-71 guard).
export interface UsageRollup {
  sample_count: number;
  ok_count: number;
  error_count: number;
  cancelled_count: number;
  prompt_tokens: number;
  completion_tokens: number;
  total_tokens: number;
  upstream_count: number;
  unknown_count: number;
  avg_ttft_ms: number | null;
  avg_duration_ms: number | null;
  tokens_source: string;
  buckets?: UsageBucket[];
  bucket_ms?: number;
}

export interface UsageBucket {
  bucket_start_ms: number;
  sample_count: number;
  prompt_tokens: number;
  completion_tokens: number;
  total_tokens: number;
  upstream_count: number;
  unknown_count: number;
  avg_duration_ms: number | null;
}

// W2-08/ADR-0007: one `Tune` with its edit state. `active` is
// the document the resolver currently serves (the operator
// edit when one applies); `default` is the shipped catalog
// document (`null` only for a persisted orphan row).
export interface TuneDocument {
  schema: string;
  id: string;
  name: string;
  engine?: string | null;
  context_length: number;
  launch: { extra_args: string[]; sentinel: boolean };
  vision: boolean;
  speculation: boolean;
  enable_thinking: boolean;
}

export interface TuneSnapshot {
  id: string;
  active: TuneDocument;
  default: TuneDocument | null;
  edited: boolean;
  default_updated: boolean;
  seed_stamp: string;
  quarantined: string | null;
}

// #251: `GET /api/v1/slots/{id}/logs?format=json` snapshot shape.
// The bare route defaults to an open-ended SSE stream; the WebUI
// must request the finite snapshot explicitly.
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

type RecipeTask = "llm" | "embedding" | "rerank" | "tts" | "asr" | "image" | "decision";

export interface Recipe {
  schema: string;
  id: string;
  name: string;
  engine: string;
  // The gateway skips the default `llm` task on the wire.
  task?: RecipeTask;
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

/// Store-backed API key row (`key_json` in api.rs, list shape:
/// fingerprint only, never the secret or hash).
export interface ApiKeyRecord {
  id: string;
  label: string;
  scopes: string;
  fingerprint: string;
  disabled: boolean;
  created_at_unix_ms: number | null;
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
  | "authStatus"
  | "slots"
  | "slotPin"
  | "slotUnload"
  | "slotLogs"
  | "recipes"
  | "recipeFit"
  | "memory"
  | "connect"
  | "settingsStatus"
  | "startupModels"
  | "localModelScan"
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
  | "benchmarkDelete"
  | "gateReport"
  | "keys"
  | "keyDelete"
  | "usage"
  | "tunes"
  | "tuneGet"
  | "tuneUpdate"
  | "tuneRestore";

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

/// Builds the usage query from segment-carried `key=value` pairs
/// (percent-encoded), mirroring `runnersPath`.
function usagePath(segments: string[]): string {
  const params = new URLSearchParams();
  for (const segment of segments) {
    const eq = segment.indexOf("=");
    if (eq > 0) {
      params.set(segment.slice(0, eq), segment.slice(eq + 1));
    }
  }
  const query = params.toString();
  return query.length > 0 ? `/api/v1/usage?${query}` : "/api/v1/usage";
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
      case "authStatus": {
        const url = new URL("/api/v1/auth/status", origin);
        assertTrustedOrigin(url);
        return fetch(url, options);
      }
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
        // #251: ask for the finite JSON snapshot; the default route
        // is an open-ended SSE stream that `response.json()` cannot
        // settle on a live gateway.
        const url = new URL(
          `/api/v1/slots/${encodeURIComponent(segments[0] ?? "")}/logs?format=json`,
          origin,
        );
        assertTrustedOrigin(url);
        return fetch(url, options);
      }
      case "recipes": {
        const url = new URL("/api/v1/recipes", origin);
        assertTrustedOrigin(url);
        return fetch(url, options);
      }
      case "recipeFit": {
        const url = new URL(`/api/v1/recipes/${encodeURIComponent(segments[0] ?? "")}/fit`, origin);
        assertTrustedOrigin(url);
        return fetch(url, options);
      }
      case "memory": {
        const url = new URL("/api/v1/memory", origin);
        assertTrustedOrigin(url);
        return fetch(url, options);
      }
      case "connect": {
        const url = new URL("/api/v1/connect", origin);
        const originParam = segments[0] ?? "";
        if (originParam.length > 0) {
          url.searchParams.set("origin", originParam);
        }
        assertTrustedOrigin(url);
        return fetch(url, options);
      }
      case "settingsStatus": {
        const url = new URL("/api/v1/settings/status", origin);
        assertTrustedOrigin(url);
        return fetch(url, options);
      }
      case "startupModels": {
        const url = new URL("/api/v1/startup-models", origin);
        assertTrustedOrigin(url);
        return fetch(url, options);
      }
      case "localModelScan": {
        const url = new URL("/api/v1/models/scan", origin);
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
      case "benchmarkDelete": {
        const url = new URL(`/api/v1/benchmarks/${encodeURIComponent(segments[0] ?? "")}`, origin);
        assertTrustedOrigin(url);
        return fetch(url, options);
      }
      case "keys": {
        const url = new URL("/api/v1/keys", origin);
        assertTrustedOrigin(url);
        return fetch(url, options);
      }
      case "keyDelete": {
        const url = new URL(`/api/v1/keys/${encodeURIComponent(segments[0] ?? "")}`, origin);
        assertTrustedOrigin(url);
        return fetch(url, options);
      }
      case "gateReport": {
        const url = new URL("/api/v1/benchmarks/gate-report", origin);
        assertTrustedOrigin(url);
        return fetch(url, options);
      }
      case "usage": {
        const url = new URL(usagePath(segments), origin);
        assertTrustedOrigin(url);
        return fetch(url, options);
      }
      case "tunes": {
        const url = new URL("/api/v1/tunes", origin);
        assertTrustedOrigin(url);
        return fetch(url, options);
      }
      case "tuneGet":
      case "tuneUpdate": {
        const url = new URL(`/api/v1/tunes/${encodeURIComponent(segments[0] ?? "")}`, origin);
        assertTrustedOrigin(url);
        return fetch(url, options);
      }
      case "tuneRestore": {
        const url = new URL(
          `/api/v1/tunes/${encodeURIComponent(segments[0] ?? "")}/restore`,
          origin,
        );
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
    if (response.status === 401) {
      notifyUnauthorized();
    }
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

export function getAuthStatus(): Promise<AuthStatus> {
  return request<AuthStatus>("authStatus", []);
}

export function getDoctor(): Promise<DoctorReport> {
  return request<DoctorReport>("doctor", []);
}

export interface UsageQuery {
  since?: number;
  until?: number;
  route?: string;
  assignment?: string;
  engine?: string;
  outcome?: string;
  bucket?: "hour" | "day";
}

export function getUsage(query: UsageQuery = {}): Promise<UsageRollup> {
  const segments: string[] = [];
  if (query.since !== undefined) {
    segments.push(`since=${query.since}`);
  }
  if (query.until !== undefined) {
    segments.push(`until=${query.until}`);
  }
  if (query.route !== undefined) {
    segments.push(`route=${query.route}`);
  }
  if (query.assignment !== undefined) {
    segments.push(`assignment=${query.assignment}`);
  }
  if (query.engine !== undefined) {
    segments.push(`engine=${query.engine}`);
  }
  if (query.outcome !== undefined) {
    segments.push(`outcome=${query.outcome}`);
  }
  if (query.bucket !== undefined) {
    segments.push(`bucket=${query.bucket}`);
  }
  return request<UsageRollup>("usage", segments);
}

export function getTunes(): Promise<TuneSnapshot[]> {
  return request<TuneSnapshot[]>("tunes", []);
}

export function getTune(id: string): Promise<TuneSnapshot> {
  return request<TuneSnapshot>("tuneGet", [id]);
}

export function updateTune(id: string, tune: TuneDocument): Promise<TuneSnapshot> {
  return request<TuneSnapshot>("tuneUpdate", [id], {
    method: "PUT",
    body: JSON.stringify(tune),
  });
}

export function restoreTune(id: string): Promise<TuneSnapshot> {
  return request<TuneSnapshot>("tuneRestore", [id], { method: "POST" });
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

/// One-shot JSON snapshot of a Slot's log lines (S-11 redaction is
/// server-side). Polled by the Logs view and used by Dashboard
/// diagnostics so both resolve without holding an SSE stream open.
export function getSlotLogs(id: string): Promise<SlotLogs> {
  return request<SlotLogs>("slotLogs", [id]);
}

/// First-run kit tier (S-60): RAM floor plus curated and
/// eligible recipe ids. Present only when the catalog carries
/// kits; pre-kits gateways return the bare array below.
interface CatalogKit {
  min_ram_gb: number;
  recipes: string[];
  eligible: string[];
}

type RecipesResponse = Recipe[] | { recipes: Recipe[]; kits: CatalogKit[] };

export function getRecipes(): Promise<RecipesResponse> {
  return request<RecipesResponse>("recipes", []);
}

export function getRecipeFit(id: string): Promise<RecipeFit> {
  return request<RecipeFit>("recipeFit", [id]);
}

export function getMemoryStatus(): Promise<MemoryStatus> {
  return request<MemoryStatus>("memory", []);
}

export function getConnect(origin?: string): Promise<ConnectResponse> {
  return request<ConnectResponse>("connect", [origin ?? ""]);
}

export function getSettingsStatus(): Promise<SettingsStatus> {
  return request<SettingsStatus>("settingsStatus", []);
}

export function getStartupModels(): Promise<StartupModelsResponse> {
  return request<StartupModelsResponse>("startupModels", []);
}

export function getLocalModelScan(): Promise<LocalModelScan> {
  return request<LocalModelScan>("localModelScan", []);
}

export function updateStartupModels(models: StartupModel[]): Promise<StartupModelsUpdateResponse> {
  return request<StartupModelsUpdateResponse>("startupModels", [], {
    method: "PUT",
    body: JSON.stringify({ models }),
  });
}

/// Normalize a `GET /api/v1/recipes` response (bare array or
/// kits envelope, S-60) into recipes + kits (empty when the
/// gateway predates kits).
export function unpackRecipes(response: RecipesResponse): {
  recipes: Recipe[];
  kits: CatalogKit[];
} {
  if (Array.isArray(response)) {
    return { recipes: response, kits: [] };
  }
  return { recipes: response.recipes, kits: response.kits };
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

export function deleteBenchmark(id: string): Promise<{ id: string; deleted: boolean }> {
  return request<{ id: string; deleted: boolean }>("benchmarkDelete", [id], {
    method: "DELETE",
  });
}

export function listKeys(): Promise<ApiKeyRecord[]> {
  return request<ApiKeyRecord[]>("keys", []);
}

export function deleteKey(id: string): Promise<{ id: string; deleted: boolean }> {
  return request<{ id: string; deleted: boolean }>("keyDelete", [id], {
    method: "DELETE",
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

// --- M11 pure helpers (unit-tested) ---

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

// --- 7-modality endpoint playground client ---
//
// Every helper posts to a literal same-origin `/v1/...` gateway
// path with the stored bearer token (when present). JSON helpers
// carry an error envelope through `apiErrorFromEnvelope`; multipart
// helpers omit Content-Type so the browser sets the boundary.

function inferenceHeaders(includeJsonContentType: boolean): Record<string, string> {
  const headers: Record<string, string> = {};
  if (includeJsonContentType) {
    headers["Content-Type"] = "application/json";
  }
  const token = storedToken();
  if (token !== null && token.trim().length > 0) {
    headers.Authorization = `Bearer ${token.trim()}`;
  }
  return headers;
}

async function inferenceRequest(path: string, init: RequestInit): Promise<Response> {
  assertSameOriginPath(path);
  try {
    return await fetch(path, init);
  } catch (error: unknown) {
    throw networkApiError(error);
  }
}

async function ensureInferenceOk(response: Response): Promise<void> {
  if (response.ok) {
    return;
  }
  if (response.status === 401) {
    notifyUnauthorized();
  }
  let body: unknown = null;
  try {
    body = await response.json();
  } catch {
    // Keep the status-based message when the body is not JSON.
  }
  throw apiErrorFromEnvelope(response.status, body);
}

async function readInferenceJson(response: Response): Promise<unknown> {
  try {
    return (await response.json()) as unknown;
  } catch {
    throw new Error("Gateway returned a response that is not valid JSON.");
  }
}

async function postInferenceJson(path: string, payload: unknown): Promise<unknown> {
  const response = await inferenceRequest(path, {
    method: "POST",
    headers: inferenceHeaders(true),
    body: JSON.stringify(payload),
  });
  await ensureInferenceOk(response);
  return readInferenceJson(response);
}

async function postInferenceForm(path: string, form: FormData): Promise<unknown> {
  const response = await inferenceRequest(path, {
    method: "POST",
    headers: inferenceHeaders(false),
    body: form,
  });
  await ensureInferenceOk(response);
  return readInferenceJson(response);
}

interface ChatCompletionPlaygroundInput {
  model: string;
  prompt: string;
  system?: string;
  maxTokens?: number;
}

export interface ChatCompletionPlaygroundResult {
  content: string;
  usage: Record<string, unknown> | null;
  raw: unknown;
}

export async function runChatCompletion(
  input: ChatCompletionPlaygroundInput,
): Promise<ChatCompletionPlaygroundResult> {
  const messages: CompletionMessage[] = [];
  if (input.system !== undefined && input.system.trim().length > 0) {
    messages.push({ role: "system", content: input.system });
  }
  messages.push({ role: "user", content: input.prompt });
  const body: Record<string, unknown> = {
    model: input.model,
    messages,
    stream: false,
  };
  if (input.maxTokens !== undefined && input.maxTokens > 0) {
    body.max_tokens = Math.trunc(input.maxTokens);
  }
  const raw = await postInferenceJson("/v1/chat/completions", body);
  return {
    content: completionContentFromJson(raw),
    usage: isRecord(raw) && isRecord(raw.usage) ? raw.usage : null,
    raw,
  };
}

interface EmbeddingPlaygroundInput {
  model: string;
  input: string;
}

export interface EmbeddingPlaygroundResult {
  vectors: number[][];
  raw: unknown;
}

export async function runEmbedding(
  input: EmbeddingPlaygroundInput,
): Promise<EmbeddingPlaygroundResult> {
  const raw = await postInferenceJson("/v1/embeddings", {
    model: input.model,
    input: input.input,
  });
  const vectors: number[][] = [];
  if (isRecord(raw) && Array.isArray(raw.data)) {
    for (const item of raw.data) {
      if (isRecord(item) && Array.isArray(item.embedding)) {
        vectors.push(item.embedding.filter((value): value is number => typeof value === "number"));
      }
    }
  }
  return { vectors, raw };
}

interface RerankPlaygroundInput {
  model: string;
  query: string;
  documents: string[];
}

interface RerankPlaygroundResultItem {
  index: number;
  score: number | null;
  document: string | null;
}

export interface RerankPlaygroundResult {
  results: RerankPlaygroundResultItem[];
  raw: unknown;
}

function rerankDocumentText(
  rawItem: Record<string, unknown>,
  index: number,
  documents: string[],
): string | null {
  if (typeof rawItem.document === "string") {
    return rawItem.document;
  }
  if (isRecord(rawItem.document) && typeof rawItem.document.text === "string") {
    return rawItem.document.text;
  }
  return documents[index] ?? null;
}

function rerankIndex(
  rawItem: Record<string, unknown>,
  documents: string[],
  fallback: number,
): number {
  if (typeof rawItem.index === "number") {
    return rawItem.index;
  }
  if (typeof rawItem.text === "string") {
    return documents.indexOf(rawItem.text);
  }
  return fallback;
}

function rerankScore(rawItem: Record<string, unknown>): number | null {
  if (typeof rawItem.relevance_score === "number") {
    return rawItem.relevance_score;
  }
  return typeof rawItem.score === "number" ? rawItem.score : null;
}

export async function runRerank(input: RerankPlaygroundInput): Promise<RerankPlaygroundResult> {
  const raw = await postInferenceJson("/v1/rerank", {
    model: input.model,
    query: input.query,
    documents: input.documents,
  });
  const results: RerankPlaygroundResultItem[] = [];
  if (isRecord(raw) && Array.isArray(raw.results)) {
    for (const item of raw.results) {
      if (!isRecord(item)) {
        continue;
      }
      const index = rerankIndex(item, input.documents, results.length);
      results.push({
        index,
        score: rerankScore(item),
        document: rerankDocumentText(item, index, input.documents),
      });
    }
  }
  return { results, raw };
}

interface SpeechPlaygroundInput {
  model: string;
  input: string;
  voice: string;
  responseFormat: string;
}

export interface SpeechPlaygroundResult {
  blob: Blob;
  contentType: string;
  bytes: number;
}

export async function synthesizeSpeech(
  input: SpeechPlaygroundInput,
): Promise<SpeechPlaygroundResult> {
  const response = await inferenceRequest("/v1/audio/speech", {
    method: "POST",
    headers: inferenceHeaders(true),
    body: JSON.stringify({
      model: input.model,
      input: input.input,
      voice: input.voice,
      response_format: input.responseFormat,
    }),
  });
  await ensureInferenceOk(response);
  const blob = await response.blob();
  return {
    blob,
    contentType: response.headers.get("content-type") ?? blob.type,
    bytes: blob.size,
  };
}

interface AudioTranscriptionInput {
  model: string;
  file: File;
  language?: string;
}

interface AudioTranslationInput {
  model: string;
  file: File;
}

export interface TranscriptionPlaygroundResult {
  text: string;
  raw: unknown;
}

function audioFormData(model: string, file: File, language?: string): FormData {
  const form = new FormData();
  form.append("file", file, file.name);
  form.append("model", model);
  if (language !== undefined && language.trim().length > 0) {
    form.append("language", language.trim());
  }
  return form;
}

function transcriptionText(raw: unknown): string {
  return isRecord(raw) && typeof raw.text === "string" ? raw.text : "";
}

export async function transcribeAudio(
  input: AudioTranscriptionInput,
): Promise<TranscriptionPlaygroundResult> {
  const raw = await postInferenceForm(
    "/v1/audio/transcriptions",
    audioFormData(input.model, input.file, input.language),
  );
  return { text: transcriptionText(raw), raw };
}

export async function translateAudio(
  input: AudioTranslationInput,
): Promise<TranscriptionPlaygroundResult> {
  const raw = await postInferenceForm(
    "/v1/audio/translations",
    audioFormData(input.model, input.file),
  );
  return { text: transcriptionText(raw), raw };
}

interface SystemOnePlaygroundInput {
  model: string;
  input: string;
  schema?: unknown;
}

interface ClassifyPlaygroundInput {
  model: string;
  input: string;
  labels: string[];
}

export interface DecisionPlaygroundResult {
  raw: unknown;
}

export async function runSystemOne(
  input: SystemOnePlaygroundInput,
): Promise<DecisionPlaygroundResult> {
  const body: Record<string, unknown> = {
    model: input.model,
    input: input.input,
  };
  if (input.schema !== undefined) {
    body.output_schema = input.schema;
  }
  return { raw: await postInferenceJson("/v1/systemone", body) };
}

export async function runClassify(
  input: ClassifyPlaygroundInput,
): Promise<DecisionPlaygroundResult> {
  return {
    raw: await postInferenceJson("/v1/classify", {
      model: input.model,
      input: input.input,
      labels: input.labels,
    }),
  };
}

export interface ImagePlaygroundItem {
  url: string | null;
  b64Json: string | null;
}

export interface ImagePlaygroundResult {
  images: ImagePlaygroundItem[];
  raw: unknown;
}

interface GenerateImagePlaygroundInput {
  model: string;
  prompt: string;
  size: string;
}

interface EditImagePlaygroundInput {
  model: string;
  prompt: string;
  size: string;
  image: File;
}

function parseImageItems(raw: unknown): ImagePlaygroundItem[] {
  if (!isRecord(raw) || !Array.isArray(raw.data)) {
    return [];
  }
  const images: ImagePlaygroundItem[] = [];
  for (const item of raw.data) {
    if (!isRecord(item)) {
      continue;
    }
    images.push({
      url: typeof item.url === "string" ? item.url : null,
      b64Json: typeof item.b64_json === "string" ? item.b64_json : null,
    });
  }
  return images;
}

export async function generateImages(
  input: GenerateImagePlaygroundInput,
): Promise<ImagePlaygroundResult> {
  const raw = await postInferenceJson("/v1/images/generations", {
    model: input.model,
    prompt: input.prompt,
    size: input.size,
  });
  return { images: parseImageItems(raw), raw };
}

export async function editImage(input: EditImagePlaygroundInput): Promise<ImagePlaygroundResult> {
  const form = new FormData();
  form.append("image", input.image, input.image.name);
  form.append("model", input.model);
  form.append("prompt", input.prompt);
  form.append("size", input.size);
  const raw = await postInferenceForm("/v1/images/edits", form);
  return { images: parseImageItems(raw), raw };
}
