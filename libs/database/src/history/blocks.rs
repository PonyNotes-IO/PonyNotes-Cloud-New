use crate::collab::BlockEdit;
use appflowy_proto::Rid;
use shared_entity::dto::history_dto::DocumentBlockEdit;
use sqlx::PgPool;
use uuid::Uuid;

pub async fn record_edits(
  pool: &PgPool,
  workspace_id: Uuid,
  windows: &[(Uuid, Rid, Rid)],
  edits: &[BlockEdit],
) -> Result<(), sqlx::Error> {
  if windows.is_empty() {
    return Ok(());
  }
  let mut ids = Vec::with_capacity(windows.len());
  let mut first_times = Vec::with_capacity(windows.len());
  let mut last_times = Vec::with_capacity(windows.len());
  let mut last_sequences = Vec::with_capacity(windows.len());
  for &(oid, first, last) in windows {
    ids.push(oid);
    first_times.push(first.timestamp as i64);
    last_times.push(last.timestamp as i64);
    last_sequences.push(i32::from(last.seq_no));
  }
  sqlx::query(
      "WITH retention AS (
         SELECT plan.version_history_days AS days FROM af_workspace w
         JOIN LATERAL (
           SELECT p.version_history_days FROM af_user_subscriptions s
           JOIN af_subscription_plans p ON p.id=s.plan_id
           WHERE s.uid=w.owner_uid AND s.status='active'
             AND s.start_date<=NOW() AND s.end_date>NOW()
           ORDER BY s.end_date DESC, s.id DESC LIMIT 1
         ) plan ON plan.version_history_days > 0
         WHERE w.workspace_id=$1 AND w.deleted_at IS NULL
       ), saved AS (
         INSERT INTO af_document_snapshot_activity
           (workspace_id,oid,edit_ms,edit_seq,editor_uid,block_type,block_ids,deleted,expires_at)
         SELECT $1,e.oid,e.edit_ms,e.edit_seq,u.uid,e.block_type,e.block_ids,e.deleted,
                to_timestamp(e.edit_ms / 1000.0)+make_interval(days=>retention.days)
         FROM jsonb_to_recordset($6) AS e(oid uuid,block_type text,block_ids text[],editor_uid bigint,edit_ms bigint,edit_seq integer,deleted boolean)
         JOIN af_user u ON u.uid=e.editor_uid CROSS JOIN retention
         WHERE e.oid=ANY($2) AND to_timestamp(e.edit_ms / 1000.0) > NOW() - make_interval(days=>retention.days)
         ORDER BY e.oid,e.edit_ms,e.edit_seq,e.block_type,e.deleted
         ON CONFLICT DO NOTHING
       )
       INSERT INTO af_document_version_pending AS pending
         (workspace_id, oid, first_edit_ms, last_edit_ms, last_edit_seq)
       SELECT $1, edit.oid, edit.first_ms, edit.last_ms, edit.last_seq
       FROM UNNEST($2::uuid[], $3::bigint[], $4::bigint[], $5::integer[])
         AS edit(oid, first_ms, last_ms, last_seq) CROSS JOIN retention
       ORDER BY edit.oid
       ON CONFLICT (workspace_id, oid) DO UPDATE
         SET first_edit_ms=LEAST(pending.first_edit_ms,
               GREATEST(pending.covered_edit_ms, EXCLUDED.first_edit_ms)),
             last_edit_ms=EXCLUDED.last_edit_ms,
             last_edit_seq=EXCLUDED.last_edit_seq
         WHERE (EXCLUDED.last_edit_ms, EXCLUDED.last_edit_seq) >
           (pending.covered_edit_ms, pending.covered_edit_seq)
           AND (pending.last_edit_ms IS NULL OR (EXCLUDED.last_edit_ms, EXCLUDED.last_edit_seq) >
                (pending.last_edit_ms, pending.last_edit_seq))",
    )
    .bind(workspace_id)
    .bind(&ids)
    .bind(&first_times)
    .bind(&last_times)
    .bind(&last_sequences)
    .bind(sqlx::types::Json(edits))
    .execute(pool)
    .await?;
  Ok(())
}

pub async fn list_edits(
  pool: &PgPool,
  workspace_id: Uuid,
  oid: Uuid,
  days: i32,
  snapshots: &[Uuid],
  include_current: bool,
  pending: &[BlockEdit],
) -> Result<Vec<DocumentBlockEdit>, sqlx::Error> {
  // Compute boundaries before filtering the page; otherwise the oldest visible version
  // would inherit edits from every preceding page.
  let rows: Vec<(String, String, String, String, String, i64, bool)> = sqlx::query_as(
    "WITH versions AS (
       SELECT snapshot_id,created_at,
              MAX(ARRAY[COALESCE(edit_ms, floor(extract(epoch FROM created_at)*1000)::bigint),
                        COALESCE(edit_seq,65535)::bigint])
                OVER (ORDER BY created_at,snapshot_id) AS covered
       FROM af_document_version
       WHERE workspace_id=$1 AND oid=$2 AND expires_at>NOW()
         AND created_at>=NOW()-make_interval(days=>$3)
     ), windows AS (
       SELECT snapshot_id, covered, lag(covered,1,ARRAY[0,0]::bigint[])
         OVER (ORDER BY created_at,snapshot_id) AS previous FROM versions
       UNION ALL
       SELECT NULL, ARRAY[9223372036854775807,65535], COALESCE(MAX(covered),ARRAY[0,0]::bigint[]) FROM versions
     ), activity AS (
       SELECT block_ids,block_type,editor_uid,edit_ms,edit_seq,deleted FROM af_document_snapshot_activity
       WHERE workspace_id=$1 AND oid=$2 AND expires_at>NOW()
       UNION ALL
       SELECT block_ids,block_type,editor_uid,edit_ms,edit_seq,deleted FROM jsonb_to_recordset($6)
         AS e(oid uuid,block_type text,block_ids text[],editor_uid bigint,edit_ms bigint,edit_seq integer,deleted boolean) WHERE e.oid=$2
     ), edits AS (
       SELECT block_id,'' AS block_type,editor_uid,edit_ms,edit_seq,deleted FROM af_document_block_edit
       WHERE workspace_id=$1 AND oid=$2 AND expires_at>NOW()
       UNION ALL
       SELECT COALESCE(anchor.id,''),a.block_type,a.editor_uid,a.edit_ms,a.edit_seq,a.deleted
       FROM activity a LEFT JOIN LATERAL unnest(a.block_ids) AS anchor(id) ON TRUE
     ), grouped AS (
       SELECT w.snapshot_id,e.block_id,e.block_type,e.editor_uid,e.deleted,MAX(ARRAY[e.edit_ms,e.edit_seq::bigint]) AS last_edit
       FROM windows w JOIN edits e ON (e.edit_ms,e.edit_seq)>(w.previous[1],w.previous[2])
         AND (e.edit_ms,e.edit_seq)<=(w.covered[1],w.covered[2])
       WHERE (w.snapshot_id=ANY($4) OR ($5 AND w.snapshot_id IS NULL))
         AND e.edit_ms>=extract(epoch FROM NOW()-make_interval(days=>$3))*1000
       GROUP BY w.snapshot_id,e.block_id,e.block_type,e.editor_uid,e.deleted
     )
     SELECT COALESCE(g.snapshot_id::text,''),g.block_id,g.block_type,COALESCE(u.name,''),
            COALESCE(u.metadata->>'icon_url',''),g.last_edit[1],g.deleted
     FROM grouped g LEFT JOIN af_user u ON u.uid=g.editor_uid
     ORDER BY g.last_edit DESC,g.block_type,g.block_id,g.editor_uid",
  )
  .bind(workspace_id)
  .bind(oid)
  .bind(days)
  .bind(snapshots)
  .bind(include_current)
  .bind(sqlx::types::Json(pending))
  .fetch_all(pool)
  .await?;
  Ok(
    rows
      .into_iter()
      .map(
        |(snapshot_id, block_id, block_type, editor_name, avatar_url, edited_at, deleted)| {
          DocumentBlockEdit {
            snapshot_id,
            block_id,
            block_type,
            editor_name,
            avatar_url,
            edited_at,
            deleted,
          }
        },
      )
      .collect(),
  )
}
