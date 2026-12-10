CREATE TABLE af_workspace_agent (
  id UUID PRIMARY KEY,
  workspace_id UUID NOT NULL REFERENCES af_workspace(workspace_id) ON DELETE CASCADE,
  uid BIGINT NOT NULL REFERENCES af_user(uid) ON DELETE CASCADE,
  visibility TEXT NOT NULL CHECK (visibility IN ('private', 'shared')),
  name TEXT NOT NULL CHECK (length(name) BETWEEN 1 AND 100),
  instructions TEXT NOT NULL CHECK (length(instructions) <= 4000)
);
CREATE INDEX af_workspace_agent_workspace ON af_workspace_agent(workspace_id);
ALTER TABLE af_workspace_agent ENABLE ROW LEVEL SECURITY;
