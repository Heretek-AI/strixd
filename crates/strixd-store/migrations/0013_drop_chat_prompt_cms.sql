-- #255: prune the out-of-scope persistent Chat and Prompt Library CMS.
-- Drop the child table (and its index) before the parent to respect
-- the foreign key; `IF EXISTS` keeps manual re-runs safe.
DROP INDEX IF EXISTS idx_chat_messages_chat_id;
DROP TABLE IF EXISTS chat_messages;
DROP TABLE IF EXISTS chats;
DROP TABLE IF EXISTS prompts;
