-- The document body lives only in af_document_version. Attribution keeps no
-- block identifiers, text or deltas. Stream positions separate adjacent saves.
CREATE TABLE af_document_snapshot_activity (
  workspace_id UUID NOT NULL REFERENCES af_workspace(workspace_id) ON DELETE CASCADE,
  oid UUID NOT NULL,
  edit_ms BIGINT NOT NULL,
  edit_seq INTEGER NOT NULL,
  editor_uid BIGINT REFERENCES af_user(uid) ON DELETE SET NULL,
  block_type TEXT NOT NULL CHECK (octet_length(block_type) <= 64),
  deleted BOOLEAN NOT NULL,
  expires_at TIMESTAMPTZ NOT NULL,
  PRIMARY KEY (workspace_id, oid, edit_ms, edit_seq, block_type, deleted)
);
CREATE INDEX af_document_snapshot_activity_expiry ON af_document_snapshot_activity(expires_at);

-- Coalesce only once the version's stream boundary is known. Edits arriving
-- during the save (even within the same millisecond) belong to the next one.
CREATE FUNCTION compact_document_snapshot_activity() RETURNS trigger
LANGUAGE plpgsql AS $$
DECLARE
  prior BIGINT[];
BEGIN
  SELECT MAX(ARRAY[COALESCE(edit_ms,floor(extract(epoch FROM created_at)*1000)::BIGINT),
                   COALESCE(edit_seq,65535)::BIGINT]) INTO prior
    FROM af_document_version
    WHERE workspace_id=NEW.workspace_id AND oid=NEW.oid AND expires_at>NOW()
      AND (created_at,snapshot_id)<(NEW.created_at,NEW.snapshot_id);

  WITH ranked AS (
    SELECT ctid, row_number() OVER (
      PARTITION BY editor_uid,block_type,deleted ORDER BY edit_ms DESC,edit_seq DESC
    ) AS position
    FROM af_document_snapshot_activity
    WHERE workspace_id=NEW.workspace_id AND oid=NEW.oid
      AND (edit_ms,edit_seq)>(COALESCE(prior[1],0),COALESCE(prior[2],0))
      AND (edit_ms,edit_seq)<=(COALESCE(NEW.edit_ms,floor(extract(epoch FROM NEW.created_at)*1000)::BIGINT),
                               COALESCE(NEW.edit_seq,65535))
  )
  DELETE FROM af_document_snapshot_activity a USING ranked r
  WHERE a.ctid=r.ctid AND r.position>1;
  RETURN NEW;
END;
$$;

CREATE TRIGGER document_snapshot_activity_saved AFTER INSERT ON af_document_version
FOR EACH ROW EXECUTE FUNCTION compact_document_snapshot_activity();
