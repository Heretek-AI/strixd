-- S-30 schema: per-Assignment request admission cap.
--
-- `max_inflight` bounds concurrent in-flight inference
-- requests for the Assignment's Slot (NULL = unlimited; the
-- gateway FIFO queue enforces it, never the worker lane).
-- Positive-only by CHECK; `Assignment::validate` rejects 0 at
-- the API/core edge with a clearer error.

ALTER TABLE assignments ADD COLUMN max_inflight INTEGER
    CHECK (max_inflight IS NULL OR max_inflight > 0);
