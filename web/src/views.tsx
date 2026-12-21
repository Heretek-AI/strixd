import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { type FormEvent, useEffect, useRef, useState } from "react";
import {
  type ChannelName,
  clearToken,
  createDownload,
  createRoute,
  type DownloadRecord,
  type DownloadTier,
  filterRunnersByChannel,
  formatBytes,
  getDownloads,
  getRecipes,
  getRoutes,
  getRunners,
  getSlotLogs,
  getSlots,
  hasActiveDownloads,
  hasStoredToken,
  parseRecipeIds,
  percentUsed,
  type Recipe,
  saveToken,
  shortDigest,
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

  const slots = slotsQuery.data ?? [];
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
