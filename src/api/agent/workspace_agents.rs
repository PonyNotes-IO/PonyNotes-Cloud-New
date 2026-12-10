use super::conversations::{knowledge_account_for, unavailable, workspace_user};
use crate::{biz::authentication::jwt::Authorization, state::AppState};
use actix_web::{error, web, HttpResponse, Scope};
use database_entity::dto::AFRole;
use ponynotes_weknora::conversations::{create_on, Visibility};
use ponynotes_weknora::{agent_catalog::metadata, library, Client};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::PgConnection;
use std::collections::HashMap;
use uuid::Uuid;

pub fn scope() -> Scope {
  web::scope("/conversations/{workspace_id}/workspace-agents")
    .route("", web::get().to(list))
    .service(
      web::resource("/{id}")
        .route(web::get().to(settings))
        .route(web::put().to(save))
        .route(web::delete().to(delete)),
    )
    .route("/{id}/conversations/{chat}", web::put().to(start))
}

#[derive(sqlx::FromRow)]
struct Mapping {
  id: Uuid,
  uid: i64,
  owner: Uuid,
  visibility: String,
  name: String,
  instructions: String,
  weknora_agent_id: Option<Uuid>,
}

const VISIBLE: &str =
  "SELECT a.id,a.uid,u.uuid AS owner,a.visibility,a.name,a.instructions,a.weknora_agent_id
   FROM af_workspace_agent a JOIN af_user u ON u.uid=a.uid
   WHERE a.workspace_id=$2 AND a.deleted_at IS NULL AND (a.uid=$1 OR a.visibility='shared')
   AND EXISTS(SELECT 1 FROM af_workspace_member WHERE uid=$1 AND workspace_id=$2)
   AND EXISTS(SELECT 1 FROM af_workspace_member WHERE uid=a.uid AND workspace_id=$2)";

impl Mapping {
  fn profile(&self, uid: i64, agent: Option<&Value>) -> actix_web::Result<Value> {
    let mut profile = if let Some(agent) = agent {
      metadata(agent, None).map_err(unavailable)?
    } else {
      json!({"name":self.name,"mode":"smart-reasoning","multi_turn":true,"knowledge_scope":"all"})
    };
    let prompt = agent
      .and_then(|a| a["config"]["system_prompt"].as_str())
      .unwrap_or(&self.instructions);
    profile["id"] = json!(format!("workspace-{}", self.id));
    profile["group"] = json!(self.visibility);
    profile["can_edit"] = json!(self.uid == uid);
    profile["description"] = json!(prompt);
    Ok(profile)
  }
}

fn missing() -> actix_web::Error {
  error::ErrorNotFound("智能体不存在或无权使用")
}

fn upstream(err: anyhow::Error) -> actix_web::Error {
  match library::status(&err) {
    400 => error::ErrorBadRequest("WeKnora 拒绝了智能体设置"),
    404 => missing(),
    409 => error::ErrorConflict("智能体状态已变化，请刷新后重试"),
    _ => unavailable(err),
  }
}

async fn owner_token<'a>(
  executor: impl sqlx::PgExecutor<'a>,
  client: &Client,
  owner: Uuid,
) -> actix_web::Result<String> {
  if !ponynotes_weknora::enabled() {
    return Err(error::ErrorServiceUnavailable("知识库尚未启用"));
  }
  let account = knowledge_account_for(owner, executor).await?;
  client.agent_login(&account).await.map_err(unavailable)
}

pub(super) async fn visible(
  state: &AppState,
  client: &Client,
  uid: i64,
  workspace: Uuid,
) -> actix_web::Result<Vec<Value>> {
  let rows: Vec<Mapping> = sqlx::query_as(VISIBLE)
    .bind(uid)
    .bind(workspace)
    .fetch_all(&state.pg_pool)
    .await
    .map_err(unavailable)?;
  let mut profiles = Vec::new();
  let mut tokens = HashMap::new();
  for row in rows {
    let Some(id) = row.weknora_agent_id else {
      profiles.push(row.profile(uid, None)?);
      continue;
    };
    if let std::collections::hash_map::Entry::Vacant(entry) = tokens.entry(row.owner) {
      entry.insert(owner_token(&state.pg_pool, client, row.owner).await?);
    }
    if let Some(agent) = client
      .workspace_agent(&tokens[&row.owner], id)
      .await
      .map_err(upstream)?
    {
      profiles.push(row.profile(uid, Some(&agent))?);
    }
  }
  profiles.sort_by(|a, b| {
    a["name"]
      .as_str()
      .cmp(&b["name"].as_str())
      .then_with(|| a["id"].as_str().cmp(&b["id"].as_str()))
  });
  Ok(profiles)
}

async fn lookup(
  connection: &mut PgConnection,
  uid: i64,
  workspace: Uuid,
  id: Uuid,
) -> actix_web::Result<Mapping> {
  sqlx::query_as(&format!("{VISIBLE} AND a.id=$3"))
    .bind(uid)
    .bind(workspace)
    .bind(id)
    .fetch_optional(connection)
    .await
    .map_err(unavailable)?
    .ok_or_else(missing)
}

async fn lock(connection: &mut PgConnection, id: Uuid) -> actix_web::Result<()> {
  // Serialize creation, legacy migration and deletion for the same PonyNotes ID.
  sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
    .bind(format!("workspace-agent:{id}"))
    .execute(connection)
    .await
    .map_err(unavailable)?;
  Ok(())
}

async fn link(connection: &mut PgConnection, id: Uuid, native: Uuid) -> actix_web::Result<()> {
  sqlx::query("UPDATE af_workspace_agent SET weknora_agent_id=$2 WHERE id=$1")
    .bind(id)
    .bind(native)
    .execute(connection)
    .await
    .map_err(unavailable)?;
  Ok(())
}

pub(super) async fn resolve(
  state: &AppState,
  client: &Client,
  uid: i64,
  workspace: Uuid,
  id: Uuid,
  allow_private: bool,
) -> actix_web::Result<(Value, Value)> {
  let mut tx = state.pg_pool.begin().await.map_err(unavailable)?;
  lock(&mut tx, id).await?;
  let row = lookup(&mut tx, uid, workspace, id).await?;
  if row.visibility == "private" && !allow_private {
    return Err(error::ErrorForbidden("请在私有对话中使用私有智能体"));
  }
  let token = owner_token(&mut *tx, client, row.owner).await?;
  let native = match row.weknora_agent_id {
    Some(id) => id,
    None => {
      let native = match client
        .find_workspace_agent(&token, id)
        .await
        .map_err(upstream)?
      {
        Some(native) => native,
        None => client
          .create_workspace_agent(
            &token,
            id,
            &json!({"name":row.name,"system_prompt":row.instructions}),
          )
          .await
          .map_err(upstream)?,
      };
      link(&mut tx, id, native).await?;
      native
    },
  };
  let agent = client
    .workspace_agent(&token, native)
    .await
    .map_err(upstream)?
    .ok_or_else(missing)?;
  let profile = row.profile(uid, Some(&agent))?;
  tx.commit().await.map_err(unavailable)?;
  Ok((profile, agent))
}

async fn list(
  auth: Authorization,
  workspace: web::Path<Uuid>,
  state: web::Data<AppState>,
  client: web::Data<Client>,
) -> actix_web::Result<HttpResponse> {
  let uid = workspace_user(&auth, *workspace, &state).await?;
  let items = visible(&state, &client, uid, *workspace).await?;
  Ok(
    HttpResponse::Ok()
      .insert_header(("Cache-Control", "no-store"))
      .json(json!({"items":items})),
  )
}

async fn settings(
  auth: Authorization,
  path: web::Path<(Uuid, Uuid)>,
  state: web::Data<AppState>,
  client: web::Data<Client>,
) -> actix_web::Result<HttpResponse> {
  let (workspace, id) = *path;
  let uid = workspace_user(&auth, workspace, &state).await?;
  let mut connection = state.pg_pool.acquire().await.map_err(unavailable)?;
  let row = lookup(&mut connection, uid, workspace, id).await?;
  drop(connection);
  let agent = if let Some(native) = row.weknora_agent_id {
    let token = owner_token(&state.pg_pool, &client, row.owner).await?;
    Some(
      client
        .workspace_agent(&token, native)
        .await
        .map_err(upstream)?
        .ok_or_else(missing)?,
    )
  } else {
    None
  };
  Ok(
    HttpResponse::Ok()
      .insert_header(("Cache-Control", "no-store"))
      .json(row.profile(uid, agent.as_ref())?),
  )
}

#[derive(Deserialize)]
struct Settings {
  name: String,
  instructions: String,
  visibility: Visibility,
  mode: Option<String>,
  knowledge_scope: Option<String>,
  multi_turn: Option<bool>,
  web_search: Option<bool>,
}

async fn require_editor(state: &AppState, uid: i64, workspace: Uuid) -> actix_web::Result<()> {
  state
    .workspace_access_control
    .enforce_role_weak(&uid, &workspace, AFRole::Member)
    .await
    .map_err(|_| error::ErrorForbidden("只有工作空间成员可以配置智能体"))
}

async fn ensure_native(
  client: &Client,
  token: &str,
  id: Uuid,
  patch: &Value,
) -> actix_web::Result<Uuid> {
  // ponytail: recover an already committed POST by marker. Strict exactly-once
  // after an upstream timeout needs a native idempotency key.
  if let Some(native) = client
    .find_workspace_agent(token, id)
    .await
    .map_err(upstream)?
  {
    client
      .update_workspace_agent(token, native, patch)
      .await
      .map_err(upstream)?;
    return Ok(native);
  }
  client
    .create_workspace_agent(token, id, patch)
    .await
    .map_err(upstream)
}

async fn save(
  auth: Authorization,
  path: web::Path<(Uuid, Uuid)>,
  state: web::Data<AppState>,
  client: web::Data<Client>,
  body: web::Json<Settings>,
) -> actix_web::Result<HttpResponse> {
  let (workspace, id) = *path;
  let uid = workspace_user(&auth, workspace, &state).await?;
  require_editor(&state, uid, workspace).await?;
  let name = body.name.trim();
  if name.is_empty()
    || name.chars().count() > 100
    || name.chars().any(char::is_control)
    || body.instructions.chars().count() > 4000
    || body.instructions.contains('\0')
    || body
      .mode
      .as_deref()
      .is_some_and(|mode| !matches!(mode, "quick-answer" | "smart-reasoning"))
    || body
      .knowledge_scope
      .as_deref()
      .is_some_and(|scope| !matches!(scope, "all" | "none"))
  {
    return Err(error::ErrorBadRequest("智能体设置无效"));
  }
  let mut patch = json!({"name":name,"system_prompt":body.instructions.trim()});
  for (field, value) in [
    ("agent_mode", json!(body.mode)),
    ("kb_selection_mode", json!(body.knowledge_scope)),
    ("multi_turn_enabled", json!(body.multi_turn)),
    ("web_search_enabled", json!(body.web_search)),
  ] {
    if !value.is_null() {
      patch[field] = value;
    }
  }
  let mut tx = state.pg_pool.begin().await.map_err(unavailable)?;
  lock(&mut tx, id).await?;
  sqlx::query("INSERT INTO af_workspace_agent(id,workspace_id,uid,visibility,name,instructions) VALUES ($1,$2,$3,$4,$5,$6) ON CONFLICT DO NOTHING")
    .bind(id).bind(workspace).bind(uid).bind(body.visibility.as_str()).bind(name).bind(body.instructions.trim())
    .execute(&mut *tx).await.map_err(unavailable)?;
  let row = lookup(&mut tx, uid, workspace, id).await?;
  if row.uid != uid || row.visibility != body.visibility.as_str() {
    return Err(error::ErrorForbidden("无权修改此智能体"));
  }
  let token = owner_token(&mut *tx, &client, row.owner).await?;
  if let Some(native) = row.weknora_agent_id {
    client
      .update_workspace_agent(&token, native, &patch)
      .await
      .map_err(upstream)?;
  } else {
    let native = ensure_native(&client, &token, id, &patch).await?;
    link(&mut tx, id, native).await?;
  }
  tx.commit().await.map_err(unavailable)?;
  Ok(HttpResponse::NoContent().finish())
}

async fn delete(
  auth: Authorization,
  path: web::Path<(Uuid, Uuid)>,
  state: web::Data<AppState>,
  client: web::Data<Client>,
) -> actix_web::Result<HttpResponse> {
  let (workspace, id) = *path;
  let uid = workspace_user(&auth, workspace, &state).await?;
  require_editor(&state, uid, workspace).await?;
  let mut tx = state.pg_pool.begin().await.map_err(unavailable)?;
  lock(&mut tx, id).await?;
  let row: Option<(Option<Uuid>, bool)> = sqlx::query_as(
    "SELECT weknora_agent_id,deleted_at IS NOT NULL FROM af_workspace_agent
     WHERE id=$1 AND workspace_id=$2 AND uid=$3
     AND EXISTS(SELECT 1 FROM af_workspace_member WHERE uid=$3 AND workspace_id=$2)",
  )
  .bind(id)
  .bind(workspace)
  .bind(uid)
  .fetch_optional(&mut *tx)
  .await
  .map_err(unavailable)?;
  let (native, deleted) = row.ok_or_else(missing)?;
  if !deleted {
    let token = owner_token(&mut *tx, &client, auth.uuid()?).await?;
    let native = match native {
      Some(native) => Some(native),
      None => client
        .find_workspace_agent(&token, id)
        .await
        .map_err(upstream)?,
    };
    if let Some(native) = native {
      client
        .delete_workspace_agent(&token, native)
        .await
        .map_err(upstream)?;
    }
    sqlx::query("UPDATE af_workspace_agent SET deleted_at=now() WHERE id=$1")
      .bind(id)
      .execute(&mut *tx)
      .await
      .map_err(unavailable)?;
  }
  tx.commit().await.map_err(unavailable)?;
  Ok(HttpResponse::NoContent().finish())
}

async fn start(
  auth: Authorization,
  path: web::Path<(Uuid, Uuid, Uuid)>,
  state: web::Data<AppState>,
  client: web::Data<Client>,
) -> actix_web::Result<HttpResponse> {
  let (workspace, id, chat) = *path;
  let uid = workspace_user(&auth, workspace, &state).await?;
  let (agent, _) = resolve(&state, &client, uid, workspace, id, true).await?;
  let mut tx = state.pg_pool.begin().await.map_err(unavailable)?;
  let row = create_on(
    &mut tx,
    uid,
    workspace,
    chat,
    agent["name"].as_str().unwrap(),
    Visibility::Private,
  )
  .await
  .map_err(unavailable)?
  .ok_or_else(|| error::ErrorConflict("会话标识已占用"))?;
  let origin = agent["id"].clone();
  let inserted = sqlx::query("INSERT INTO af_weknora_agent_sessions(uid,workspace_id,document_id,state) VALUES ($1,$2,$3,$4) ON CONFLICT DO NOTHING")
    .bind(uid).bind(workspace).bind(chat).bind(json!({"mode":agent["mode"],"origin_agent":origin,"selected_agent":agent})).execute(&mut *tx).await.map_err(unavailable)?;
  if inserted.rows_affected() == 0 {
    let existing: Option<String> = sqlx::query_scalar("SELECT state->>'origin_agent' FROM af_weknora_agent_sessions WHERE uid=$1 AND workspace_id=$2 AND document_id=$3")
      .bind(uid).bind(workspace).bind(chat).fetch_one(&mut *tx).await.map_err(unavailable)?;
    if existing.as_deref() != origin.as_str() {
      return Err(error::ErrorConflict("会话标识已占用"));
    }
  }
  tx.commit().await.map_err(unavailable)?;
  Ok(HttpResponse::Ok().json(row))
}
