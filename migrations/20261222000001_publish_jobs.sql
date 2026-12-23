-- Only the receipt survives a worker restart, never the submitted document or its assets.
CREATE TABLE af_publish_job (
  job_id uuid PRIMARY KEY,
  workspace_id uuid NOT NULL REFERENCES af_workspace(workspace_id) ON DELETE CASCADE,
  requester uuid NOT NULL,
  deadline timestamptz NOT NULL,
  status text NOT NULL DEFAULT 'pending' CHECK (status IN ('pending', 'pass', 'failed')),
  message text
);

-- Publishing, renaming and withdrawing share a namespace and must not overtake each other.
CREATE UNIQUE INDEX af_publish_job_active ON af_publish_job(workspace_id) WHERE status = 'pending';
CREATE INDEX af_publish_job_deadline ON af_publish_job(deadline);
