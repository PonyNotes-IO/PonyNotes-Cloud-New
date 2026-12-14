CREATE TABLE af_workspace_builtin_agent_settings (
  workspace_id UUID NOT NULL REFERENCES af_workspace(workspace_id) ON DELETE CASCADE,
  builtin_id TEXT NOT NULL,
  private_uid BIGINT REFERENCES af_user(uid) ON DELETE CASCADE,
  settings JSONB NOT NULL,
  UNIQUE NULLS NOT DISTINCT (workspace_id, builtin_id, private_uid)
);

ALTER TABLE af_workspace_builtin_agent_settings ENABLE ROW LEVEL SECURITY;
