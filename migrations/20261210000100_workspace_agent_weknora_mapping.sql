ALTER TABLE af_workspace_agent
  ADD COLUMN weknora_agent_id UUID,
  ADD COLUMN deleted_at TIMESTAMPTZ;

CREATE UNIQUE INDEX af_workspace_agent_weknora_id
  ON af_workspace_agent(weknora_agent_id) WHERE weknora_agent_id IS NOT NULL;
