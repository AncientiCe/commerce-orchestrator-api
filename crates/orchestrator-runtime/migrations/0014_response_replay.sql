CREATE TABLE IF NOT EXISTS response_replay (
  replay_key TEXT PRIMARY KEY,
  state JSONB NOT NULL,
  expires_at BIGINT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_response_replay_expires_at ON response_replay (expires_at);
