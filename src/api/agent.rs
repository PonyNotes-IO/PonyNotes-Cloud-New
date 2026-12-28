//! Project model discovery and a scoped OpenAI proxy.
use actix_web::{error, web, HttpRequest, HttpResponse, Scope};
use appflowy_ai_client::{AIModel, ModelLimits};
use futures_util::StreamExt;
use redis::AsyncCommands;
use serde_json::{json, Value};

use crate::{biz::authentication::jwt::UserUuid, state::AppState};

mod conversations;
pub(crate) use conversations::authorize_artifact_blob;
pub(crate) mod automation_auth;
mod automations;
pub(crate) mod custom_models;
mod note_tools;
mod workspace_agents;

const SESSION_SECONDS: u64 = 86400;

pub fn agent_scope() -> Scope {
  web::scope("/agent")
    .service(custom_models::scope())
    .service(
      web::resource("/note-tools")
        .app_data(web::JsonConfig::default().limit(1024 * 1024))
        .route(web::post().to(note_tools::rpc)),
    )
    .route(
      "/conversations/{workspace_id}/artifacts",
      web::get().to(conversations::list_artifacts),
    )
    .route(
      "/conversations/{workspace_id}/agents",
      web::get().to(conversations::agent_catalog),
    )
    .service(
      web::resource("/conversations/{workspace_id}/suggested-questions")
        .app_data(web::JsonConfig::default().limit(16 * 1024))
        .route(web::post().to(conversations::starter_questions)),
    )
    .route(
      "/conversations/{workspace_id}/references",
      web::get().to(conversations::reference_catalog),
    )
    .route(
      "/conversations/{workspace_id}/references/{knowledge_id}",
      web::get().to(conversations::reference_file),
    )
    .route(
      "/conversations/{workspace_id}/history",
      web::get().to(conversations::list_transcripts),
    )
    .service(workspace_agents::scope())
    .service(conversations::scope())
    .service(conversations::collection_scope())
    .route("/automations", web::get().to(automations::list_personal))
    .service(automations::scope())
    .route("/models", web::get().to(models))
    .route("/usage", web::get().to(usage))
    .route("/session", web::post().to(create_session))
    .route("/session", web::delete().to(revoke_session))
    .service(
      web::resource("/workspaces/{workspace_id}/chat/completions")
        .app_data(web::JsonConfig::default().limit(20 * 1024 * 1024))
        .route(web::post().to(completions)),
    )
    .service(
      web::resource("/chat/completions")
        .app_data(web::JsonConfig::default().limit(20 * 1024 * 1024))
        .route(web::post().to(completions)),
    )
}

async fn user_uid(user: &UserUuid, state: &AppState) -> actix_web::Result<i64> {
  state
    .user_cache
    .get_user_uid(user)
    .await
    .map_err(|_| error::ErrorUnauthorized("请重新登录后使用内部模型"))
}

async fn models(user: UserUuid, state: web::Data<AppState>) -> actix_web::Result<HttpResponse> {
  user_uid(&user, &state).await?;
  let models = state.chat_client.agent_models();
  Ok(
    HttpResponse::Ok()
      .insert_header(("Cache-Control", "no-store"))
      .json(json!({"data": models})),
  )
}

/// Conservative floor used when a provider never reported its real limits.
pub(crate) const DEFAULT_CONTEXT_WINDOW: u32 = 128_000;
pub(crate) const DEFAULT_MAX_OUTPUT_TOKENS: u32 = 8_192;

pub(crate) fn builtin_limits(state: &AppState, name: &str) -> ModelLimits {
  AIModel::from_str(name)
    .and_then(|model| state.chat_client.model_limits(model))
    .unwrap_or_default()
}

fn builtin_model(state: &AppState, name: &str) -> actix_web::Result<AIModel> {
  AIModel::from_str(name)
    .filter(|model| state.chat_client.is_model_available(*model))
    .ok_or_else(|| error::ErrorBadRequest("所选内置模型已不可用，请重新选择"))
}

#[derive(serde::Deserialize)]
struct UsageQuery {
  model: Option<String>,
  workspace_id: Option<String>,
}

async fn usage(
  user: UserUuid,
  state: web::Data<AppState>,
  query: web::Query<UsageQuery>,
) -> actix_web::Result<HttpResponse> {
  if let Some(name) = &query.model {
    builtin_model(&state, name)?;
  }
  let uid = user_uid(&user, &state).await?;
  let owner = super::ai::resource_owner_uid(&state, uid, query.workspace_id.as_deref()).await?;
  let remaining = super::ai::check_ai_remaining_by_uid(&state, owner).await?;
  Ok(
    HttpResponse::Ok()
      .insert_header(("Cache-Control", "no-store"))
      .json(
        json!({"unit": "AI_CALLS", "remaining": remaining, "unlimited": remaining == i64::MAX}),
      ),
  )
}

async fn create_session(
  user: UserUuid,
  state: web::Data<AppState>,
) -> actix_web::Result<HttpResponse> {
  let uid = user_uid(&user, &state).await?;
  let token = issue_session_token(&state, uid).await?;
  Ok(
    HttpResponse::Ok()
      .insert_header(("Cache-Control", "no-store"))
      .json(json!({"token": token, "expires_in": SESSION_SECONDS})),
  )
}

async fn issue_session_token(state: &AppState, uid: i64) -> actix_web::Result<String> {
  let token = format!("pn-agent-{}", nanoid::nanoid!(48));
  let mut redis = state.redis_connection_manager.clone();
  let _: () = redis
    .set_ex(format!("agent:session:{token}"), uid, SESSION_SECONDS)
    .await
    .map_err(|_| error::ErrorServiceUnavailable("内部模型会话创建失败"))?;
  Ok(token)
}

fn conversation_model_key(uid: i64, workspace: uuid::Uuid, document: uuid::Uuid) -> String {
  format!("agent:conversation:model:{uid}:{workspace}:{document}")
}

async fn revoke_conversation_model(
  state: &AppState,
  uid: i64,
  workspace: uuid::Uuid,
  document: uuid::Uuid,
) -> actix_web::Result<()> {
  let mut redis = state.redis_connection_manager.clone();
  let token: Option<String> = redis::cmd("GETDEL")
    .arg(conversation_model_key(uid, workspace, document))
    .query_async(&mut redis)
    .await
    .map_err(|_| error::ErrorServiceUnavailable("模型会话撤销失败"))?;
  if let Some(token) = token {
    let _: usize = redis
      .del(format!("agent:session:{token}"))
      .await
      .map_err(|_| error::ErrorServiceUnavailable("模型会话撤销失败"))?;
  }
  Ok(())
}

fn session_token(req: &HttpRequest) -> actix_web::Result<&str> {
  let token = req
    .headers()
    .get("Authorization")
    .and_then(|value| value.to_str().ok())
    .and_then(|value| value.strip_prefix("Bearer "))
    .ok_or_else(|| error::ErrorUnauthorized("内部模型会话无效，请重新连接 Agent"))?;
  let valid = if let Some(rest) = token.strip_prefix(automation_auth::AUTOMATION_TOKEN_PREFIX) {
    rest.split_once('-').is_some_and(|(uid, digest)| {
      !uid.is_empty()
        && uid.bytes().all(|c| c.is_ascii_digit())
        && digest.len() == 32
        && digest.bytes().all(|c| c.is_ascii_hexdigit())
    })
  } else {
    token.starts_with("pn-agent-")
      && token.len() == 57
      && token
        .bytes()
        .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
  };
  if !valid {
    return Err(error::ErrorUnauthorized(
      "内部模型会话无效，请重新连接 Agent",
    ));
  }
  Ok(token)
}

async fn revoke_session(
  req: HttpRequest,
  state: web::Data<AppState>,
) -> actix_web::Result<HttpResponse> {
  let token = session_token(&req)?;
  let mut redis = state.redis_connection_manager.clone();
  let _: usize = redis
    .del(format!("agent:session:{token}"))
    .await
    .map_err(|_| error::ErrorServiceUnavailable("内部模型会话撤销失败"))?;
  Ok(HttpResponse::NoContent().finish())
}

async fn completions(
  req: HttpRequest,
  state: web::Data<AppState>,
  payload: web::Json<Value>,
) -> actix_web::Result<HttpResponse> {
  let token = session_token(&req)?;
  let uid = if token.starts_with(automation_auth::AUTOMATION_TOKEN_PREFIX) {
    automation_auth::signer(&state)?
      .automation_uid(token)
      .ok_or_else(|| error::ErrorUnauthorized("自动化凭据无效，请重新保存自动化任务"))?
  } else {
    let mut redis = state.redis_connection_manager.clone();
    let uid: Option<i64> = redis
      .get(format!("agent:session:{token}"))
      .await
      .map_err(|_| error::ErrorServiceUnavailable("内部模型会话查询失败"))?;
    uid.ok_or_else(|| error::ErrorUnauthorized("内部模型会话已过期，请重新连接 Agent"))?
  };
  let body = payload.into_inner();
  if body["model"]
    .as_str()
    .filter(|v| !v.trim().is_empty())
    .is_none()
    || !body["messages"].is_array()
  {
    return Err(error::ErrorBadRequest("请选择内部模型并提供消息"));
  }
  let workspace: Option<String> = state
    .redis_connection_manager
    .clone()
    .get(format!("agent:session:workspace:{token}"))
    .await
    .map_err(|_| error::ErrorServiceUnavailable("内部模型会话查询失败"))?;
  builtin_completion(
    &state,
    uid,
    workspace
      .as_deref()
      .or(req.match_info().get("workspace_id")),
    body,
    "agent",
  )
  .await
}

pub(crate) async fn builtin_completion(
  state: &AppState,
  uid: i64,
  workspace_id: Option<&str>,
  mut body: Value,
  scene: &'static str,
) -> actix_web::Result<HttpResponse> {
  let model = builtin_model(state, body["model"].as_str().unwrap_or_default())?;
  let owner = super::ai::resource_owner_uid(state, uid, workspace_id).await?;
  if super::ai::check_ai_remaining_by_uid(state, owner).await? < 1 {
    return Ok(HttpResponse::PaymentRequired().json(json!({"error": {
      "code": "AI_LIMIT_EXCEEDED", "message": "AI 调用次数已用完，请升级订阅或购买补充包"
    }})));
  }
  let guard = match super::ai_guard::check_agent(state, uid, model, workspace_id, &mut body).await {
    Ok(guard) => guard,
    Err(response) => return Ok(response),
  };
  body["user"] = json!(uid.to_string());
  let streaming = body["stream"] == true;
  let route = state.chat_client.billing_route(
    model,
    body["reasoning_effort"].as_str().unwrap_or("off") != "off",
    None,
  );
  let failed = |outcome| {
    super::ai_billing::record_sample(
      state.pg_pool.clone(),
      owner,
      scene,
      route.clone(),
      Default::default(),
      outcome,
    );
    error::ErrorBadGateway("内置模型请求失败，请稍后重试")
  };
  let response = state
    .chat_client
    .agent_completion(model, body)
    .await
    .map_err(|_| failed("connection_failed"))?;
  if !response.status().is_success() {
    return Err(failed("upstream_error"));
  }
  if streaming {
    let stream = response
      .bytes_stream()
      .map(|result| result.map_err(anyhow::Error::from));
    let stream =
      super::ai_billing::shadow(Box::pin(stream), state.pg_pool.clone(), owner, scene, route);
    return Ok(super::ai_guard::review_stream(
      guard,
      stream,
      state.pg_pool.clone(),
      owner,
    ));
  }
  let body = response
    .json::<Value>()
    .await
    .map_err(|_| failed("invalid_json"))?;
  if crate::biz::ai_billing::collecting() {
    let mut meter = crate::biz::ai_billing::Meter::default();
    meter.observe(&body);
    let outcome = if meter.failed {
      "error"
    } else if meter.usage.is_some() {
      "success"
    } else {
      "missing_usage"
    };
    super::ai_billing::record_sample(state.pg_pool.clone(), owner, scene, route, meter, outcome);
  }
  let body = match super::ai_guard::review_json(&guard, &body).await {
    Ok(body) => body,
    Err(reason) => return Ok(HttpResponse::BadGateway().json(reason.error())),
  };
  super::ai::record_ai_chat_usage_by_uid(&state.pg_pool, owner).await?;
  let tokens =
    appflowy_ai_client::usage::ChatUsage::default().push(format!("data: {body}\n\n").as_bytes());
  super::ai::record_chat_tokens(&state.pg_pool, owner, tokens).await?;
  Ok(HttpResponse::Ok().json(body))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn login_tokens_cannot_be_used_as_agent_session_tokens() {
    let req = actix_web::test::TestRequest::default()
      .insert_header(("Authorization", "Bearer login-jwt"))
      .to_http_request();
    assert!(session_token(&req).is_err());
    let value = format!("pn-agent-{}", nanoid::nanoid!(48));
    let req = actix_web::test::TestRequest::default()
      .insert_header(("Authorization", format!("Bearer {value}")))
      .to_http_request();
    assert_eq!(session_token(&req).unwrap(), value);
  }
}
