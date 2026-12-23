use super::{AppError, AppResponse, AppState, Data, Json, Payload, UserUuid, Uuid};
use actix_web::web;
use database::publish::lock_publication;
use database_entity::dto::{PublishCollabItem, PublishCollabMetadata};
use serde::Serialize;
use serde_json::Value;
use sqlx::PgPool;
use std::{future::Future, time::Duration};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::{Semaphore, SemaphorePermit};
use tokio::time::{timeout, timeout_at, Instant};
use tokio_stream::StreamExt;
use tokio_util::io::StreamReader;

const TIMEOUT: Duration = Duration::from_secs(30 * 60);
const EXPIRED: &str = "发布审核超时或任务已中断，请重新发布";
static PUBLISH_SLOTS: Semaphore = Semaphore::const_new(4);

type Item = PublishCollabItem<Value, Vec<u8>>;
pub(super) type Reply = actix_web::Result<Json<AppResponse<Receipt>>>;

#[derive(Serialize)]
pub(super) struct Receipt {
  job_id: Uuid,
}

#[derive(Serialize, sqlx::FromRow)]
pub(super) struct Status {
  status: String,
  #[serde(skip_serializing_if = "Option::is_none")]
  message: Option<String>,
}

pub(super) async fn member_uid(
  state: &AppState,
  workspace: &Uuid,
  requester: &Uuid,
) -> Result<i64, AppError> {
  let uid = state.user_cache.get_user_uid(requester).await?;
  let role = database::workspace::select_user_role(&state.pg_pool, &uid, workspace).await?;
  if !role.can_create_collab() {
    return Err(AppError::NotEnoughPermissions);
  }
  Ok(uid)
}

pub(super) fn permit() -> Result<SemaphorePermit<'static>, AppError> {
  PUBLISH_SLOTS
    .try_acquire()
    .map_err(|_| AppError::TooManyRequests("正在审核的笔记较多，请稍后再试".into()))
}

pub(super) async fn read_batch(payload: Payload) -> Result<Vec<Item>, AppError> {
  let reader = StreamReader::new(payload.map(|chunk| chunk.map_err(std::io::Error::other)));
  timeout(Duration::from_secs(120), parse_batch(reader))
    .await
    .map_err(|_| AppError::RequestTimeout("上传发布内容超时，请重试".into()))?
}

async fn parse_batch(mut reader: impl AsyncRead + Unpin) -> Result<Vec<Item>, AppError> {
  let mut items = Vec::new();
  // Only serialized collabs and metadata travel in this request, not the referenced files.
  let mut metadata_left = 8 * 1024 * 1024;
  let mut data_left = 128 * 1024 * 1024;
  loop {
    let len = reader.read_u32_le().await? as usize;
    if len == 0 {
      break;
    }
    if len > 4 * 1024 * 1024 || len > metadata_left || items.len() >= 1024 {
      return Err(AppError::InvalidRequest("metadata too large".into()));
    }
    metadata_left -= len;
    let mut meta: PublishCollabMetadata<Value> = {
      let mut buf = vec![0; len];
      reader.read_exact(&mut buf).await?;
      serde_json::from_slice(&buf)?
    };
    if let Some(fields) = meta.metadata.as_object_mut() {
      fields.retain(|key, _| !key.starts_with("audited_"));
    }
    let len = reader.read_u32_le().await? as usize;
    if len > 32 * 1024 * 1024 || len > data_left {
      return Err(AppError::InvalidRequest("data too large".into()));
    }
    data_left -= len;
    let mut data = vec![0; len];
    reader.read_exact(&mut data).await?;
    items.push(PublishCollabItem {
      meta,
      data,
      comments_enabled: true,
      duplicate_enabled: true,
    });
  }
  if items.is_empty() {
    return Err(AppError::InvalidRequest(
      "did not receive any data to publish".into(),
    ));
  }
  Ok(items)
}

async fn reserve(
  pool: &PgPool,
  workspace: Uuid,
  requester: Uuid,
  view_ids: &[Uuid],
) -> Result<Uuid, AppError> {
  sqlx::query("DELETE FROM af_publish_job WHERE deadline < now() - interval '1 day'")
    .execute(pool)
    .await?;
  let mut txn = pool.begin().await?;
  lock_publication(&mut txn, &workspace).await?;
  // A minute beyond the hard timeout lets the worker finish recording the outcome.
  let receipt = sqlx::query_scalar(
    "INSERT INTO af_publish_job(job_id, workspace_id, requester, view_ids, deadline)
     SELECT gen_random_uuid(), $1, $2, $3, clock_timestamp() + make_interval(secs => $4)
     WHERE NOT EXISTS (
       SELECT 1 FROM af_publish_job WHERE workspace_id = $1 AND status = 'pending'
         AND deadline > clock_timestamp() AND view_ids && $3
     ) RETURNING job_id",
  )
  .bind(workspace)
  .bind(requester)
  .bind(view_ids)
  .bind(TIMEOUT.as_secs_f64() + 60.0)
  .fetch_optional(txn.as_mut())
  .await?;
  let job = receipt
    .ok_or_else(|| AppError::TooManyRequests("发布审核正在进行，请等待或撤销发布".into()))?;
  txn.commit().await?;
  Ok(job)
}

fn public_message(error: &AppError) -> &str {
  match error {
    AppError::InvalidRequest(message) | AppError::RequestTimeout(message) => message,
    AppError::PublishNameAlreadyExists { .. } => "发布名称已被占用，请修改后重试",
    AppError::PublishNameInvalidCharacter { .. } | AppError::PublishNameTooLong { .. } => {
      "发布名称无效，请修改后重试"
    },
    AppError::NotEnoughPermissions | AppError::UserUnAuthorized(_) => "没有权限发布此笔记",
    _ => "发布失败，请稍后重试",
  }
}

async fn fail(pool: &PgPool, job_id: Uuid, failure: &str) -> Result<(), AppError> {
  sqlx::query(
    "UPDATE af_publish_job SET status = 'failed', message = $2
     WHERE job_id = $1 AND status = 'pending' AND deadline > clock_timestamp()",
  )
  .bind(job_id)
  .bind(failure)
  .execute(pool)
  .await?;
  Ok(())
}

pub(super) async fn run<F>(
  pool: PgPool,
  workspace: Uuid,
  requester: Uuid,
  view_ids: &[Uuid],
  background: bool,
  operation: impl FnOnce(Uuid) -> F + 'static,
) -> Reply
where
  F: Future<Output = Result<(), AppError>> + 'static,
{
  let job_id = reserve(&pool, workspace, requester, view_ids).await?;
  let deadline = Instant::now() + TIMEOUT;
  // The commit checks the receipt even if the HTTP connection closed during review.
  let task = actix_web::rt::spawn(async move {
    let result = timeout_at(deadline, operation(job_id))
      .await
      .unwrap_or_else(|_| Err(AppError::RequestTimeout(EXPIRED.into())));
    if let Err(error) = &result {
      if let Err(err) = fail(&pool, job_id, public_message(error)).await {
        tracing::error!(%job_id, %err, "Failed to finalize publication job");
      }
    }
    result
  });
  if background {
    return Ok(Json(AppResponse::Ok().with_data(Receipt { job_id })));
  }
  task.await.map_err(AppError::from)??;
  Ok(Json(AppResponse::Ok()))
}

async fn lookup(
  pool: &PgPool,
  workspace: Uuid,
  requester: Uuid,
  job_id: Uuid,
) -> Result<Status, AppError> {
  let mut row: Status = sqlx::query_as(
    "SELECT CASE WHEN status = 'pending' AND deadline <= now() THEN 'failed' ELSE status END AS status,
            message FROM af_publish_job
     WHERE workspace_id = $1 AND requester = $2 AND job_id = $3
       AND deadline >= now() - interval '1 day'",
  )
  .bind(workspace)
  .bind(requester)
  .bind(job_id)
  .fetch_optional(pool)
  .await?
  .ok_or_else(|| AppError::RecordNotFound("发布任务不存在或已过期".into()))?;
  if row.status == "failed" && row.message.is_none() {
    row.message = Some(EXPIRED.into());
  }
  Ok(row)
}

pub(super) async fn get_status(
  path: web::Path<(Uuid, Uuid)>,
  requester: UserUuid,
  state: Data<AppState>,
) -> actix_web::Result<Json<AppResponse<Status>>> {
  let (workspace, job_id) = path.into_inner();
  member_uid(&state, &workspace, &requester).await?;
  let status = lookup(&state.pg_pool, workspace, *requester, job_id).await?;
  Ok(Json(AppResponse::Ok().with_data(status)))
}

#[cfg(test)]
mod tests {
  use super::*;
  use database::publish::{
    insert_or_replace_publish_collabs, set_published_collabs_as_unpublished, PUBLICATION_WITHDRAWN,
  };

  #[tokio::test]
  async fn upload_cannot_supply_audit_results_or_truncated_data() {
    let metadata = serde_json::to_vec(&serde_json::json!({
      "view_id": Uuid::new_v4(), "publish_name": "test",
      "metadata": {"view": {"name": "title"}, "audited_assets": {}, "audited_database": {}}
    }))
    .unwrap();
    let mut bytes = (metadata.len() as u32).to_le_bytes().to_vec();
    bytes.extend(metadata);
    bytes.extend(2_u32.to_le_bytes());
    bytes.push(1);
    assert!(parse_batch(bytes.as_slice()).await.is_err());
    bytes.push(2);
    bytes.extend(0_u32.to_le_bytes());
    let batch = parse_batch(bytes.as_slice()).await.unwrap();
    assert_eq!(batch[0].data, [1, 2]);
    assert_eq!(
      batch[0].meta.metadata,
      serde_json::json!({"view":{"name":"title"}})
    );
  }

  async fn setup(pool: &PgPool) -> (Uuid, Uuid, Uuid) {
    sqlx::raw_sql(concat!(
      "CREATE TABLE af_workspace(workspace_id uuid PRIMARY KEY);
       CREATE TABLE af_user(uid bigint PRIMARY KEY, uuid uuid UNIQUE);
       CREATE TABLE af_workspace_member(workspace_id uuid, uid bigint, role_id int);
       CREATE TABLE af_published_collab(workspace_id uuid, view_id uuid, publish_name text,
         published_by bigint, metadata jsonb, blob bytea, comments_enabled boolean,
         duplicate_enabled boolean, unpublished_at timestamptz, created_at timestamptz DEFAULT now(),
         PRIMARY KEY (workspace_id, view_id), UNIQUE (workspace_id, publish_name));
       CREATE TABLE af_received_published_collab(published_view_id uuid);",
      include_str!("../../../migrations/20261222000000_publish_audit.sql"),
      include_str!("../../../migrations/20261222000001_publish_jobs.sql"),
      include_str!("../../../migrations/20261222001001_publish_job_views.sql"),
      include_str!("../../../migrations/20261223000000_publish_history.sql"),
    ))
    .execute(pool)
    .await
    .unwrap();
    let (workspace, publisher, other_member) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    sqlx::query("INSERT INTO af_workspace VALUES ($1)")
      .bind(workspace)
      .execute(pool)
      .await
      .unwrap();
    sqlx::query("INSERT INTO af_user VALUES (1, $1), (2, $2)")
      .bind(publisher)
      .bind(other_member)
      .execute(pool)
      .await
      .unwrap();
    sqlx::query("INSERT INTO af_workspace_member VALUES ($1, 1, 2), ($1, 2, 2)")
      .bind(workspace)
      .execute(pool)
      .await
      .unwrap();
    (workspace, publisher, other_member)
  }

  fn snapshot(view_id: Uuid, name: &str, blob: u8) -> Item {
    Item {
      meta: PublishCollabMetadata {
        view_id,
        publish_name: name.to_owned(),
        metadata: serde_json::json!({}),
      },
      data: vec![blob],
      comments_enabled: true,
      duplicate_enabled: true,
    }
  }

  async fn blob(pool: &PgPool, view: Uuid) -> Option<Vec<u8>> {
    sqlx::query_scalar(
      "SELECT blob FROM af_published_collab WHERE view_id = $1 AND unpublished_at IS NULL",
    )
    .bind(view)
    .fetch_optional(pool)
    .await
    .unwrap()
  }

  #[sqlx::test(migrations = false)]
  async fn receipts_are_scoped_and_expired_workers_cannot_replace_new_jobs(pool: PgPool) {
    let (workspace, user, other_user) = setup(&pool).await;
    let view = Uuid::new_v4();
    let other_view = Uuid::new_v4();
    let (first, unrelated) = tokio::join!(
      reserve(&pool, workspace, user, std::slice::from_ref(&view)),
      reserve(&pool, workspace, user, std::slice::from_ref(&other_view)),
    );
    let first = first.unwrap();
    unrelated.unwrap();
    assert!(lookup(&pool, workspace, other_user, first).await.is_err());
    assert!(lookup(&pool, Uuid::new_v4(), user, first).await.is_err());
    assert!(matches!(
      reserve(&pool, workspace, user, &[view]).await,
      Err(AppError::TooManyRequests(_))
    ));
    sqlx::query(
      "UPDATE af_publish_job SET deadline = now() - interval '1 second' WHERE job_id = $1",
    )
    .bind(first)
    .execute(&pool)
    .await
    .unwrap();
    let next = reserve(&pool, workspace, user, &[view]).await.unwrap();
    assert!(insert_or_replace_publish_collabs(
      &pool,
      &workspace,
      &user,
      first,
      vec![snapshot(view, "test", 1)],
      false
    )
    .await
    .is_err());
    assert_eq!(
      lookup(&pool, workspace, user, first).await.unwrap().status,
      "failed"
    );
    fail(&pool, next, "视频审核未通过").await.unwrap();
    let attempt: (String, String) = sqlx::query_as(
      "SELECT status, message FROM af_publish_attempt WHERE job_id = $1",
    )
    .bind(next)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(attempt, ("failed".into(), "视频审核未通过".into()));
    assert_eq!(
      lookup(&pool, workspace, user, next)
        .await
        .unwrap()
        .message
        .as_deref(),
      Some("视频审核未通过")
    );
  }

  #[sqlx::test(migrations = false)]
  async fn withdrawal_fences_old_workers_but_allows_a_new_publication(pool: PgPool) {
    let (workspace, user, other_user) = setup(&pool).await;
    let (view, other_view) = (Uuid::new_v4(), Uuid::new_v4());
    let first = reserve(&pool, workspace, user, &[view]).await.unwrap();
    assert!(
      set_published_collabs_as_unpublished(&pool, &workspace, &other_user, &[view])
        .await
        .is_err()
    );
    let other = reserve(&pool, workspace, user, &[other_view])
      .await
      .unwrap();
    set_published_collabs_as_unpublished(&pool, &workspace, &user, &[view])
      .await
      .unwrap();
    let fresh = reserve(&pool, workspace, user, &[view]).await.unwrap();
    insert_or_replace_publish_collabs(
      &pool,
      &workspace,
      &user,
      fresh,
      vec![snapshot(view, "test", 2)],
      false,
    )
    .await
    .unwrap();
    assert!(insert_or_replace_publish_collabs(
      &pool,
      &workspace,
      &user,
      first,
      vec![snapshot(view, "test", 1)],
      false
    )
    .await
    .is_err());
    fail(
      &pool,
      first,
      "worker must not overwrite the cancellation reason",
    )
    .await
    .unwrap();
    let withdrawn = lookup(&pool, workspace, user, first).await.unwrap();
    assert_eq!(withdrawn.message.as_deref(), Some(PUBLICATION_WITHDRAWN));
    assert_eq!(blob(&pool, view).await, Some(vec![2]));
    assert_eq!(
      lookup(&pool, workspace, user, fresh).await.unwrap().status,
      "pass"
    );

    let update = reserve(&pool, workspace, user, &[view]).await.unwrap();
    let (_, withdrawn) = tokio::join!(
      insert_or_replace_publish_collabs(
        &pool,
        &workspace,
        &user,
        update,
        vec![snapshot(view, "test", 3)],
        false
      ),
      set_published_collabs_as_unpublished(&pool, &workspace, &user, std::slice::from_ref(&view)),
    );
    withdrawn.unwrap();
    assert_eq!(blob(&pool, view).await, None);
    let operators: Vec<Uuid> = sqlx::query_scalar(
      "SELECT operator_uuid FROM af_publish_revocation WHERE view_id = $1",
    )
    .bind(view)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(operators, vec![user]);
    insert_or_replace_publish_collabs(
      &pool,
      &workspace,
      &user,
      other,
      vec![snapshot(other_view, "other", 4)],
      false,
    )
    .await
    .unwrap();
    assert_eq!(blob(&pool, other_view).await, Some(vec![4]));
  }

  #[sqlx::test(migrations = false)]
  async fn a_name_claimed_during_audit_does_not_overwrite_another_view_or_pass(pool: PgPool) {
    let (workspace, user, _) = setup(&pool).await;
    let (view, other_view) = (Uuid::new_v4(), Uuid::new_v4());
    let first = reserve(&pool, workspace, user, &[view]).await.unwrap();
    let second = reserve(&pool, workspace, user, &[other_view])
      .await
      .unwrap();
    insert_or_replace_publish_collabs(
      &pool,
      &workspace,
      &user,
      second,
      vec![snapshot(other_view, "same", 2)],
      false,
    )
    .await
    .unwrap();
    let error = insert_or_replace_publish_collabs(
      &pool,
      &workspace,
      &user,
      first,
      vec![snapshot(view, "same", 1)],
      false,
    )
    .await
    .unwrap_err();
    assert!(matches!(error, AppError::PublishNameAlreadyExists { .. }));
    assert_eq!(
      lookup(&pool, workspace, user, first).await.unwrap().status,
      "pending"
    );
    assert_eq!(blob(&pool, view).await, None);
    assert_eq!(blob(&pool, other_view).await, Some(vec![2]));
  }
}
