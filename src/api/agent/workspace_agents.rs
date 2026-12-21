pub(super) mod builtin;
mod models;

use super::conversations::{
  knowledge_account_for, unavailable, workspace_agent_access, workspace_user,
};
use crate::{api::feature_roles::Role, biz::authentication::jwt::Authorization, state::AppState};
use actix_web::{error, web, HttpResponse, Scope};
use ponynotes_weknora::conversations::{create_on, Visibility};
use ponynotes_weknora::{
  agent_catalog::{marked_workspace_description, metadata, workspace_agent_description},
  agent_library, library, Client,
};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::PgConnection;
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

pub fn scope() -> Scope {
  web::scope("/conversations/{workspace_id}/workspace-agents")
    .route("", web::get().to(list))
    .service(
      web::resource("/builtins/{id}")
        .route(web::get().to(builtin::settings))
        .route(web::put().to(builtin::save)),
    )
    .route("/type-presets", web::get().to(type_presets))
    .route("/knowledge-bases", web::get().to(knowledge_bases))
    .route("/settings-options/{kind}", web::get().to(settings_options))
    .route("/folders/{folder}", web::put().to(create_folder))
    .route("/{id}/folder", web::put().to(move_to_folder))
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
  creator_name: String,
  creator_avatar_url: Option<String>,
  visibility: String,
  name: String,
  instructions: String,
  weknora_agent_id: Option<Uuid>,
  service_agent_id: Option<Uuid>,
  folder_id: Option<Uuid>,
}

const VISIBLE: &str =
  "SELECT a.id,a.uid,u.uuid AS owner,u.name AS creator_name,u.metadata->>'icon_url' AS creator_avatar_url,
          a.visibility,a.name,a.instructions,a.weknora_agent_id,a.service_agent_id,a.folder_id
   FROM af_workspace_agent a JOIN af_user u ON u.uid=a.uid
   WHERE a.workspace_id=$2 AND a.deleted_at IS NULL AND EXISTS(
     SELECT 1 FROM af_workspace_feature_roles r WHERE r.uid=$1 AND r.workspace_id=$2 AND (
       (a.uid=$1 AND a.visibility='private') OR
       (a.visibility='shared' AND r.agent_role IN ('member','admin'))
     )
   )
   AND EXISTS(SELECT 1 FROM af_workspace_member WHERE uid=a.uid AND workspace_id=$2)";

impl Mapping {
  fn native_id(&self) -> Option<Uuid> {
    self.service_agent_id.or(self.weknora_agent_id)
  }

  fn legacy_owner(&self) -> Option<Uuid> {
    (self.service_agent_id.is_none() && self.weknora_agent_id.is_some()).then_some(self.owner)
  }

  fn marker(&self, workspace: Uuid) -> Uuid {
    if self.legacy_owner().is_some() {
      self.id
    } else {
      ponynotes_weknora::agent_catalog::service_template_marker(self.id, self.owner, workspace)
    }
  }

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
    profile["creator_name"] = json!(self.creator_name);
    profile["creator_avatar_url"] = json!(self.creator_avatar_url);
    profile["folder_id"] = json!(self.folder_id);
    profile["is_creator"] = json!(self.uid == uid);
    profile["description"] = json!(agent.map(workspace_agent_description).unwrap_or(""));
    profile["instructions"] = json!(prompt);
    add_execution_settings(
      &mut profile,
      agent.map(|agent| &agent["config"]).unwrap_or(&Value::Null),
    );
    Ok(profile)
  }
}

fn add_execution_settings(profile: &mut Value, config: &Value) {
  profile["supported_file_types"] = config["supported_file_types"]
    .as_array()
    .map_or(json!([]), |types| json!(types));
  if let Some(starters) = config["question_suggestions"]["starters"].as_object() {
    let count = starters
      .get("count")
      .and_then(Value::as_u64)
      .unwrap_or(6)
      .min(8);
    let enabled = starters.get("enabled") == Some(&Value::Bool(true));
    let curated = starters.get("mode").and_then(Value::as_str) != Some("knowledge");
    profile["starter_prompts"] = json!(starters
      .get("items")
      .and_then(Value::as_array)
      .into_iter()
      .flatten()
      .filter_map(Value::as_str)
      .filter(|item| enabled && curated && !item.trim().is_empty())
      .take(count as usize)
      .collect::<Vec<_>>());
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

async fn template_token<'a>(
  executor: impl sqlx::PgExecutor<'a>,
  client: &Client,
  legacy_owner: Option<Uuid>,
) -> actix_web::Result<String> {
  if let Some(owner) = legacy_owner {
    return owner_token(executor, client, owner).await;
  }
  if !ponynotes_weknora::enabled() {
    return Err(error::ErrorServiceUnavailable("知识库尚未启用"));
  }
  let tenant: Value = sqlx::query_scalar(
    "SELECT state->'service'->'tenant_id' FROM af_weknora_sync_state WHERE singleton",
  )
  .fetch_one(executor)
  .await
  .map_err(unavailable)?;
  client
    .service_agent_token(&tenant)
    .await
    .map_err(unavailable)
}

pub(super) async fn visible(
  state: &AppState,
  client: &Client,
  uid: i64,
  workspace: Uuid,
  role: Role,
) -> actix_web::Result<Vec<Value>> {
  let rows: Vec<Mapping> = sqlx::query_as(VISIBLE)
    .bind(uid)
    .bind(workspace)
    .fetch_all(&state.pg_pool)
    .await
    .map_err(unavailable)?;
  let mut profiles = Vec::new();
  let mut tokens = HashMap::new();
  let mut models = HashMap::new();
  for row in rows {
    let Some(id) = row.native_id() else {
      profiles.push(row.profile(uid, None)?);
      continue;
    };
    if let std::collections::hash_map::Entry::Vacant(entry) = tokens.entry(row.legacy_owner()) {
      entry.insert(template_token(&state.pg_pool, client, row.legacy_owner()).await?);
    }
    if let Some(agent) = client
      .workspace_agent(&tokens[&row.legacy_owner()], id)
      .await
      .map_err(upstream)?
    {
      let mut profile = row.profile(uid, Some(&agent))?;
      if let Some(model_id) = agent["config"]["model_id"]
        .as_str()
        .filter(|id| !id.is_empty())
      {
        if let std::collections::hash_map::Entry::Vacant(entry) = models.entry(row.legacy_owner()) {
          entry.insert(client.agent_model_names(&tokens[&row.legacy_owner()]).await);
        }
        profile["model_configured"] = json!(true);
        profile["model_name"] = json!(models[&row.legacy_owner()].get(model_id));
      }
      profiles.push(profile);
    }
  }
  for profile in &mut profiles {
    let editable = can_edit(role, profile["group"].as_str().unwrap_or(""));
    profile["can_edit"] = json!(editable);
    profile["can_delete"] = json!(editable && profile["is_creator"] == true);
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
  sqlx::query("UPDATE af_workspace_agent SET service_agent_id=$2 WHERE id=$1")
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
  let token = template_token(&mut *tx, client, row.legacy_owner()).await?;
  let native = match row.native_id() {
    Some(id) => id,
    None => {
      let native = match client
        .find_workspace_agent(&token, row.marker(workspace))
        .await
        .map_err(upstream)?
      {
        Some(native) => native,
        None => client
          .create_workspace_agent(
            &token,
            row.marker(workspace),
            &json!({"name":row.name,"system_prompt":row.instructions,"description":ponynotes_weknora::agent_catalog::attributed_description(&row.creator_name,workspace,"")}),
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
  let mut agent = agent;
  if row.legacy_owner().is_none() {
    let config = &mut agent["config"];
    if config["system_prompt"].as_str().unwrap_or("").is_empty() {
      if let Some(key) = config["system_prompt_id"]
        .as_str()
        .filter(|key| !key.is_empty())
      {
        if let Some(prompt) = client
          .agent_prompt_template(&token, key)
          .await
          .map_err(upstream)?
        {
          config["system_prompt"] = json!(prompt);
        }
      }
    }
  }
  tx.commit().await.map_err(unavailable)?;
  Ok((profile, agent))
}

async fn list(
  auth: Authorization,
  workspace: web::Path<Uuid>,
  state: web::Data<AppState>,
  client: web::Data<Client>,
) -> actix_web::Result<HttpResponse> {
  let (uid, role) = workspace_agent_access(&auth, *workspace, &state).await?;
  let items = visible(&state, &client, uid, *workspace, role).await?;
  let folders: Vec<(Uuid, String, Option<i64>)> = sqlx::query_as(
    "SELECT id,name,private_uid FROM af_workspace_agent_folder
     WHERE workspace_id=$1 AND (($3 AND private_uid IS NULL) OR private_uid=$2)
     ORDER BY name,id",
  )
  .bind(*workspace)
  .bind(uid)
  .bind(role != Role::None)
  .fetch_all(&state.pg_pool)
  .await
  .map_err(unavailable)?;
  let folders: Vec<_> = folders
    .into_iter()
    .map(|(id, name, owner)| {
      let group = if owner.is_some() { "private" } else { "shared" };
      json!({"id":id,"name":name,"group":group})
    })
    .collect();
  Ok(
    HttpResponse::Ok()
      .insert_header(("Cache-Control", "no-store"))
      .json(json!({"items":items,"folders":folders})),
  )
}

#[derive(Deserialize)]
struct FolderSettings {
  name: String,
  visibility: Visibility,
}

async fn create_folder(
  auth: Authorization,
  path: web::Path<(Uuid, Uuid)>,
  state: web::Data<AppState>,
  body: web::Json<FolderSettings>,
) -> actix_web::Result<HttpResponse> {
  let (workspace, id) = *path;
  let uid = require_scoped_editor(&auth, workspace, &state, body.visibility).await?;
  let name = body.name.trim();
  if name.is_empty() || name.chars().count() > 100 || name.chars().any(char::is_control) {
    return Err(error::ErrorBadRequest("文件夹名称无效"));
  }
  let private_uid = (body.visibility.as_str() == "private").then_some(uid);
  let result = sqlx::query(
    "INSERT INTO af_workspace_agent_folder AS f (id,workspace_id,private_uid,name)
     VALUES ($1,$2,$3,$4) ON CONFLICT (id) DO UPDATE SET name=EXCLUDED.name
     WHERE f.workspace_id=EXCLUDED.workspace_id AND f.name=EXCLUDED.name
       AND f.private_uid IS NOT DISTINCT FROM EXCLUDED.private_uid",
  )
  .bind(id)
  .bind(workspace)
  .bind(private_uid)
  .bind(name)
  .execute(&state.pg_pool)
  .await
  .map_err(unavailable)?;
  if result.rows_affected() == 0 {
    return Err(error::ErrorConflict("文件夹状态已变化，请重试"));
  }
  Ok(HttpResponse::NoContent().finish())
}

async fn check_folder(
  connection: &mut PgConnection,
  workspace: Uuid,
  uid: i64,
  visibility: &str,
  folder: Option<Uuid>,
) -> actix_web::Result<()> {
  if let Some(folder) = folder {
    let private_uid = (visibility == "private").then_some(uid);
    let matched: bool = sqlx::query_scalar(
      "SELECT EXISTS(SELECT 1 FROM af_workspace_agent_folder
       WHERE id=$1 AND workspace_id=$2 AND private_uid IS NOT DISTINCT FROM $3)",
    )
    .bind(folder)
    .bind(workspace)
    .bind(private_uid)
    .fetch_one(connection)
    .await
    .map_err(unavailable)?;
    if !matched {
      return Err(error::ErrorNotFound("文件夹不存在或无权使用"));
    }
  }
  Ok(())
}

#[derive(Deserialize)]
struct FolderPlacement {
  #[serde(deserialize_with = "Deserialize::deserialize")]
  folder_id: Option<Uuid>,
}

async fn move_to_folder(
  auth: Authorization,
  path: web::Path<(Uuid, Uuid)>,
  state: web::Data<AppState>,
  body: web::Json<FolderPlacement>,
) -> actix_web::Result<HttpResponse> {
  let (workspace, id) = *path;
  let (uid, role) = workspace_agent_access(&auth, workspace, &state).await?;
  let mut tx = state.pg_pool.begin().await.map_err(unavailable)?;
  lock(&mut tx, id).await?;
  let row = lookup(&mut tx, uid, workspace, id).await?;
  if !can_edit(role, &row.visibility) {
    return Err(error::ErrorForbidden("无权移动此智能体"));
  }
  check_folder(&mut tx, workspace, uid, &row.visibility, body.folder_id).await?;
  sqlx::query("UPDATE af_workspace_agent SET folder_id=$2 WHERE id=$1")
    .bind(id)
    .bind(body.folder_id)
    .execute(&mut *tx)
    .await
    .map_err(unavailable)?;
  tx.commit().await.map_err(unavailable)?;
  Ok(HttpResponse::NoContent().finish())
}

async fn settings(
  auth: Authorization,
  path: web::Path<(Uuid, Uuid)>,
  state: web::Data<AppState>,
  client: web::Data<Client>,
) -> actix_web::Result<HttpResponse> {
  let (workspace, id) = *path;
  let (uid, role) = workspace_agent_access(&auth, workspace, &state).await?;
  let mut connection = state.pg_pool.acquire().await.map_err(unavailable)?;
  let row = lookup(&mut connection, uid, workspace, id).await?;
  drop(connection);
  let (mut agent, token) = if let Some(native) = row.native_id() {
    let token = template_token(&state.pg_pool, &client, row.legacy_owner()).await?;
    let agent = client
      .workspace_agent(&token, native)
      .await
      .map_err(upstream)?
      .ok_or_else(missing)?;
    (Some(agent), Some(token))
  } else {
    (None, None)
  };
  let mut profile = row.profile(uid, agent.as_ref())?;
  let editable = can_edit(role, &row.visibility);
  profile["can_edit"] = json!(editable);
  profile["can_delete"] = json!(editable && row.uid == uid);
  if editable {
    if let (Some(agent), Some(token)) = (agent.as_mut(), token.as_deref()) {
      if let Some(id) = agent["config"]["model_id"]
        .as_str()
        .and_then(|id| Uuid::parse_str(id).ok())
      {
        models::restore_choice(&client, token, id, &mut agent["config"], &mut profile).await;
      }
    }
    let config = agent.as_ref().map(|a| &a["config"]).unwrap_or(&Value::Null);
    add_editor_settings(
      &mut profile,
      config,
      &auth,
      &state,
      &client,
      uid,
      workspace,
      row.visibility == "shared",
    )
    .await?;
  }
  settings_response(profile)
}

async fn add_editor_settings(
  profile: &mut Value,
  config: &Value,
  auth: &Authorization,
  state: &AppState,
  client: &Client,
  uid: i64,
  workspace: Uuid,
  shared_scope: bool,
) -> actix_web::Result<()> {
  if profile["knowledge_scope"] == "selected" {
    let session = library::Session::load_workspaces(client, auth.uuid()?, uid, &auth.token)
      .await
      .map_err(unavailable)?;
    let mut connection = state.pg_pool.acquire().await.map_err(unavailable)?;
    let available = library::workspace_agent_bases(&mut connection, &session, workspace)
      .await
      .map_err(unavailable)?;
    let selected = config["knowledge_bases"].as_array();
    profile["knowledge_base_ids"] = json!(available
      .into_iter()
      .filter(|(base, _)| !shared_scope || base["visibility"] == "shared")
      .filter(|(base, native)| selected
        .is_some_and(|ids| ids.contains(&base["id"]) || ids.iter().any(|id| id == native.as_str())))
      .map(|(base, _)| base["id"].clone())
      .collect::<Vec<_>>());
  }
  profile["retrieve_kb_only_when_mentioned"] =
    json!(config["retrieve_kb_only_when_mentioned"] == true);
  profile["advanced_settings"] = Value::Object(
    ADVANCED_FIELDS
      .iter()
      .filter_map(|&field| {
        config
          .get(field)
          .filter(|value| !value.is_null())
          .map(|value| (field.to_owned(), value.clone()))
      })
      .collect(),
  );
  Ok(())
}

fn settings_response(profile: Value) -> actix_web::Result<HttpResponse> {
  Ok(
    HttpResponse::Ok()
      .insert_header(("Cache-Control", "no-store"))
      .json(profile),
  )
}

async fn knowledge_bases(
  query: web::Query<builtin::ScopeQuery>,
  auth: Authorization,
  workspace: web::Path<Uuid>,
  state: web::Data<AppState>,
  client: web::Data<Client>,
) -> actix_web::Result<HttpResponse> {
  let uid = workspace_user(&auth, *workspace, &state).await?;
  let session = library::Session::load_workspaces(&client, auth.uuid()?, uid, &auth.token)
    .await
    .map_err(unavailable)?;
  let mut items =
    library::workspace_agent_base_choices(&state.pg_pool, &client, &session, *workspace)
      .await
      .map_err(unavailable)?;
  if query.shared() {
    items.retain(|base| base["visibility"] == "shared");
  }
  Ok(
    HttpResponse::Ok()
      .insert_header(("Cache-Control", "no-store"))
      .json(json!({"items":items})),
  )
}

async fn type_presets(
  query: web::Query<SettingsOptions>,
  auth: Authorization,
  workspace: web::Path<Uuid>,
  state: web::Data<AppState>,
  client: web::Data<Client>,
) -> actix_web::Result<HttpResponse> {
  let uid = require_scoped_editor(
    &auth,
    *workspace,
    &state,
    query.visibility.unwrap_or_default(),
  )
  .await?;
  let token = option_token(&state, &client, &auth, uid, *workspace, query.template_id).await?;
  let items = client.agent_type_presets(&token).await.map_err(upstream)?;
  Ok(HttpResponse::Ok().json(json!({"items":items})))
}

#[derive(Deserialize)]
struct SettingsOptions {
  template_id: Option<Uuid>,
  sandbox_config_id: Option<Uuid>,
  visibility: Option<Visibility>,
}

async fn option_token(
  state: &AppState,
  client: &Client,
  auth: &Authorization,
  uid: i64,
  workspace: Uuid,
  template: Option<Uuid>,
) -> actix_web::Result<String> {
  if let Some(id) = template {
    // New templates use the service tenant. Recognize existing mappings only
    // inside the caller's workspace and visibility boundary.
    let mapping: Option<Mapping> = sqlx::query_as(&format!("{VISIBLE} AND a.id=$3"))
      .bind(uid)
      .bind(workspace)
      .bind(id)
      .fetch_optional(&state.pg_pool)
      .await
      .map_err(unavailable)?;
    template_token(
      &state.pg_pool,
      client,
      mapping.and_then(|row| row.legacy_owner()),
    )
    .await
  } else {
    owner_token(&state.pg_pool, client, auth.uuid()?).await
  }
}

async fn settings_options(
  auth: Authorization,
  path: web::Path<(Uuid, String)>,
  query: web::Query<SettingsOptions>,
  state: web::Data<AppState>,
  client: web::Data<Client>,
) -> actix_web::Result<HttpResponse> {
  let (workspace, kind) = path.into_inner();
  let uid = require_scoped_editor(
    &auth,
    workspace,
    &state,
    query.visibility.unwrap_or_default(),
  )
  .await?;
  let items = if kind == "chat-models" {
    let mut connection = state.pg_pool.acquire().await.map_err(unavailable)?;
    models::choices(
      &mut connection,
      workspace,
      uid,
      query.visibility.unwrap_or_default(),
    )
    .await?
  } else if kind == "rerank-models" {
    let mut connection = state.pg_pool.acquire().await.map_err(unavailable)?;
    agent_library::rerank_options(&mut connection, &client, workspace)
      .await
      .map_err(unavailable)?
  } else if kind == "models" {
    let token = owner_token(&state.pg_pool, &client, auth.uuid()?).await?;
    client
      .workspace_agent_models(&token, workspace)
      .await
      .map_err(upstream)?
  } else {
    let token = option_token(&state, &client, &auth, uid, workspace, query.template_id).await?;
    client
      .workspace_agent_options(&token, &kind, query.sandbox_config_id)
      .await
      .map_err(upstream)?
  };
  Ok(
    HttpResponse::Ok()
      .insert_header(("Cache-Control", "no-store"))
      .json(json!({"items":items})),
  )
}

const ADVANCED_FIELDS: &[&str] = &[
  "system_prompt_id",
  "context_template",
  "context_template_id",
  "rewrite_prompt_system",
  "rewrite_prompt_user",
  "fallback_strategy",
  "fallback_response",
  "fallback_prompt",
  "model_id",
  "rerank_model_id",
  "query_understand_model_id",
  "temperature",
  "max_completion_tokens",
  "reasoning_effort",
  "citation_enabled",
  "max_iterations",
  "llm_call_timeout",
  "retain_retrieval_history",
  "history_turns",
  "enable_rewrite",
  "faq_priority_enabled",
  "faq_direct_answer_threshold",
  "faq_score_boost",
  "question_suggestions",
  "web_search_provider_id",
  "web_search_max_results",
  "web_fetch_enabled",
  "web_fetch_top_n",
  "image_upload_enabled",
  "vlm_model_id",
  "attachment_image_understanding",
  "attachment_ocr_max_pages",
  "image_storage_provider",
  "audio_upload_enabled",
  "asr_model_id",
  "attachment_parse_wait_timeout_sec",
  "chat_parser_engine_rules",
  "allowed_tools",
  "mcp_selection_mode",
  "mcp_services",
  "mcp_auth_wait_timeout",
  "access_level",
  "sandbox_config_id",
  "skills_selection_mode",
  "selected_skills",
];

fn valid_advanced(field: &str, value: &Value) -> bool {
  if !ADVANCED_FIELDS.contains(&field) {
    return false;
  }
  let text = |limit| {
    value
      .as_str()
      .is_some_and(|s| s.chars().count() <= limit && !s.contains('\0'))
  };
  let integer = |min, max| value.as_i64().is_some_and(|n| (min..=max).contains(&n));
  let list = |limit: usize, width: usize| {
    value.as_array().is_some_and(|items| {
      items.len() <= limit
        && items.iter().all(|item| {
          item
            .as_str()
            .is_some_and(|s| !s.is_empty() && s.chars().count() <= width && !s.contains('\0'))
        })
    })
  };
  match field {
    "temperature" => value.as_f64().is_some_and(|v| (0.0..=1.0).contains(&v)),
    "max_iterations" => value.as_i64() == Some(-1) || integer(2, 50),
    "max_completion_tokens" => value.as_i64() == Some(0) || integer(100, 100_000),
    "llm_call_timeout" | "mcp_auth_wait_timeout" => integer(0, 3600),
    "attachment_parse_wait_timeout_sec" => integer(0, 600),
    "history_turns" => integer(1, 100),
    "attachment_ocr_max_pages" => integer(0, 64),
    "web_search_max_results" | "web_fetch_top_n" => integer(1, 10),
    "faq_direct_answer_threshold" => value.as_f64().is_some_and(|v| (0.7..=1.0).contains(&v)),
    "faq_score_boost" => value.as_f64().is_some_and(|v| (1.0..=2.0).contains(&v)),
    "fallback_strategy" => matches!(value.as_str(), Some("fixed" | "model")),
    "sandbox_config_id" => value
      .as_str()
      .is_some_and(|s| s.is_empty() || Uuid::parse_str(s).is_ok()),
    "context_template"
    | "rewrite_prompt_system"
    | "rewrite_prompt_user"
    | "fallback_response"
    | "fallback_prompt" => text(64_000),
    "allowed_tools" | "mcp_services" => list(256, 200),
    "selected_skills" => list(50, 200),
    "skills_selection_mode" | "mcp_selection_mode" => {
      matches!(value.as_str(), Some("all" | "selected" | "none"))
    },
    "access_level" => matches!(value.as_str(), Some("read_only" | "confirm" | "auto_write")),
    "reasoning_effort" => matches!(
      value.as_str(),
      Some("" | "off" | "auto" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max")
    ),
    "question_suggestions" => valid_suggestions(value),
    "chat_parser_engine_rules" => value.as_array().is_some_and(|rules| {
      rules.len() <= 96
        && rules.iter().all(|rule| {
          rule.as_object().is_some_and(|row| {
            row.keys().all(|k| {
              matches!(
                k.as_str(),
                "file_types" | "engine" | "xlsx_first_row_as_header"
              )
            }) && rule["engine"]
              .as_str()
              .is_some_and(|engine| !engine.is_empty() && engine.len() <= 100)
              && rule["file_types"].as_array().is_some_and(|types| {
                !types.is_empty()
                  && types.len() <= 96
                  && types.iter().all(|kind| {
                    kind
                      .as_str()
                      .is_some_and(|s| s.len() <= 32 && !s.contains('\0'))
                  })
              })
              && (rule["xlsx_first_row_as_header"].is_null()
                || rule["xlsx_first_row_as_header"].is_boolean())
          })
        })
    }),
    "system_prompt_id"
    | "context_template_id"
    | "model_id"
    | "rerank_model_id"
    | "query_understand_model_id"
    | "web_search_provider_id"
    | "vlm_model_id"
    | "asr_model_id"
    | "image_storage_provider" => text(200),
    _ => value.is_boolean(),
  }
}

fn valid_suggestions(value: &Value) -> bool {
  let Some(sections) = value.as_object() else {
    return false;
  };
  !sections.is_empty()
    && sections.iter().all(|(section, settings)| {
      let starter = match section.as_str() {
        "starters" => true,
        "follow_ups" => false,
        _ => return false,
      };
      settings.as_object().is_some_and(|settings| {
        settings.iter().all(|(key, v)| match key.as_str() {
          "enabled" => v.is_boolean(),
          "suppress_on_fallback"
          | "suppress_when_answer_asks_question"
          | "knowledge_fallback"
          | "allow_regenerate"
            if !starter =>
          {
            v.is_boolean()
          },
          "mode" => {
            matches!(v.as_str(), Some("knowledge" | "hybrid"))
              || (starter && v == "curated")
              || (!starter && v == "generated")
          },
          "count" => v
            .as_u64()
            .is_some_and(|n| (1..=if starter { 8 } else { 5 }).contains(&n)),
          "items" if starter => v.as_array().is_some_and(|items| {
            items.len() <= 8
              && items.iter().all(|i| {
                i.as_str().is_some_and(|s| {
                  !s.trim().is_empty() && s.chars().count() <= 200 && !s.contains('\0')
                })
              })
          }),
          "model_id" | "additional_instruction" if !starter => v.as_str().is_some_and(|s| {
            s.chars().count() <= if key == "model_id" { 200 } else { 2000 } && !s.contains('\0')
          }),
          "max_context_turns" if !starter => v.as_u64().is_some_and(|n| (1..=5).contains(&n)),
          "categories" if !starter => v.as_array().is_some_and(|items| {
            (1..=3).contains(&items.len())
              && items
                .iter()
                .all(|i| matches!(i.as_str(), Some("clarify" | "deepen" | "action")))
          }),
          _ => false,
        })
      })
    })
}

#[derive(Deserialize)]
struct Settings {
  name: String,
  instructions: String,
  description: Option<String>,
  agent_type: Option<String>,
  memory_enabled: Option<bool>,
  visibility: Visibility,
  folder_id: Option<Uuid>,
  mode: Option<String>,
  knowledge_scope: Option<String>,
  knowledge_base_ids: Option<Vec<Uuid>>,
  supported_file_types: Option<Vec<String>>,
  retrieve_kb_only_when_mentioned: Option<bool>,
  multi_turn: Option<bool>,
  web_search: Option<bool>,
  #[serde(default)]
  advanced_settings: serde_json::Map<String, Value>,
}

// VISIBLE restricts private rows to their owner. Roles govern collaboration only.
fn can_edit(role: Role, visibility: &str) -> bool {
  visibility == "private" || (visibility == "shared" && role == Role::Admin)
}

async fn require_scoped_editor(
  auth: &Authorization,
  workspace: Uuid,
  state: &AppState,
  visibility: Visibility,
) -> actix_web::Result<i64> {
  let (uid, role) = workspace_agent_access(auth, workspace, state).await?;
  if !can_edit(role, visibility.as_str()) {
    return Err(error::ErrorForbidden("只有智能体管理员可以配置协作智能体"));
  }
  Ok(uid)
}

async fn require_editor(
  auth: &Authorization,
  workspace: Uuid,
  state: &AppState,
) -> actix_web::Result<i64> {
  let (uid, role) = workspace_agent_access(auth, workspace, state).await?;
  if role != Role::Admin {
    return Err(error::ErrorForbidden("只有智能体管理员可以配置智能体"));
  }
  Ok(uid)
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
    update_native(client, token, id, native, patch).await?;
    return Ok(native);
  }
  validate_skill_settings(client, token, &Value::Null, patch).await?;
  client
    .create_workspace_agent(token, id, patch)
    .await
    .map_err(upstream)
}

async fn validate_skill_settings(
  client: &Client,
  token: &str,
  current: &Value,
  patch: &Value,
) -> actix_web::Result<()> {
  let keys = [
    "sandbox_config_id",
    "skills_selection_mode",
    "selected_skills",
  ];
  if keys.iter().all(|key| patch.get(*key).is_none()) {
    return Ok(());
  }
  let setting = |key: &str| patch.get(key).unwrap_or(&current[key]);
  let sandbox = setting("sandbox_config_id")
    .as_str()
    .and_then(|id| Uuid::parse_str(id).ok());
  if !matches!(
    setting("skills_selection_mode").as_str(),
    Some("all" | "selected")
  ) {
    return Ok(());
  }
  let sandbox = sandbox.ok_or_else(|| error::ErrorBadRequest("请先为智能体选择沙箱"))?;
  if setting("skills_selection_mode") == "selected" {
    if let Some(names) = setting("selected_skills")
      .as_array()
      .filter(|names| !names.is_empty())
    {
      let items = client
        .workspace_agent_options(token, "skills", Some(sandbox))
        .await
        .map_err(upstream)?;
      if names
        .iter()
        .any(|name| !items.iter().any(|item| item["id"] == *name))
      {
        return Err(error::ErrorBadRequest(
          "部分技能在所选沙箱中不可用，请重新选择",
        ));
      }
    }
  }
  Ok(())
}

async fn update_native(
  client: &Client,
  token: &str,
  id: Uuid,
  native: Uuid,
  settings: &Value,
) -> actix_web::Result<()> {
  let mut patch = settings.clone();
  if let Some(description) = settings["description"].as_str() {
    patch["description"] = json!(marked_workspace_description(id, description));
  }
  if [
    "agent_type",
    "memory_enabled",
    "supported_file_types",
    "retrieve_kb_only_when_mentioned",
  ]
  .iter()
  .any(|field| patch.get(field).is_some())
    || ADVANCED_FIELDS
      .iter()
      .any(|field| patch.get(*field).is_some())
  {
    // The native PATCH handler does not accept these config fields.
    let current = client
      .workspace_agent(token, native)
      .await
      .map_err(upstream)?
      .ok_or_else(missing)?;
    validate_skill_settings(client, token, &current["config"], &patch).await?;
    client
      .replace_workspace_agent_settings(token, &current, &patch)
      .await
      .map_err(upstream)
  } else {
    client
      .update_workspace_agent(token, native, &patch)
      .await
      .map_err(upstream)
  }
}

async fn save(
  auth: Authorization,
  path: web::Path<(Uuid, Uuid)>,
  state: web::Data<AppState>,
  client: web::Data<Client>,
  body: web::Json<Settings>,
) -> actix_web::Result<HttpResponse> {
  let (workspace, id) = *path;
  let uid = require_scoped_editor(&auth, workspace, &state, body.visibility).await?;
  validate_settings(&body)?;
  let name = body.name.trim();
  let mut tx = state.pg_pool.begin().await.map_err(unavailable)?;
  lock(&mut tx, id).await?;
  check_folder(
    &mut tx,
    workspace,
    uid,
    body.visibility.as_str(),
    body.folder_id,
  )
  .await?;
  sqlx::query("INSERT INTO af_workspace_agent(id,workspace_id,uid,visibility,name,instructions,folder_id) VALUES ($1,$2,$3,$4,$5,$6,$7) ON CONFLICT DO NOTHING")
    .bind(id).bind(workspace).bind(uid).bind(body.visibility.as_str()).bind(name).bind(body.instructions.trim())
    .bind(body.folder_id)
    .execute(&mut *tx).await.map_err(unavailable)?;
  let row = lookup(&mut tx, uid, workspace, id).await?;
  if row.visibility != body.visibility.as_str() {
    return Err(error::ErrorForbidden("无权修改此智能体"));
  }
  let token = template_token(&mut *tx, &client, row.legacy_owner()).await?;
  let mut patch = settings_patch(
    &mut tx,
    &auth,
    &client,
    uid,
    workspace,
    &token,
    &body,
    row.visibility == "shared",
  )
  .await?;
  if let Some(model) = models::selected_choice(&mut tx, workspace, uid, &body).await? {
    patch["model_id"] = json!(
      models::bind(
        &mut tx,
        &state,
        &client,
        &token,
        workspace,
        uid,
        body.visibility,
        &model
      )
      .await?
    );
  }
  if row.legacy_owner().is_none()
    && (row.native_id().is_none() || patch.get("description").is_some())
  {
    patch["description"] = json!(ponynotes_weknora::agent_catalog::attributed_description(
      &row.creator_name,
      workspace,
      patch["description"].as_str().unwrap_or("")
    ));
  }
  if let Some(native) = row.native_id() {
    update_native(&client, &token, row.marker(workspace), native, &patch).await?;
  } else {
    let native = ensure_native(&client, &token, row.marker(workspace), &patch).await?;
    link(&mut tx, id, native).await?;
  }
  tx.commit().await.map_err(unavailable)?;
  Ok(HttpResponse::NoContent().finish())
}

fn validate_settings(body: &Settings) -> actix_web::Result<()> {
  let name = body.name.trim();
  if name.is_empty()
    || name.chars().count() > 100
    || name.chars().any(char::is_control)
    || body.instructions.chars().count() > 4000
    || body.instructions.contains('\0')
    || body
      .description
      .as_deref()
      .is_some_and(|description| description.chars().count() > 1000 || description.contains('\0'))
    || body
      .agent_type
      .as_deref()
      .is_some_and(|agent_type| agent_type.is_empty() || agent_type.len() > 64)
    || body
      .mode
      .as_deref()
      .is_some_and(|mode| !matches!(mode, "quick-answer" | "smart-reasoning"))
    || body
      .knowledge_scope
      .as_deref()
      .is_some_and(|scope| !matches!(scope, "all" | "selected" | "none"))
    || match (&body.knowledge_base_ids, body.knowledge_scope.as_deref()) {
      (Some(ids), Some("selected")) => {
        ids.is_empty() || ids.len() > 50 || ids.iter().collect::<HashSet<_>>().len() != ids.len()
      },
      (None, Some("selected")) | (Some(_), _) => true,
      _ => false,
    }
    || body.supported_file_types.as_ref().is_some_and(|types| {
      let supported = ponynotes_weknora::attachments::NATIVE_EXTENSIONS;
      types.len() > supported.len() || types.iter().any(|kind| !supported.contains(&kind.as_str()))
    })
    || body
      .advanced_settings
      .iter()
      .any(|(field, value)| !valid_advanced(field, value))
  {
    return Err(error::ErrorBadRequest("智能体设置无效"));
  }
  Ok(())
}

async fn settings_patch(
  connection: &mut PgConnection,
  auth: &Authorization,
  client: &Client,
  uid: i64,
  workspace: Uuid,
  token: &str,
  body: &Settings,
  shared_scope: bool,
) -> actix_web::Result<Value> {
  if let Some(id) = body
    .advanced_settings
    .get("rerank_model_id")
    .and_then(Value::as_str)
    .filter(|id| !id.is_empty())
  {
    let options = agent_library::rerank_options(connection, client, workspace)
      .await
      .map_err(unavailable)?;
    if !options.iter().any(|model| model["id"] == id) {
      return Err(error::ErrorBadRequest(
        "所选 ReRank 模型已不可用，请重新选择",
      ));
    }
  }
  let knowledge_bases = if let Some(ids) = &body.knowledge_base_ids {
    let session = library::Session::load_workspaces(client, auth.uuid()?, uid, &auth.token)
      .await
      .map_err(unavailable)?;
    let available = library::workspace_agent_bases(connection, &session, workspace)
      .await
      .map_err(unavailable)?;
    let native_ids = ids
      .iter()
      .map(|id| {
        available
          .iter()
          .find(|(base, _)| {
            base["id"] == id.to_string() && (!shared_scope || base["visibility"] == "shared")
          })
          .map(|(_, native)| native)
          .ok_or_else(|| error::ErrorForbidden("所选知识库已删除或无权访问，请重新选择"))
      })
      .collect::<actix_web::Result<Vec<_>>>()?;
    json!(native_ids)
  } else if body.knowledge_scope.is_some() {
    json!([])
  } else {
    Value::Null
  };
  let mut patch = json!({});
  if let Some(agent_type) = &body.agent_type {
    let presets = client.agent_type_presets(token).await.map_err(upstream)?;
    let preset = presets
      .iter()
      .find(|preset| preset["id"] == agent_type.as_str())
      .ok_or_else(|| error::ErrorBadRequest("智能体类型已不可用，请重新选择"))?;
    if let Some(config) = preset["config"].as_object() {
      patch = json!(config);
      if patch.get("supported_file_types").is_none() {
        patch["supported_file_types"] = json!([]);
      }
    }
    patch["agent_type"] = json!(agent_type);
  }
  patch["name"] = json!(body.name.trim());
  patch["system_prompt"] = json!(body.instructions.trim());
  for (field, value) in [
    (
      "description",
      json!(body.description.as_deref().map(str::trim)),
    ),
    ("agent_mode", json!(body.mode)),
    ("kb_selection_mode", json!(body.knowledge_scope)),
    ("knowledge_bases", knowledge_bases),
    ("supported_file_types", json!(body.supported_file_types)),
    (
      "retrieve_kb_only_when_mentioned",
      json!(body.retrieve_kb_only_when_mentioned),
    ),
    ("multi_turn_enabled", json!(body.multi_turn)),
    ("web_search_enabled", json!(body.web_search)),
    ("memory_enabled", json!(body.memory_enabled)),
  ] {
    if !value.is_null() {
      patch[field] = value;
    }
  }
  patch
    .as_object_mut()
    .unwrap()
    .extend(body.advanced_settings.clone());
  Ok(patch)
}

async fn delete(
  auth: Authorization,
  path: web::Path<(Uuid, Uuid)>,
  state: web::Data<AppState>,
  client: web::Data<Client>,
) -> actix_web::Result<HttpResponse> {
  let (workspace, id) = *path;
  let (uid, role) = workspace_agent_access(&auth, workspace, &state).await?;
  let mut tx = state.pg_pool.begin().await.map_err(unavailable)?;
  lock(&mut tx, id).await?;
  let row: Option<(Option<Uuid>, Option<Uuid>, bool)> = sqlx::query_as(
    "SELECT weknora_agent_id,service_agent_id,deleted_at IS NOT NULL FROM af_workspace_agent
     WHERE id=$1 AND workspace_id=$2 AND uid=$3 AND (visibility='private' OR $4)
     AND EXISTS(SELECT 1 FROM af_workspace_member WHERE uid=$3 AND workspace_id=$2)",
  )
  .bind(id)
  .bind(workspace)
  .bind(uid)
  .bind(role == Role::Admin)
  .fetch_optional(&mut *tx)
  .await
  .map_err(unavailable)?;
  let (legacy, central, deleted) = row.ok_or_else(missing)?;
  if !deleted {
    let legacy_owner = (central.is_none() && legacy.is_some()).then_some(auth.uuid()?);
    let token = template_token(&mut *tx, &client, legacy_owner).await?;
    let native = match central.or(legacy) {
      Some(native) => Some(native),
      None => client
        .find_workspace_agent(
          &token,
          ponynotes_weknora::agent_catalog::service_template_marker(id, auth.uuid()?, workspace),
        )
        .await
        .map_err(upstream)?,
    };
    if let (Some(source), Some(_)) = (legacy, central) {
      let source_token = owner_token(&mut *tx, &client, auth.uuid()?).await?;
      client
        .delete_workspace_agent(&source_token, source)
        .await
        .map_err(upstream)?;
    }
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
  path: web::Path<(Uuid, String, Uuid)>,
  query: web::Query<builtin::ScopeQuery>,
  state: web::Data<AppState>,
  client: web::Data<Client>,
) -> actix_web::Result<HttpResponse> {
  let (workspace, id, chat) = path.into_inner();
  let uid = workspace_user(&auth, workspace, &state).await?;
  let agent = if let Ok(id) = Uuid::parse_str(&id) {
    resolve(&state, &client, uid, workspace, id, true).await?.0
  } else {
    let selection = builtin::selection(id)?;
    let token = owner_token(&state.pg_pool, &client, auth.uuid()?).await?;
    let native = builtin::native(&client, &token, &selection).await?;
    builtin::effective(
      &state,
      workspace,
      (!query.shared()).then_some(uid),
      query.shared(),
      native,
    )
    .await?
    .0
  };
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
    .bind(uid).bind(workspace).bind(chat).bind(json!({"mode":agent["mode"],"origin_agent":origin,"selected_agent":agent,"agent_selected":true})).execute(&mut *tx).await.map_err(unavailable)?;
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

#[cfg(test)]
mod access_tests {
  use super::*;

  #[sqlx::test(migrations = false)]
  async fn visibility_filters_other_private_and_revoked_shared_agents(pool: sqlx::PgPool) {
    sqlx::raw_sql(r#"
      CREATE TABLE af_workspace_feature_roles(uid bigint,workspace_id uuid,agent_role text);
      CREATE TABLE af_user(uid bigint,uuid uuid,name text,metadata jsonb);
      CREATE TABLE af_workspace_member(uid bigint,workspace_id uuid);
      CREATE TABLE af_workspace_agent(id uuid,uid bigint,workspace_id uuid,visibility text,name text,
        instructions text,weknora_agent_id uuid,service_agent_id uuid,folder_id uuid,deleted_at timestamptz);
      INSERT INTO af_user SELECT n,gen_random_uuid(),'user'||n,'{}' FROM generate_series(1,2)n;
    "#).execute(&pool).await.unwrap();
    let workspace = Uuid::new_v4();
    sqlx::query("INSERT INTO af_workspace_feature_roles VALUES (1,$1,'none')")
      .bind(workspace)
      .execute(&pool)
      .await
      .unwrap();
    sqlx::query("INSERT INTO af_workspace_member VALUES (1,$1),(2,$1)")
      .bind(workspace)
      .execute(&pool)
      .await
      .unwrap();
    sqlx::query("INSERT INTO af_workspace_agent(id,uid,workspace_id,visibility,name,instructions)
      SELECT gen_random_uuid(),uid,workspace_id,v,'sample','' FROM af_workspace_member CROSS JOIN unnest(ARRAY['private','shared']) v")
      .execute(&pool).await.unwrap();
    for (name, role, count) in [
      ("none", Role::None, 1),
      ("member", Role::Member, 3),
      ("admin", Role::Admin, 3),
    ] {
      sqlx::query("UPDATE af_workspace_feature_roles SET agent_role=$1")
        .bind(name)
        .execute(&pool)
        .await
        .unwrap();
      let rows: Vec<Mapping> = sqlx::query_as(VISIBLE)
        .bind(1i64)
        .bind(workspace)
        .fetch_all(&pool)
        .await
        .unwrap();
      assert_eq!(rows.len(), count);
      assert!(rows
        .iter()
        .all(|row| row.visibility == "shared" || row.uid == 1));
      assert!(can_edit(role, "private"));
      assert_eq!(can_edit(role, "shared"), role == Role::Admin);
    }
    sqlx::query("DELETE FROM af_workspace_feature_roles")
      .execute(&pool)
      .await
      .unwrap();
    let rows: Vec<Mapping> = sqlx::query_as(VISIBLE)
      .bind(1i64)
      .bind(workspace)
      .fetch_all(&pool)
      .await
      .unwrap();
    assert!(rows.is_empty());
  }
}
