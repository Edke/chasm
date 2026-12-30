-- Index prompts by session and action so per-session lookups (wake-up state,
-- latest prompt timestamp, session prompt checks) avoid scanning the table.
CREATE INDEX prompts_session_action ON prompts (session_id, action_id);
