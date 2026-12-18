-- Keep only navigation targets with each activity summary. No document data
-- is stored here; the snapshot is still the unit of restore.
ALTER TABLE af_document_snapshot_activity
  ADD COLUMN block_ids TEXT[] NOT NULL DEFAULT '{}';

CREATE OR REPLACE FUNCTION compact_document_snapshot_activity() RETURNS trigger
LANGUAGE plpgsql AS $$
DECLARE
  prior BIGINT[];
BEGIN
  SELECT MAX(ARRAY[COALESCE(edit_ms,floor(extract(epoch FROM created_at)*1000)::BIGINT),
                   COALESCE(edit_seq,65535)::BIGINT]) INTO prior
    FROM af_document_version
    WHERE workspace_id=NEW.workspace_id AND oid=NEW.oid AND expires_at>NOW()
      AND (created_at,snapshot_id)<(NEW.created_at,NEW.snapshot_id);
  -- Merge anchors into the most recent action of each kind before pruning
  -- earlier actions. Only the just-saved stream window participates.
  WITH actions AS (
    SELECT ctid AS row_id,block_ids,
           first_value(ctid) OVER (
             PARTITION BY editor_uid,block_type,deleted ORDER BY edit_ms DESC,edit_seq DESC
           ) AS latest
    FROM af_document_snapshot_activity
    WHERE workspace_id=NEW.workspace_id AND oid=NEW.oid
      AND (edit_ms,edit_seq)>(COALESCE(prior[1],0),COALESCE(prior[2],0))
      AND (edit_ms,edit_seq)<=(COALESCE(NEW.edit_ms,floor(extract(epoch FROM NEW.created_at)*1000)::BIGINT),
                               COALESCE(NEW.edit_seq,65535))
  ), anchors AS (
    SELECT latest,array_agg(DISTINCT id ORDER BY id) AS ids
    FROM actions CROSS JOIN LATERAL unnest(block_ids) AS blocks(id)
    GROUP BY latest
  ), merged AS (
    UPDATE af_document_snapshot_activity a SET block_ids=b.ids
    FROM anchors b WHERE a.ctid=b.latest AND a.block_ids IS DISTINCT FROM b.ids
  )
  DELETE FROM af_document_snapshot_activity a USING actions b
  WHERE a.ctid=b.row_id AND b.row_id<>b.latest;
  RETURN NEW;
END;
$$;
