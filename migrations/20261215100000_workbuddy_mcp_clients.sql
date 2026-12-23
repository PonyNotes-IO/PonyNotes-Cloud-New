CREATE TABLE af_workbuddy_mcp_client (
  client_id text PRIMARY KEY,
  client_name text NOT NULL CHECK (client_name IN ('WorkBuddy Connector', 'CodeBuddy')),
  redirect_uris text[] NOT NULL,
  token_auth_method text NOT NULL CHECK (token_auth_method IN ('none', 'client_secret_basic', 'client_secret_post')),
  secret_hash bytea,
  CHECK ((token_auth_method = 'none') = (secret_hash IS NULL))
);
