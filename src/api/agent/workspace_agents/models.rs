use super::{
  error, json, unavailable, upstream, Client, PgConnection, Settings, Uuid, Value, Visibility,
};
use crate::{api::agent::custom_models, state::AppState};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use hmac::Mac;
use reqwest::Method;
use secrecy::ExposeSecret;

const MARKER: &str = "PonyNotes knowledge chat agent ";

pub(in crate::api::agent) async fn choices(
  connection: &mut PgConnection,
  workspace: Uuid,
  uid: i64,
  visibility: Visibility,
) -> actix_web::Result<Vec<Value>> {
  let items = ponynotes_weknora::knowledge_chat::options(
    connection,
    &workspace.to_string(),
    uid,
    visibility == Visibility::Private,
    &[],
  )
  .await
  .map_err(unavailable)?;
  Ok(items.into_iter().map(|item| json!({
    "id": item["id"],
    "name": item["display_name"].as_str().filter(|name| !name.is_empty()).or(item["name"].as_str()),
  })).collect())
}

pub(super) async fn selected_choice(
  connection: &mut PgConnection,
  workspace: Uuid,
  uid: i64,
  settings: &Settings,
) -> actix_web::Result<Option<Value>> {
  let Some(alias) = settings
    .advanced_settings
    .get("model_id")
    .and_then(Value::as_str)
    .filter(|id| id.starts_with("custom:"))
  else {
    return Ok(None);
  };
  choices(connection, workspace, uid, settings.visibility)
    .await?
    .into_iter()
    .find(|model| model["id"] == alias)
    .map(Some)
    .ok_or_else(|| error::ErrorForbidden("所选模型已删除或无权使用，请重新选择"))
}

pub(in crate::api::agent) async fn bind(
  connection: &mut PgConnection,
  state: &AppState,
  client: &Client,
  token: &str,
  workspace: Uuid,
  uid: i64,
  visibility: Visibility,
  model: &Value,
) -> actix_web::Result<Uuid> {
  let alias = model["id"]
    .as_str()
    .ok_or_else(|| unavailable("missing model"))?;
  let id = alias
    .strip_prefix("custom:")
    .and_then(|id| Uuid::parse_str(id).ok())
    .ok_or_else(|| unavailable("invalid model"))?;
  let scope = format!("{workspace}/{uid}/{}", visibility.as_str());
  let marker = format!("{MARKER}{scope}/{alias}");
  // Reuse the same engine record if a previous write survived a Cloud rollback.
  sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
    .bind(&marker)
    .execute(connection)
    .await
    .map_err(unavailable)?;
  let response = client
    .agent_request(token, "models", Method::GET, None)
    .await
    .map_err(upstream)?;
  if let Some(id) = response["data"]
    .as_array()
    .into_iter()
    .flatten()
    .find(|item| item["description"] == marker)
    .and_then(|item| item["id"].as_str())
    .and_then(|id| Uuid::parse_str(id).ok())
  {
    return Ok(id);
  }
  let root = std::env::var("PONYNOTES_WEKNORA_EMBEDDING_URL")
    .unwrap_or_else(|_| "http://appflowy_cloud:8000/internal/knowledge".into());
  let credential = URL_SAFE_NO_PAD.encode(
    custom_models::workspace_agent_model_mac(
      state.config.gotrue.jwt_secret.expose_secret(),
      workspace,
      uid,
      visibility,
      id,
    )
    .finalize()
    .into_bytes(),
  );
  let body = json!({
    "name": alias, "display_name": model["name"], "description": marker,
    "type": "KnowledgeQA", "source": "remote",
    "parameters": {"provider": "generic", "interface_type": "openai",
      "base_url": format!("{}/agent-model/{scope}/v1", root.trim_end_matches('/')), "api_key": credential}
  });
  let created = client
    .agent_request(token, "models", Method::POST, Some(&body))
    .await
    .map_err(upstream)?;
  created["data"]["id"]
    .as_str()
    .and_then(|id| Uuid::parse_str(id).ok())
    .ok_or_else(|| unavailable("missing model"))
}

pub(super) async fn restore_choice(
  client: &Client,
  token: &str,
  id: Uuid,
  config: &mut Value,
  profile: &mut Value,
) {
  if let Ok(response) = client
    .agent_request(token, &format!("models/{id}"), Method::GET, None)
    .await
  {
    let model = &response["data"];
    if model["description"]
      .as_str()
      .is_some_and(|description| description.starts_with(MARKER))
    {
      config["model_id"] = model["name"].clone();
    } else {
      profile["model_name"] = model["display_name"]
        .as_str()
        .filter(|name| !name.is_empty())
        .or(model["name"].as_str())
        .into();
    }
  }
}
