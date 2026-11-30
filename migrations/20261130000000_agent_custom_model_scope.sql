ALTER TABLE af_agent_custom_models
  ADD COLUMN share_with_workspace BOOLEAN NOT NULL DEFAULT FALSE,
  ALTER COLUMN workspace_id DROP NOT NULL,
  DROP CONSTRAINT af_agent_custom_models_workspace_id_fkey,
  ADD FOREIGN KEY (workspace_id) REFERENCES af_workspace(workspace_id) ON DELETE SET NULL;

-- Preserve models already supplied by the current workspace owner.
UPDATE af_agent_custom_models m
SET share_with_workspace = TRUE
FROM af_workspace w
WHERE m.workspace_id = w.workspace_id AND m.creator_uid = w.owner_uid;
