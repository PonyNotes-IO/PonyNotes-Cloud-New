-- A snapshot can finish writing after a later edit has already arrived.
ALTER TABLE af_document_version
  ADD COLUMN edit_ms BIGINT,
  ADD COLUMN edit_seq INTEGER;

-- Redis stream IDs make retries by either sync protocol idempotent. No note text is copied.
CREATE TABLE af_document_block_edit (
  workspace_id UUID NOT NULL REFERENCES af_workspace(workspace_id) ON DELETE CASCADE,
  oid UUID NOT NULL,
  edit_ms BIGINT NOT NULL,
  edit_seq INTEGER NOT NULL,
  block_id TEXT NOT NULL CHECK (octet_length(block_id) BETWEEN 1 AND 512),
  editor_uid BIGINT REFERENCES af_user(uid) ON DELETE SET NULL,
  expires_at TIMESTAMPTZ NOT NULL,
  deleted BOOLEAN NOT NULL DEFAULT FALSE,
  PRIMARY KEY (workspace_id, oid, edit_ms, edit_seq, block_id)
);
CREATE INDEX af_document_block_edit_expiry ON af_document_block_edit(expires_at);
