-- M2 initial schema for strixd-store.
-- `sqlx` tracks applied migrations in its own bookkeeping table, so this
-- migration runs once; `IF NOT EXISTS` is belt-and-braces for manual reuse.
-- Text ids are `uuid` hex strings; timestamps are Unix epoch milliseconds
-- stored as `INTEGER`.

CREATE TABLE IF NOT EXISTS slots (
    id TEXT PRIMARY KEY,
    recipe_id TEXT NOT NULL,
    engine TEXT NOT NULL,
    state TEXT NOT NULL,
    pinned INTEGER NOT NULL DEFAULT 0 CHECK (pinned IN (0, 1)),
    estimated_ram_bytes INTEGER NOT NULL CHECK (estimated_ram_bytes >= 0),
    pid INTEGER CHECK (pid IS NULL OR pid > 0),
    last_used_at_unix_ms INTEGER NOT NULL,
    created_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS downloads (
    id TEXT PRIMARY KEY,
    recipe_id TEXT,
    source TEXT NOT NULL,
    dest_path TEXT NOT NULL,
    total_bytes INTEGER CHECK (total_bytes IS NULL OR total_bytes >= 0),
    downloaded_bytes INTEGER NOT NULL DEFAULT 0 CHECK (downloaded_bytes >= 0),
    sha256 TEXT,
    state TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS api_keys (
    id TEXT PRIMARY KEY,
    label TEXT NOT NULL DEFAULT '',
    key_hash TEXT NOT NULL UNIQUE,
    created_at_unix_ms INTEGER,
    disabled INTEGER NOT NULL DEFAULT 0 CHECK (disabled IN (0, 1))
);

CREATE TABLE IF NOT EXISTS chats (
    id TEXT PRIMARY KEY,
    title TEXT NOT NULL DEFAULT '',
    route_alias TEXT,
    recipe_id TEXT,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS chat_messages (
    id TEXT PRIMARY KEY,
    chat_id TEXT NOT NULL,
    role TEXT NOT NULL,
    content TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    FOREIGN KEY (chat_id) REFERENCES chats (id) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS prompts (
    id TEXT PRIMARY KEY,
    title TEXT NOT NULL,
    body TEXT NOT NULL,
    system_prompt TEXT,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS benchmarks (
    id TEXT PRIMARY KEY,
    recipe_id TEXT,
    route TEXT,
    engine TEXT NOT NULL,
    ttft_ms REAL,
    prefill_tok_s REAL,
    decode_tok_s REAL,
    peak_gtt_bytes INTEGER CHECK (peak_gtt_bytes IS NULL OR peak_gtt_bytes >= 0),
    peak_vram_bytes INTEGER CHECK (peak_vram_bytes IS NULL OR peak_vram_bytes >= 0),
    created_at INTEGER NOT NULL,
    notes TEXT,
    report_json TEXT
);

CREATE INDEX IF NOT EXISTS idx_slots_state ON slots (state);
CREATE INDEX IF NOT EXISTS idx_downloads_state ON downloads (state);
CREATE INDEX IF NOT EXISTS idx_chat_messages_chat_id ON chat_messages (chat_id);
CREATE INDEX IF NOT EXISTS idx_benchmarks_recipe_id ON benchmarks (recipe_id);
