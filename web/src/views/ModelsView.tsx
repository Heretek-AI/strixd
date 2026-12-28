import { useMutation, useQueries, useQuery, useQueryClient } from "@tanstack/react-query";
import { type FormEvent, useState } from "react";
import {
  createDownload,
  type DownloadRecord,
  type DownloadTier,
  getDownloads,
  getLocalModelScan,
  getMemoryStatus,
  getRecipeFit,
  getRecipes,
  getStartupModels,
  type Recipe,
  type StartupModel,
  unpackRecipes,
  updateStartupModels,
} from "../api";
import { errorMessage } from "../lib/errors";
import { fitPreview, fitSentence, provenanceLabel } from "../lib/fit";
import { formatBytes, hasActiveDownloads, percentUsed, shortDigest } from "../lib/format";
import { ConfirmButton } from "../ui/ConfirmButton";
import { EmptyState } from "../ui/EmptyState";
import { Progress } from "../ui/Progress";
import { QueryError } from "./QueryError";

function destinationName(path: string): string {
  const parts = path.split("/").filter((part) => part.length > 0);
  return parts.length > 0 ? parts[parts.length - 1] : path;
}

function DownloadRow({ download }: { download: DownloadRecord }) {
  const percent = percentUsed(download.downloaded_bytes, download.total_bytes);
  const totalLabel = download.total_bytes === null ? "—" : formatBytes(download.total_bytes);
  return (
    <li className="rounded-lg border border-line bg-surface p-4">
      <div className="flex flex-wrap items-baseline justify-between gap-2">
        <p className="break-all text-sm font-medium text-fg">
          {destinationName(download.dest_path)}
        </p>
        <span className="rounded-full bg-raised px-2 py-0.5 text-xs text-fg-3">
          {download.state}
        </span>
      </div>
      <p className="mt-1 break-all text-xs text-faint">{download.source}</p>
      <Progress
        className="mt-3"
        label={`Download progress for ${destinationName(download.dest_path)}`}
        percent={percent}
      />
      <p className="mt-2 text-xs text-mute">
        {formatBytes(download.downloaded_bytes)} / {totalLabel}
        {percent !== null ? ` (${percent}%)` : ""}
      </p>
    </li>
  );
}

/// Local Tier Store GGUF scan (PB-08/MB-06): shows configured scan roots,
/// split-GGUF completeness, paired mmproj/draft companions, and honest
/// reasons for non-actionable files (incomplete shards are never labelled
/// as runtime-only).
export function LocalModelScanPanel() {
  const scanQuery = useQuery({ queryKey: ["localModelScan"], queryFn: getLocalModelScan });
  const entries = scanQuery.data?.entries ?? [];
  const roots = scanQuery.data?.scan_roots ?? [];
  const errors = scanQuery.data?.errors ?? [];
  return (
    <section
      className="mt-8 rounded-lg border border-line bg-surface p-4"
      aria-label="Local model files"
    >
      <h3 className="font-medium">Local model files</h3>
      <p className="mt-1 text-sm text-mute">
        GGUF files found under the configured Tier Store roots. Missing split shards are reported as
        incomplete with the exact shard count; companion projector/draft files are paired with the
        main model in the same directory.
      </p>
      {scanQuery.isPending ? (
        <p className="mt-3 text-sm text-mute">Scanning local Tier Store roots…</p>
      ) : null}
      {scanQuery.isError ? (
        <div className="mt-3">
          <QueryError error={scanQuery.error} onRetry={() => scanQuery.refetch()} />
        </div>
      ) : null}
      {roots.length > 0 ? (
        <ul className="mt-3 flex flex-wrap gap-2 text-xs text-fg-3" aria-label="Scan roots">
          {roots.map((root) => (
            <li
              key={root.path}
              className="rounded-full bg-raised px-2 py-0.5 font-mono"
              title={root.exists ? "root exists" : "root missing"}
            >
              {root.path}
              {root.exists ? "" : " (missing)"}
            </li>
          ))}
        </ul>
      ) : null}
      {scanQuery.data !== undefined && entries.length === 0 ? (
        <p className="mt-3 text-sm text-fg-3">No GGUF files found under the scan roots.</p>
      ) : null}
      {errors.length > 0 ? (
        <div
          role="alert"
          className="mt-3 rounded-md border border-line-strong bg-bg px-3 py-2 text-xs text-warn-fg"
        >
          <p>Scan incomplete — {errors.length} path(s) could not be read:</p>
          <ul className="mt-1 list-disc pl-5">
            {errors.map((error) => (
              <li key={`${error.path}:${error.message}`}>
                <span className="font-mono">{error.path}</span>: {error.message}
              </li>
            ))}
          </ul>
        </div>
      ) : null}
      {entries.length > 0 ? (
        <ul className="mt-3 grid gap-2">
          {entries.map((entry) => (
            <li key={entry.path} className="rounded-md border border-line bg-bg px-3 py-2 text-sm">
              <div className="flex flex-wrap items-center justify-between gap-2">
                <span className="flex flex-wrap items-center gap-2">
                  <span className="font-mono text-fg-2">{entry.name}</span>
                  <span className="rounded-full bg-raised px-2 py-0.5 text-xs text-fg-3">
                    {entry.role}
                  </span>
                  {entry.shard_total !== null ? (
                    <span className="text-xs text-fg-3">
                      {entry.shards_present ?? 0}/{entry.shard_total} shards
                    </span>
                  ) : null}
                </span>
                <span className="text-xs text-fg-3">
                  {entry.actionable ? "Ready" : "Not loadable"} · {formatBytes(entry.size_bytes)}
                </span>
              </div>
              {!entry.actionable && entry.reason !== null ? (
                <p className="mt-1 text-xs text-warn-fg">{entry.reason}</p>
              ) : null}
              {entry.companions.length > 0 ? (
                <ul className="mt-2 grid gap-1 pl-3 text-xs text-fg-3" aria-label="Companions">
                  {entry.companions.map((companion) => (
                    <li key={companion.path}>
                      companion {companion.role}:{" "}
                      <span className="font-mono">{companion.name}</span>
                      {!companion.actionable && companion.reason !== null
                        ? ` — ${companion.reason}`
                        : ""}
                    </li>
                  ))}
                </ul>
              ) : null}
            </li>
          ))}
        </ul>
      ) : null}
    </section>
  );
}

/// Persistent startup auto-load set manager (PB-09/MB-06): edits are
/// written atomically through `/api/v1/startup-models` and take effect
/// on the next gateway restart (primary loads first, failures are
/// non-fatal and shown from the last boot outcomes).
export function StartupModelsPanel() {
  const queryClient = useQueryClient();
  const startupQuery = useQuery({ queryKey: ["startupModels"], queryFn: getStartupModels });
  const [modelName, setModelName] = useState("");
  const [makePrimary, setMakePrimary] = useState(false);
  const [notice, setNotice] = useState<string | null>(null);
  const [formError, setFormError] = useState<string | null>(null);
  const mutation = useMutation({
    mutationFn: (models: StartupModel[]) => updateStartupModels(models),
    onSuccess: async () => {
      setModelName("");
      setMakePrimary(false);
      setNotice("Saved startup models. Restart the gateway to apply them at boot.");
      await queryClient.invalidateQueries({ queryKey: ["startupModels"] });
    },
    onError: () => setNotice(null),
  });
  const models = startupQuery.data?.models ?? [];
  const outcomes = startupQuery.data?.outcomes ?? [];
  const outcomeFor = (model: string) => outcomes.find((outcome) => outcome.model === model);

  function addModel() {
    if (!startupQuery.isSuccess) {
      setFormError("Load startup models before editing.");
      return;
    }
    const trimmed = modelName.trim();
    if (trimmed.length === 0) {
      setFormError("Model id must not be empty.");
      return;
    }
    if (trimmed.includes(" ")) {
      setFormError("Model id must not contain whitespace.");
      return;
    }
    setFormError(null);
    const next: StartupModel[] = makePrimary
      ? [
          ...models.map((entry) => ({ ...entry, primary: false })),
          { model: trimmed, primary: true },
        ]
      : [...models, { model: trimmed }];
    mutation.mutate(next);
  }

  function removeModel(index: number) {
    mutation.mutate(models.filter((_, current) => current !== index));
  }

  return (
    <section
      className="mt-8 rounded-lg border border-line bg-surface p-4"
      aria-label="Startup models"
    >
      <h3 className="font-medium">Startup models</h3>
      <p className="mt-1 text-sm text-mute">
        These Route aliases or Assignment names load automatically when the gateway starts. The
        primary loads first; per-entry failures are logged and shown without blocking boot. Changes
        are validated and written atomically, then applied after a gateway restart.
      </p>
      {startupQuery.isPending ? (
        <p className="mt-3 text-sm text-mute">Loading startup models…</p>
      ) : null}
      {startupQuery.isError ? (
        <div className="mt-3">
          <QueryError error={startupQuery.error} onRetry={() => startupQuery.refetch()} />
        </div>
      ) : null}
      {startupQuery.data !== undefined && models.length === 0 ? (
        <p className="mt-3 text-sm text-fg-3">No startup models configured.</p>
      ) : null}
      {models.length > 0 ? (
        <ul className="mt-3 grid gap-2">
          {models.map((entry, index) => {
            const outcome = outcomeFor(entry.model);
            return (
              <li
                key={entry.model}
                className="flex flex-wrap items-center justify-between gap-2 rounded-md border border-line bg-bg px-3 py-2 text-sm"
              >
                <span className="flex flex-wrap items-center gap-2">
                  <span className="font-mono text-fg-2">{entry.model}</span>
                  {entry.primary === true ? (
                    <span className="rounded-full bg-raised px-2 py-0.5 text-xs text-fg-3">
                      primary
                    </span>
                  ) : null}
                  {outcome !== undefined ? (
                    <span className="text-xs text-fg-3">
                      boot: {outcome.status}
                      {outcome.error !== null ? ` — ${outcome.error}` : ""}
                    </span>
                  ) : null}
                </span>
                <button
                  type="button"
                  onClick={() => removeModel(index)}
                  disabled={mutation.isPending}
                  className="rounded-md bg-raised px-2 py-1 text-xs text-fg-2 hover:bg-hover disabled:opacity-50"
                >
                  Remove
                </button>
              </li>
            );
          })}
        </ul>
      ) : null}
      <div className="mt-3 flex flex-wrap items-end gap-2">
        <label className="block text-sm">
          <span className="text-mute">Model id (Route alias or Assignment)</span>
          <input
            value={modelName}
            onChange={(event) => setModelName(event.target.value)}
            placeholder="startup-model-or-route"
            className="mt-1 w-56 rounded-md border border-line-strong bg-bg px-3 py-2 text-fg"
          />
        </label>
        <label className="flex items-center gap-2 pb-2 text-sm text-fg-3">
          <input
            type="checkbox"
            checked={makePrimary}
            onChange={(event) => setMakePrimary(event.target.checked)}
            className="h-4 w-4 accent-blood"
          />
          <span>Primary</span>
        </label>
        <button
          type="button"
          onClick={addModel}
          disabled={!startupQuery.isSuccess || mutation.isPending}
          className="rounded-md bg-inverse px-3 py-2 text-sm font-medium text-inverse-fg disabled:opacity-50"
        >
          {mutation.isPending ? "Saving…" : "Add startup model"}
        </button>
      </div>
      {formError !== null ? (
        <p className="mt-2 text-sm text-err" role="alert">
          {formError}
        </p>
      ) : null}
      {mutation.isError ? (
        <p className="mt-2 text-sm text-err" role="alert">
          {errorMessage(mutation.error)}
        </p>
      ) : null}
      {notice !== null ? <p className="mt-2 text-sm text-ok">{notice}</p> : null}
    </section>
  );
}

export function ModelsView() {
  const queryClient = useQueryClient();
  const recipesQuery = useQuery({ queryKey: ["recipes"], queryFn: getRecipes });
  const memoryQuery = useQuery({
    queryKey: ["memory"],
    queryFn: getMemoryStatus,
    retry: false,
  });
  const downloadsQuery = useQuery({
    queryKey: ["downloads"],
    queryFn: getDownloads,
    refetchInterval: (query) => {
      const downloads = query.state.data;
      return downloads !== undefined && hasActiveDownloads(downloads) ? 2000 : 10000;
    },
  });

  const unpacked = recipesQuery.data !== undefined ? unpackRecipes(recipesQuery.data) : undefined;
  const recipes = unpacked?.recipes;
  const kits = unpacked?.kits ?? [];
  const [onlyFitting, setOnlyFitting] = useState(true);
  // Hover/focus fit preview (MB-06/F-M2-08): one card previews at a
  // time; the button is the keyboard-accessible equivalent of hover.
  const [hoveredRecipeId, setHoveredRecipeId] = useState<string | null>(null);
  const [expandedPreviewId, setExpandedPreviewId] = useState<string | null>(null);
  const fitQueries = useQueries({
    queries: (recipes ?? []).map((recipe) => ({
      queryKey: ["recipeFit", recipe.id],
      queryFn: () => getRecipeFit(recipe.id),
      retry: false,
    })),
  });
  const fitsById = new Map<
    string,
    { data?: Awaited<ReturnType<typeof getRecipeFit>>; isError: boolean; isPending: boolean }
  >();
  (recipes ?? []).forEach((recipe, index) => {
    const query = fitQueries[index];
    if (query !== undefined) {
      fitsById.set(recipe.id, {
        data: query.data,
        isError: query.isError,
        isPending: query.isPending,
      });
    }
  });
  const visibleRecipes = (recipes ?? []).filter((recipe) => {
    if (!onlyFitting) {
      return true;
    }
    const fit = fitsById.get(recipe.id)?.data;
    return fit === undefined || fit.verdict !== "exceeds";
  });

  return (
    <section aria-label="Models and Recipes">
      <h2 className="text-xl font-semibold">Models &amp; Recipes</h2>
      <p className="mt-1 text-sm text-mute">
        Each Recipe binds weights to an Engine. Artifact tiers show whether bytes live in the
        general Tier Store area (`model_dir`) or the high-throughput NVMe Tier Store area
        (`nvme_tier_dir`).
      </p>

      {recipesQuery.isPending ? <p className="mt-6 text-sm text-mute">Loading Recipes…</p> : null}
      {recipesQuery.isError ? (
        <div className="mt-6">
          <QueryError error={recipesQuery.error} onRetry={() => recipesQuery.refetch()} />
        </div>
      ) : null}
      {recipes?.length === 0 ? (
        <EmptyState
          title="No Recipes are available yet."
          detail="Recipes appear here when the gateway catalog has entries; the download form below adds artifacts to the Tier Store."
          className="mt-6"
        />
      ) : null}

      {kits.length > 0 ? (
        <section className="mt-6 grid gap-3" aria-label="First-run kits">
          <p className="text-sm text-mute">
            RAM tiers are a floor, not a guarantee: unified memory is shared with the OS, desktop,
            KV cache, co-resident models, and each running Engine. 24/32 GiB hosts should prefer
            small-context picks; 262K-context multi-session setups are 128 GiB class.
          </p>
          {kits.map((kit) => (
            <article key={kit.min_ram_gb} className="rounded-lg border border-line bg-surface p-4">
              <h3 className="font-medium text-fg">{kit.min_ram_gb} GiB kit</h3>
              <p className="mt-1 text-sm text-mute">
                {kit.recipes.length > 0
                  ? `Curated first-run picks: ${kit.recipes.join(", ")}.`
                  : "No curated picks at this tier yet."}{" "}
                {kit.eligible.length} eligible on a {kit.min_ram_gb} GiB host.
              </p>
            </article>
          ))}
        </section>
      ) : null}

      <StartupModelsPanel />
      <LocalModelScanPanel />

      {recipes !== undefined && recipes.length > 0 ? (
        <label className="mt-4 flex items-center gap-2 text-sm text-fg-3">
          <input
            type="checkbox"
            checked={onlyFitting}
            onChange={(event) => setOnlyFitting(event.target.checked)}
            className="h-4 w-4 accent-blood"
          />
          <span>
            Only show recipes that fit this host ({visibleRecipes.length} of {recipes.length})
          </span>
        </label>
      ) : null}

      <div className="mt-6 grid gap-4 md:grid-cols-2">
        {visibleRecipes.map((recipe) => {
          const fit = fitsById.get(recipe.id);
          const previewSurface =
            fit?.data !== undefined ? fitPreview(fit.data, memoryQuery.data) : undefined;
          const previewOpen = hoveredRecipeId === recipe.id || expandedPreviewId === recipe.id;
          return (
            <article
              key={recipe.id}
              onMouseEnter={() => setHoveredRecipeId(recipe.id)}
              onMouseLeave={() =>
                setHoveredRecipeId((current) => (current === recipe.id ? null : current))
              }
              className="rounded-lg border border-line bg-surface p-4"
            >
              <div className="flex flex-wrap items-baseline justify-between gap-2">
                <h3 className="font-medium text-fg">{recipe.name}</h3>
                <span className="text-xs text-faint">{recipe.id}</span>
              </div>
              <dl className="mt-3 grid grid-cols-2 gap-x-4 gap-y-2 text-sm">
                <div>
                  <dt className="text-faint">Engine</dt>
                  <dd className="text-fg-2">{recipe.engine}</dd>
                </div>
                <div>
                  <dt className="text-faint">Task</dt>
                  <dd className="text-fg-2">{recipe.task ?? "llm"}</dd>
                </div>
                <div>
                  <dt className="text-faint">Memory</dt>
                  <dd className="text-fg-2">
                    {formatBytes(recipe.memory.estimated_ram_gib * 1024 ** 3)}
                    <span className="ml-1 text-xs text-faint">
                      ({provenanceLabel(recipe.memory)})
                    </span>
                  </dd>
                </div>
                <div>
                  <dt className="text-faint">Revision</dt>
                  <dd className="text-fg-2">{recipe.revision ?? "—"}</dd>
                </div>
                <div>
                  <dt className="text-faint">SHA-256</dt>
                  <dd className="font-mono text-xs text-fg-3">{shortDigest(recipe.sha256)}</dd>
                </div>
                <div>
                  <dt className="text-faint">Artifacts</dt>
                  <dd className="text-fg-2">{recipe.artifacts.length}</dd>
                </div>
              </dl>
              <ul className="mt-3 flex flex-wrap gap-2" aria-label="Artifact tiers">
                {recipe.artifacts.map((artifact) => (
                  <li
                    key={`${artifact.kind}-${artifact.tier}-${artifact.source}`}
                    className="rounded-full bg-raised px-2 py-0.5 text-xs text-fg-3"
                  >
                    {artifact.kind}: {artifact.tier}
                  </li>
                ))}
              </ul>
              <p className="mt-3 rounded-sm border border-line bg-bg px-3 py-2 text-xs text-fg-3">
                {fit?.data !== undefined
                  ? fitSentence(fit.data)
                  : fit?.isError
                    ? "Fit unknown — live memory counters are unavailable."
                    : "Checking fit…"}
              </p>
              {previewSurface !== undefined ? (
                <button
                  type="button"
                  aria-expanded={previewOpen}
                  aria-controls={`fit-preview-${recipe.id}`}
                  onClick={() =>
                    setExpandedPreviewId((current) => (current === recipe.id ? null : recipe.id))
                  }
                  onFocus={() => setHoveredRecipeId(recipe.id)}
                  onBlur={() =>
                    setHoveredRecipeId((current) => (current === recipe.id ? null : current))
                  }
                  className="mt-2 rounded-md bg-raised px-2 py-1 text-xs text-fg-2 hover:bg-hover"
                >
                  Fit preview
                </button>
              ) : null}
              {previewSurface !== undefined && previewOpen ? (
                <div
                  id={`fit-preview-${recipe.id}`}
                  role="status"
                  className="mt-2 rounded-sm border border-line-strong bg-bg px-3 py-2 text-xs text-fg-2"
                >
                  <p>{previewSurface.total}</p>
                  <p>{previewSurface.detail}</p>
                </div>
              ) : null}
            </article>
          );
        })}
      </div>

      <h3 className="mt-10 text-lg font-medium">Downloads</h3>
      {downloadsQuery.isPending ? (
        <p className="mt-3 text-sm text-mute">Loading downloads…</p>
      ) : null}
      {downloadsQuery.isError ? (
        <div className="mt-3">
          <QueryError error={downloadsQuery.error} onRetry={() => downloadsQuery.refetch()} />
        </div>
      ) : null}
      {downloadsQuery.data !== undefined && downloadsQuery.data.length === 0 ? (
        <EmptyState
          title="No downloads yet."
          detail="Start one with the download form below."
          className="mt-3"
        />
      ) : null}
      <ul className="mt-4 grid gap-3 md:grid-cols-2">
        {downloadsQuery.data?.map((download) => (
          <DownloadRow key={download.id} download={download} />
        ))}
      </ul>

      <DownloadCreateForm
        recipes={recipes ?? []}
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
    // Block pending submissions even when implicit submission
    // (Enter) reaches the handler without clicking the button.
    if (mutation.isPending) {
      return;
    }
    if (source.trim().length === 0) {
      setFormError("Source URL must not be empty.");
      return;
    }
    setFormError(null);
    mutation.mutate();
  }

  return (
    <form onSubmit={onSubmit} className="mt-8 rounded-lg border border-line bg-surface p-4">
      <h3 className="font-medium">Download into Tier Store</h3>
      <p className="mt-1 text-sm text-mute">
        Choose the Tier Store area: <code className="font-mono text-xs">model_dir</code> for general
        weights, <code className="font-mono text-xs">nvme_tier_dir</code> for high-throughput NVMe
        artifacts.
      </p>
      <div className="mt-3 grid gap-3 md:grid-cols-[1fr_12rem_auto]">
        <label className="block text-sm">
          <span className="text-mute">Source URL</span>
          <input
            value={source}
            onChange={(event) => setSource(event.target.value)}
            placeholder="https://…/model.gguf or hf://owner/repo/path"
            className="mt-1 w-full rounded-md border border-line-strong bg-bg px-3 py-2 text-fg"
          />
        </label>
        <label className="block text-sm">
          <span className="text-mute">Tier Store area</span>
          <select
            aria-label="Tier Store area"
            value={tier}
            onChange={(event) => setTier(event.target.value as DownloadTier)}
            className="mt-1 block w-full rounded-md border border-line-strong bg-bg px-3 py-2 text-fg"
          >
            <option value="model_dir">model_dir (general)</option>
            <option value="nvme_tier_dir">nvme_tier_dir (NVMe)</option>
          </select>
        </label>
        <div className="self-end">
          <ConfirmButton
            label={mutation.isPending ? "Starting…" : "Start download"}
            confirmLabel={`Start download of ${source.trim()}?`}
            consequence={`Writes the artifact into the Tier Store (${tier}).`}
            disabled={mutation.isPending || source.trim().length === 0}
            variant="primary"
            submitWhenArmed
            className="rounded-md bg-inverse px-4 py-2 text-sm font-medium text-inverse-fg disabled:opacity-50"
          />
        </div>
      </div>
      {recipes.length > 0 ? (
        <p className="mt-2 text-xs text-faint">
          Tip: copy a Recipe artifact source above; tiers listed on each Recipe card show where its
          bytes belong.
        </p>
      ) : null}
      {formError !== null ? (
        <p className="mt-3 text-sm text-err" role="alert">
          {formError}
        </p>
      ) : null}
    </form>
  );
}
