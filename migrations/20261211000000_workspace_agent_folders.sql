CREATE TABLE af_workspace_agent_folder (
  id UUID PRIMARY KEY,
  workspace_id UUID NOT NULL REFERENCES af_workspace(workspace_id) ON DELETE CASCADE,
  private_uid BIGINT REFERENCES af_user(uid) ON DELETE CASCADE,
  name TEXT NOT NULL CHECK (length(name) BETWEEN 1 AND 100)
);
CREATE INDEX af_workspace_agent_folder_workspace ON af_workspace_agent_folder(workspace_id);
ALTER TABLE af_workspace_agent_folder ENABLE ROW LEVEL SECURITY;

ALTER TABLE af_workspace_agent
  ADD COLUMN folder_id UUID REFERENCES af_workspace_agent_folder(id) ON DELETE SET NULL;
