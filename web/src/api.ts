// Typed client for the strixd management API.
//
// Field names mirror the Rust serde structs exactly:
// - DoctorReport / DoctorCheck: crates/strixd-sysfs/src/lib.rs
//   (`checks:[{name,status,detail}]`, `ok`, `amd_card`); `status`
//   serializes as `pass`/`warn`/`fail` (snake_case enum).
// - TelemetrySnapshot: crates/strixd-sysfs/src/lib.rs (all fields
//   `Option<...>`, serialized as `null` when absent).
// - Slot / Recipe / Route / RunnerManifest: crates/strixd-core/src/lib.rs
//   (Engine kebab-case, SlotState snake_case, ArtifactTier snake_case;
//   optional Recipe/RunnerRelease fields are skipped when absent).
// - Downloads rows: `download_json` in crates/strixd-gateway/src/api.rs.
// - Error envelope `{error:{message,type,code}}`: `api_error` in api.rs.

export type ChannelName = "nightly" | "verified";

interface DoctorCheck {
  name: string;
  status: "pass" | "warn" | "fail";
  detail: string;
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
}

interface RecipeLaunch {
  extra_args: string[];
}

export interface Recipe {
  schema: string;
  id: string;
  name: string;
  engine: string;
  context_length: number;
  revision?: string;
  sha256?: string;
  memory: RecipeMemory;
  launch: RecipeLaunch;
  artifacts: RecipeArtifact[];
}

interface Route {
  alias: string;
  recipe_ids: string[];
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

async function request<T>(path: string, init?: RequestInit): Promise<T> {
  assertSameOriginPath(path);
  const headers: Record<string, string> = {};
  if (init?.body !== undefined) {
    headers["Content-Type"] = "application/json";
  }
  const token = storedToken();
  if (token !== null && token.trim().length > 0) {
    headers.Authorization = `Bearer ${token.trim()}`;
  }
  const response = await fetch(path, { ...init, headers });
  if (!response.ok) {
    let message = `Request failed (${response.status})`;
    let body: unknown = null;
    try {
      body = await response.json();
    } catch {
      body = null;
    }
    if (isRecord(body) && isRecord(body.error) && typeof body.error.message === "string") {
      message = body.error.message;
    }
    throw new Error(message);
  }
  return (await response.json()) as T;
}

export function getDoctor(): Promise<DoctorReport> {
  return request<DoctorReport>("/api/v1/doctor");
}

export function getSlots(): Promise<Slot[]> {
  return request<Slot[]>("/api/v1/slots");
}

export function pinSlot(id: string, pinned: boolean): Promise<{ id: string; pinned: boolean }> {
  return request<{ id: string; pinned: boolean }>(`/api/v1/slots/${encodeURIComponent(id)}/pin`, {
    method: "POST",
    body: JSON.stringify({ pinned }),
  });
}

export function unloadSlot(id: string): Promise<{ id: string; unloaded: boolean }> {
  return request<{ id: string; unloaded: boolean }>(`/api/v1/slots/${encodeURIComponent(id)}`, {
    method: "DELETE",
  });
}

export function getSlotLogs(id: string): Promise<SlotLogs> {
  return request<SlotLogs>(`/api/v1/slots/${encodeURIComponent(id)}/logs`);
}

export function getRecipes(): Promise<Recipe[]> {
  return request<Recipe[]>("/api/v1/recipes");
}

export function getRunners(channel?: ChannelName, engine?: string): Promise<RunnerManifest> {
  const params = new URLSearchParams();
  if (channel !== undefined) {
    params.set("channel", channel);
  }
  if (engine !== undefined && engine.trim().length > 0) {
    params.set("engine", engine.trim());
  }
  const query = params.toString();
  const path = query.length > 0 ? `/api/v1/runners?${query}` : "/api/v1/runners";
  return request<RunnerManifest>(path);
}

export function getRoutes(): Promise<Route[]> {
  return request<Route[]>("/api/v1/routes");
}

export function createRoute(route: Route): Promise<Route> {
  return request<Route>("/api/v1/routes", {
    method: "POST",
    body: JSON.stringify({ alias: route.alias, recipe_ids: route.recipe_ids }),
  });
}

export function getDownloads(): Promise<DownloadRecord[]> {
  return request<DownloadRecord[]>("/api/v1/downloads");
}

export type DownloadTier = "model_dir" | "nvme_tier_dir";

export function createDownload(input: {
  source: string;
  tier: DownloadTier;
  sha256?: string;
  recipe_id?: string;
}): Promise<DownloadRecord> {
  return request<DownloadRecord>("/api/v1/downloads", {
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
