-- A snapshot is disposable. Keep only the identifiers and display fields needed for withdrawal history.
CREATE TABLE af_publish_revocation (
  id bigserial PRIMARY KEY,
  workspace_id uuid NOT NULL REFERENCES af_workspace(workspace_id) ON DELETE CASCADE,
  view_id uuid NOT NULL,
  publish_name text NOT NULL,
  published_by bigint NOT NULL,
  operator_uuid uuid,
  admin_name text,
  published_at timestamptz NOT NULL,
  revoked_at timestamptz NOT NULL,
  blob_bytes int NOT NULL
);
CREATE INDEX af_publish_revocation_time ON af_publish_revocation(revoked_at DESC, id DESC);

-- Admin withdrawal and moderation change the snapshot in place. Client removal is logged
-- explicitly by its DELETE statement: replacing a snapshot also uses DELETE.
CREATE FUNCTION af_log_share_offline() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  INSERT INTO af_publish_revocation(workspace_id,view_id,publish_name,published_by,
                                    admin_name,published_at,revoked_at,blob_bytes)
  VALUES (NEW.workspace_id, NEW.view_id, coalesce(nullif(btrim(NEW.metadata #>> '{view,name}'),''), NEW.publish_name),
          NEW.published_by, coalesce(NEW.metadata #>> '{adminRevoke,name}', '后台下架'),
          NEW.created_at, NEW.unpublished_at, octet_length(NEW.blob));
  RETURN NEW;
END $$;
CREATE TRIGGER af_share_offline AFTER UPDATE OF unpublished_at ON af_published_collab
  FOR EACH ROW WHEN (OLD.unpublished_at IS NULL AND NEW.unpublished_at IS NOT NULL)
  EXECUTE FUNCTION af_log_share_offline();

INSERT INTO af_publish_revocation(workspace_id,view_id,publish_name,published_by,
                                  admin_name,published_at,revoked_at,blob_bytes)
SELECT workspace_id,view_id,coalesce(nullif(btrim(metadata #>> '{view,name}'),''),publish_name),
       published_by,metadata #>> '{adminRevoke,name}',created_at,unpublished_at,octet_length(blob)
FROM af_published_collab WHERE unpublished_at IS NOT NULL;

-- Receipts expire after one day. Project only the latest attempt per view, never its body or assets.
CREATE TABLE af_publish_attempt (
  workspace_id uuid NOT NULL REFERENCES af_workspace(workspace_id) ON DELETE CASCADE,
  view_id uuid NOT NULL,
  job_id uuid NOT NULL,
  requester uuid NOT NULL,
  title text,
  status text NOT NULL,
  message text,
  started_at timestamptz NOT NULL,
  deadline timestamptz NOT NULL,
  updated_at timestamptz NOT NULL,
  PRIMARY KEY(workspace_id,view_id)
);
CREATE INDEX af_publish_attempt_job ON af_publish_attempt(job_id);

CREATE FUNCTION af_track_publish_attempt() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  IF TG_OP = 'INSERT' THEN
    INSERT INTO af_publish_attempt(workspace_id,view_id,job_id,requester,status,started_at,deadline,updated_at)
    SELECT DISTINCT NEW.workspace_id,v,NEW.job_id,NEW.requester,NEW.status,now(),NEW.deadline,now()
    FROM unnest(NEW.view_ids) v
    ON CONFLICT (workspace_id,view_id) DO UPDATE SET job_id=excluded.job_id, requester=excluded.requester,
      title=NULL, status=excluded.status, message=NULL, started_at=excluded.started_at,
      deadline=excluded.deadline, updated_at=excluded.updated_at;
  ELSE
    UPDATE af_publish_attempt SET status=CASE WHEN NEW.message LIKE '发布审核已取消%' THEN 'cancelled' ELSE NEW.status END,
      message=NEW.message, updated_at=clock_timestamp(), deadline=NEW.deadline WHERE job_id=NEW.job_id;
  END IF;
  RETURN NEW;
END $$;
CREATE TRIGGER af_publish_job_attempt AFTER INSERT OR UPDATE OF status,deadline ON af_publish_job
  FOR EACH ROW EXECUTE FUNCTION af_track_publish_attempt();

-- Legacy receipts have a 30 minute timeout plus one minute for finalization, no completion timestamp.
INSERT INTO af_publish_attempt(workspace_id,view_id,job_id,requester,status,message,started_at,deadline,updated_at)
SELECT DISTINCT ON (workspace_id,v) workspace_id,v,job_id,requester,
       CASE WHEN message LIKE '发布审核已取消%' THEN 'cancelled' ELSE status END,
       message,deadline - interval '31 minutes',deadline,deadline - interval '31 minutes'
FROM af_publish_job CROSS JOIN LATERAL unnest(view_ids) v
ORDER BY workspace_id,v,deadline DESC;
