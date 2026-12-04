CREATE TABLE af_weknora_note_sync_schedule (
  workspace_id uuid NOT NULL REFERENCES af_workspace(workspace_id) ON DELETE CASCADE,
  uid bigint NOT NULL REFERENCES af_user(uid) ON DELETE CASCADE,
  source_id uuid NOT NULL,
  interval_minutes integer NOT NULL CHECK (interval_minutes IN (30, 60, 360, 720, 1440)),
  due_at timestamptz NOT NULL,
  PRIMARY KEY (workspace_id, uid, source_id)
);
CREATE INDEX af_weknora_note_sync_schedule_due ON af_weknora_note_sync_schedule (due_at);
