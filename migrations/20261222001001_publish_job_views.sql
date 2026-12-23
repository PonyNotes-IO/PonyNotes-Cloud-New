-- Jobs reserved by the old binary have no view IDs and cannot be resumed.
ALTER TABLE af_publish_job ADD COLUMN view_ids uuid[] NOT NULL DEFAULT '{}';
ALTER TABLE af_publish_job ALTER COLUMN view_ids DROP DEFAULT;
UPDATE af_publish_job
SET status = 'failed', message = '发布任务已中断，请重新发布'
WHERE status = 'pending';
DROP INDEX af_publish_job_active;
CREATE INDEX af_publish_job_pending_workspace ON af_publish_job(workspace_id) WHERE status = 'pending';
