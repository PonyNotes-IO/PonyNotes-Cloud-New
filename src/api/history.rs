use crate::biz::authentication::jwt::UserUuid;
use crate::biz::subscription::ops::get_user_resource_limit_status;
use crate::state::AppState;
use access_control::act::Action;
use actix_web::{web, HttpResponse};
use app_error::AppError;
use collab::core::collab::{default_client_id, CollabOptions};
use collab::core::origin::CollabOrigin;
use collab::preclude::Collab;
use collab_document::{blocks::DocumentData, document::Document};
use futures::TryStreamExt;
use serde::Deserialize;
use shared_entity::dto::history_dto::{
  DocumentVersionData, DocumentVersionList, DocumentVersionMeta,
};
use shared_entity::response::{AppResponse, JsonAppResponse};
use std::collections::HashSet;
use uuid::Uuid;

mod automatic;
mod index;
pub use automatic::run_automatic_versions;
pub use index::index;

pub const MAX_VERSION_BYTES: usize = 5 * 1024 * 1024;
const PAGE_SIZE: i64 = 50;

fn validate_document(data: &DocumentData) -> Result<(), AppError> {
  let invalid = || AppError::InvalidRequest("invalid document block tree".into());
  let root = data.blocks.get(&data.page_id).ok_or_else(invalid)?;
  if root.ty != "page" || root.id != data.page_id {
    return Err(invalid());
  }
  let mut visited = HashSet::new();
  let mut pending = vec![(data.page_id.as_str(), 0)];
  while let Some((id, depth)) = pending.pop() {
    if depth > 256 || !visited.insert(id) {
      return Err(invalid());
    }
    let block = data.blocks.get(id).ok_or_else(invalid)?;
    if block.id != id {
      return Err(invalid());
    }
    if let Some(children) = data.meta.children_map.get(&block.children) {
      for child in children {
        let child_block = data.blocks.get(child).ok_or_else(invalid)?;
        if child_block.parent != id {
          return Err(invalid());
        }
        pending.push((child.as_str(), depth + 1));
      }
    }
  }
  Ok(())
}

// Tree order and content matter; block, children-map and external-text IDs do not.
fn version_content(data: &DocumentData) -> Result<serde_json::Value, AppError> {
  fn node(data: &DocumentData, id: &str, depth: usize) -> Result<serde_json::Value, AppError> {
    if depth > 256 {
      return Err(AppError::InvalidRequest(
        "invalid document block tree".into(),
      ));
    }
    let block = data
      .blocks
      .get(id)
      .ok_or_else(|| AppError::InvalidRequest("missing document block".into()))?;
    let mut attributes = serde_json::to_value(&block.data)?;
    if block.external_type.as_deref() == Some("text") {
      if let Some(text) = block
        .external_id
        .as_ref()
        .and_then(|id| data.meta.text_map.as_ref()?.get(id))
      {
        attributes["delta"] = serde_json::from_str(text)?;
      }
    }
    // Adjacent equal-format text runs may have different CRDT segmentation.
    if let Some(delta) = attributes.get_mut("delta").and_then(|v| v.as_array_mut()) {
      let mut normalized: Vec<serde_json::Value> = Vec::new();
      for mut op in std::mem::take(delta) {
        if op
          .get("attributes")
          .is_some_and(|v| v.is_null() || v.as_object().is_some_and(|m| m.is_empty()))
        {
          op.as_object_mut().unwrap().remove("attributes");
        }
        if op.get("insert").and_then(|v| v.as_str()) == Some("") {
          continue;
        }
        if let Some(last) = normalized.last_mut() {
          if last.get("attributes") == op.get("attributes") {
            if let (Some(a), Some(b)) = (
              last.get("insert").and_then(|v| v.as_str()),
              op.get("insert").and_then(|v| v.as_str()),
            ) {
              last["insert"] = serde_json::Value::String(format!("{a}{b}"));
              continue;
            }
          }
        }
        normalized.push(op);
      }
      *delta = normalized;
    }
    let children = data
      .meta
      .children_map
      .get(&block.children)
      .into_iter()
      .flatten()
      .map(|child| node(data, child, depth + 1))
      .collect::<Result<Vec<_>, _>>()?;
    // Non-text external identities can reference separately stored resources.
    let external = match block.external_type.as_deref() {
      None | Some("") | Some("text") => None,
      _ => Some((&block.external_type, &block.external_id)),
    };
    Ok(
      serde_json::json!({"type": block.ty, "data": attributes, "external": external, "children": children}),
    )
  }
  node(data, &data.page_id, 0)
}

async fn find_existing_version(
  tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
  target: &VersionTarget,
  content: &serde_json::Value,
  latest_only: bool,
) -> Result<Option<(Uuid, i64, String)>, AppError> {
  let mut rows = sqlx::query_as::<_, (Uuid, i64, Vec<u8>, String)>(
    "SELECT snapshot_id, (EXTRACT(EPOCH FROM created_at)*1000)::BIGINT, document, COALESCE(source, '')
     FROM af_document_version WHERE workspace_id=$1 AND oid=$2
       AND expires_at>clock_timestamp() AND created_at>=clock_timestamp()-make_interval(days=>$3)
     ORDER BY created_at DESC, snapshot_id DESC LIMIT $4",
  )
  .bind(target.workspace)
  .bind(target.oid)
  .bind(target.days)
  .bind(latest_only.then_some(1_i64))
  .fetch(&mut **tx);
  while let Some((id, created_at, bytes, source)) = rows.try_next().await? {
    let stored: DocumentData = serde_json::from_slice(&bytes)?;
    if version_content(&stored)? == *content {
      return Ok(Some((id, created_at, source)));
    }
  }
  Ok(None)
}

#[derive(Default, Deserialize)]
pub struct HistoryQuery {
  #[serde(default)]
  offset: u32,
}

#[derive(Deserialize)]
pub struct SaveQuery {
  #[serde(default)]
  restore_backup: bool,
}

struct VersionTarget {
  workspace: Uuid,
  oid: Uuid,
  owner: i64,
  days: i32,
}

async fn version_target(
  state: &AppState,
  workspace: Uuid,
  oid: Uuid,
) -> Result<Option<VersionTarget>, AppError> {
  let row = sqlx::query_as::<_, (i64, i32)>(
    "SELECT w.owner_uid, COALESCE(plan.version_history_days, 0) FROM af_workspace w
     JOIN af_collab c ON c.workspace_id=w.workspace_id
     LEFT JOIN LATERAL (
       SELECT p.version_history_days FROM af_user_subscriptions s
       JOIN af_subscription_plans p ON p.id=s.plan_id
       WHERE s.uid=w.owner_uid AND s.status='active'
         AND s.start_date<=NOW() AND s.end_date>NOW()
       ORDER BY s.end_date DESC, s.id DESC LIMIT 1
     ) plan ON TRUE
     WHERE w.workspace_id=$1 AND c.oid=$2 AND c.partition_key=0
       AND w.deleted_at IS NULL AND c.deleted_at IS NULL",
  )
  .bind(workspace)
  .bind(oid)
  .fetch_optional(&state.pg_pool)
  .await?;
  Ok(row.map(|(owner, days)| VersionTarget {
    workspace,
    oid,
    owner,
    days,
  }))
}

// Match the document's workspace before consulting object-scoped permission caches.
async fn authorize(
  state: &AppState,
  user: &Uuid,
  workspace: Uuid,
  oid: Uuid,
) -> Result<(i64, VersionTarget), AppError> {
  let uid = state.user_cache.get_user_uid(user).await?;
  let target = version_target(state, workspace, oid)
    .await?
    .ok_or(AppError::NotEnoughPermissions)?;
  state
    .collab_access_control
    .enforce_action(&workspace, &uid, &oid, Action::Write)
    .await?;
  if target.days <= 0 {
    return Err(AppError::PlanLimitExceeded(
      "version_history_unavailable".into(),
    ));
  }
  Ok((uid, target))
}

fn permission_error(error: AppError) -> actix_web::Error {
  let status = if matches!(
    error,
    AppError::NotEnoughPermissions | AppError::PlanLimitExceeded(_)
  ) {
    actix_web::http::StatusCode::FORBIDDEN
  } else if matches!(error, AppError::InvalidRequest(_)) {
    actix_web::http::StatusCode::BAD_REQUEST
  } else if matches!(error, AppError::RecordNotFound(_)) {
    actix_web::http::StatusCode::NOT_FOUND
  } else {
    actix_web::http::StatusCode::INTERNAL_SERVER_ERROR
  };
  actix_web::error::InternalError::from_response(
    "document history",
    HttpResponse::build(status).json(AppResponse::<()>::from(error)),
  )
  .into()
}

pub async fn list(
  user: UserUuid,
  state: web::Data<AppState>,
  path: web::Path<(Uuid, Uuid)>,
  query: web::Query<HistoryQuery>,
) -> actix_web::Result<JsonAppResponse<DocumentVersionList>> {
  let (workspace, oid) = path.into_inner();
  let (_, target) = authorize(&state, &user, workspace, oid)
    .await
    .map_err(permission_error)?;
  let days = target.days;
  let rows: Vec<(Uuid, i64, String, String)> = sqlx::query_as(
    "SELECT v.snapshot_id, (EXTRACT(EPOCH FROM v.created_at)*1000)::BIGINT,
            COALESCE(v.source, ''), COALESCE(u.name, '')
     FROM af_document_version v LEFT JOIN af_user u ON u.uid=v.created_by
     WHERE v.workspace_id=$1 AND v.oid=$2 AND v.expires_at>NOW()
       AND v.created_at>=NOW()-make_interval(days=>$3)
     ORDER BY v.created_at DESC, v.snapshot_id DESC LIMIT $4 OFFSET $5",
  )
  .bind(workspace)
  .bind(oid)
  .bind(days)
  .bind(PAGE_SIZE + 1)
  .bind(i64::from(query.offset))
  .fetch_all(&state.pg_pool)
  .await
  .map_err(AppError::from)
  .map_err(permission_error)?;
  let has_more = rows.len() > PAGE_SIZE as usize;
  let snapshots: Vec<_> = rows
    .iter()
    .take(PAGE_SIZE as usize)
    .map(|row| row.0)
    .collect();
  let pending = if query.offset == 0 {
    match state
      .collab_cache
      .pending_block_edits(&workspace, oid)
      .await
    {
      Ok(edits) => edits,
      Err(err) => {
        tracing::warn!(%err, %oid, "only persisted document edit metadata is available");
        vec![]
      },
    }
  } else {
    vec![]
  };
  let block_edits = database::history::blocks::list_edits(
    &state.pg_pool,
    workspace,
    oid,
    days,
    &snapshots,
    query.offset == 0,
    &pending,
  )
  .await
  .map_err(AppError::from)
  .map_err(permission_error)?;
  let storage_limited = sqlx::query_scalar::<_, bool>(
    "SELECT storage_limited FROM af_document_version_pending WHERE workspace_id=$1 AND oid=$2",
  )
  .bind(workspace)
  .bind(oid)
  .fetch_optional(&state.pg_pool)
  .await
  .map_err(AppError::from)
  .map_err(permission_error)?
  .unwrap_or(false);
  let items = rows
    .into_iter()
    .take(PAGE_SIZE as usize)
    .map(|(id, created_at, source, saved_by)| DocumentVersionMeta {
      snapshot_id: id.to_string(),
      object_id: oid.to_string(),
      created_at,
      reused: false,
      source,
      saved_by,
    })
    .collect();
  Ok(
    AppResponse::Ok()
      .with_data(DocumentVersionList {
        items,
        has_more,
        retention_days: days,
        storage_limited,
        block_edits,
      })
      .into(),
  )
}

pub async fn get(
  user: UserUuid,
  state: web::Data<AppState>,
  path: web::Path<(Uuid, Uuid, Uuid)>,
) -> actix_web::Result<JsonAppResponse<DocumentVersionData>> {
  let (workspace, oid, id) = path.into_inner();
  let (_, target) = authorize(&state, &user, workspace, oid)
    .await
    .map_err(permission_error)?;
  let bytes: Option<Vec<u8>> = sqlx::query_scalar(
    "SELECT document FROM af_document_version WHERE workspace_id=$1 AND oid=$2 AND snapshot_id=$3
     AND expires_at>NOW() AND created_at>=NOW()-make_interval(days=>$4)",
  )
  .bind(workspace)
  .bind(oid)
  .bind(id)
  .bind(target.days)
  .fetch_optional(&state.pg_pool)
  .await
  .map_err(AppError::from)
  .map_err(permission_error)?;
  let bytes = bytes.ok_or_else(|| {
    permission_error(AppError::RecordNotFound(
      "version expired or missing".into(),
    ))
  })?;
  let document = serde_json::from_slice(&bytes)
    .map_err(AppError::from)
    .map_err(permission_error)?;
  Ok(
    AppResponse::Ok()
      .with_data(DocumentVersionData { document })
      .into(),
  )
}

pub async fn save(
  user: UserUuid,
  state: web::Data<AppState>,
  path: web::Path<(Uuid, Uuid)>,
  query: web::Query<SaveQuery>,
  body: web::Json<DocumentVersionData>,
) -> actix_web::Result<JsonAppResponse<DocumentVersionMeta>> {
  let (workspace, oid) = path.into_inner();
  let (uid, target) = authorize(&state, &user, workspace, oid)
    .await
    .map_err(permission_error)?;
  let document: DocumentData = serde_json::from_value(body.into_inner().document)
    .map_err(|e| permission_error(AppError::InvalidRequest(e.to_string())))?;
  let source = if query.restore_backup {
    "restore_backup"
  } else {
    "manual"
  };
  let coverage = if !query.restore_backup {
    let local = version_content(&document).map_err(permission_error)?;
    match state
      .collab_cache
      .get_document_history_state(&workspace, oid)
      .await
    {
      Ok((rid, encoded)) => automatic::decode_document(oid, encoded)
        .await
        .ok()
        .and_then(|remote| version_content(&remote).ok())
        .filter(|remote| *remote == local)
        .map(|_| rid),
      Err(_) => None,
    }
  } else {
    None
  };
  let mut tx = state
    .pg_pool
    .begin()
    .await
    .map_err(AppError::from)
    .map_err(permission_error)?;
  if coverage.is_some() {
    // Match the worker's lock order before taking the owner quota lock.
    sqlx::query(
      "INSERT INTO af_document_version_pending (workspace_id, oid)
       VALUES ($1, $2) ON CONFLICT (workspace_id, oid) DO NOTHING",
    )
    .bind(workspace)
    .bind(oid)
    .execute(&mut *tx)
    .await
    .map_err(AppError::from)
    .map_err(permission_error)?;
    sqlx::query(
      "SELECT 1 FROM af_document_version_pending WHERE workspace_id=$1 AND oid=$2 FOR UPDATE",
    )
    .bind(workspace)
    .bind(oid)
    .execute(&mut *tx)
    .await
    .map_err(AppError::from)
    .map_err(permission_error)?;
  }
  let version = write_version(
    &state,
    &mut tx,
    &target,
    Some(uid),
    document,
    source,
    coverage,
  )
  .await
  .map_err(permission_error)?;
  if let Some(rid) = coverage {
    let latest_id = sqlx::query_scalar::<_, Uuid>(
      "SELECT snapshot_id FROM af_document_version
       WHERE workspace_id=$1 AND oid=$2 AND expires_at>NOW()
         AND created_at>=NOW()-make_interval(days=>$3)
       ORDER BY created_at DESC,snapshot_id DESC LIMIT 1",
    )
    .bind(workspace)
    .bind(oid)
    .bind(target.days)
    .fetch_optional(&mut *tx)
    .await
    .map_err(AppError::from)
    .map_err(permission_error)?;
    if latest_id.is_some_and(|id| id.to_string() == version.snapshot_id) {
      automatic::mark_covered(&mut tx, workspace, oid, rid)
        .await
        .map_err(permission_error)?;
    }
  }
  tx.commit()
    .await
    .map_err(AppError::from)
    .map_err(permission_error)?;
  Ok(AppResponse::Ok().with_data(version).into())
}

async fn write_version(
  state: &AppState,
  tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
  target: &VersionTarget,
  uid: Option<i64>,
  document: DocumentData,
  source: &str,
  coverage: Option<appflowy_proto::Rid>,
) -> Result<DocumentVersionMeta, AppError> {
  let VersionTarget {
    workspace,
    oid,
    owner,
    days,
  } = *target;
  validate_document(&document)?;
  let bytes = serde_json::to_vec(&document).map_err(AppError::from)?;
  if bytes.len() > MAX_VERSION_BYTES {
    return Err(AppError::InvalidRequest("version exceeds 5 MiB".into()));
  }
  let content = version_content(&document)?;
  // Validate in an isolated document; history requests never open or mutate the live collab.
  tokio::task::spawn_blocking(move || {
    let collab = Collab::new_with_options(
      CollabOrigin::Empty,
      CollabOptions::new(oid.to_string(), default_client_id()),
    )
    .map_err(|e| AppError::InvalidRequest(e.to_string()))?;
    Document::create_with_data(collab, document)
      .map_err(|e| AppError::InvalidRequest(e.to_string()))?;
    Ok::<_, AppError>(())
  })
  .await
  .map_err(|e| AppError::Internal(e.into()))??;
  let resource = get_user_resource_limit_status(&state.pg_pool, owner).await?;
  let limit = (resource.storage_limit_mb * 1024.0 * 1024.0) as i64;
  // Serialize version writes across all workspaces billed to this owner.
  sqlx::query("SELECT pg_advisory_xact_lock($1)")
    .bind(owner)
    .execute(&mut **tx)
    .await?;
  if let Some((id, created_at, existing_source)) =
    find_existing_version(tx, target, &content, source == "automatic").await?
  {
    return Ok(DocumentVersionMeta {
      snapshot_id: id.to_string(),
      object_id: oid.to_string(),
      created_at,
      reused: true,
      source: existing_source,
      saved_by: String::new(),
    });
  }
  let used = database::subscription::get_user_total_usage_bytes(&mut **tx, owner).await?;
  if used.saturating_add(bytes.len() as i64) > limit {
    return Err(AppError::PlanLimitExceeded("cloud_storage_full".into()));
  }
  let (id, created_at): (Uuid, i64) = sqlx::query_as(
    "INSERT INTO af_document_version(workspace_id,oid,created_by,document,expires_at,source,edit_ms,edit_seq)
     VALUES($1,$2,$3,$4,NOW()+make_interval(days=>$5),$6,$7,$8)
     RETURNING snapshot_id,(EXTRACT(EPOCH FROM created_at)*1000)::BIGINT",
  )
  .bind(workspace)
  .bind(oid)
  .bind(uid)
  .bind(bytes)
  .bind(days)
  .bind(source)
  .bind(coverage.map(|rid| rid.timestamp as i64))
  .bind(coverage.map(|rid| i32::from(rid.seq_no)))
  .fetch_one(&mut **tx)
  .await?;
  Ok(DocumentVersionMeta {
    snapshot_id: id.to_string(),
    object_id: oid.to_string(),
    created_at,
    reused: false,
    source: source.to_owned(),
    saved_by: String::new(),
  })
}

#[cfg(test)]
mod tests {
  use super::*;
  use collab_document::document_data::default_document_data;

  #[tokio::test]
  #[ignore = "requires a disposable TEST_DATABASE_URL ending in /block_history_test"]
  async fn block_history_matches_version_windows_and_workspace_retention() -> anyhow::Result<()> {
    use appflowy_proto::Rid;
    use database::{
      collab::BlockEdit,
      history::blocks::{list_edits, record_edits},
    };
    let url = std::env::var("TEST_DATABASE_URL")?;
    assert!(url.ends_with("/block_history_test"));
    let pool = sqlx::postgres::PgPoolOptions::new()
      .max_connections(1)
      .connect(&url)
      .await?;
    sqlx::raw_sql(r#"
      CREATE TEMP TABLE af_user(uid bigint PRIMARY KEY, name text, metadata jsonb);
      CREATE TEMP TABLE af_workspace(workspace_id uuid PRIMARY KEY, owner_uid bigint, deleted_at timestamptz);
      CREATE TEMP TABLE af_subscription_plans(id int, version_history_days integer, plan_code text);
      CREATE TEMP TABLE af_user_subscriptions(id int, uid bigint, plan_id int, status text, start_date timestamptz, end_date timestamptz);
      CREATE TEMP TABLE af_document_version(snapshot_id uuid, workspace_id uuid, oid uuid, created_at timestamptz, expires_at timestamptz,
        edit_ms bigint, edit_seq integer);
      CREATE TEMP TABLE af_document_version_pending(workspace_id uuid, oid uuid, first_edit_ms bigint, last_edit_ms bigint,
        last_edit_seq int, covered_edit_ms bigint DEFAULT 0, covered_edit_seq int DEFAULT 0, PRIMARY KEY(workspace_id,oid));
      CREATE TEMP TABLE af_document_block_edit(workspace_id uuid, oid uuid, edit_ms bigint, edit_seq int, block_id text,
        editor_uid bigint, expires_at timestamptz, deleted boolean NOT NULL, PRIMARY KEY(workspace_id,oid,edit_ms,edit_seq,block_id));
      CREATE TEMP TABLE af_document_snapshot_activity(workspace_id uuid, oid uuid, edit_ms bigint, edit_seq int,
        editor_uid bigint, block_type text, deleted boolean, expires_at timestamptz, block_ids text[] NOT NULL,
        PRIMARY KEY(workspace_id,oid,edit_ms,edit_seq,block_type,deleted));
      INSERT INTO af_user VALUES(1,'Alpha','{}'), (2,'Beta','{"icon_url":"https://example.org/b.png"}');
      INSERT INTO af_subscription_plans VALUES(1,7,'standard');
      INSERT INTO af_user_subscriptions VALUES(1,1,1,'active',NOW()-INTERVAL '1 day',NOW()+INTERVAL '1 day');
    "#).execute(&pool).await?;
    let (workspace, other, oid) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
    let now = chrono::Utc::now().timestamp_millis();
    sqlx::query("INSERT INTO af_workspace VALUES($1,1,NULL),($2,2,NULL)")
      .bind(workspace)
      .bind(other)
      .execute(&pool)
      .await?;
    sqlx::query("INSERT INTO af_document_version SELECT id,$1,$2,to_timestamp(ms/1000.0),NOW()+INTERVAL '7 days'
                 FROM unnest($3::uuid[], $4::bigint[]) AS s(id,ms)")
      .bind(workspace).bind(oid).bind([first,second]).bind([now-3000,now-1000]).execute(&pool).await?;
    let edit = |kind: &str, editor_uid, offset| BlockEdit {
      oid,
      block_ids: vec![format!("anchor-{editor_uid}")],
      block_type: kind.into(),
      editor_uid,
      edit_ms: now - offset,
      deleted: false,
      edit_seq: 0,
    };
    let events = [
      edit("paragraph", 1, 4000),
      edit("body", 2, 2500),
      edit("body", 2, 2300),
      edit("body", 1, 2000),
      edit("expired", 2, 8 * 86400000),
    ];
    let windows = [(
      oid,
      Rid::new((now - 4000) as u64, 0),
      Rid::new((now - 2000) as u64, 0),
    )];
    for ws in [workspace, workspace, other] {
      record_edits(&pool, ws, &windows, &events).await?;
    }
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM af_document_snapshot_activity")
      .fetch_one(&pool)
      .await?;
    // Late activity can arrive after the save. Listing still groups it by snapshot.
    assert_eq!(count, 4);
    let pending = [edit("body", 2, 2300), edit("unsaved", 1, 500)];
    let page = list_edits(&pool, workspace, oid, 7, &[second], true, &pending).await?;
    assert_eq!(page.len(), 3);
    assert!(page[0].snapshot_id.is_empty());
    assert_eq!(page[0].block_type, "unsaved");
    assert_eq!(page[0].block_id, "anchor-1");
    assert_eq!(page[2].block_id, "anchor-2");
    let mut paste = edit("body", 2, 2200);
    paste.block_ids.push("second-paragraph".into());
    let changes = list_edits(&pool, workspace, oid, 7, &[second], false, &[paste]).await?;
    let beta: Vec<_> = changes
      .iter()
      .filter(|e| e.editor_name == "Beta")
      .map(|e| e.block_id.as_str())
      .collect();
    assert_eq!(beta, ["anchor-2", "second-paragraph"]);
    assert_eq!(page[1].editor_name, "Alpha");
    assert_eq!(page[2].editor_name, "Beta");
    assert_eq!(page[2].edited_at, now - 2300);
    assert!(page[2].avatar_url.ends_with("b.png"));
    assert_eq!(page[2].snapshot_id, second.to_string());
    let mut deletion = edit("body", 1, 2000);
    deletion.edit_seq = 1;
    deletion.deleted = true;
    let actions = list_edits(&pool, workspace, oid, 7, &[second], false, &[deletion]).await?;
    assert_eq!(
      actions
        .iter()
        .map(|e| (e.editor_name.as_str(), e.deleted))
        .collect::<Vec<_>>(),
      vec![("Alpha", true), ("Alpha", false), ("Beta", false)]
    );
    let earlier = list_edits(&pool, workspace, oid, 7, &[first], false, &[]).await?;
    assert_eq!(earlier.len(), 1);
    assert_eq!(earlier[0].block_type, "paragraph");
    assert_eq!(earlier[0].edited_at, now - 4000);
    // Two edits arrived in the same millisecond; the second wasn't in the saved document.
    sqlx::query("UPDATE af_document_version SET edit_ms=$1, edit_seq=0 WHERE snapshot_id=$2")
      .bind(now - 2000)
      .bind(second)
      .execute(&pool)
      .await?;
    let mut later = edit("arrived during save", 1, 2000);
    later.edit_seq = 1;
    let tail = list_edits(&pool, workspace, oid, 7, &[second], true, &[later]).await?;
    assert_eq!(tail.len(), 3);
    assert!(tail
      .iter()
      .any(|e| e.block_type == "arrived during save" && e.snapshot_id.is_empty()));
    assert!(tail
      .iter()
      .any(|e| e.editor_name == "Alpha" && e.snapshot_id == second.to_string()));
    assert!(
      list_edits(&pool, other, oid, 7, &[first, second], true, &[])
        .await?
        .is_empty()
    );
    Ok(())
  }

  fn example() -> DocumentData {
    serde_json::from_value(serde_json::json!({
      "page_id": "root", "blocks": {
        "root": {"id":"root", "ty":"page", "parent":"", "children":"root-children", "data":{}},
        "paragraph": {"id":"paragraph", "ty":"paragraph", "parent":"root", "children":"paragraph-children", "external_id":"text", "external_type":"text", "data":{}}
      }, "meta": {"children_map":{"root-children":["paragraph"], "paragraph-children":[]},
        "text_map":{"text":"[{\"insert\":\"hello\"}]"}}
    })).unwrap()
  }

  #[test]
  fn identical_content_ignores_internal_ids_and_unused_maps() {
    let first = example();
    let renamed = serde_json::to_string(&first)
      .unwrap()
      .replace("root", "new-root")
      .replace("paragraph", "new-block")
      .replace("text", "new-text");
    // The block type and external type are content, not IDs.
    let renamed = renamed
      .replace("\"ty\":\"new-block\"", "\"ty\":\"paragraph\"")
      .replace(
        "\"external_type\":\"new-text\"",
        "\"external_type\":\"text\"",
      )
      .replace("\"new-text_map\"", "\"text_map\"");
    let mut second: DocumentData = serde_json::from_str(&renamed).unwrap();
    second
      .meta
      .text_map
      .as_mut()
      .unwrap()
      .insert("unused".into(), "[]".into());
    assert_eq!(
      version_content(&first).unwrap(),
      version_content(&second).unwrap()
    );
  }

  #[test]
  fn identical_text_runs_ignore_crdt_segmentation() {
    let first = example();
    let mut second = example();
    second.meta.text_map.as_mut().unwrap().insert(
      "text".into(),
      r#"[{"insert":"he","attributes":{}},{"insert":"llo"},{"insert":""}]"#.into(),
    );
    assert_eq!(
      version_content(&first).unwrap(),
      version_content(&second).unwrap()
    );
  }

  #[test]
  fn inline_and_external_text_have_the_same_content() {
    let external = example();
    let mut inline = example();
    let block = inline.blocks.get_mut("paragraph").unwrap();
    block.external_id = None;
    block.external_type = None;
    block
      .data
      .insert("delta".into(), serde_json::json!([{"insert":"hello"}]));
    assert_eq!(
      version_content(&external).unwrap(),
      version_content(&inline).unwrap()
    );
  }

  #[test]
  fn text_format_type_and_resource_changes_are_distinct() {
    let first = example();
    for delta in [
      r#"[{"insert":"changed"}]"#,
      r#"[{"insert":"hello","attributes":{"bold":true}}]"#,
    ] {
      let mut changed = example();
      changed
        .meta
        .text_map
        .as_mut()
        .unwrap()
        .insert("text".into(), delta.into());
      assert_ne!(
        version_content(&first).unwrap(),
        version_content(&changed).unwrap()
      );
    }
    let mut changed = example();
    changed.blocks.get_mut("paragraph").unwrap().ty = "heading".into();
    assert_ne!(
      version_content(&first).unwrap(),
      version_content(&changed).unwrap()
    );
    let mut first = example();
    first
      .blocks
      .get_mut("paragraph")
      .unwrap()
      .data
      .insert("url".into(), serde_json::json!("image-a.png"));
    let mut changed = first.clone();
    changed
      .blocks
      .get_mut("paragraph")
      .unwrap()
      .data
      .insert("url".into(), serde_json::json!("image-b.png"));
    assert_ne!(
      version_content(&first).unwrap(),
      version_content(&changed).unwrap()
    );
  }

  #[test]
  fn rejects_missing_root_and_cycles_before_storage() {
    let id = Uuid::new_v4().to_string();
    let mut data = default_document_data(&id);
    assert!(validate_document(&data).is_ok());
    let root_id = data.page_id.clone();
    let children = data.blocks[&root_id].children.clone();
    data.blocks.get_mut(&root_id).unwrap().parent = root_id.clone();
    data
      .meta
      .children_map
      .insert(children, vec![root_id.clone()]);
    assert!(validate_document(&data).is_err());
    data.blocks.remove(&root_id);
    assert!(validate_document(&data).is_err());
  }
}
