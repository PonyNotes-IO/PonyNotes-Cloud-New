CREATE TABLE af_workbuddy_mcp_grant (
  id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
  user_uuid uuid NOT NULL REFERENCES auth.users(id) ON DELETE CASCADE,
  client_id text NOT NULL,
  redirect_uri text NOT NULL,
  challenge text NOT NULL,
  code_hash bytea UNIQUE,
  access_hash bytea UNIQUE,
  refresh_hash bytea UNIQUE,
  access_expires_at timestamptz,
  expires_at timestamptz NOT NULL
);

CREATE INDEX af_workbuddy_mcp_grant_user ON af_workbuddy_mcp_grant(user_uuid);
CREATE INDEX af_workbuddy_mcp_grant_expiry ON af_workbuddy_mcp_grant(expires_at);
