-- Keep the source ID for recoverable cutover and raw-ID access checks.
ALTER TABLE af_workspace_agent ADD COLUMN service_agent_id UUID UNIQUE;
