import { useQuery, useQueryClient } from "@tanstack/react-query";
import { type FormEvent, useEffect, useRef, useState } from "react";
import {
  type BenchmarkRecord,
  createBenchmark,
  createGateReport,
  deleteBenchmark,
  type GateReport,
  getRoutes,
  getRunners,
  listBenchmarks,
  streamChatCompletion,
  streamTelemetry,
  type TelemetrySnapshot,
} from "../api";
import { summarizeBenchmark, validateGateReportPayload } from "../lib/benchmark";
import { enqueueDeferredDelete, removeFromQueryList } from "../lib/deferredDelete";
import { errorMessage } from "../lib/errors";
import { formatBytes } from "../lib/format";
import { Card } from "../ui/Card";
import { ConfirmButton } from "../ui/ConfirmButton";
import { EmptyState } from "../ui/EmptyState";
import { downloadText } from "./ChatView";
import { QueryError } from "./QueryError";

interface BenchmarkRunInput {
  route: string;
  prompt: string;
  engine: string;
  maxTokens: number;
}

interface LastRunMetrics {
  engine: string;
  route: string;
  ttft_ms: number;
  decode_tok_s: number | null;
  est_tokens: number;
  peak_gtt_bytes: number | null;
  peak_vram_bytes: number | null;
}

type BenchmarkTiming = ReturnType<typeof summarizeBenchmark>;

interface TelemetryPeakTracker {
  peaks: () => { gtt: number | null; vram: number | null };
  close: () => void;
}

function startTelemetryPeakTracker(
  onPeaks: (peaks: { gtt: number | null; vram: number | null }) => void,
): TelemetryPeakTracker {
  let peakGtt: number | null = null;
  let peakVram: number | null = null;
  // Authenticated fetch streaming (same transport as Dashboard):
  // EventSource cannot send the bearer header, so on non-loopback
  // binds telemetry would 401 and peaks would stay null.
  const controller = new AbortController();
  void streamTelemetry(controller.signal, (snapshot: TelemetrySnapshot) => {
    if (snapshot.gtt_used_bytes !== null) {
      peakGtt = Math.max(peakGtt ?? 0, snapshot.gtt_used_bytes);
    }
    if (snapshot.vram_used_bytes !== null) {
      peakVram = Math.max(peakVram ?? 0, snapshot.vram_used_bytes);
    }
    onPeaks({ gtt: peakGtt, vram: peakVram });
  }).catch(() => {
    // Stream ended/aborted/failed: peaks keep last good maxima.
  });
  return {
    peaks: () => ({ gtt: peakGtt, vram: peakVram }),
    close: () => controller.abort(),
  };
}

async function saveBenchmarkRun(params: {
  engine: string;
  route: string;
  prompt: string;
  maxTokens: number;
  timing: BenchmarkTiming;
  peaks: { gtt: number | null; vram: number | null };
  failure: string | null;
  invalidateBenchmarks: () => Promise<void>;
}): Promise<string | null> {
  try {
    await createBenchmark({
      engine: params.engine,
      route: params.route,
      ttft_ms: params.timing.ttftMs,
      decode_tok_s: params.timing.decodeTokS ?? undefined,
      peak_gtt_bytes: params.peaks.gtt ?? undefined,
      peak_vram_bytes: params.peaks.vram ?? undefined,
      notes:
        params.failure === null
          ? "bench via WebUI (chars/4 token heuristic)"
          : `failed: ${params.failure} (chars/4 token heuristic)`,
      report_json: {
        route: params.route,
        prompt_chars: Array.from(params.prompt).length,
        max_tokens: params.maxTokens,
        ttft_ms: params.timing.ttftMs,
        total_ms: params.timing.totalMs,
        decode_ms: params.timing.decodeMs,
        est_tokens: params.timing.estTokens,
        decode_tok_s: params.timing.decodeTokS,
        heuristic: "chars/4",
        peak_gtt_bytes: params.peaks.gtt,
        peak_vram_bytes: params.peaks.vram,
      },
    });
    await params.invalidateBenchmarks();
    return params.failure;
  } catch (error) {
    const postMessageText = errorMessage(error);
    return params.failure === null
      ? `Run finished but saving the benchmark failed: ${postMessageText}`
      : `${params.failure} (also failed to save the benchmark: ${postMessageText})`;
  }
}

/// Runs one benchmark stream, returning the resolved text (or, on
/// mid-stream failure, the text accumulated from deltas received
/// before the throw) plus the failure message when one occurred.
async function executeBenchmarkStream(
  input: BenchmarkRunInput,
  signal: AbortSignal,
  onDelta: (delta: string) => void,
  onFallback: () => void,
): Promise<{ text: string; failure: string | null }> {
  let accumulated = "";
  try {
    const text = await streamChatCompletion(
      {
        model: input.route,
        messages: [{ role: "user", content: input.prompt }],
        max_tokens: input.maxTokens,
      },
      {
        signal,
        onDelta: (delta) => {
          accumulated += delta;
          onDelta(delta);
        },
        onFallback,
      },
    );
    return { text, failure: null };
  } catch (error) {
    return { text: accumulated, failure: errorMessage(error) };
  }
}

/// Empty completed output is a failed run, never a success.
function benchmarkFailure(text: string, failure: string | null): string | null {
  if (failure === null && text.trim().length === 0) {
    return "no output received";
  }
  return failure;
}

function benchmarkEngine(engine: string): string {
  return engine.trim().length > 0 ? engine.trim() : "unknown";
}

/// Last-run metrics are seeded only by successful runs.
function benchmarkLastMetrics(
  input: BenchmarkRunInput,
  timing: BenchmarkTiming,
  peaks: { gtt: number | null; vram: number | null },
  failure: string | null,
): LastRunMetrics | null {
  if (failure !== null) {
    return null;
  }
  return {
    engine: benchmarkEngine(input.engine),
    route: input.route,
    ttft_ms: timing.ttftMs,
    decode_tok_s: timing.decodeTokS,
    est_tokens: timing.estTokens,
    peak_gtt_bytes: peaks.gtt,
    peak_vram_bytes: peaks.vram,
  };
}

function useBenchmarkRun() {
  const queryClient = useQueryClient();
  const [running, setRunning] = useState(false);
  const [runError, setRunError] = useState<string | null>(null);
  const [outputText, setOutputText] = useState("");
  const [summary, setSummary] = useState<ReturnType<typeof summarizeBenchmark> | null>(null);
  const [livePeaks, setLivePeaks] = useState<{ gtt: number | null; vram: number | null }>({
    gtt: null,
    vram: null,
  });
  const [lastMetrics, setLastMetrics] = useState<LastRunMetrics | null>(null);
  const abortRef = useRef<AbortController | null>(null);
  const trackerRef = useRef<TelemetryPeakTracker | null>(null);
  const mountedRef = useRef(true);

  // Unmount (navigation away mid-run): abort fetch, close the
  // telemetry EventSource, and suppress further setState/saves.
  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      abortRef.current?.abort();
      trackerRef.current?.close();
    };
  }, []);

  async function run(input: BenchmarkRunInput) {
    if (running) {
      return;
    }
    setRunning(true);
    setRunError(null);
    setOutputText("");
    setSummary(null);
    setLastMetrics(null);
    setLivePeaks({ gtt: null, vram: null });
    const tracker = startTelemetryPeakTracker(setLivePeaks);
    trackerRef.current = tracker;
    const controller = new AbortController();
    abortRef.current = controller;
    let startedAtMs = performance.now();
    let firstTokenAtMs: number | null = null;
    let text = "";
    let failure: string | null = null;
    const streamed = await executeBenchmarkStream(
      input,
      controller.signal,
      (delta) => {
        if (firstTokenAtMs === null) {
          firstTokenAtMs = performance.now();
        }
        if (mountedRef.current) {
          setOutputText((previous) => previous + delta);
        }
      },
      () => {
        // Fallback to non-stream: restart the clock so TTFT/decode
        // describe only the successful generation.
        startedAtMs = performance.now();
        firstTokenAtMs = null;
      },
    );
    text = streamed.text;
    failure = benchmarkFailure(text, streamed.failure);
    const timing = summarizeBenchmark({
      startedAtMs,
      firstTokenAtMs,
      endedAtMs: performance.now(),
      outputText: text,
    });
    tracker.close();
    if (trackerRef.current === tracker) {
      trackerRef.current = null;
    }
    const peaks = tracker.peaks();
    if (!mountedRef.current) {
      return; // navigated away: no setState, no benchmark save
    }
    setSummary(timing);
    setLivePeaks(peaks);
    const engine = benchmarkEngine(input.engine);
    const lastMetrics = benchmarkLastMetrics(input, timing, peaks, failure);
    if (lastMetrics !== null) {
      setLastMetrics(lastMetrics);
    }
    const saveError = await saveBenchmarkRun({
      engine,
      route: input.route,
      prompt: input.prompt,
      maxTokens: input.maxTokens,
      timing,
      peaks,
      failure,
      invalidateBenchmarks: async () => {
        await queryClient.invalidateQueries({ queryKey: ["benchmarks"] });
      },
    });
    if (!mountedRef.current) {
      return;
    }
    if (saveError !== null) {
      setRunError(saveError);
    }
    setRunning(false);
    abortRef.current = null;
  }

  return { running, runError, outputText, summary, livePeaks, lastMetrics, run };
}

function formatMetric(value: number | null): string {
  return value === null ? "—" : value.toFixed(1);
}

function formatBytesOrDash(value: number | null): string {
  return value === null ? "—" : formatBytes(value);
}

function formatDelta(before: number | null, after: number | null, bytes: boolean): string {
  if (before === null || after === null) {
    return "—";
  }
  const delta = after - before;
  const sign = delta > 0 ? "+" : delta < 0 ? "-" : "";
  const magnitude = bytes ? formatBytes(Math.abs(delta)) : Math.abs(delta).toFixed(1);
  return `${sign}${magnitude}`;
}

interface GateRunnerOption {
  id: string;
  engine: string;
  version: string;
  sha256: string;
  url: string | undefined;
}

export function BenchmarksView() {
  const benchRun = useBenchmarkRun();
  return (
    <section aria-label="Benchmark Suite">
      <h2 className="text-xl font-semibold">Benchmark Suite</h2>
      <p className="mt-1 text-sm text-mute">
        Runs a streamed request through a Route and records what was actually measured: TTFT
        (request start to the first token chunk) and total time are measured; output tok/s is an
        estimate from the documented chars/4 heuristic over the decode window (total minus TTFT).
        Prefill is not separated from TTFT, so runs leave prefill tok/s empty rather than inventing
        a number. Peak GTT/VRAM are the maxima observed in telemetry SSE frames received during the
        run (2s tick); peaks between frames are not captured.
      </p>
      <BenchmarkRunPanel benchRun={benchRun} />
      <PastBenchmarksPanel />
      <GateReportPanel lastMetrics={benchRun.lastMetrics} />
    </section>
  );
}

type BenchmarkRunState = ReturnType<typeof useBenchmarkRun>;

function BenchmarkRunPanel({ benchRun }: { benchRun: BenchmarkRunState }) {
  const routesQuery = useQuery({ queryKey: ["routes"], queryFn: getRoutes });
  const [routeAlias, setRouteAlias] = useState("");
  const [promptText, setPromptText] = useState("Hello, bench! Reply briefly.");
  const [maxTokensText, setMaxTokensText] = useState("128");
  const [engineInput, setEngineInput] = useState("");
  const [runFormError, setRunFormError] = useState<string | null>(null);
  const routes = routesQuery.data ?? [];
  const firstRouteAlias = routes.length > 0 ? routes[0].alias : "";
  useEffect(() => {
    if (routeAlias.length === 0 && firstRouteAlias.length > 0) {
      setRouteAlias(firstRouteAlias);
    }
  }, [routeAlias, firstRouteAlias]);

  function onRunBenchmark(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (routeAlias.trim().length === 0) {
      setRunFormError("Select a Route before running.");
      return;
    }
    if (promptText.trim().length === 0) {
      setRunFormError("Prompt must not be empty.");
      return;
    }
    const maxTokens = Number.parseInt(maxTokensText, 10);
    if (!Number.isFinite(maxTokens) || maxTokens <= 0) {
      setRunFormError("Max tokens must be a positive number.");
      return;
    }
    setRunFormError(null);
    void benchRun.run({
      route: routeAlias,
      prompt: promptText,
      engine: engineInput,
      maxTokens,
    });
  }

  return (
    <>
      <form onSubmit={onRunBenchmark} className="mt-6 rounded-lg border border-line bg-surface p-4">
        <h3 className="font-medium">Run a benchmark</h3>
        <div className="mt-3 grid gap-3 md:grid-cols-2">
          <label className="block text-sm">
            <span className="text-mute">Route</span>
            <select
              aria-label="Benchmark Route"
              value={routeAlias}
              onChange={(event) => setRouteAlias(event.target.value)}
              className="mt-1 w-full rounded-md border border-line-strong bg-bg px-3 py-2 text-fg"
            >
              {routes.length === 0 ? <option value="">No Routes available</option> : null}
              {routes.map((route) => (
                <option key={route.alias} value={route.alias}>
                  {route.alias}
                </option>
              ))}
            </select>
          </label>
          <label className="block text-sm">
            <span className="text-mute">Max tokens</span>
            <input
              value={maxTokensText}
              onChange={(event) => setMaxTokensText(event.target.value)}
              inputMode="numeric"
              className="mt-1 w-full rounded-md border border-line-strong bg-bg px-3 py-2 text-fg"
            />
          </label>
          <label className="block text-sm md:col-span-2">
            <span className="text-mute">Prompt</span>
            <textarea
              value={promptText}
              onChange={(event) => setPromptText(event.target.value)}
              rows={3}
              className="mt-1 w-full rounded-md border border-line-strong bg-bg px-3 py-2 text-fg"
            />
          </label>
          <label className="block text-sm md:col-span-2">
            <span className="text-mute">
              Engine (stored on the benchmark row; blank records “unknown”)
            </span>
            <input
              value={engineInput}
              onChange={(event) => setEngineInput(event.target.value)}
              placeholder="unknown"
              className="mt-1 w-full rounded-md border border-line-strong bg-bg px-3 py-2 text-fg"
            />
          </label>
        </div>
        {runFormError !== null ? (
          <p className="mt-3 text-sm text-err" role="alert">
            {runFormError}
          </p>
        ) : null}
        {benchRun.runError !== null ? (
          <p className="mt-3 text-sm text-err" role="alert">
            {benchRun.runError}
          </p>
        ) : null}
        <button
          type="submit"
          disabled={benchRun.running}
          className="mt-4 rounded-md bg-inverse px-4 py-2 text-sm font-medium text-inverse-fg disabled:opacity-50"
        >
          {benchRun.running ? "Running…" : "Run benchmark"}
        </button>
        {benchRun.running ? (
          <p className="mt-3 text-sm text-mute">
            Sampling telemetry… peak GTT so far: {formatBytesOrDash(benchRun.livePeaks.gtt)} · peak
            VRAM so far: {formatBytesOrDash(benchRun.livePeaks.vram)}
          </p>
        ) : null}
      </form>

      {benchRun.summary !== null ? (
        <div className="mt-6 rounded-lg border border-line bg-surface p-4">
          <h3 className="font-medium">Last run</h3>
          <dl className="mt-3 grid grid-cols-2 gap-x-4 gap-y-2 text-sm md:grid-cols-3">
            <div>
              <dt className="text-faint">TTFT (measured)</dt>
              <dd className="text-fg-2">{formatMetric(benchRun.summary.ttftMs)} ms</dd>
            </div>
            <div>
              <dt className="text-faint">Total time (measured)</dt>
              <dd className="text-fg-2">{formatMetric(benchRun.summary.totalMs)} ms</dd>
            </div>
            <div>
              <dt className="text-faint">Decode window</dt>
              <dd className="text-fg-2">{formatMetric(benchRun.summary.decodeMs)} ms</dd>
            </div>
            <div>
              <dt className="text-faint">Est. output tokens (chars/4)</dt>
              <dd className="text-fg-2">{benchRun.summary.estTokens}</dd>
            </div>
            <div>
              <dt className="text-faint">Decode tok/s (estimate)</dt>
              <dd className="text-fg-2">{formatMetric(benchRun.summary.decodeTokS)}</dd>
            </div>
            <div>
              <dt className="text-faint">Peak GTT / VRAM (sampled)</dt>
              <dd className="text-fg-2">
                {formatBytesOrDash(benchRun.livePeaks.gtt)} /{" "}
                {formatBytesOrDash(benchRun.livePeaks.vram)}
              </dd>
            </div>
          </dl>
          {benchRun.outputText.length > 0 ? (
            <pre className="mt-3 max-h-40 overflow-auto rounded-md bg-bg p-3 font-mono text-xs whitespace-pre-wrap text-fg-3">
              {benchRun.outputText}
            </pre>
          ) : null}
        </div>
      ) : null}
    </>
  );
}

function PastBenchmarksPanel() {
  const queryClient = useQueryClient();
  const benchmarksQuery = useQuery({ queryKey: ["benchmarks"], queryFn: listBenchmarks });

  // W2-10 (#166): deletes are deferred behind an Undo toast —
  // the row drops optimistically and the DELETE commits only
  // when the toast settles without Undo.
  function onDeleteBenchmark(benchmark: BenchmarkRecord) {
    removeFromQueryList<BenchmarkRecord>(queryClient, ["benchmarks"], benchmark.id);
    setSelectedIds((previous) => previous.filter((id) => id !== benchmark.id));
    enqueueDeferredDelete({
      message: `Deleted benchmark ${benchmark.engine} run (${benchmark.route ?? "no Route"})`,
      commit: async () => {
        await deleteBenchmark(benchmark.id);
        await queryClient.invalidateQueries({ queryKey: ["benchmarks"] });
      },
      onRestored: async () => {
        await queryClient.invalidateQueries({ queryKey: ["benchmarks"] });
      },
    });
  }
  const [selectedIds, setSelectedIds] = useState<string[]>([]);
  const benchmarks: BenchmarkRecord[] = benchmarksQuery.data ?? [];
  const compared: BenchmarkRecord[] = selectedIds
    .map((id) => benchmarks.find((benchmark) => benchmark.id === id))
    .filter((benchmark): benchmark is BenchmarkRecord => benchmark !== undefined);

  function toggleCompared(id: string, checked: boolean) {
    setSelectedIds((previous) => {
      if (checked) {
        return previous.includes(id) || previous.length >= 2 ? previous : [...previous, id];
      }
      return previous.filter((candidate) => candidate !== id);
    });
  }

  const compareRows: {
    label: string;
    pick: (benchmark: BenchmarkRecord) => number | null;
    bytes: boolean;
  }[] = [
    { label: "TTFT (ms)", pick: (benchmark) => benchmark.ttft_ms, bytes: false },
    { label: "Prefill tok/s", pick: (benchmark) => benchmark.prefill_tok_s, bytes: false },
    { label: "Decode tok/s", pick: (benchmark) => benchmark.decode_tok_s, bytes: false },
    { label: "Peak GTT", pick: (benchmark) => benchmark.peak_gtt_bytes, bytes: true },
    { label: "Peak VRAM", pick: (benchmark) => benchmark.peak_vram_bytes, bytes: true },
  ];

  return (
    <>
      <h3 className="mt-10 text-lg font-medium">Past benchmarks</h3>
      {benchmarksQuery.isPending ? (
        <p className="mt-3 text-sm text-mute">Loading benchmarks…</p>
      ) : null}
      {benchmarksQuery.isError ? (
        <div className="mt-3">
          <QueryError error={benchmarksQuery.error} onRetry={() => benchmarksQuery.refetch()} />
        </div>
      ) : null}
      {benchmarksQuery.data !== undefined && benchmarks.length === 0 ? (
        <EmptyState
          title="No benchmark runs yet."
          detail="Run a benchmark above to record TTFT and decode measurements."
          className="mt-3"
        />
      ) : null}
      {benchmarks.length > 0 ? (
        <div className="mt-4 overflow-x-auto rounded-lg border border-line">
          <table className="w-full text-left text-sm">
            <thead className="bg-surface text-mute">
              <tr>
                <th scope="col" className="px-4 py-2 font-medium">
                  Compare
                </th>
                <th scope="col" className="px-4 py-2 font-medium">
                  Engine
                </th>
                <th scope="col" className="px-4 py-2 font-medium">
                  Route
                </th>
                <th scope="col" className="px-4 py-2 font-medium">
                  TTFT (ms)
                </th>
                <th scope="col" className="px-4 py-2 font-medium">
                  Prefill tok/s
                </th>
                <th scope="col" className="px-4 py-2 font-medium">
                  Decode tok/s
                </th>
                <th scope="col" className="px-4 py-2 font-medium">
                  Peak GTT
                </th>
                <th scope="col" className="px-4 py-2 font-medium">
                  Peak VRAM
                </th>
                <th scope="col" className="px-4 py-2 font-medium">
                  Created
                </th>
                <th scope="col" className="px-4 py-2 font-medium">
                  Delete
                </th>
              </tr>
            </thead>
            <tbody>
              {benchmarks.map((benchmark) => (
                <tr key={benchmark.id} className="border-t border-line">
                  <td className="px-4 py-2">
                    <input
                      type="checkbox"
                      aria-label={`Compare benchmark ${benchmark.id}`}
                      checked={selectedIds.includes(benchmark.id)}
                      disabled={!selectedIds.includes(benchmark.id) && selectedIds.length >= 2}
                      onChange={(event) => toggleCompared(benchmark.id, event.target.checked)}
                      className="h-4 w-4"
                    />
                  </td>
                  <td className="px-4 py-2 text-fg-2">{benchmark.engine}</td>
                  <td className="px-4 py-2 text-fg-3">{benchmark.route ?? "—"}</td>
                  <td className="px-4 py-2 text-fg-3">{formatMetric(benchmark.ttft_ms)}</td>
                  <td className="px-4 py-2 text-fg-3">{formatMetric(benchmark.prefill_tok_s)}</td>
                  <td className="px-4 py-2 text-fg-3">{formatMetric(benchmark.decode_tok_s)}</td>
                  <td className="px-4 py-2 text-fg-3">
                    {formatBytesOrDash(benchmark.peak_gtt_bytes)}
                  </td>
                  <td className="px-4 py-2 text-fg-3">
                    {formatBytesOrDash(benchmark.peak_vram_bytes)}
                  </td>
                  <td className="px-4 py-2 text-xs text-mute">
                    {new Date(benchmark.created_at).toISOString()}
                  </td>
                  <td className="px-4 py-2">
                    <ConfirmButton
                      label="Delete"
                      confirmLabel={`Delete benchmark ${benchmark.id}?`}
                      consequence="Deletes this benchmark record. Undo is available briefly afterwards."
                      onConfirm={() => onDeleteBenchmark(benchmark)}
                      className="rounded-md bg-raised px-3 py-1.5 text-sm text-fg-2 hover:bg-hover"
                    />
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      ) : null}

      {compared.length === 2 ? (
        <div className="mt-6 rounded-lg border border-line bg-surface p-4">
          <h3 className="font-medium">Side-by-side comparison</h3>
          <div className="mt-3 overflow-x-auto">
            <table className="w-full text-left text-sm">
              <thead className="text-mute">
                <tr>
                  <th scope="col" className="px-4 py-2 font-medium">
                    Metric
                  </th>
                  <th scope="col" className="px-4 py-2 font-medium">
                    Run A ({compared[0].id})
                  </th>
                  <th scope="col" className="px-4 py-2 font-medium">
                    Run B ({compared[1].id})
                  </th>
                  <th scope="col" className="px-4 py-2 font-medium">
                    Delta (B − A)
                  </th>
                </tr>
              </thead>
              <tbody>
                {compareRows.map((row) => (
                  <tr key={row.label} className="border-t border-line">
                    <td className="px-4 py-2 text-fg-3">{row.label}</td>
                    <td className="px-4 py-2 text-fg-2">
                      {row.bytes
                        ? formatBytesOrDash(row.pick(compared[0]))
                        : formatMetric(row.pick(compared[0]))}
                    </td>
                    <td className="px-4 py-2 text-fg-2">
                      {row.bytes
                        ? formatBytesOrDash(row.pick(compared[1]))
                        : formatMetric(row.pick(compared[1]))}
                    </td>
                    <td className="px-4 py-2 text-fg-2">
                      {formatDelta(row.pick(compared[0]), row.pick(compared[1]), row.bytes)}
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        </div>
      ) : null}
    </>
  );
}

type RunnersManifest = Awaited<ReturnType<typeof getRunners>>;

function gateRunnerOptions(manifest: RunnersManifest): GateRunnerOption[] {
  const options: GateRunnerOption[] = [];
  for (const entry of manifest.runners) {
    const nightly = entry.channels.nightly;
    if (nightly?.sha256 !== undefined && nightly.version !== undefined) {
      options.push({
        id: entry.id,
        engine: entry.engine,
        version: nightly.version,
        sha256: nightly.sha256,
        url: nightly.url,
      });
    }
  }
  const rocmNightly = manifest.rocm_base.channels.nightly;
  if (rocmNightly?.sha256 !== undefined && rocmNightly.version !== undefined) {
    options.push({
      id: "rocm_base",
      engine: "ROCm base",
      version: rocmNightly.version,
      sha256: rocmNightly.sha256,
      url: rocmNightly.url,
    });
  }
  return options;
}

function GateRunnersStatus({
  pending,
  errorMessageText,
  loaded,
  optionCount,
  onRetry,
}: {
  pending: boolean;
  errorMessageText: string | null;
  loaded: boolean;
  optionCount: number;
  onRetry: () => void;
}) {
  return (
    <>
      {pending ? <p className="mt-3 text-sm text-mute">Loading Runners…</p> : null}
      {errorMessageText !== null ? (
        <div className="mt-3">
          <QueryError message={errorMessageText} onRetry={onRetry} />
        </div>
      ) : null}
      {loaded && optionCount === 0 ? (
        <EmptyState title="No Runner has a populated nightly release yet." className="mt-3" />
      ) : null}
    </>
  );
}

function GateFormFeedback({
  passSelected,
  errors,
  error,
}: {
  passSelected: boolean;
  errors: string[];
  error: string | null;
}) {
  return (
    <>
      {passSelected ? (
        <p className="mt-3 text-sm text-warn" role="alert">
          You are about to export Pass. Only do this for a run you actually gate-verified on Strix
          Halo hardware against this exact nightly Runner.
        </p>
      ) : null}
      {errors.length > 0 ? (
        <ul className="mt-3 grid gap-1 text-sm text-err" role="alert">
          {errors.map((gateErrorItem) => (
            <li key={gateErrorItem}>{gateErrorItem}</li>
          ))}
        </ul>
      ) : null}
      {error !== null ? (
        <p className="mt-3 text-sm text-err" role="alert">
          {error}
        </p>
      ) : null}
    </>
  );
}

function GateReportPreview({ report }: { report: GateReport | null }) {
  if (report === null) {
    return null;
  }
  return (
    <Card className="mt-6">
      <h3 className="font-medium">Gate report preview</h3>
      <pre className="mt-3 overflow-x-auto rounded-md bg-bg p-3 font-mono text-xs text-fg-3">
        {JSON.stringify(report, null, 2)}
      </pre>
    </Card>
  );
}

/// Gate-metrics provenance: attach session metrics ONLY when the
/// last run targeted this Runner's Engine; otherwise export the
/// bare gate document (never another Runner's numbers).
function gateMetricsProvenance(
  lastMetrics: LastRunMetrics | null,
  runnerEngine: string,
): { metrics: Record<string, unknown> | undefined; engine: string | undefined } {
  if (lastMetrics === null || lastMetrics.engine !== runnerEngine) {
    return { metrics: undefined, engine: undefined };
  }
  return {
    metrics: {
      engine: lastMetrics.engine,
      route: lastMetrics.route,
      ttft_ms: lastMetrics.ttft_ms,
      decode_tok_s: lastMetrics.decode_tok_s,
      est_tokens: lastMetrics.est_tokens,
      peak_gtt_bytes: lastMetrics.peak_gtt_bytes,
      peak_vram_bytes: lastMetrics.peak_vram_bytes,
      heuristic: "chars/4",
    },
    engine: lastMetrics.engine,
  };
}

function GateReportPanel({ lastMetrics }: { lastMetrics: LastRunMetrics | null }) {
  const runnersQuery = useQuery({ queryKey: ["runners", "gate"], queryFn: () => getRunners() });
  const [gateRunnerId, setGateRunnerId] = useState("");
  const [gateResult, setGateResult] = useState("");
  const [gateErrors, setGateErrors] = useState<string[]>([]);
  const [gateError, setGateError] = useState<string | null>(null);
  const [gateReport, setGateReport] = useState<GateReport | null>(null);
  const [gateSubmitting, setGateSubmitting] = useState(false);

  const gateOptions: GateRunnerOption[] =
    runnersQuery.data === undefined ? [] : gateRunnerOptions(runnersQuery.data);
  const firstGateRunnerId = gateOptions.length > 0 ? gateOptions[0].id : "";
  useEffect(() => {
    if (gateRunnerId.length === 0 && firstGateRunnerId.length > 0) {
      setGateRunnerId(firstGateRunnerId);
    }
  }, [gateRunnerId, firstGateRunnerId]);
  const selectedGateRunner = gateOptions.find((option) => option.id === gateRunnerId) ?? null;

  async function onExportGateReport(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    setGateError(null);
    setGateReport(null);
    if (selectedGateRunner === null) {
      setGateErrors(["Select a Runner with a populated nightly release."]);
      return;
    }
    const candidate = {
      runner_id: selectedGateRunner.id,
      version: selectedGateRunner.version,
      sha256: selectedGateRunner.sha256,
      url: selectedGateRunner.url,
      result: gateResult,
    };
    const errors = validateGateReportPayload(candidate);
    if (errors.length > 0) {
      setGateErrors(errors);
      return;
    }
    if (gateResult !== "pass" && gateResult !== "fail") {
      setGateErrors(['Result must be "pass" or "fail".']);
      return;
    }
    setGateErrors([]);
    setGateSubmitting(true);
    try {
      const provenance = gateMetricsProvenance(lastMetrics, selectedGateRunner.engine);
      const report = await createGateReport({
        runner_id: candidate.runner_id,
        version: candidate.version,
        sha256: candidate.sha256,
        url: candidate.url,
        result: gateResult,
        metrics: provenance.metrics,
        engine: provenance.engine,
      });
      setGateReport(report);
      downloadText(
        `gate-report-${report.runner_id}.json`,
        `${JSON.stringify(report, null, 2)}\n`,
        "application/json",
      );
    } catch (error) {
      setGateError(errorMessage(error));
    } finally {
      setGateSubmitting(false);
    }
  }

  return (
    <>
      <form
        onSubmit={onExportGateReport}
        className="mt-10 rounded-lg border border-line bg-surface p-4"
      >
        <h3 className="font-medium">Export verified gate report</h3>
        <p className="mt-1 text-sm text-mute">
          Builds the canonical <code className="font-mono text-xs">strixd.verified-gate.v1</code>{" "}
          document for <code className="font-mono text-xs">Heretek-AI/strixd-runners</code>. Only
          Runners with a populated nightly release (version and SHA-256) are listed, and
          version/SHA-256/URL are filled read-only from that nightly entry. Only export Pass for
          gate-verified runs: the promotion workflow refuses anything whose SHA-256, version, or URL
          does not equal the current nightly entry.
        </p>
        <GateRunnersStatus
          pending={runnersQuery.isPending}
          errorMessageText={runnersQuery.isError ? errorMessage(runnersQuery.error) : null}
          loaded={runnersQuery.data !== undefined}
          optionCount={gateOptions.length}
          onRetry={() => runnersQuery.refetch()}
        />
        <div className="mt-3 grid gap-3 md:grid-cols-2">
          <label className="block text-sm">
            <span className="text-mute">Runner</span>
            <select
              aria-label="Gate Runner"
              value={gateRunnerId}
              onChange={(event) => setGateRunnerId(event.target.value)}
              className="mt-1 w-full rounded-md border border-line-strong bg-bg px-3 py-2 text-fg"
            >
              {gateOptions.map((option) => (
                <option key={option.id} value={option.id}>
                  {option.id} ({option.engine})
                </option>
              ))}
            </select>
          </label>
          <fieldset className="block text-sm">
            <legend className="text-mute">Result (explicit choice required)</legend>
            <div className="mt-1 flex gap-2">
              {(["pass", "fail"] as const).map((candidate) => (
                <button
                  key={candidate}
                  type="button"
                  aria-pressed={gateResult === candidate}
                  onClick={() => setGateResult(candidate)}
                  className={
                    gateResult === candidate
                      ? "rounded-md bg-inverse px-3 py-2 text-sm font-medium text-inverse-fg"
                      : "rounded-md bg-raised px-3 py-2 text-sm text-fg-2 hover:bg-hover"
                  }
                >
                  {candidate === "pass" ? "Pass" : "Fail"}
                </button>
              ))}
            </div>
          </fieldset>
          <label className="block text-sm">
            <span className="text-mute">Version (from nightly)</span>
            <input
              readOnly
              value={selectedGateRunner?.version ?? "—"}
              className="mt-1 w-full rounded-md border border-line-strong bg-bg px-3 py-2 font-mono text-xs text-fg-3"
            />
          </label>
          <label className="block text-sm">
            <span className="text-mute">URL (from nightly)</span>
            <input
              readOnly
              value={selectedGateRunner?.url ?? "—"}
              className="mt-1 w-full rounded-md border border-line-strong bg-bg px-3 py-2 font-mono text-xs text-fg-3"
            />
          </label>
          <label className="block text-sm md:col-span-2">
            <span className="text-mute">SHA-256 (from nightly)</span>
            <input
              readOnly
              value={selectedGateRunner?.sha256 ?? "—"}
              className="mt-1 w-full rounded-md border border-line-strong bg-bg px-3 py-2 font-mono text-xs break-all text-fg-3"
            />
          </label>
        </div>
        <GateFormFeedback
          passSelected={gateResult === "pass"}
          errors={gateErrors}
          error={gateError}
        />
        <button
          type="submit"
          disabled={gateSubmitting || selectedGateRunner === null}
          className="mt-4 rounded-md bg-inverse px-4 py-2 text-sm font-medium text-inverse-fg disabled:opacity-50"
        >
          {gateSubmitting ? "Exporting…" : "Export gate report"}
        </button>
        {lastMetrics === null ? (
          <p className="mt-2 text-xs text-faint">
            No successful benchmark run in this session, so the export carries no metrics object.
          </p>
        ) : null}
      </form>

      <GateReportPreview report={gateReport} />
    </>
  );
}
