-- S-40 schema: credential scopes for API keys.
--
-- `scopes` is the key's tier: 'inference' (default for rows
-- predating this migration and for env-minted keys) reaches
-- only the /v1/* inference surface; 'admin' also reaches the
-- management API. Stored as text like `execution_mode` on
-- assignments; parse failures at the gateway boundary fall
-- back to least-privilege 'inference'.

ALTER TABLE api_keys ADD COLUMN scopes TEXT NOT NULL DEFAULT 'inference'
    CHECK (scopes IN ('inference', 'admin'));
