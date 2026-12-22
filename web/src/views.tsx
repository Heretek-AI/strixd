import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { type FormEvent, useEffect, useRef, useState } from "react";
import {
  type BenchmarkRecord,
  buildSystemMessage,
  type ChannelName,
  type ChatMessageRecord,
  type ChatRecord,
  clearToken,
  createBenchmark,
  createChat,
  createDownload,
  createGateReport,
  createPrompt,
  createRoute,
  type DownloadRecord,
  type DownloadTier,
  deleteChat,
  deletePrompt,
  exportChatJson,
  exportChatMarkdown,
  filterRunnersByChannel,
  formatBytes,
  type GateReport,
  getChat,
  getDownloads,
  getPrompt,
  getRecipes,
  getRoutes,
  getRunners,
  getSlotLogs,
  getSlots,
  hasActiveDownloads,
  hasStoredToken,
  listBenchmarks,
  listChats,
  listMessages,
  listPrompts,
  type PromptRecord,
  parseRecipeIds,
  percentUsed,
  postMessage,
  type Recipe,
  saveToken,
  shortDigest,
  streamChatCompletion,
  streamTelemetry,
  summarizeBenchmark,
  type TelemetrySnapshot,
  updateChat,
  updatePrompt,
  validateGateReportPayload,
} from "./api";

export function QueryError({ message, onRetry }: { message: string; onRetry: () => void }) {
  return (
    <div
      className="rounded-lg border border-red-900 bg-red-950/40 p-4 text-sm text-red-200"
      role="alert"
    >
      <p>{message}</p>
      <button
        type="button"
        onClick={onRetry}
        className="mt-3 rounded-md bg-red-900 px-3 py-1.5 text-sm font-medium text-red-100 hover:bg-red-800"
      >
        Retry
      </button>
    </div>
  );
}

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : "Something went wrong.";
}

function destinationName(path: string): string {
  const parts = path.split("/").filter((part) => part.length > 0);
  return parts.length > 0 ? parts[parts.length - 1] : path;
}

function DownloadRow({ download }: { download: DownloadRecord }) {
  const percent = percentUsed(download.downloaded_bytes, download.total_bytes);
  const totalLabel = download.total_bytes === null ? "—" : formatBytes(download.total_bytes);
  return (
    <li className="rounded-lg border border-zinc-800 bg-zinc-900 p-4">
      <div className="flex flex-wrap items-baseline justify-between gap-2">
        <p className="break-all text-sm font-medium text-zinc-100">
          {destinationName(download.dest_path)}
        </p>
        <span className="rounded-full bg-zinc-800 px-2 py-0.5 text-xs text-zinc-300">
          {download.state}
        </span>
      </div>
      <p className="mt-1 break-all text-xs text-zinc-500">{download.source}</p>
      <div
        className="mt-3 h-2 overflow-hidden rounded-full bg-zinc-800"
        role="progressbar"
        aria-label={`Download progress for ${destinationName(download.dest_path)}`}
        aria-valuemin={0}
        aria-valuemax={100}
        aria-valuenow={percent ?? 0}
      >
        <div className="h-full bg-sky-500" style={{ width: `${percent ?? 0}%` }} />
      </div>
      <p className="mt-2 text-xs text-zinc-400">
        {formatBytes(download.downloaded_bytes)} / {totalLabel}
        {percent !== null ? ` (${percent}%)` : ""}
      </p>
    </li>
  );
}

export function ModelsView() {
  const queryClient = useQueryClient();
  const recipesQuery = useQuery({ queryKey: ["recipes"], queryFn: getRecipes });
  const downloadsQuery = useQuery({
    queryKey: ["downloads"],
    queryFn: getDownloads,
    refetchInterval: (query) => {
      const downloads = query.state.data;
      return downloads !== undefined && hasActiveDownloads(downloads) ? 2000 : 10000;
    },
  });

  return (
    <section aria-label="Models and Recipes">
      <h2 className="text-xl font-semibold">Models &amp; Recipes</h2>
      <p className="mt-1 text-sm text-zinc-400">
        Each Recipe binds weights to an Engine. Artifact tiers show whether bytes live in the
        general Tier Store area (`model_dir`) or the high-throughput NVMe Tier Store area
        (`nvme_tier_dir`).
      </p>

      {recipesQuery.isPending ? (
        <p className="mt-6 text-sm text-zinc-400">Loading Recipes…</p>
      ) : null}
      {recipesQuery.isError ? (
        <div className="mt-6">
          <QueryError
            message={errorMessage(recipesQuery.error)}
            onRetry={() => recipesQuery.refetch()}
          />
        </div>
      ) : null}
      {recipesQuery.data !== undefined && recipesQuery.data.length === 0 ? (
        <p className="mt-6 text-sm text-zinc-400">No Recipes are available yet.</p>
      ) : null}

      <div className="mt-6 grid gap-4 md:grid-cols-2">
        {recipesQuery.data?.map((recipe) => (
          <article key={recipe.id} className="rounded-lg border border-zinc-800 bg-zinc-900 p-4">
            <div className="flex flex-wrap items-baseline justify-between gap-2">
              <h3 className="font-medium text-zinc-100">{recipe.name}</h3>
              <span className="text-xs text-zinc-500">{recipe.id}</span>
            </div>
            <dl className="mt-3 grid grid-cols-2 gap-x-4 gap-y-2 text-sm">
              <div>
                <dt className="text-zinc-500">Engine</dt>
                <dd className="text-zinc-200">{recipe.engine}</dd>
              </div>
              <div>
                <dt className="text-zinc-500">Context length</dt>
                <dd className="text-zinc-200">{recipe.context_length}</dd>
              </div>
              <div>
                <dt className="text-zinc-500">Memory</dt>
                <dd className="text-zinc-200">
                  {formatBytes(recipe.memory.estimated_ram_gib * 1024 ** 3)}
                </dd>
              </div>
              <div>
                <dt className="text-zinc-500">Revision</dt>
                <dd className="text-zinc-200">{recipe.revision ?? "—"}</dd>
              </div>
              <div>
                <dt className="text-zinc-500">SHA-256</dt>
                <dd className="font-mono text-xs text-zinc-300">{shortDigest(recipe.sha256)}</dd>
              </div>
              <div>
                <dt className="text-zinc-500">Artifacts</dt>
                <dd className="text-zinc-200">{recipe.artifacts.length}</dd>
              </div>
            </dl>
            <ul className="mt-3 flex flex-wrap gap-2" aria-label="Artifact tiers">
              {recipe.artifacts.map((artifact) => (
                <li
                  key={`${artifact.kind}-${artifact.tier}-${artifact.source}`}
                  className="rounded-full bg-zinc-800 px-2 py-0.5 text-xs text-zinc-300"
                >
                  {artifact.kind}: {artifact.tier}
                </li>
              ))}
            </ul>
          </article>
        ))}
      </div>

      <h3 className="mt-10 text-lg font-medium">Downloads</h3>
      {downloadsQuery.isPending ? (
        <p className="mt-3 text-sm text-zinc-400">Loading downloads…</p>
      ) : null}
      {downloadsQuery.isError ? (
        <div className="mt-3">
          <QueryError
            message={errorMessage(downloadsQuery.error)}
            onRetry={() => downloadsQuery.refetch()}
          />
        </div>
      ) : null}
      {downloadsQuery.data !== undefined && downloadsQuery.data.length === 0 ? (
        <p className="mt-3 text-sm text-zinc-400">No downloads yet.</p>
      ) : null}
      <ul className="mt-4 grid gap-3 md:grid-cols-2">
        {downloadsQuery.data?.map((download) => (
          <DownloadRow key={download.id} download={download} />
        ))}
      </ul>

      <DownloadCreateForm
        recipes={recipesQuery.data ?? []}
        onCreated={async () => {
          await queryClient.invalidateQueries({ queryKey: ["downloads"] });
        }}
      />
    </section>
  );
}

/// Start-download form: source URL (or pick a Recipe artifact) plus
/// an explicit `model_dir` vs `nvme_tier_dir` Tier Store selector,
/// mirroring the gateway's `tier` field on `POST /api/v1/downloads`.
function DownloadCreateForm({
  recipes,
  onCreated,
}: {
  recipes: Recipe[];
  onCreated: () => Promise<void>;
}) {
  const [source, setSource] = useState("");
  const [tier, setTier] = useState<DownloadTier>("model_dir");
  const [formError, setFormError] = useState<string | null>(null);
  const mutation = useMutation({
    mutationFn: () => createDownload({ source: source.trim(), tier }),
    onSuccess: async () => {
      setSource("");
      setFormError(null);
      await onCreated();
    },
    onError: (error) => setFormError(errorMessage(error)),
  });

  function onSubmit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (source.trim().length === 0) {
      setFormError("Source URL must not be empty.");
      return;
    }
    setFormError(null);
    mutation.mutate();
  }

  return (
    <form onSubmit={onSubmit} className="mt-8 rounded-lg border border-zinc-800 bg-zinc-900 p-4">
      <h3 className="font-medium">Download into Tier Store</h3>
      <p className="mt-1 text-sm text-zinc-400">
        Choose the Tier Store area: <code className="font-mono text-xs">model_dir</code> for general
        weights, <code className="font-mono text-xs">nvme_tier_dir</code> for high-throughput NVMe
        artifacts.
      </p>
      <div className="mt-3 grid gap-3 md:grid-cols-[1fr_12rem_auto]">
        <label className="block text-sm">
          <span className="text-zinc-400">Source URL</span>
          <input
            value={source}
            onChange={(event) => setSource(event.target.value)}
            placeholder="https://…/model.gguf or hf://owner/repo/path"
            className="mt-1 w-full rounded-md border border-zinc-700 bg-zinc-950 px-3 py-2 text-zinc-100"
          />
        </label>
        <label className="block text-sm">
          <span className="text-zinc-400">Tier Store area</span>
          <select
            aria-label="Tier Store area"
            value={tier}
            onChange={(event) => setTier(event.target.value as DownloadTier)}
            className="mt-1 block w-full rounded-md border border-zinc-700 bg-zinc-950 px-3 py-2 text-zinc-100"
          >
            <option value="model_dir">model_dir (general)</option>
            <option value="nvme_tier_dir">nvme_tier_dir (NVMe)</option>
          </select>
        </label>
        <button
          type="submit"
          disabled={mutation.isPending || source.trim().length === 0}
          className="self-end rounded-md bg-zinc-100 px-4 py-2 text-sm font-medium text-zinc-900 disabled:opacity-50"
        >
          {mutation.isPending ? "Starting…" : "Start download"}
        </button>
      </div>
      {recipes.length > 0 ? (
        <p className="mt-2 text-xs text-zinc-500">
          Tip: copy a Recipe artifact source above; tiers listed on each Recipe card show where its
          bytes belong.
        </p>
      ) : null}
      {formError !== null ? (
        <p className="mt-3 text-sm text-red-300" role="alert">
          {formError}
        </p>
      ) : null}
    </form>
  );
}

export function RunnersView() {
  const [channel, setChannel] = useState<ChannelName>("nightly");
  const runnersQuery = useQuery({
    queryKey: ["runners", channel],
    queryFn: () => getRunners(channel),
  });
  const entries =
    runnersQuery.data === undefined
      ? []
      : filterRunnersByChannel(runnersQuery.data.runners, channel);

  return (
    <section aria-label="Runners">
      <h2 className="text-xl font-semibold">Runners</h2>
      <p className="mt-1 text-sm text-zinc-400">
        A Runner is a versioned, ROCm-pinned packaged build of an Engine. Pick a Channel to see
        which Runners have a release published to it.
      </p>
      <p className="mt-1 text-sm text-zinc-500">
        Execution mode (native vs container) and ROCm version pinning are gateway-global today
        (config `execution_mode` / the ROCm base above) — no per-Runner launch endpoint exists yet,
        so this view is read-only for them rather than showing inert toggles.
      </p>

      <fieldset className="mt-4 flex gap-2">
        <legend className="sr-only">Channel</legend>
        {(["nightly", "verified"] as ChannelName[]).map((candidate) => (
          <button
            key={candidate}
            type="button"
            aria-pressed={channel === candidate}
            onClick={() => setChannel(candidate)}
            className={
              channel === candidate
                ? "rounded-md bg-zinc-100 px-3 py-1.5 text-sm font-medium text-zinc-900"
                : "rounded-md bg-zinc-800 px-3 py-1.5 text-sm text-zinc-200 hover:bg-zinc-700"
            }
          >
            {candidate}
          </button>
        ))}
      </fieldset>

      {runnersQuery.isPending ? (
        <p className="mt-6 text-sm text-zinc-400">Loading Runners…</p>
      ) : null}
      {runnersQuery.isError ? (
        <div className="mt-6">
          <QueryError
            message={errorMessage(runnersQuery.error)}
            onRetry={() => runnersQuery.refetch()}
          />
        </div>
      ) : null}
      {runnersQuery.data !== undefined && entries.length === 0 ? (
        <p className="mt-6 text-sm text-zinc-400">No Runner has a {channel} release yet.</p>
      ) : null}

      <div className="mt-6 grid gap-4 md:grid-cols-2">
        {entries.map((entry) => {
          const release = channel === "nightly" ? entry.channels.nightly : entry.channels.verified;
          return (
            <article key={entry.id} className="rounded-lg border border-zinc-800 bg-zinc-900 p-4">
              <div className="flex flex-wrap items-baseline justify-between gap-2">
                <h3 className="font-medium text-zinc-100">{entry.id}</h3>
                <span className="text-xs text-zinc-500">{entry.engine}</span>
              </div>
              <dl className="mt-3 grid grid-cols-2 gap-x-4 gap-y-2 text-sm">
                <div>
                  <dt className="text-zinc-500">Configuration</dt>
                  <dd className="text-zinc-200">{entry.configuration}</dd>
                </div>
                <div>
                  <dt className="text-zinc-500">Upstream</dt>
                  <dd className="text-zinc-200">{entry.upstream_repo}</dd>
                </div>
                <div>
                  <dt className="text-zinc-500">Recipe dir</dt>
                  <dd className="text-zinc-200">{entry.recipe_dir}</dd>
                </div>
                <div>
                  <dt className="text-zinc-500">Release ({channel})</dt>
                  <dd className="text-zinc-200">{release?.version ?? "unpublished"}</dd>
                </div>
                <div className="col-span-2">
                  <dt className="text-zinc-500">Artifact URL</dt>
                  <dd className="break-all text-xs text-zinc-300">
                    {release?.url !== undefined ? (
                      <a href={release.url} className="break-all text-sky-400 hover:text-sky-300">
                        {shortDigest(release.url)}
                      </a>
                    ) : (
                      "—"
                    )}
                  </dd>
                </div>
                <div>
                  <dt className="text-zinc-500">SHA-256</dt>
                  <dd className="font-mono text-xs text-zinc-300">
                    {shortDigest(release?.sha256)}
                  </dd>
                </div>
                <div>
                  <dt className="text-zinc-500">ROCm base target</dt>
                  <dd className="text-zinc-200">{runnersQuery.data?.rocm_base.target ?? "—"}</dd>
                </div>
              </dl>
            </article>
          );
        })}
      </div>

      <p className="mt-6 text-sm text-zinc-500">
        The Runner manifest does not carry a native/container execution mode, so this view makes no
        such claim: a Slot runs natively or in a container per its Engine launch at load time.
      </p>
    </section>
  );
}

function snippetCopies(origin: string): { label: string; text: string }[] {
  const openAi = [
    `curl ${origin}/v1/chat/completions \\`,
    `  -H "Authorization: Bearer $STRIXD_API_KEY" \\`,
    `  -H "Content-Type: application/json" \\`,
    `  -d '{"model":"<Route alias>","messages":[{"role":"user","content":"Hello"}]}'`,
  ].join("\n");
  const anthropic = [
    `curl ${origin}/v1/messages \\`,
    `  -H "Authorization: Bearer $STRIXD_API_KEY" \\`,
    `  -H "x-api-key: $STRIXD_API_KEY" \\`,
    `  -H "anthropic-version: 2023-06-01" \\`,
    `  -H "Content-Type: application/json" \\`,
    `  -d '{"model":"<Route alias>","max_tokens":256,"messages":[{"role":"user","content":"Hello"}]}'`,
  ].join("\n");
  return [
    { label: "OpenAI", text: openAi },
    { label: "Anthropic", text: anthropic },
  ];
}

export function RoutesView() {
  const queryClient = useQueryClient();
  const routesQuery = useQuery({ queryKey: ["routes"], queryFn: getRoutes });
  const [alias, setAlias] = useState("");
  const [recipeIdsInput, setRecipeIdsInput] = useState("");
  const [formError, setFormError] = useState<string | null>(null);
  const [tokenInput, setTokenInput] = useState("");
  const [tokenStored, setTokenStored] = useState<boolean>(() => hasStoredToken());
  const [tokenError, setTokenError] = useState<string | null>(null);
  const [copiedLabel, setCopiedLabel] = useState<string | null>(null);
  const origin = typeof window !== "undefined" ? window.location.origin : "http://127.0.0.1:8080";

  const createRouteMutation = useMutation({
    mutationFn: createRoute,
    onSuccess: async () => {
      setAlias("");
      setRecipeIdsInput("");
      setFormError(null);
      await queryClient.invalidateQueries({ queryKey: ["routes"] });
    },
  });

  function onCreateRoute(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    const trimmedAlias = alias.trim();
    const recipeIds = parseRecipeIds(recipeIdsInput);
    if (trimmedAlias.length === 0) {
      setFormError("Alias must not be empty.");
      return;
    }
    if (recipeIds.length === 0) {
      setFormError("Enter at least one Recipe id.");
      return;
    }
    setFormError(null);
    createRouteMutation.mutate({ alias: trimmedAlias, recipe_ids: recipeIds });
  }

  async function onSaveToken() {
    if (tokenInput.trim().length > 0 && !saveToken(tokenInput)) {
      setTokenError("Token rejected: use printable ASCII without spaces.");
      return;
    }
    setTokenError(null);
    setTokenStored(hasStoredToken());
    setTokenInput("");
    // Refresh authenticated queries so a saved token takes effect
    // immediately (routes/doctor/slots/recipes/runners/downloads).
    await queryClient.invalidateQueries();
  }

  async function onClearToken() {
    clearToken();
    setTokenError(null);
    setTokenStored(hasStoredToken());
    setTokenInput("");
    await queryClient.invalidateQueries();
  }

  async function onCopy(text: string, label: string) {
    try {
      await navigator.clipboard.writeText(text);
      setCopiedLabel(label);
    } catch {
      setCopiedLabel(null);
    }
  }

  const mutationError = createRouteMutation.isError
    ? errorMessage(createRouteMutation.error)
    : null;

  return (
    <section aria-label="Routes and API">
      <h2 className="text-xl font-semibold">Routes &amp; API</h2>
      <p className="mt-1 text-sm text-zinc-400">
        A Route is a stable model alias on the gateway that maps requests to one or more Recipes.
      </p>

      {routesQuery.isPending ? <p className="mt-6 text-sm text-zinc-400">Loading Routes…</p> : null}
      {routesQuery.isError ? (
        <div className="mt-6">
          <QueryError
            message={errorMessage(routesQuery.error)}
            onRetry={() => routesQuery.refetch()}
          />
        </div>
      ) : null}
      {routesQuery.data !== undefined && routesQuery.data.length === 0 ? (
        <p className="mt-6 text-sm text-zinc-400">No Routes yet. Create one below.</p>
      ) : null}
      {routesQuery.data !== undefined && routesQuery.data.length > 0 ? (
        <div className="mt-6 overflow-x-auto rounded-lg border border-zinc-800">
          <table className="w-full text-left text-sm">
            <thead className="bg-zinc-900 text-zinc-400">
              <tr>
                <th scope="col" className="px-4 py-2 font-medium">
                  Alias
                </th>
                <th scope="col" className="px-4 py-2 font-medium">
                  Recipe ids
                </th>
              </tr>
            </thead>
            <tbody>
              {routesQuery.data.map((route) => (
                <tr key={route.alias} className="border-t border-zinc-800">
                  <td className="px-4 py-2 font-medium text-zinc-100">{route.alias}</td>
                  <td className="px-4 py-2 text-zinc-300">{route.recipe_ids.join(", ")}</td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      ) : null}

      <form
        onSubmit={onCreateRoute}
        className="mt-8 rounded-lg border border-zinc-800 bg-zinc-900 p-4"
      >
        <h3 className="font-medium">Create a Route</h3>
        <div className="mt-3 grid gap-3 md:grid-cols-2">
          <label className="block text-sm">
            <span className="text-zinc-400">Alias</span>
            <input
              value={alias}
              onChange={(event) => setAlias(event.target.value)}
              placeholder="fast-chat"
              className="mt-1 w-full rounded-md border border-zinc-700 bg-zinc-950 px-3 py-2 text-zinc-100"
            />
          </label>
          <label className="block text-sm">
            <span className="text-zinc-400">Recipe ids (comma-separated)</span>
            <input
              value={recipeIdsInput}
              onChange={(event) => setRecipeIdsInput(event.target.value)}
              placeholder="recipe-a, recipe-b"
              className="mt-1 w-full rounded-md border border-zinc-700 bg-zinc-950 px-3 py-2 text-zinc-100"
            />
          </label>
        </div>
        {formError !== null ? (
          <p className="mt-3 text-sm text-red-300" role="alert">
            {formError}
          </p>
        ) : null}
        {mutationError !== null ? (
          <p className="mt-3 text-sm text-red-300" role="alert">
            {mutationError}
          </p>
        ) : null}
        <button
          type="submit"
          disabled={createRouteMutation.isPending}
          className="mt-4 rounded-md bg-zinc-100 px-3 py-1.5 text-sm font-medium text-zinc-900 disabled:opacity-50"
        >
          {createRouteMutation.isPending ? "Creating…" : "Create Route"}
        </button>
      </form>

      <div className="mt-8 rounded-lg border border-zinc-800 bg-zinc-900 p-4">
        <h3 className="font-medium">API keys</h3>
        <p className="mt-1 text-sm text-zinc-400">
          On a loopback bind no key is needed. When the gateway requires one, paste your bearer
          token here: it is stored only in this browser (`localStorage` key `strixd-token`) and sent
          as an `Authorization: Bearer` header on management requests — including the Dashboard
          telemetry stream, which is fetched with the same header.
        </p>
        {tokenError !== null ? (
          <p className="mt-2 text-sm text-red-300" role="alert">
            {tokenError}
          </p>
        ) : null}
        <p className="mt-2 text-sm text-zinc-300">
          {tokenStored
            ? "A bearer token is stored in this browser."
            : "No bearer token is stored in this browser."}
        </p>
        <div className="mt-3 flex flex-wrap gap-2">
          <label className="block flex-1 text-sm">
            <span className="sr-only">Bearer token</span>
            <input
              type="password"
              value={tokenInput}
              onChange={(event) => setTokenInput(event.target.value)}
              placeholder="Bearer token"
              autoComplete="off"
              className="w-full rounded-md border border-zinc-700 bg-zinc-950 px-3 py-2 text-zinc-100"
            />
          </label>
          <button
            type="button"
            onClick={onSaveToken}
            className="rounded-md bg-zinc-100 px-3 py-2 text-sm font-medium text-zinc-900"
          >
            Save token
          </button>
          <button
            type="button"
            onClick={onClearToken}
            className="rounded-md bg-zinc-800 px-3 py-2 text-sm text-zinc-200 hover:bg-zinc-700"
          >
            Clear token
          </button>
        </div>
      </div>

      <div className="mt-8 grid gap-4 lg:grid-cols-2">
        {snippetCopies(origin).map((snippet) => (
          <div key={snippet.label} className="rounded-lg border border-zinc-800 bg-zinc-900 p-4">
            <div className="flex items-center justify-between gap-2">
              <h3 className="font-medium">{snippet.label} snippet</h3>
              <button
                type="button"
                onClick={() => onCopy(snippet.text, snippet.label)}
                className="rounded-md bg-zinc-800 px-3 py-1.5 text-sm text-zinc-200 hover:bg-zinc-700"
              >
                {copiedLabel === snippet.label ? "Copied" : "Copy"}
              </button>
            </div>
            <pre className="mt-3 overflow-x-auto rounded-md bg-zinc-950 p-3 font-mono text-xs text-zinc-300">
              {snippet.text}
            </pre>
          </div>
        ))}
      </div>
    </section>
  );
}

export function LogsView() {
  const slotsQuery = useQuery({
    queryKey: ["slots"],
    queryFn: getSlots,
    refetchInterval: 5000,
  });
  const [selectedSlotId, setSelectedSlotId] = useState("");
  const [autoScroll, setAutoScroll] = useState(true);
  const logRef = useRef<HTMLPreElement>(null);

  const slots = slotsQuery.data?.slots ?? [];
  const firstSlotId = slots.length > 0 ? slots[0].id : "";

  // Reconcile selection against the live Slot list: keep the
  // current id while it exists; otherwise select the first
  // available id, or clear when the list is empty.
  useEffect(() => {
    if (slots.length === 0) {
      if (selectedSlotId.length > 0) {
        setSelectedSlotId("");
      }
      return;
    }
    if (!slots.some((slot) => slot.id === selectedSlotId)) {
      setSelectedSlotId(firstSlotId);
    }
  }, [selectedSlotId, firstSlotId, slots]);

  const logsQuery = useQuery({
    queryKey: ["slot-logs", selectedSlotId],
    queryFn: () => getSlotLogs(selectedSlotId),
    enabled: selectedSlotId.length > 0,
    refetchInterval: 2000,
  });

  const lines = logsQuery.data?.lines ?? [];

  return (
    <section aria-label="Logs">
      <h2 className="text-xl font-semibold">Logs</h2>
      <p className="mt-1 text-sm text-zinc-400">
        Per-Slot Engine output, refreshed every 2 seconds.
      </p>

      {slotsQuery.isPending ? <p className="mt-6 text-sm text-zinc-400">Loading Slots…</p> : null}
      {slotsQuery.isError ? (
        <div className="mt-6">
          <QueryError
            message={errorMessage(slotsQuery.error)}
            onRetry={() => slotsQuery.refetch()}
          />
        </div>
      ) : null}
      {slotsQuery.data !== undefined && slots.length === 0 ? (
        <p className="mt-6 text-sm text-zinc-400">No Slots yet, so there are no logs to show.</p>
      ) : null}

      {slots.length > 0 ? (
        <>
          <div className="mt-4 flex flex-wrap items-center gap-4">
            <label className="flex items-center gap-2 text-sm">
              <span className="text-zinc-400">Slot</span>
              <select
                aria-label="Slot"
                value={selectedSlotId}
                onChange={(event) => setSelectedSlotId(event.target.value)}
                className="rounded-md border border-zinc-700 bg-zinc-950 px-3 py-2 text-zinc-100"
              >
                {slots.map((slot) => (
                  <option key={slot.id} value={slot.id}>
                    {slot.id} ({slot.recipe_id})
                  </option>
                ))}
              </select>
            </label>
            <label className="flex items-center gap-2 text-sm text-zinc-300">
              <input
                type="checkbox"
                checked={autoScroll}
                onChange={(event) => setAutoScroll(event.target.checked)}
                className="h-4 w-4"
              />
              Auto-scroll
            </label>
            <span className="text-sm text-zinc-500">
              {lines.length} {lines.length === 1 ? "line" : "lines"}
            </span>
          </div>

          {logsQuery.isError ? (
            <div className="mt-4">
              <QueryError
                message={errorMessage(logsQuery.error)}
                onRetry={() => logsQuery.refetch()}
              />
            </div>
          ) : null}
          {!logsQuery.isError && lines.length === 0 ? (
            <p className="mt-4 text-sm text-zinc-400">No log lines yet for this Slot.</p>
          ) : null}
          <pre
            ref={(element) => {
              logRef.current = element;
              if (element !== null && autoScroll) {
                element.scrollTop = element.scrollHeight;
              }
            }}
            className="mt-4 max-h-[32rem] overflow-auto rounded-lg border border-zinc-800 bg-zinc-900 p-4 font-mono text-xs whitespace-pre-wrap text-zinc-200"
          >
            {lines.join("\n")}
          </pre>
        </>
      ) : null}
    </section>
  );
}

function downloadText(filename: string, text: string, mimeType: string): void {
  const blob = new Blob([text], { type: mimeType });
  const url = URL.createObjectURL(blob);
  const anchor = document.createElement("a");
  anchor.href = url;
  anchor.download = filename;
  anchor.click();
  URL.revokeObjectURL(url);
}

function previewText(text: string, limit: number): string {
  return text.length > limit ? `${text.slice(0, limit)}…` : text;
}

function ChatSidebar({
  chats,
  chatsPending,
  chatsErrorMessage,
  chatsLoaded,
  selectedChatId,
  confirmDeleteId,
  onNewChat,
  onSelectChat,
  onDeleteChat,
  onRetryChats,
  onConfirmDeleteChange,
}: {
  chats: ChatRecord[];
  chatsPending: boolean;
  chatsErrorMessage: string | null;
  chatsLoaded: boolean;
  selectedChatId: string;
  confirmDeleteId: string | null;
  onNewChat: () => void;
  onSelectChat: (id: string) => void;
  onDeleteChat: (id: string) => void;
  onRetryChats: () => void;
  onConfirmDeleteChange: (id: string | null) => void;
}) {
  return (
    <div className="rounded-lg border border-zinc-800 bg-zinc-900 p-4">
      <div className="flex items-center justify-between gap-2">
        <h3 className="font-medium">Chats</h3>
        <button
          type="button"
          onClick={onNewChat}
          className="rounded-md bg-zinc-100 px-3 py-1.5 text-sm font-medium text-zinc-900"
        >
          New chat
        </button>
      </div>
      {chatsPending ? <p className="mt-3 text-sm text-zinc-400">Loading chats…</p> : null}
      {chatsErrorMessage !== null ? (
        <div className="mt-3">
          <QueryError message={chatsErrorMessage} onRetry={onRetryChats} />
        </div>
      ) : null}
      {chatsLoaded && chats.length === 0 ? (
        <p className="mt-3 text-sm text-zinc-400">No chats yet. Send a message to start one.</p>
      ) : null}
      <ul className="mt-3 grid gap-2">
        {chats.map((chat) => (
          <li key={chat.id} className="rounded-md bg-zinc-950 p-3">
            <button
              type="button"
              aria-current={chat.id === selectedChatId ? "true" : undefined}
              onClick={() => onSelectChat(chat.id)}
              className="block w-full text-left"
            >
              <span className="block truncate text-sm font-medium text-zinc-100">{chat.title}</span>
              <span className="mt-1 block text-xs text-zinc-500">
                {chat.route_alias ?? "no Route"} · {new Date(chat.updated_at).toISOString()}
              </span>
            </button>
            {confirmDeleteId === chat.id ? (
              <div className="mt-2 flex flex-wrap items-center gap-2 text-sm">
                <span className="text-red-300">Delete this chat?</span>
                <button
                  type="button"
                  onClick={() => onDeleteChat(chat.id)}
                  className="rounded-md bg-red-900 px-2 py-1 text-xs font-medium text-red-100 hover:bg-red-800"
                >
                  Confirm delete
                </button>
                <button
                  type="button"
                  onClick={() => onConfirmDeleteChange(null)}
                  className="rounded-md bg-zinc-800 px-2 py-1 text-xs text-zinc-200 hover:bg-zinc-700"
                >
                  Cancel
                </button>
              </div>
            ) : (
              <button
                type="button"
                onClick={() => onConfirmDeleteChange(chat.id)}
                className="mt-2 rounded-md bg-zinc-800 px-2 py-1 text-xs text-zinc-300 hover:bg-zinc-700"
              >
                Delete
              </button>
            )}
          </li>
        ))}
      </ul>
    </div>
  );
}

function ChatThread({
  selectedChatId,
  messagesPending,
  messagesErrorMessage,
  messages,
  streamingText,
  sending,
  onRetryMessages,
}: {
  selectedChatId: string;
  messagesPending: boolean;
  messagesErrorMessage: string | null;
  messages: ChatMessageRecord[];
  streamingText: string;
  sending: boolean;
  onRetryMessages: () => void;
}) {
  return (
    <section
      className="mt-4 grid gap-3 rounded-lg border border-zinc-800 bg-zinc-900 p-4"
      aria-label="Messages"
    >
      {selectedChatId.length === 0 ? (
        <p className="text-sm text-zinc-400">
          Pick a chat on the left, or just send a message to start a new one.
        </p>
      ) : null}
      {messagesPending && selectedChatId.length > 0 ? (
        <p className="text-sm text-zinc-400">Loading messages…</p>
      ) : null}
      {messagesErrorMessage !== null ? (
        <QueryError message={messagesErrorMessage} onRetry={onRetryMessages} />
      ) : null}
      {selectedChatId.length > 0 && messages.length === 0 && !sending ? (
        <p className="text-sm text-zinc-400">No messages in this chat yet.</p>
      ) : null}
      {messages.map((message) => (
        <article
          key={message.id}
          className={`rounded-md p-3 ${message.role === "user" ? "bg-sky-950/60" : "bg-zinc-950"}`}
        >
          <p className="text-xs font-medium tracking-wide text-zinc-400 uppercase">
            {message.role}
          </p>
          <p className="mt-1 text-sm whitespace-pre-wrap text-zinc-100">{message.content}</p>
        </article>
      ))}
      {streamingText.length > 0 ? (
        <article className="rounded-md bg-zinc-950 p-3" aria-label="Assistant reply streaming">
          <p className="text-xs font-medium tracking-wide text-zinc-400 uppercase">assistant</p>
          <p className="mt-1 text-sm whitespace-pre-wrap text-zinc-100">{streamingText}</p>
        </article>
      ) : null}
    </section>
  );
}

async function performChatSend(params: {
  chatId: string;
  routeAlias: string;
  content: string;
  system: { role: string; content: string } | null;
  historyMessages: ChatMessageRecord[];
  signal: AbortSignal;
  onChatCreated: (chatId: string) => void;
  onDelta: (delta: string) => void;
}): Promise<string> {
  let chatId = params.chatId;
  if (chatId.length === 0) {
    const created = await createChat({
      title: params.content.slice(0, 60),
      route_alias: params.routeAlias,
    });
    chatId = created.id;
    params.onChatCreated(chatId);
  }
  // Retry dedupe: if the previous send already persisted this exact
  // user text as the last stored message (engine errored after the
  // save, draft retained), reuse that row instead of persisting a
  // second copy and re-sending it twice in history.
  const lastStored = params.historyMessages[params.historyMessages.length - 1];
  const alreadyPersisted =
    lastStored !== undefined && lastStored.role === "user" && lastStored.content === params.content;
  const historyMessages = alreadyPersisted
    ? params.historyMessages
    : [...params.historyMessages, { role: "user", content: params.content } as ChatMessageRecord];
  const history = [
    ...(params.system !== null ? [params.system] : []),
    ...historyMessages.map((message) => ({ role: message.role, content: message.content })),
  ];
  if (!alreadyPersisted) {
    await postMessage(chatId, "user", params.content);
  }
  return streamChatCompletion(
    { model: params.routeAlias, messages: history },
    { signal: params.signal, onDelta: params.onDelta },
  );
}

function chatSendError(error: unknown, aborted: boolean): string {
  return aborted ? "Generation stopped. The partial reply was not saved." : errorMessage(error);
}

async function finishChatSend(params: {
  chatId: string;
  reply: string;
  signal: AbortSignal;
}): Promise<string | null> {
  if (params.signal.aborted) {
    return "Generation stopped. The partial reply was not saved.";
  }
  if (params.reply.trim().length === 0) {
    return "The Engine returned an empty response; nothing was saved as an assistant message.";
  }
  await postMessage(params.chatId, "assistant", params.reply);
  return null;
}

/// Existing chats may only send/export once BOTH detail and history
/// loaded successfully — unresolved history is never an empty thread.
function chatHistoryReady(input: {
  selected: boolean;
  messagesPresent: boolean;
  messagesPending: boolean;
  messagesFailed: boolean;
  detailPresent: boolean;
  detailPending: boolean;
  detailFailed: boolean;
}): boolean {
  return (
    !input.selected ||
    (input.messagesPresent &&
      !input.messagesPending &&
      !input.messagesFailed &&
      input.detailPresent &&
      !input.detailPending &&
      !input.detailFailed)
  );
}

function pickFirstChatId(chats: ChatRecord[]): string {
  return chats[0]?.id ?? "";
}

function pickFirstRouteAlias(routes: Array<{ alias: string }>): string {
  return routes[0]?.alias ?? "";
}

export function ChatView({
  pendingPrompt,
  onConsumePendingPrompt,
}: {
  pendingPrompt: PromptRecord | null;
  onConsumePendingPrompt: () => void;
}) {
  const queryClient = useQueryClient();
  const chatsQuery = useQuery({ queryKey: ["chats"], queryFn: listChats });
  const routesQuery = useQuery({ queryKey: ["routes"], queryFn: getRoutes });
  const promptsQuery = useQuery({ queryKey: ["prompts"], queryFn: listPrompts });
  const [selectedChatId, setSelectedChatId] = useState("");
  const [routeAlias, setRouteAlias] = useState("");
  const [promptId, setPromptId] = useState("");
  const [draft, setDraft] = useState("");
  const [sending, setSending] = useState(false);
  const [streamingText, setStreamingText] = useState("");
  const [chatError, setChatError] = useState<string | null>(null);
  const [confirmDeleteId, setConfirmDeleteId] = useState<string | null>(null);
  const abortRef = useRef<AbortController | null>(null);
  const generationRef = useRef(0);
  const appliedPromptRef = useRef<string | null>(null);
  // Navigating away mid-generation aborts the stream so no further
  // saves/setState land on this unmounted view.
  useEffect(() => {
    return () => abortRef.current?.abort();
  }, []);

  const chats = chatsQuery.data ?? [];
  const firstChatId = pickFirstChatId(chats);
  const routes = routesQuery.data ?? [];
  const firstRouteAlias = pickFirstRouteAlias(routes);
  const chatDetailQuery = useQuery({
    queryKey: ["chat", selectedChatId],
    queryFn: () => getChat(selectedChatId),
    enabled: selectedChatId.length > 0,
  });
  const detailRouteAlias = chatDetailQuery.data?.route_alias;
  const messagesQuery = useQuery({
    queryKey: ["chat-messages", selectedChatId],
    queryFn: () => listMessages(selectedChatId),
    enabled: selectedChatId.length > 0,
  });

  useEffect(() => {
    if (selectedChatId.length === 0 && firstChatId.length > 0) {
      setSelectedChatId(firstChatId);
    }
  }, [selectedChatId, firstChatId]);

  useEffect(() => {
    if (routeAlias.length === 0 && firstRouteAlias.length > 0) {
      setRouteAlias(firstRouteAlias);
    }
  }, [routeAlias, firstRouteAlias]);

  useEffect(() => {
    if (detailRouteAlias !== null && detailRouteAlias !== undefined) {
      setRouteAlias(detailRouteAlias);
    }
  }, [detailRouteAlias]);

  async function onRouteChange(nextAlias: string) {
    const previousAlias = routeAlias;
    setRouteAlias(nextAlias);
    if (selectedChatId.length > 0 && nextAlias.length > 0) {
      try {
        await updateChat(selectedChatId, { route_alias: nextAlias });
        await queryClient.invalidateQueries({ queryKey: ["chat", selectedChatId] });
        await queryClient.invalidateQueries({ queryKey: ["chats"] });
      } catch (error) {
        setRouteAlias(previousAlias);
        setChatError(errorMessage(error));
      }
    }
  }

  useEffect(() => {
    if (pendingPrompt !== null && appliedPromptRef.current !== pendingPrompt.id) {
      appliedPromptRef.current = pendingPrompt.id;
      setPromptId(pendingPrompt.id);
      onConsumePendingPrompt();
    }
  }, [pendingPrompt, onConsumePendingPrompt]);

  const currentChat: ChatRecord | null =
    chatDetailQuery.data ?? chats.find((chat) => chat.id === selectedChatId) ?? null;
  const messages: ChatMessageRecord[] = messagesQuery.data ?? [];
  const prompts = promptsQuery.data ?? [];
  const historyReady = chatHistoryReady({
    selected: selectedChatId.length > 0,
    messagesPresent: messagesQuery.data !== undefined,
    messagesPending: messagesQuery.isPending,
    messagesFailed: messagesQuery.isError,
    detailPresent: chatDetailQuery.data !== undefined,
    detailPending: chatDetailQuery.isPending,
    detailFailed: chatDetailQuery.isError,
  });

  async function invalidateChat(chatId: string) {
    await queryClient.invalidateQueries({ queryKey: ["chat-messages", chatId] });
    await queryClient.invalidateQueries({ queryKey: ["chats"] });
    await queryClient.invalidateQueries({ queryKey: ["chat", chatId] });
  }

  async function onNewChat() {
    setChatError(null);
    try {
      const created = await createChat({
        title: "Untitled chat",
        ...(routeAlias.length > 0 ? { route_alias: routeAlias } : {}),
      });
      setSelectedChatId(created.id);
      await queryClient.invalidateQueries({ queryKey: ["chats"] });
    } catch (error) {
      setChatError(errorMessage(error));
    }
  }

  async function onDeleteChat(id: string) {
    setChatError(null);
    try {
      await deleteChat(id);
      setConfirmDeleteId(null);
      if (id === selectedChatId) {
        setSelectedChatId("");
      }
      await queryClient.invalidateQueries({ queryKey: ["chats"] });
    } catch (error) {
      setChatError(errorMessage(error));
    }
  }

  async function onSend(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    const content = draft.trim();
    if (content.length === 0 || sending) {
      return;
    }
    if (!historyReady) {
      setChatError("Chat history is still loading — wait for it to finish before sending.");
      return;
    }
    if (routeAlias.trim().length === 0) {
      setChatError("Select a Route before sending.");
      return;
    }
    const generation = ++generationRef.current;
    const submittedDraft = draft;
    setChatError(null);
    setSending(true);
    setStreamingText("");
    const controller = new AbortController();
    abortRef.current = controller;
    let activeChatId = selectedChatId;
    try {
      const reply = await performChatSend({
        chatId: activeChatId,
        routeAlias,
        content,
        system: buildSystemMessage(prompts.find((prompt) => prompt.id === promptId) ?? null),
        historyMessages: messages,
        signal: controller.signal,
        onChatCreated: (chatId) => {
          activeChatId = chatId;
          // Scoped: only adopt the new chat if this generation is
          // still the selected one (no stale switch mid-send).
          if (generationRef.current === generation) {
            setSelectedChatId(chatId);
          }
        },
        onDelta: (delta) => {
          // Scoped: deltas from a superseded generation (user
          // switched chats mid-stream) never paint into this thread.
          if (generationRef.current === generation) {
            setStreamingText((previous) => previous + delta);
          }
        },
      });
      const finishError = await finishChatSend({
        chatId: activeChatId,
        reply,
        signal: controller.signal,
      });
      if (finishError !== null) {
        setChatError(finishError);
        return;
      }
      // Clear only the submitted revision: text typed during the
      // generation (a newer draft) survives.
      setDraft((current) => (current === submittedDraft ? "" : current));
      setStreamingText("");
    } catch (error) {
      setChatError(chatSendError(error, controller.signal.aborted));
    } finally {
      // Send lock releases ONLY after history sync completes, so a
      // retry can never race stale cache into a duplicate POST.
      if (activeChatId.length > 0) {
        await invalidateChat(activeChatId);
      }
      setSending(false);
      abortRef.current = null;
    }
  }

  function onExportMarkdown() {
    if (currentChat !== null) {
      downloadText(
        `chat-${currentChat.id}.md`,
        exportChatMarkdown(currentChat, messages),
        "text/markdown",
      );
    }
  }

  function onExportJson() {
    if (currentChat !== null) {
      downloadText(
        `chat-${currentChat.id}.json`,
        exportChatJson(currentChat, messages),
        "application/json",
      );
    }
  }

  return (
    <section aria-label="Chat">
      <h2 className="text-xl font-semibold">Chat</h2>
      <p className="mt-1 text-sm text-zinc-400">
        Multi-turn conversations persisted in SQLite, answered through the selected Route. The user
        message is saved before the Engine runs; an assistant reply is saved only on completion, so
        errors and stopped runs never appear as assistant messages.
      </p>

      <div className="mt-6 grid gap-6 lg:grid-cols-[16rem_1fr]">
        <ChatSidebar
          chats={chats}
          chatsPending={chatsQuery.isPending}
          chatsErrorMessage={chatsQuery.isError ? errorMessage(chatsQuery.error) : null}
          chatsLoaded={chatsQuery.data !== undefined}
          selectedChatId={selectedChatId}
          confirmDeleteId={confirmDeleteId}
          onNewChat={onNewChat}
          onSelectChat={(id) => {
            generationRef.current += 1;
            setSelectedChatId(id);
            setStreamingText("");
            setChatError(null);
          }}
          onDeleteChat={onDeleteChat}
          onRetryChats={() => chatsQuery.refetch()}
          onConfirmDeleteChange={setConfirmDeleteId}
        />
        <div>
          <div className="flex flex-wrap items-end gap-4">
            <label className="block text-sm">
              <span className="text-zinc-400">Route</span>
              <select
                aria-label="Route"
                value={routeAlias}
                onChange={(event) => void onRouteChange(event.target.value)}
                className="mt-1 block rounded-md border border-zinc-700 bg-zinc-950 px-3 py-2 text-zinc-100"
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
              <span className="text-zinc-400">System prompt (Prompt Library)</span>
              <select
                aria-label="System prompt"
                value={promptId}
                onChange={(event) => setPromptId(event.target.value)}
                className="mt-1 block rounded-md border border-zinc-700 bg-zinc-950 px-3 py-2 text-zinc-100"
              >
                <option value="">No system prompt</option>
                {prompts.map((prompt) => (
                  <option key={prompt.id} value={prompt.id}>
                    {prompt.title}
                  </option>
                ))}
              </select>
            </label>
            <div className="flex gap-2">
              <button
                type="button"
                disabled={currentChat === null || !historyReady}
                onClick={onExportMarkdown}
                className="rounded-md bg-zinc-800 px-3 py-2 text-sm text-zinc-200 hover:bg-zinc-700 disabled:opacity-50"
              >
                Export Markdown
              </button>
              <button
                type="button"
                disabled={currentChat === null || !historyReady}
                onClick={onExportJson}
                className="rounded-md bg-zinc-800 px-3 py-2 text-sm text-zinc-200 hover:bg-zinc-700 disabled:opacity-50"
              >
                Export JSON
              </button>
            </div>
          </div>
          {routesQuery.isError ? (
            <div className="mt-3">
              <QueryError
                message={errorMessage(routesQuery.error)}
                onRetry={() => routesQuery.refetch()}
              />
            </div>
          ) : null}

          <ChatThread
            selectedChatId={selectedChatId}
            messagesPending={messagesQuery.isPending}
            messagesErrorMessage={messagesQuery.isError ? errorMessage(messagesQuery.error) : null}
            messages={messages}
            streamingText={streamingText}
            sending={sending}
            onRetryMessages={() => messagesQuery.refetch()}
          />

          {chatError !== null ? (
            <p className="mt-3 text-sm text-red-300" role="alert">
              {chatError}
            </p>
          ) : null}

          <form onSubmit={onSend} className="mt-4">
            <label className="block text-sm">
              <span className="text-zinc-400">Message</span>
              <textarea
                disabled={sending}
                value={draft}
                onChange={(event) => setDraft(event.target.value)}
                rows={3}
                placeholder="Message via the selected Route…"
                className="mt-1 w-full rounded-md border border-zinc-700 bg-zinc-950 px-3 py-2 text-zinc-100"
              />
            </label>
            <div className="mt-3 flex gap-2">
              <button
                type="submit"
                disabled={sending || draft.trim().length === 0 || !historyReady}
                className="rounded-md bg-zinc-100 px-4 py-2 text-sm font-medium text-zinc-900 disabled:opacity-50"
              >
                {sending ? "Sending…" : "Send"}
              </button>
              {sending ? (
                <button
                  type="button"
                  onClick={() => abortRef.current?.abort()}
                  className="rounded-md bg-red-900 px-4 py-2 text-sm font-medium text-red-100 hover:bg-red-800"
                >
                  Stop
                </button>
              ) : null}
            </div>
          </form>
        </div>
      </div>
    </section>
  );
}

export function PromptsView({ onUseInChat }: { onUseInChat: (prompt: PromptRecord) => void }) {
  const queryClient = useQueryClient();
  const promptsQuery = useQuery({ queryKey: ["prompts"], queryFn: listPrompts });
  const [editingId, setEditingId] = useState<string | null>(null);
  const [title, setTitle] = useState("");
  const [body, setBody] = useState("");
  const [systemPrompt, setSystemPrompt] = useState("");
  const [formError, setFormError] = useState<string | null>(null);
  const [confirmDeleteId, setConfirmDeleteId] = useState<string | null>(null);

  const saveMutation = useMutation({
    mutationFn: async () => {
      const input = { title: title.trim(), body: body.trim(), system_prompt: systemPrompt };
      return editingId === null ? createPrompt(input) : updatePrompt(editingId, input);
    },
    onSuccess: async () => {
      resetForm();
      await queryClient.invalidateQueries({ queryKey: ["prompts"] });
    },
  });

  const deleteMutation = useMutation({
    mutationFn: (id: string) => deletePrompt(id),
    onSuccess: async () => {
      setConfirmDeleteId(null);
      await queryClient.invalidateQueries({ queryKey: ["prompts"] });
    },
  });

  const savingPrompt = saveMutation.isPending;

  function resetForm() {
    setEditingId(null);
    setTitle("");
    setBody("");
    setSystemPrompt("");
    setFormError(null);
  }

  async function onEdit(id: string) {
    setFormError(null);
    try {
      const prompt = await getPrompt(id);
      setEditingId(prompt.id);
      setTitle(prompt.title);
      setBody(prompt.body);
      setSystemPrompt(prompt.system_prompt ?? "");
    } catch (error) {
      setFormError(errorMessage(error));
    }
  }

  function onSubmit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (title.trim().length === 0) {
      setFormError("Title must not be empty.");
      return;
    }
    if (body.trim().length === 0) {
      setFormError("Body must not be empty.");
      return;
    }
    setFormError(null);
    saveMutation.mutate();
  }

  const prompts = promptsQuery.data ?? [];
  const mutationError = saveMutation.isError
    ? errorMessage(saveMutation.error)
    : deleteMutation.isError
      ? errorMessage(deleteMutation.error)
      : null;

  return (
    <section aria-label="Prompt Library">
      <h2 className="text-xl font-semibold">Prompt Library</h2>
      <p className="mt-1 text-sm text-zinc-400">
        Reusable templates: the body is the prompt text, and the optional system prompt is applied
        as the system message when an entry is used in Chat.
      </p>

      {promptsQuery.isPending ? (
        <p className="mt-6 text-sm text-zinc-400">Loading prompts…</p>
      ) : null}
      {promptsQuery.isError ? (
        <div className="mt-6">
          <QueryError
            message={errorMessage(promptsQuery.error)}
            onRetry={() => promptsQuery.refetch()}
          />
        </div>
      ) : null}
      {promptsQuery.data !== undefined && prompts.length === 0 ? (
        <p className="mt-6 text-sm text-zinc-400">No prompts yet. Create one below.</p>
      ) : null}

      <div className="mt-6 grid gap-4 md:grid-cols-2">
        {prompts.map((prompt) => (
          <article key={prompt.id} className="rounded-lg border border-zinc-800 bg-zinc-900 p-4">
            <h3 className="font-medium text-zinc-100">{prompt.title}</h3>
            <p className="mt-2 text-sm whitespace-pre-wrap text-zinc-300">
              {previewText(prompt.body, 160)}
            </p>
            {prompt.system_prompt !== null && prompt.system_prompt.length > 0 ? (
              <p className="mt-2 text-xs whitespace-pre-wrap text-zinc-500">
                System: {previewText(prompt.system_prompt, 120)}
              </p>
            ) : null}
            <div className="mt-3 flex flex-wrap gap-2">
              <button
                type="button"
                onClick={() => onUseInChat(prompt)}
                className="rounded-md bg-zinc-100 px-3 py-1.5 text-sm font-medium text-zinc-900"
              >
                Use in Chat
              </button>
              <button
                type="button"
                disabled={savingPrompt}
                onClick={() => onEdit(prompt.id)}
                className="rounded-md bg-zinc-800 px-3 py-1.5 text-sm text-zinc-200 hover:bg-zinc-700"
              >
                Edit
              </button>
              {confirmDeleteId === prompt.id ? (
                <>
                  <button
                    type="button"
                    disabled={deleteMutation.isPending}
                    onClick={() => deleteMutation.mutate(prompt.id)}
                    className="rounded-md bg-red-900 px-3 py-1.5 text-sm font-medium text-red-100 hover:bg-red-800 disabled:opacity-50"
                  >
                    Confirm delete
                  </button>
                  <button
                    type="button"
                    onClick={() => setConfirmDeleteId(null)}
                    className="rounded-md bg-zinc-800 px-3 py-1.5 text-sm text-zinc-200 hover:bg-zinc-700"
                  >
                    Cancel
                  </button>
                </>
              ) : (
                <button
                  type="button"
                  onClick={() => setConfirmDeleteId(prompt.id)}
                  className="rounded-md bg-zinc-800 px-3 py-1.5 text-sm text-zinc-200 hover:bg-zinc-700"
                >
                  Delete
                </button>
              )}
            </div>
          </article>
        ))}
      </div>

      <form onSubmit={onSubmit} className="mt-8 rounded-lg border border-zinc-800 bg-zinc-900 p-4">
        <h3 className="font-medium">{editingId === null ? "Create a prompt" : "Edit prompt"}</h3>
        <div className="mt-3 grid gap-3">
          <label className="block text-sm">
            <span className="text-zinc-400">Title</span>
            <input
              disabled={savingPrompt}
              value={title}
              onChange={(event) => setTitle(event.target.value)}
              placeholder="Terse answers"
              className="mt-1 w-full rounded-md border border-zinc-700 bg-zinc-950 px-3 py-2 text-zinc-100"
            />
          </label>
          <label className="block text-sm">
            <span className="text-zinc-400">Body</span>
            <textarea
              disabled={savingPrompt}
              value={body}
              onChange={(event) => setBody(event.target.value)}
              rows={3}
              placeholder="Answer briefly and plainly."
              className="mt-1 w-full rounded-md border border-zinc-700 bg-zinc-950 px-3 py-2 text-zinc-100"
            />
          </label>
          <label className="block text-sm">
            <span className="text-zinc-400">System prompt (optional)</span>
            <textarea
              disabled={savingPrompt}
              value={systemPrompt}
              onChange={(event) => setSystemPrompt(event.target.value)}
              rows={2}
              placeholder="You are a concise assistant."
              className="mt-1 w-full rounded-md border border-zinc-700 bg-zinc-950 px-3 py-2 text-zinc-100"
            />
          </label>
        </div>
        {formError !== null ? (
          <p className="mt-3 text-sm text-red-300" role="alert">
            {formError}
          </p>
        ) : null}
        {mutationError !== null ? (
          <p className="mt-3 text-sm text-red-300" role="alert">
            {mutationError}
          </p>
        ) : null}
        <div className="mt-4 flex gap-2">
          <button
            type="submit"
            disabled={saveMutation.isPending}
            className="rounded-md bg-zinc-100 px-3 py-1.5 text-sm font-medium text-zinc-900 disabled:opacity-50"
          >
            {saveMutation.isPending
              ? "Saving…"
              : editingId === null
                ? "Create prompt"
                : "Save prompt"}
          </button>
          {editingId !== null ? (
            <button
              type="button"
              disabled={savingPrompt}
              onClick={resetForm}
              className="rounded-md bg-zinc-800 px-3 py-1.5 text-sm text-zinc-200 hover:bg-zinc-700"
            >
              Cancel edit
            </button>
          ) : null}
        </div>
      </form>
    </section>
  );
}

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
      <p className="mt-1 text-sm text-zinc-400">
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
      <form
        onSubmit={onRunBenchmark}
        className="mt-6 rounded-lg border border-zinc-800 bg-zinc-900 p-4"
      >
        <h3 className="font-medium">Run a benchmark</h3>
        <div className="mt-3 grid gap-3 md:grid-cols-2">
          <label className="block text-sm">
            <span className="text-zinc-400">Route</span>
            <select
              aria-label="Benchmark Route"
              value={routeAlias}
              onChange={(event) => setRouteAlias(event.target.value)}
              className="mt-1 w-full rounded-md border border-zinc-700 bg-zinc-950 px-3 py-2 text-zinc-100"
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
            <span className="text-zinc-400">Max tokens</span>
            <input
              value={maxTokensText}
              onChange={(event) => setMaxTokensText(event.target.value)}
              inputMode="numeric"
              className="mt-1 w-full rounded-md border border-zinc-700 bg-zinc-950 px-3 py-2 text-zinc-100"
            />
          </label>
          <label className="block text-sm md:col-span-2">
            <span className="text-zinc-400">Prompt</span>
            <textarea
              value={promptText}
              onChange={(event) => setPromptText(event.target.value)}
              rows={3}
              className="mt-1 w-full rounded-md border border-zinc-700 bg-zinc-950 px-3 py-2 text-zinc-100"
            />
          </label>
          <label className="block text-sm md:col-span-2">
            <span className="text-zinc-400">
              Engine (stored on the benchmark row; blank records “unknown”)
            </span>
            <input
              value={engineInput}
              onChange={(event) => setEngineInput(event.target.value)}
              placeholder="unknown"
              className="mt-1 w-full rounded-md border border-zinc-700 bg-zinc-950 px-3 py-2 text-zinc-100"
            />
          </label>
        </div>
        {runFormError !== null ? (
          <p className="mt-3 text-sm text-red-300" role="alert">
            {runFormError}
          </p>
        ) : null}
        {benchRun.runError !== null ? (
          <p className="mt-3 text-sm text-red-300" role="alert">
            {benchRun.runError}
          </p>
        ) : null}
        <button
          type="submit"
          disabled={benchRun.running}
          className="mt-4 rounded-md bg-zinc-100 px-4 py-2 text-sm font-medium text-zinc-900 disabled:opacity-50"
        >
          {benchRun.running ? "Running…" : "Run benchmark"}
        </button>
        {benchRun.running ? (
          <p className="mt-3 text-sm text-zinc-400">
            Sampling telemetry… peak GTT so far: {formatBytesOrDash(benchRun.livePeaks.gtt)} · peak
            VRAM so far: {formatBytesOrDash(benchRun.livePeaks.vram)}
          </p>
        ) : null}
      </form>

      {benchRun.summary !== null ? (
        <div className="mt-6 rounded-lg border border-zinc-800 bg-zinc-900 p-4">
          <h3 className="font-medium">Last run</h3>
          <dl className="mt-3 grid grid-cols-2 gap-x-4 gap-y-2 text-sm md:grid-cols-3">
            <div>
              <dt className="text-zinc-500">TTFT (measured)</dt>
              <dd className="text-zinc-200">{formatMetric(benchRun.summary.ttftMs)} ms</dd>
            </div>
            <div>
              <dt className="text-zinc-500">Total time (measured)</dt>
              <dd className="text-zinc-200">{formatMetric(benchRun.summary.totalMs)} ms</dd>
            </div>
            <div>
              <dt className="text-zinc-500">Decode window</dt>
              <dd className="text-zinc-200">{formatMetric(benchRun.summary.decodeMs)} ms</dd>
            </div>
            <div>
              <dt className="text-zinc-500">Est. output tokens (chars/4)</dt>
              <dd className="text-zinc-200">{benchRun.summary.estTokens}</dd>
            </div>
            <div>
              <dt className="text-zinc-500">Decode tok/s (estimate)</dt>
              <dd className="text-zinc-200">{formatMetric(benchRun.summary.decodeTokS)}</dd>
            </div>
            <div>
              <dt className="text-zinc-500">Peak GTT / VRAM (sampled)</dt>
              <dd className="text-zinc-200">
                {formatBytesOrDash(benchRun.livePeaks.gtt)} /{" "}
                {formatBytesOrDash(benchRun.livePeaks.vram)}
              </dd>
            </div>
          </dl>
          {benchRun.outputText.length > 0 ? (
            <pre className="mt-3 max-h-40 overflow-auto rounded-md bg-zinc-950 p-3 font-mono text-xs whitespace-pre-wrap text-zinc-300">
              {benchRun.outputText}
            </pre>
          ) : null}
        </div>
      ) : null}
    </>
  );
}

function PastBenchmarksPanel() {
  const benchmarksQuery = useQuery({ queryKey: ["benchmarks"], queryFn: listBenchmarks });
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
        <p className="mt-3 text-sm text-zinc-400">Loading benchmarks…</p>
      ) : null}
      {benchmarksQuery.isError ? (
        <div className="mt-3">
          <QueryError
            message={errorMessage(benchmarksQuery.error)}
            onRetry={() => benchmarksQuery.refetch()}
          />
        </div>
      ) : null}
      {benchmarksQuery.data !== undefined && benchmarks.length === 0 ? (
        <p className="mt-3 text-sm text-zinc-400">No benchmark runs yet.</p>
      ) : null}
      {benchmarks.length > 0 ? (
        <div className="mt-4 overflow-x-auto rounded-lg border border-zinc-800">
          <table className="w-full text-left text-sm">
            <thead className="bg-zinc-900 text-zinc-400">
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
              </tr>
            </thead>
            <tbody>
              {benchmarks.map((benchmark) => (
                <tr key={benchmark.id} className="border-t border-zinc-800">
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
                  <td className="px-4 py-2 text-zinc-200">{benchmark.engine}</td>
                  <td className="px-4 py-2 text-zinc-300">{benchmark.route ?? "—"}</td>
                  <td className="px-4 py-2 text-zinc-300">{formatMetric(benchmark.ttft_ms)}</td>
                  <td className="px-4 py-2 text-zinc-300">
                    {formatMetric(benchmark.prefill_tok_s)}
                  </td>
                  <td className="px-4 py-2 text-zinc-300">
                    {formatMetric(benchmark.decode_tok_s)}
                  </td>
                  <td className="px-4 py-2 text-zinc-300">
                    {formatBytesOrDash(benchmark.peak_gtt_bytes)}
                  </td>
                  <td className="px-4 py-2 text-zinc-300">
                    {formatBytesOrDash(benchmark.peak_vram_bytes)}
                  </td>
                  <td className="px-4 py-2 text-xs text-zinc-400">
                    {new Date(benchmark.created_at).toISOString()}
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      ) : null}

      {compared.length === 2 ? (
        <div className="mt-6 rounded-lg border border-zinc-800 bg-zinc-900 p-4">
          <h3 className="font-medium">Side-by-side comparison</h3>
          <div className="mt-3 overflow-x-auto">
            <table className="w-full text-left text-sm">
              <thead className="text-zinc-400">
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
                  <tr key={row.label} className="border-t border-zinc-800">
                    <td className="px-4 py-2 text-zinc-300">{row.label}</td>
                    <td className="px-4 py-2 text-zinc-200">
                      {row.bytes
                        ? formatBytesOrDash(row.pick(compared[0]))
                        : formatMetric(row.pick(compared[0]))}
                    </td>
                    <td className="px-4 py-2 text-zinc-200">
                      {row.bytes
                        ? formatBytesOrDash(row.pick(compared[1]))
                        : formatMetric(row.pick(compared[1]))}
                    </td>
                    <td className="px-4 py-2 text-zinc-200">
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
      {pending ? <p className="mt-3 text-sm text-zinc-400">Loading Runners…</p> : null}
      {errorMessageText !== null ? (
        <div className="mt-3">
          <QueryError message={errorMessageText} onRetry={onRetry} />
        </div>
      ) : null}
      {loaded && optionCount === 0 ? (
        <p className="mt-3 text-sm text-zinc-400">No Runner has a populated nightly release yet.</p>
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
        <p className="mt-3 text-sm text-amber-300" role="alert">
          You are about to export Pass. Only do this for a run you actually gate-verified on Strix
          Halo hardware against this exact nightly Runner.
        </p>
      ) : null}
      {errors.length > 0 ? (
        <ul className="mt-3 grid gap-1 text-sm text-red-300" role="alert">
          {errors.map((gateErrorItem) => (
            <li key={gateErrorItem}>{gateErrorItem}</li>
          ))}
        </ul>
      ) : null}
      {error !== null ? (
        <p className="mt-3 text-sm text-red-300" role="alert">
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
    <div className="mt-6 rounded-lg border border-zinc-800 bg-zinc-900 p-4">
      <h3 className="font-medium">Gate report preview</h3>
      <pre className="mt-3 overflow-x-auto rounded-md bg-zinc-950 p-3 font-mono text-xs text-zinc-300">
        {JSON.stringify(report, null, 2)}
      </pre>
    </div>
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
        className="mt-10 rounded-lg border border-zinc-800 bg-zinc-900 p-4"
      >
        <h3 className="font-medium">Export verified gate report</h3>
        <p className="mt-1 text-sm text-zinc-400">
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
            <span className="text-zinc-400">Runner</span>
            <select
              aria-label="Gate Runner"
              value={gateRunnerId}
              onChange={(event) => setGateRunnerId(event.target.value)}
              className="mt-1 w-full rounded-md border border-zinc-700 bg-zinc-950 px-3 py-2 text-zinc-100"
            >
              {gateOptions.map((option) => (
                <option key={option.id} value={option.id}>
                  {option.id} ({option.engine})
                </option>
              ))}
            </select>
          </label>
          <fieldset className="block text-sm">
            <legend className="text-zinc-400">Result (explicit choice required)</legend>
            <div className="mt-1 flex gap-2">
              {(["pass", "fail"] as const).map((candidate) => (
                <button
                  key={candidate}
                  type="button"
                  aria-pressed={gateResult === candidate}
                  onClick={() => setGateResult(candidate)}
                  className={
                    gateResult === candidate
                      ? "rounded-md bg-zinc-100 px-3 py-2 text-sm font-medium text-zinc-900"
                      : "rounded-md bg-zinc-800 px-3 py-2 text-sm text-zinc-200 hover:bg-zinc-700"
                  }
                >
                  {candidate === "pass" ? "Pass" : "Fail"}
                </button>
              ))}
            </div>
          </fieldset>
          <label className="block text-sm">
            <span className="text-zinc-400">Version (from nightly)</span>
            <input
              readOnly
              value={selectedGateRunner?.version ?? "—"}
              className="mt-1 w-full rounded-md border border-zinc-700 bg-zinc-950 px-3 py-2 font-mono text-xs text-zinc-300"
            />
          </label>
          <label className="block text-sm">
            <span className="text-zinc-400">URL (from nightly)</span>
            <input
              readOnly
              value={selectedGateRunner?.url ?? "—"}
              className="mt-1 w-full rounded-md border border-zinc-700 bg-zinc-950 px-3 py-2 font-mono text-xs text-zinc-300"
            />
          </label>
          <label className="block text-sm md:col-span-2">
            <span className="text-zinc-400">SHA-256 (from nightly)</span>
            <input
              readOnly
              value={selectedGateRunner?.sha256 ?? "—"}
              className="mt-1 w-full rounded-md border border-zinc-700 bg-zinc-950 px-3 py-2 font-mono text-xs break-all text-zinc-300"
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
          className="mt-4 rounded-md bg-zinc-100 px-4 py-2 text-sm font-medium text-zinc-900 disabled:opacity-50"
        >
          {gateSubmitting ? "Exporting…" : "Export gate report"}
        </button>
        {lastMetrics === null ? (
          <p className="mt-2 text-xs text-zinc-500">
            No successful benchmark run in this session, so the export carries no metrics object.
          </p>
        ) : null}
      </form>

      <GateReportPreview report={gateReport} />
    </>
  );
}
