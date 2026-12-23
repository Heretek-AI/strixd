import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { type FormEvent, useState } from "react";
import {
  createDownload,
  type DownloadRecord,
  type DownloadTier,
  formatBytes,
  getDownloads,
  getRecipes,
  hasActiveDownloads,
  percentUsed,
  type Recipe,
  shortDigest,
} from "../api";
import { errorMessage } from "../lib/errors";
import { ConfirmButton } from "../ui/ConfirmButton";
import { EmptyState } from "../ui/EmptyState";
import { QueryError } from "./QueryError";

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
        <EmptyState
          title="No Recipes are available yet."
          detail="Recipes appear here when the gateway catalog has entries; the download form below adds artifacts to the Tier Store."
          className="mt-6"
        />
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
        <div className="self-end">
          <ConfirmButton
            label={mutation.isPending ? "Starting…" : "Start download"}
            confirmLabel={`Start download of ${source.trim()}?`}
            consequence={`Writes the artifact into the Tier Store (${tier}).`}
            disabled={mutation.isPending || source.trim().length === 0}
            variant="primary"
            submitWhenArmed
            className="rounded-md bg-zinc-100 px-4 py-2 text-sm font-medium text-zinc-900 disabled:opacity-50"
          />
        </div>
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
