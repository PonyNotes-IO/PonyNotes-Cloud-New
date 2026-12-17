use super::*;
use crate::api::file_storage::{artifact_quota, BlobPathV0};
use aws_sdk_s3::primitives::ByteStream;
use tokio::io::AsyncWriteExt;

pub(in crate::api::agent) async fn list_artifacts(
  auth: Authorization,
  workspace: web::Path<Uuid>,
  state: web::Data<AppState>,
) -> actix_web::Result<HttpResponse> {
  let uid = workspace_user(&auth, *workspace, &state).await?;
  state
    .workspace_access_control
    .enforce_role_weak(&uid, &workspace, AFRole::Member)
    .await?;
  let items = visible_files(&state.pg_pool, uid, *workspace)
    .await
    .map_err(unavailable)?;
  Ok(
    HttpResponse::Ok()
      .insert_header(("Cache-Control", "no-store"))
      .json(json!({"items":items})),
  )
}

async fn visible_files(
  pool: &sqlx::PgPool,
  uid: i64,
  workspace: Uuid,
) -> Result<Vec<Value>, sqlx::Error> {
  sqlx::query_scalar(
    r#"SELECT f.value || jsonb_build_object(
       'document', c.conversation_id, 'document_name', c.title,
       'member', COALESCE(a.name, creator.name), 'mine', COALESCE(a.uid, c.uid)=$1,
       'shared', c.visibility='shared', 'file_size', b.file_size,
       'created_at', COALESCE(f.value->>'created_at', b.modified_at::text))
       FROM af_agent_conversations c
       JOIN af_user creator ON creator.uid=c.uid
       CROSS JOIN LATERAL jsonb_each(c.artifacts) f
       LEFT JOIN af_user a ON a.uuid=(f.value->>'author_id')::uuid
       JOIN af_blob_metadata b ON b.workspace_id=c.workspace_id
         AND b.file_id=regexp_replace(f.value->>'cloud_url','^.*/','') AND b.deleted_at IS NULL
       WHERE c.workspace_id=$2 AND (c.uid=$1 OR c.visibility='shared')
       ORDER BY b.modified_at DESC"#,
  )
  .bind(uid)
  .bind(workspace)
  .fetch_all(pool)
  .await
}

pub(super) fn valid_extension(value: &str) -> bool {
  (1..=12).contains(&value.len()) && value.bytes().all(|c| c.is_ascii_alphanumeric())
}

fn blob_name(document: Uuid, message: Uuid, index: u32, name: &str) -> String {
  let suffix = name
    .rsplit_once('.')
    .map(|(_, ext)| ext)
    .filter(|ext| valid_extension(ext))
    .map(|ext| format!(".{}", ext.to_ascii_lowercase()))
    .unwrap_or_default();
  format!("pn-agent-v1-{document}-{message}-{index}{suffix}")
}

pub(super) struct SharedRun {
  state: web::Data<AppState>,
  client: web::Data<Client>,
  workspace: Uuid,
  document: Uuid,
  speaker: i64,
  session: String,
  token: String,
  external: bool,
}

impl SharedRun {
  pub(super) fn new(
    state: web::Data<AppState>,
    client: web::Data<Client>,
    ctx: &Context,
    record: &Value,
  ) -> Self {
    Self {
      state,
      client,
      workspace: ctx.workspace,
      document: ctx.document,
      speaker: record["active_uid"].as_i64().unwrap_or(ctx.uid),
      session: record["session_id"].as_str().unwrap_or_default().to_owned(),
      token: ctx.scope.token.clone(),
      external: ctx.external,
    }
  }

  fn session_auth(&self) -> SessionAuth<'_> {
    if self.external {
      SessionAuth::Shared {
        workspace: self.workspace,
        conversation: self.document,
      }
    } else {
      SessionAuth::Legacy(&self.token)
    }
  }

  // Keep draining the engine response if the initiating device closes the chat.
  pub(super) fn forward(
    self,
    upstream: reqwest::Response,
    original: Option<Uuid>,
  ) -> impl futures_util::Stream<Item = actix_web::Result<web::Bytes>> {
    let (tx, rx) = tokio::sync::mpsc::channel(16);
    actix_web::rt::spawn(async move {
      let mut chunks = upstream.bytes_stream();
      let mut message = original;
      let mut line = Vec::new();
      while let Some(chunk) = chunks.next().await {
        let Ok(chunk) = chunk else {
          let _ = tx.send(Err(unavailable("shared stream"))).await;
          break;
        };
        if message.is_none() {
          message = message_id(&mut line, &chunk);
        }
        let _ = tx.send(Ok(chunk)).await;
      }
      if let Some(id) = message {
        if let Err(err) = self.sync(id).await {
          tracing::warn!(%id, %err, "shared artifact sync failed");
          let _ = tx
            .send(Ok(web::Bytes::from_static(
              b"data: {\"response_type\":\"artifact_error\"}\n\n",
            )))
            .await;
        }
      }
    });
    tokio_stream::wrappers::ReceiverStream::new(rx)
  }

  async fn sync(&self, message: Uuid) -> actix_web::Result<()> {
    let path = format!("sessions/{}/messages/{message}/artifacts", self.session);
    let result = self
      .client
      .session_request(self.session_auth(), &path, Method::GET, None)
      .await
      .map_err(unavailable)?;
    let files = result["data"]
      .as_array()
      .ok_or_else(|| unavailable("artifact list"))?;
    let mut failed = None;
    for file in files {
      if let Err(err) = self.save(message, &path, file).await {
        failed = Some(err);
      }
    }
    failed.map_or(Ok(()), Err)
  }

  async fn save(&self, message: Uuid, path: &str, file: &Value) -> actix_web::Result<()> {
    let invalid = || error::ErrorBadRequest("产物记录无效");
    let index = file["index"]
      .as_u64()
      .and_then(|n| u32::try_from(n).ok())
      .ok_or_else(invalid)?;
    let size = file["file_size"]
      .as_u64()
      .and_then(|n| usize::try_from(n).ok())
      .ok_or_else(invalid)?;
    let name = file["file_name"].as_str().ok_or_else(invalid)?;
    let workspace = self.workspace;
    let key = format!("{message}/{index}");
    let blob = BlobPathV0 {
      workspace_id: workspace,
      file_id: blob_name(self.document, message, index, name),
    };
    let url = format!("/api/file_storage/{workspace}/blob/{}", blob.file_id);
    let metadata = json!({"message_id":message,"index":index,"file_name":name,"file_size":size,
      "created_at":file["created_at"]});
    if !begin_sync(
      &self.state.pg_pool,
      workspace,
      self.document,
      &key,
      metadata,
      self.speaker,
    )
    .await?
    {
      return Ok(());
    }
    let (mut guard, exists) = artifact_quota(&self.state, self.speaker, &blob, size).await?;
    let pending = sqlx::query_scalar::<_, bool>(
      "SELECT artifacts->$3::text->>'cloud_url' IS NULL
        AND artifacts->$3::text->'deleted' IS DISTINCT FROM 'true'::jsonb FROM af_agent_conversations
        WHERE workspace_id=$1 AND conversation_id=$2 AND visibility='shared' FOR UPDATE",
    )
    .bind(workspace)
    .bind(self.document)
    .bind(&key)
    .fetch_optional(&mut *guard)
    .await
    .map_err(unavailable)?;
    if pending != Some(true) {
      return Ok(());
    }
    if !exists {
      let mut response = self
        .client
        .agent_file(self.session_auth(), &format!("{path}/{index}/download"))
        .await
        .map_err(unavailable)?;
      let temp = tempfile::NamedTempFile::new().map_err(unavailable)?;
      let mut output = tokio::fs::File::create(temp.path())
        .await
        .map_err(unavailable)?;
      let mut remaining = size;
      while let Some(chunk) = response.chunk().await.map_err(unavailable)? {
        remaining = remaining.checked_sub(chunk.len()).ok_or_else(invalid)?;
        output.write_all(&chunk).await.map_err(unavailable)?;
      }
      if remaining != 0 {
        return Err(invalid());
      }
      output.flush().await.map_err(unavailable)?;
      drop(output);
      let bytes = ByteStream::from_path(temp.path())
        .await
        .map_err(unavailable)?;
      self
        .state
        .upload_storage()
        .put_blob_with_content_type(blob, bytes, "application/octet-stream".into(), size)
        .await?;
    }
    finish_sync(&mut guard, workspace, self.document, &key, &url).await?;
    guard.commit().await.map_err(unavailable)?;
    Ok(())
  }
}

// The first speaker owns the file even if another member retries the upload.
async fn begin_sync(
  pool: &sqlx::PgPool,
  workspace: Uuid,
  document: Uuid,
  key: &str,
  metadata: Value,
  speaker: i64,
) -> actix_web::Result<bool> {
  let pending = sqlx::query(
    "UPDATE af_agent_conversations SET artifacts=jsonb_set(artifacts,ARRAY[$3]::text[],
      COALESCE(artifacts->$3::text, $4::jsonb || jsonb_build_object('author_id',(SELECT uuid FROM af_user WHERE uid=$5))),true)
      WHERE workspace_id=$1 AND conversation_id=$2 AND visibility='shared'
        AND artifacts->$3::text->>'cloud_url' IS NULL
        AND artifacts->$3::text->'deleted' IS DISTINCT FROM 'true'::jsonb")
    .bind(workspace).bind(document).bind(key).bind(metadata).bind(speaker)
    .execute(pool).await.map_err(unavailable)?;
  Ok(pending.rows_affected() == 1)
}

async fn finish_sync(
  connection: &mut sqlx::PgConnection,
  workspace: Uuid,
  document: Uuid,
  key: &str,
  url: &str,
) -> actix_web::Result<()> {
  sqlx::query("UPDATE af_agent_conversations SET artifacts=jsonb_set(artifacts,ARRAY[$3,'cloud_url']::text[],to_jsonb($4::text),true)
    WHERE workspace_id=$1 AND conversation_id=$2 AND visibility='shared'")
    .bind(workspace).bind(document).bind(key).bind(url).execute(connection).await.map_err(unavailable)?;
  Ok(())
}

pub(in crate::api::agent) async fn retry(
  auth: Authorization,
  path: web::Path<(Uuid, Uuid, Uuid)>,
  state: web::Data<AppState>,
  client: web::Data<Client>,
) -> actix_web::Result<HttpResponse> {
  let (workspace, document, message) = *path;
  let ctx = context(
    &auth,
    &web::Path::from((workspace, document)),
    &state,
    &client,
  )
  .await?;
  if !ctx.shared {
    return Err(error::ErrorForbidden("仅共享会话支持自动同步"));
  }
  let record = stored(&ctx, &state).await?;
  SharedRun::new(state, client, &ctx, &record)
    .sync(message)
    .await?;
  Ok(HttpResponse::NoContent().finish())
}

fn message_id(line: &mut Vec<u8>, chunk: &[u8]) -> Option<Uuid> {
  for part in chunk.split_inclusive(|b| *b == b'\n') {
    if line.len() + part.len() <= 4 * 1024 * 1024 {
      line.extend_from_slice(part);
    }
    if part.ends_with(b"\n") {
      let event = line
        .strip_prefix(b"data:")
        .and_then(|data| serde_json::from_slice::<Value>(data).ok());
      line.clear();
      if let Some(id) = event.and_then(|e| e["assistant_message_id"].as_str()?.parse().ok()) {
        return Some(id);
      }
    }
  }
  None
}

#[cfg(test)]
mod tests {
  use super::*;
  #[tokio::test]
  #[ignore = "requires a disposable TEST_DATABASE_URL ending in /agent_artifact_test"]
  async fn shared_files_follow_the_speaker_and_only_count_once_for_workspace_owner() {
    let url = std::env::var("TEST_DATABASE_URL").unwrap();
    assert!(url.ends_with("/agent_artifact_test"));
    let pool = sqlx::postgres::PgPoolOptions::new()
      .max_connections(1)
      .connect(&url)
      .await
      .unwrap();
    sqlx::raw_sql(r#"
      CREATE TEMP TABLE af_user(uid bigint, uuid uuid, name text, metadata jsonb);
      CREATE TEMP TABLE af_workspace(workspace_id uuid, owner_uid bigint,deleted_at timestamptz);
      CREATE TEMP TABLE af_agent_conversations(conversation_id uuid, workspace_id uuid, uid bigint,title text,visibility text,artifacts jsonb);
      CREATE TEMP TABLE af_blob_metadata(workspace_id uuid, file_id text, file_size bigint,file_type text,deleted_at timestamptz,modified_at timestamptz DEFAULT now(),UNIQUE(workspace_id,file_id));
      CREATE TEMP TABLE af_collab(workspace_id uuid,len bigint);
      CREATE TEMP TABLE af_document_version(workspace_id uuid,document bytea);
      INSERT INTO af_user SELECT n,gen_random_uuid(),'user'||n,'{}' FROM generate_series(1,3)n;
      INSERT INTO af_workspace VALUES (gen_random_uuid(),1,NULL);
      INSERT INTO af_agent_conversations SELECT gen_random_uuid(),workspace_id,2,'shared','shared',
        '{}'::jsonb FROM af_workspace;
      INSERT INTO af_agent_conversations SELECT gen_random_uuid(),workspace_id,2,'private','private','{"answer/0":{"cloud_url":"/blob/b"}}' FROM af_workspace;
    "#).execute(&pool).await.unwrap();
    let ws: Uuid = sqlx::query_scalar("SELECT workspace_id FROM af_workspace")
      .fetch_one(&pool)
      .await
      .unwrap();
    let doc: Uuid = sqlx::query_scalar(
      "SELECT conversation_id FROM af_agent_conversations WHERE visibility='shared'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    for user in [3, 2] {
      assert!(
        begin_sync(&pool, ws, doc, "answer/0", json!({"index":0}), user)
          .await
          .unwrap()
      );
    }
    assert!(visible_files(&pool, 3, ws).await.unwrap().is_empty());
    finish_sync(
      &mut *pool.acquire().await.unwrap(),
      ws,
      doc,
      "answer/0",
      "/blob/a",
    )
    .await
    .unwrap();
    assert!(!begin_sync(&pool, ws, doc, "answer/0", json!({}), 2)
      .await
      .unwrap());
    for name in ["a", "a", "b"] {
      database::resource_usage::insert_blob_metadata(
        &pool,
        name,
        &ws,
        "application/octet-stream",
        17,
      )
      .await
      .unwrap();
    }
    let files = visible_files(&pool, 3, ws).await.unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0]["mine"], true);
    assert_eq!(files[0]["member"], "user3");
    assert_eq!(visible_files(&pool, 2, ws).await.unwrap().len(), 2);
    assert_eq!(visible_files(&pool, 1, ws).await.unwrap()[0]["mine"], false);
    assert!(visible_files(&pool, 1, Uuid::new_v4())
      .await
      .unwrap()
      .is_empty());
    assert_eq!(
      database::subscription::get_user_total_usage_bytes(&pool, 1)
        .await
        .unwrap(),
      34
    );
    assert_eq!(
      database::subscription::get_user_total_usage_bytes(&pool, 3)
        .await
        .unwrap(),
      0
    );
    let key = format!("pn-agent-v1-{doc}-{}-1.md", Uuid::new_v4());
    database::resource_usage::insert_blob_metadata(&pool, &key, &ws, "text/plain", 31)
      .await
      .unwrap();
    sqlx::query("UPDATE af_agent_conversations SET artifacts = artifacts || $1 WHERE conversation_id=$2")
      .bind(json!({"answer/1":{"cloud_url":format!("/blob/{key}")}}))
      .bind(doc)
      .execute(&pool)
      .await
      .unwrap();
    assert_eq!(database::subscription::get_user_total_usage_bytes(&pool, 1).await.unwrap(), 65);
    let mut tx = pool.begin().await.unwrap();
    database::resource_usage::delete_blob_metadata(&mut tx, &ws, &key).await.unwrap();
    tx.commit().await.unwrap();
    let links: Value = sqlx::query_scalar("SELECT artifacts FROM af_agent_conversations WHERE conversation_id=$1")
      .bind(doc).fetch_one(&pool).await.unwrap();
    assert_eq!(links["answer/1"], json!({"deleted":true}));
    assert!(!begin_sync(&pool, ws, doc, "answer/1", json!({"index":1}), 2)
      .await
      .unwrap());
    assert_eq!(visible_files(&pool, 3, ws).await.unwrap().len(), 1);
    assert_eq!(links["answer/0"]["cloud_url"], "/blob/a");
    assert_eq!(database::subscription::get_user_total_usage_bytes(&pool, 1).await.unwrap(), 34);
  }

  #[test]
  fn shared_stream_and_retry_use_one_safe_blob_per_file() {
    let id = Uuid::new_v4();
    let mut line = Vec::new();
    assert_eq!(
      message_id(&mut line, b"event: status\r\ndata: {\"assistant_"),
      None
    );
    assert_eq!(
      message_id(
        &mut line,
        format!("message_id\":\"{id}\"}}\r\n\n").as_bytes()
      ),
      Some(id)
    );
    assert_eq!(
      blob_name(id, id, 3, "../Report.PDF"),
      format!("pn-agent-v1-{id}-{id}-3.pdf")
    );
    assert_eq!(
      blob_name(id, id, 3, "bad.x/y"),
      format!("pn-agent-v1-{id}-{id}-3")
    );
  }
}
