-- Only versioned references and provider diagnostics. No object contents or signed storage URLs.
CREATE TABLE IF NOT EXISTS af_publish_asset (
  id uuid PRIMARY KEY,
  workspace_id uuid NOT NULL,
  view_id uuid NOT NULL,
  source jsonb NOT NULL,
  name text NOT NULL,
  kind text NOT NULL,
  format text NOT NULL,
  has_audio boolean,
  audit_token uuid UNIQUE,
  expires_at timestamptz,
  task_id text,
  request_id text,
  decision text,
  reason text,
  created_at timestamptz NOT NULL DEFAULT now(),
  updated_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS af_publish_asset_view ON af_publish_asset (workspace_id, view_id);
CREATE INDEX IF NOT EXISTS af_publish_asset_created ON af_publish_asset (created_at);
