use super::{
  add_editor_settings, add_execution_settings, missing, owner_token, require_editor,
  settings_patch, settings_response, unavailable, upstream, validate_settings,
  validate_skill_settings, Settings,
};
use crate::state::AppState;
use actix_web::{error, web, HttpResponse};
use chrono::{DateTime, Utc};
use ponynotes_weknora::{
  agent_catalog::{merge_workspace_agent_config, metadata, Selection},
  conversations::Visibility,
  Client,
};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use sqlx::PgExecutor;
use std::collections::HashMap;
use uuid::Uuid;

use super::Authorization;

#[derive(Deserialize)]
pub(in crate::api::agent) struct ScopeQuery {
  visibility: Option<Visibility>,
}

impl ScopeQuery {
  pub(in crate::api::agent) fn shared(&self) -> bool {
    self.visibility == Some(Visibility::Shared)
  }
}

const OVERRIDES: &str =
  "SELECT DISTINCT ON (builtin_id) builtin_id, private_uid, settings, updated_at
   FROM af_workspace_builtin_agent_settings
   WHERE workspace_id=$1 AND (private_uid=$2 OR ($3 AND private_uid IS NULL))
   AND ($4::text IS NULL OR builtin_id=$4)
   ORDER BY builtin_id, private_uid NULLS LAST";

async fn read<'a>(
  db: impl PgExecutor<'a>,
  workspace: Uuid,
  private_uid: Option<i64>,
  fallback_to_shared: bool,
  id: &str,
) -> actix_web::Result<Option<(Option<i64>, Map<String, Value>)>> {
  let row: Option<(String, Option<i64>, Value, Option<DateTime<Utc>>)> = sqlx::query_as(OVERRIDES)
    .bind(workspace)
    .bind(private_uid)
    .bind(fallback_to_shared)
    .bind(id)
    .fetch_optional(db)
    .await
    .map_err(unavailable)?;
  row
    .map(|(_, uid, settings, _)| match settings {
      Value::Object(fields) => Ok((uid, fields)),
      _ => Err(unavailable("invalid builtin settings")),
    })
    .transpose()
}

pub(super) fn selection(id: String) -> actix_web::Result<Selection> {
  let selection = Selection {
    id,
    source_tenant_id: None,
  };
  if !selection.id.starts_with("builtin-") || !selection.valid() {
    return Err(missing());
  }
  Ok(selection)
}

pub(super) async fn native(
  client: &Client,
  token: &str,
  selection: &Selection,
) -> actix_web::Result<Value> {
  let native = client
    .selected_agent(token, selection)
    .await
    .map_err(upstream)?;
  if native["id"] != selection.id || native["is_builtin"] != true {
    return Err(missing());
  }
  Ok(native)
}

fn apply(preset: &mut Value, mut patch: Map<String, Value>) -> actix_web::Result<()> {
  for key in ["name", "description"] {
    if let Some(value) = patch.remove(key) {
      preset[key] = value;
    }
  }
  let config = preset["config"]
    .as_object_mut()
    .ok_or_else(|| unavailable("invalid builtin config"))?;
  merge_workspace_agent_config(config, patch);
  Ok(())
}

fn profile(
  preset: &Value,
  patch: Option<&Map<String, Value>>,
  shared: bool,
) -> actix_web::Result<Value> {
  let mut profile = metadata(preset, None).map_err(unavailable)?;
  if let Some(name) = patch.and_then(|patch| patch.get("name")) {
    profile["name"] = name.clone();
  }
  if patch.is_some() {
    profile["builtin_configured"] = json!(true);
  }
  if shared {
    profile["builtin_scope"] = json!("shared");
  }
  add_execution_settings(&mut profile, &preset["config"]);
  Ok(profile)
}

pub(in crate::api::agent) async fn apply_catalog(
  state: &AppState,
  client: &Client,
  token: &str,
  workspace: Uuid,
  private_uid: Option<i64>,
  items: &mut [Value],
) -> actix_web::Result<()> {
  let rows: Vec<(
    String,
    Option<i64>,
    sqlx::types::Json<Map<String, Value>>,
    Option<DateTime<Utc>>,
  )> = sqlx::query_as(OVERRIDES)
    .bind(workspace)
    .bind(private_uid)
    .bind(true)
    .bind(None::<&str>)
    .fetch_all(&state.pg_pool)
    .await
    .map_err(unavailable)?;
  let overrides: HashMap<_, _> = rows
    .into_iter()
    .map(|(id, _, patch, updated_at)| (id, (patch.0, updated_at)))
    .collect();
  let mut models = None;
  let mut custom_models = None;
  for item in items.iter_mut().filter(|item| item["group"] == "builtin") {
    if let Some((patch, updated_at)) = item["id"].as_str().and_then(|id| overrides.get(id)) {
      let selection = selection(item["id"].as_str().unwrap().to_owned())?;
      let mut preset = native(client, token, &selection).await?;
      apply(&mut preset, patch.clone())?;
      let mut resolved = profile(&preset, Some(patch), private_uid.is_none())?;
      if let Some(updated_at) = updated_at {
        let native_updated_at = resolved["updated_at"]
          .as_str()
          .and_then(|value| DateTime::parse_from_rfc3339(value).ok());
        if native_updated_at.is_none_or(|native| *updated_at > native.with_timezone(&Utc)) {
          resolved["updated_at"] = json!(updated_at);
        }
      }
      if let Some(id) = preset["config"]["model_id"]
        .as_str()
        .filter(|id| !id.is_empty())
      {
        resolved["model_configured"] = json!(true);
        if id.starts_with("custom:") {
          if custom_models.is_none() {
            let mut db = state.pg_pool.acquire().await.map_err(unavailable)?;
            let visibility = if private_uid.is_some() {
              Visibility::Private
            } else {
              Visibility::Shared
            };
            custom_models = Some(
              super::models::choices(
                &mut db,
                workspace,
                private_uid.unwrap_or_default(),
                visibility,
              )
              .await?,
            );
          }
          resolved["model_name"] = custom_models
            .as_deref()
            .unwrap_or_default()
            .iter()
            .find(|model| model["id"] == id)
            .map(|model| model["name"].clone())
            .unwrap_or(Value::Null);
        } else {
          if models.is_none() {
            models = Some(client.agent_model_names(token).await);
          }
          resolved["model_name"] = json!(models.as_ref().and_then(|names| names.get(id)));
        }
      }
      *item = resolved;
    } else if private_uid.is_none() {
      item["builtin_scope"] = json!("shared");
    }
  }
  Ok(())
}

pub(in crate::api::agent) async fn effective(
  state: &AppState,
  workspace: Uuid,
  private_uid: Option<i64>,
  force_shared: bool,
  mut preset: Value,
) -> actix_web::Result<(Value, Value, bool)> {
  let id = preset["id"].as_str().ok_or_else(missing)?;
  let row = read(&state.pg_pool, workspace, private_uid, true, id).await?;
  let Some((owner, patch)) = row else {
    return Ok((profile(&preset, None, force_shared)?, preset, false));
  };
  apply(&mut preset, patch.clone())?;
  let mut resolved = profile(&preset, Some(&patch), force_shared)?;
  resolved["is_creator"] = json!(owner.is_some());
  Ok((resolved, preset, true))
}

pub(super) async fn settings(
  auth: Authorization,
  path: web::Path<(Uuid, String)>,
  query: web::Query<ScopeQuery>,
  state: web::Data<AppState>,
  client: web::Data<Client>,
) -> actix_web::Result<HttpResponse> {
  let (workspace, id) = path.into_inner();
  let uid = require_editor(&auth, workspace, &state).await?;
  let selection = selection(id)?;
  let shared = query.shared();
  let row = read(
    &state.pg_pool,
    workspace,
    (!shared).then_some(uid),
    shared,
    &selection.id,
  )
  .await?;
  let token = owner_token(&state.pg_pool, &client, auth.uuid()?).await?;
  let mut preset = native(&client, &token, &selection).await?;
  let patch = row.map(|(_, patch)| patch);
  if let Some(patch) = &patch {
    apply(&mut preset, patch.clone())?;
  }
  let mut resolved = profile(&preset, patch.as_ref(), shared)?;
  let config = &preset["config"];
  resolved["instructions"] = json!(config["system_prompt"].as_str().unwrap_or(""));
  add_editor_settings(
    &mut resolved,
    config,
    &auth,
    &state,
    &client,
    uid,
    workspace,
    shared,
  )
  .await?;
  settings_response(resolved)
}

pub(super) async fn save(
  auth: Authorization,
  path: web::Path<(Uuid, String)>,
  state: web::Data<AppState>,
  client: web::Data<Client>,
  body: web::Json<Settings>,
) -> actix_web::Result<HttpResponse> {
  let (workspace, id) = path.into_inner();
  let uid = require_editor(&auth, workspace, &state).await?;
  validate_settings(&body)?;
  if body.folder_id.is_some() {
    return Err(error::ErrorBadRequest("内置智能体设置按工作空间保存"));
  }
  let selection = selection(id)?;
  let token = owner_token(&state.pg_pool, &client, auth.uuid()?).await?;
  let mut preset = native(&client, &token, &selection).await?;
  let shared = body.visibility == Visibility::Shared;
  let private_uid = (!shared).then_some(uid);
  let mut tx = state.pg_pool.begin().await.map_err(unavailable)?;
  sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
    .bind(format!(
      "builtin-agent:{workspace}:{}:{private_uid:?}",
      selection.id
    ))
    .execute(&mut *tx)
    .await
    .map_err(unavailable)?;
  let mut current = read(&mut *tx, workspace, private_uid, shared, &selection.id)
    .await?
    .map(|(_, patch)| patch)
    .unwrap_or_default();
  let patch = settings_patch(
    &mut tx, &auth, &client, uid, workspace, &token, &body, shared,
  )
  .await?;
  super::models::selected_choice(&mut tx, workspace, uid, &body).await?;
  apply(&mut preset, current.clone())?;
  validate_skill_settings(&client, &token, &preset["config"], &patch).await?;
  if patch.get("question_suggestions").is_some() {
    current
      .entry("question_suggestions")
      .or_insert_with(|| json!({}));
  }
  merge_workspace_agent_config(&mut current, patch.as_object().cloned().unwrap_or_default());
  sqlx::query(
    "INSERT INTO af_workspace_builtin_agent_settings(workspace_id,builtin_id,private_uid,settings,updated_at)
     VALUES ($1,$2,$3,$4,statement_timestamp()) ON CONFLICT (workspace_id,builtin_id,private_uid)
     DO UPDATE SET settings=EXCLUDED.settings, updated_at=EXCLUDED.updated_at",
  )
  .bind(workspace)
  .bind(selection.id)
  .bind(private_uid)
  .bind(Value::Object(current))
  .execute(&mut *tx)
  .await
  .map_err(unavailable)?;
  tx.commit().await.map_err(unavailable)?;
  Ok(HttpResponse::NoContent().finish())
}
