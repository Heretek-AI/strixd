import { useQuery } from "@tanstack/react-query";
import { useState } from "react";
import { type ChannelName, getRunners } from "../api";
import { errorMessage } from "../lib/errors";
import { filterRunnersByChannel, shortDigest } from "../lib/format";
import { EmptyState } from "../ui/EmptyState";
import { QueryError } from "./QueryError";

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
        <EmptyState
          title={`No Runner has a ${channel} release yet.`}
          detail="No Runner matches the selected Channel."
          filtered
          className="mt-6"
        />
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
