-- S-37 schema: benchmark identity/outcome/provenance minimum.
--
-- Every post-S-37 row carries the workload it measured, the
-- engine build it ran on, the lane/device, an argv hash, the
-- host snapshot, a classified outcome, and whether token
-- figures came from the chars/4 heuristic. Pre-S-37 rows keep
-- NULLs (unknown provenance, never backfilled with guesses);
-- the verified gate (S-38) refuses their evidence shapes.
--
-- `workload_json` holds {kind, prompt_tokens, gen_tokens,
-- depth, sampler, concurrency, reps} plus per-rep raw TTFT and
-- medians; `host_json` holds {kernel, rocm_version,
-- total_memory_bytes, exclusive, user_count}.

ALTER TABLE benchmarks ADD COLUMN outcome TEXT NOT NULL DEFAULT 'unknown'
    CHECK (outcome IN ('ok', 'failed', 'oom', 'hang', 'skipped-contended', 'unknown'));
ALTER TABLE benchmarks ADD COLUMN heuristic INTEGER NOT NULL DEFAULT 0
    CHECK (heuristic IN (0, 1));
ALTER TABLE benchmarks ADD COLUMN workload_json TEXT;
ALTER TABLE benchmarks ADD COLUMN host_json TEXT;
ALTER TABLE benchmarks ADD COLUMN engine_digest TEXT;
ALTER TABLE benchmarks ADD COLUMN engine_build TEXT;
ALTER TABLE benchmarks ADD COLUMN lane TEXT;
ALTER TABLE benchmarks ADD COLUMN device TEXT;
ALTER TABLE benchmarks ADD COLUMN argv_hash TEXT;
ALTER TABLE benchmarks ADD COLUMN cell_key TEXT;

CREATE INDEX IF NOT EXISTS idx_benchmarks_cell_key ON benchmarks (cell_key);
CREATE INDEX IF NOT EXISTS idx_benchmarks_outcome ON benchmarks (outcome);
