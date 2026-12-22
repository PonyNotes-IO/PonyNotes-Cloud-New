-- Shared with Web Desktop's published-note moderation console. Existing installations
-- may already have the table from sql/af_publish_audit.sql.
CREATE TABLE IF NOT EXISTS af_publish_audit (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    workspace_id uuid NOT NULL,
    view_id uuid NOT NULL,
    publish_name text,
    published_by bigint,
    audit_status varchar(20) NOT NULL DEFAULT 'pending',
    risk_level varchar(20) DEFAULT 'none',
    label varchar(128),
    reason text,
    content_excerpt text,
    action varchar(20) DEFAULT 'none',
    provider varchar(32),
    raw_response jsonb,
    audited_at timestamptz,
    operator varchar(64),
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now()
);
CREATE UNIQUE INDEX IF NOT EXISTS af_publish_audit_uk ON af_publish_audit (workspace_id, view_id);
CREATE INDEX IF NOT EXISTS af_publish_audit_status_idx ON af_publish_audit (audit_status);
CREATE INDEX IF NOT EXISTS af_publish_audit_publisher_idx ON af_publish_audit (published_by);
