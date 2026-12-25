import { useQuery } from "@tanstack/react-query";
import { useMemo, useState } from "react";
import { getUsage, type UsageBucket, type UsageRollup } from "../api";
import {
  bucketThroughputTokS,
  formatAvgMs,
  formatCount,
  formatTokens,
  type UsageWindow,
  usageWindowQuery,
  WINDOW_LABELS,
} from "../lib/usage";
import { Button } from "../ui/Button";
import { Card } from "../ui/Card";
import { SkeletonBlock, SkeletonRegion } from "../ui/Skeleton";
import { QueryError } from "./QueryError";

const WINDOWS: UsageWindow[] = ["24h", "7d", "30d", "all"];
const BUCKET_MS: Record<UsageWindow, number> = {
  "24h": 3_600_000,
  "7d": 86_400_000,
  "30d": 86_400_000,
  all: 86_400_000,
};
// The API offers whole hour/day buckets only; 24h uses hours,
// everything wider uses days (7d → 7 bars, 30d → 30 bars).
const BUCKET_PARAM: Partial<Record<UsageWindow, "hour" | "day">> = {
  "24h": "hour",
  "7d": "day",
  "30d": "day",
  all: "day",
};

function Kpi({ label, value, detail }: { label: string; value: string; detail?: string }) {
  return (
    <div>
      <p className="text-xs text-fg-3">{label}</p>
      <p className="mt-0.5 text-lg font-medium">{value}</p>
      {detail !== undefined ? <p className="text-xs text-fg-3">{detail}</p> : null}
    </div>
  );
}

function ThroughputChart({ buckets, bucketMs }: { buckets: UsageBucket[]; bucketMs: number }) {
  const rates = buckets.map((bucket) => ({
    bucket,
    rate: bucketThroughputTokS(bucket, bucketMs),
  }));
  const maxRate = rates.reduce<number>((max, r) => Math.max(max, r.rate ?? 0), 0);
  if (buckets.length === 0 || maxRate <= 0) {
    return (
      <p className="text-sm text-fg-3">
        No upstream tokens recorded in this window — throughput cannot be measured yet.
      </p>
    );
  }
  const summary = rates
    .map((r) => {
      const when = new Date(r.bucket.bucket_start_ms).toISOString();
      return r.rate === null ? `${when}: no data` : `${when}: ${r.rate.toFixed(1)} tok/s`;
    })
    .join(", ");
  return (
    <div>
      <div
        className="flex h-28 items-end gap-1"
        role="img"
        aria-label={`Throughput by bucket (tokens per second): ${summary}`}
      >
        {rates.map(({ bucket, rate }) => (
          <div
            key={bucket.bucket_start_ms}
            className="min-w-2 flex-1 rounded-t bg-info"
            style={{ height: rate === null ? "2%" : `${Math.max(3, (rate / maxRate) * 100)}%` }}
            title={
              rate === null
                ? `${new Date(bucket.bucket_start_ms).toISOString()}: no upstream tokens`
                : `${new Date(bucket.bucket_start_ms).toISOString()}: ${rate.toFixed(1)} tok/s`
            }
          />
        ))}
      </div>
      {/* Data-table equivalent: always visible (S-71 acceptance —
          the chart never stands alone without its numbers). */}
      <table className="mt-3 w-full text-left text-xs text-fg-2">
        <caption className="sr-only">Throughput by bucket, tokens per second</caption>
        <thead>
          <tr className="border-b border-line text-fg-3">
            <th scope="col" className="py-1 pr-2 font-normal">
              Bucket start
            </th>
            <th scope="col" className="py-1 pr-2 font-normal">
              Requests
            </th>
            <th scope="col" className="py-1 pr-2 font-normal">
              Tokens (upstream)
            </th>
            <th scope="col" className="py-1 font-normal">
              tok/s
            </th>
          </tr>
        </thead>
        <tbody>
          {rates.map(({ bucket, rate }) => (
            <tr key={bucket.bucket_start_ms} className="border-b border-line/60">
              <td className="py-1 pr-2">{new Date(bucket.bucket_start_ms).toISOString()}</td>
              <td className="py-1 pr-2">{formatCount(bucket.sample_count)}</td>
              <td className="py-1 pr-2">{formatCount(bucket.total_tokens)}</td>
              <td className="py-1">{rate === null ? "—" : rate.toFixed(1)}</td>
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}

function UsageBody({ rollup, window }: { rollup: UsageRollup; window: UsageWindow }) {
  if (rollup.sample_count === 0) {
    return (
      <p className="mt-2 text-sm text-fg-3">
        No requests recorded yet. Usage appears here once inference requests reach the gateway.
      </p>
    );
  }
  const partial = rollup.unknown_count > 0;
  const buckets = rollup.buckets ?? [];
  const bucketMs = BUCKET_MS[window];
  return (
    <>
      <div className="mt-3 grid grid-cols-2 gap-4 md:grid-cols-4">
        <Kpi
          label="Requests"
          value={formatCount(rollup.sample_count)}
          detail={`${formatCount(rollup.ok_count)} ok · ${formatCount(rollup.error_count)} error · ${formatCount(rollup.cancelled_count)} cancelled`}
        />
        <Kpi
          label="Tokens (upstream)"
          value={formatTokens(rollup.total_tokens)}
          detail={`${formatCount(rollup.upstream_count)} of ${formatCount(rollup.sample_count)} requests reported usage`}
        />
        <Kpi label="Avg first token" value={formatAvgMs(rollup.avg_ttft_ms)} />
        <Kpi label="Avg duration" value={formatAvgMs(rollup.avg_duration_ms)} />
      </div>
      {partial ? (
        <p className="mt-2 text-xs text-warn-fg" role="status">
          Partial data: {formatCount(rollup.unknown_count)} requests reported no token usage — token
          totals cover the other {formatCount(rollup.upstream_count)} only.
        </p>
      ) : (
        <p className="mt-2 text-xs text-fg-3">
          All requests in this window reported upstream token usage.
        </p>
      )}
      <div className="mt-4">
        <h4 className="text-sm font-medium">Throughput</h4>
        <p className="mt-1 text-xs text-fg-3">
          Upstream tokens per second by {BUCKET_PARAM[window] === "hour" ? "hour" : "day"}.
        </p>
        <div className="mt-2">
          <ThroughputChart buckets={buckets} bucketMs={bucketMs} />
        </div>
      </div>
    </>
  );
}

/// Usage KPI row + throughput history (W2-06, S-71): consumes
/// only `GET /api/v1/usage` — every number is a recorded ledger
/// aggregate; nothing is synthesized client-side.
export function UsagePanel() {
  const [window, setWindow] = useState<UsageWindow>("7d");
  // Memoized per window: `Date.now()` inside the query key would
  // churn on every render and refetch forever.
  const query = useMemo(() => usageWindowQuery(window, Date.now(), BUCKET_PARAM[window]), [window]);
  const usageQuery = useQuery({
    queryKey: ["usage", query],
    queryFn: () => getUsage(query),
  });

  return (
    <Card className="mt-6" aria-label="Usage">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <h3 className="font-medium">Usage</h3>
        <fieldset className="flex gap-1" aria-label="Usage window">
          <legend className="sr-only">Usage window</legend>
          {WINDOWS.map((candidate) => (
            <Button
              key={candidate}
              variant={candidate === window ? "primary" : "ghost"}
              onClick={() => setWindow(candidate)}
              aria-pressed={candidate === window}
            >
              {WINDOW_LABELS[candidate]}
            </Button>
          ))}
        </fieldset>
      </div>
      {usageQuery.isPending ? (
        <SkeletonRegion label="Loading usage" className="mt-3">
          <SkeletonBlock className="h-20 w-full" />
        </SkeletonRegion>
      ) : null}
      {usageQuery.isError ? (
        <div className="mt-3">
          <QueryError error={usageQuery.error} onRetry={() => usageQuery.refetch()} />
        </div>
      ) : null}
      {usageQuery.data !== undefined ? (
        <UsageBody rollup={usageQuery.data} window={window} />
      ) : null}
    </Card>
  );
}
