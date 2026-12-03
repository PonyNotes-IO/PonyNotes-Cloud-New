use crate::biz::authentication::jwt::Authorization;

mod note_sync;
use crate::biz::subscription::ops::record_usage;
use crate::state::AppState;
use access_control::act::Action;
use actix_web::{web, HttpRequest, HttpResponse, Scope};
use ponynotes_weknora::{embedding, library, Client};
use serde_json::{json, Value};
use shared_entity::dto::subscription_dto::{UsageRecordRequest, UsageType};
use uuid::Uuid;

pub fn knowledge_scope() -> Scope {
  web::scope("/api/knowledge")
    .app_data(web::JsonConfig::default().limit(16384))
    .service(
      web::resource("/{action:save_answer}")
        .app_data(web::JsonConfig::default().limit(2 * 1024 * 1024))
        .route(web::post().to(knowledge)),
    )
    .route("/{action}", web::post().to(knowledge))
}

pub fn knowledge_embedding_scope() -> Scope {
  // Docker-only route: public Nginx explicitly denies /internal/knowledge/.
  web::scope("/internal/knowledge")
    .app_data(web::JsonConfig::default().limit(8000000))
    .route("/{workspace_id}/v1/embeddings", web::post().to(embeddings))
}

fn failure(status: u16) -> HttpResponse {
  let message = match status {
    400 => "知识库参数错误。",
    401 => "登录已过期，请重新登录。",
    403 => "你没有此知识库的访问或管理权限。",
    404 => "知识库接口不存在。",
    409 => "操作冲突，请刷新知识库状态后重试。",
    413 => "图片过大，无法预览。",
    415 => "暂不支持预览此图片格式。",
    422 => "请先为知识库配置 Wiki 生成模型。",
    _ => "知识库暂时不可用，请稍后重试。",
  };
  HttpResponse::build(actix_web::http::StatusCode::from_u16(status).unwrap())
    .insert_header(("Cache-Control", "no-store"))
    .json(json!({"success":false,"message":message}))
}

async fn knowledge(
  auth: Authorization,
  request: HttpRequest,
  action: web::Path<String>,
  payload: web::Json<Value>,
  state: web::Data<AppState>,
  client: web::Data<Client>,
) -> actix_web::Result<HttpResponse> {
  if !library::ACTIONS.contains(&action.as_str()) {
    return Ok(failure(404));
  }
  if !ponynotes_weknora::enabled() {
    return Ok(failure(503));
  }
  let uuid = auth.uuid()?;
  let uid = state.user_cache.get_user_uid(&uuid).await?;
  if action.as_str() != "bases" {
    let workspace = match library::uuid(&payload, "workspace_id") {
      Ok(id) => id,
      Err(_) => return Ok(failure(400)),
    };
    let permission = if matches!(
      action.as_str(),
      "create"
        | "rename"
        | "icon"
        | "duplicate"
        | "delete"
        | "save_answer"
        | "import_url"
        | "web_import_options"
        | "data_source"
        | "workspace_sync"
        | "wiki_enable"
        | "model_save"
        | "model_delete"
        | "model_bind"
    ) {
      Action::Write
    } else {
      Action::Read
    };
    if state
      .workspace_access_control
      .enforce_action(&uid, &workspace, permission)
      .await
      .is_err()
    {
      return Ok(failure(403));
    }
  }
  let result: anyhow::Result<HttpResponse> = async {
    let session = library::Session::authenticate(&client, uuid, uid, &auth.token).await?;
    if action.as_str() == "gallery_image" {
      let (mime, image) =
        library::gallery_image(&state.pg_pool, &client, &session, &auth.token, &payload).await?;
      return Ok(
        HttpResponse::Ok()
          .insert_header(("Cache-Control", "private, no-store"))
          .insert_header(("X-Content-Type-Options", "nosniff"))
          .content_type(mime)
          .body(image),
      );
    }
    let data = if action.as_str() == "workspace_sync" {
      let sources = ponynotes_weknora::note_source::WorkspaceNoteSources::open(
        &state.pg_pool,
        &client,
        &session,
        &payload,
      )
      .await?;
      match payload["operation"].as_str() {
        Some("note_sync") => {
          let access = &state.config.access_control;
          anyhow::ensure!(
            access.is_enabled
              && access.enable_collab_access_control
              && access.enable_workspace_access_control
              && access.enable_realtime_access_control,
            "workspace sync requires document access control"
          );
          let source = sources.source(&payload).await?;
          let user = super::util::realtime_user_for_web_request(request.headers(), uid)?;
          note_sync::start(state.clone(), user, &payload, source).await
        },
        Some("list") => {
          let mut result = sources.execute(&payload).await?;
          let workspace = library::uuid(&payload, "workspace_id")?;
          if let Some(sources) = result["sources"].as_array_mut() {
            for source in sources {
              let id = library::uuid(source, "id")?;
              source["note_sync"] = note_sync::status(&state, uid, workspace, id).await?;
            }
          }
          Ok(result)
        },
        _ => sources.execute(&payload).await,
      }
    } else {
      library::execute(
        &state.pg_pool,
        &client,
        &session,
        &auth.token,
        &action,
        &payload,
      )
      .await
    }?;
    Ok(
      HttpResponse::Ok()
        .insert_header(("Cache-Control", "no-store"))
        .json(json!({"success":true,"data":data})),
    )
  }
  .await;
  Ok(match result {
    Ok(response) => response,
    Err(error) => failure(library::status(&error)),
  })
}

async fn embeddings(
  request: HttpRequest,
  workspace: web::Path<Uuid>,
  payload: web::Json<Value>,
  state: web::Data<AppState>,
  client: web::Data<Client>,
) -> HttpResponse {
  if !ponynotes_weknora::enabled() {
    return failure(503);
  }
  let result: anyhow::Result<Value> = async {
    let proxy: Option<Value> = sqlx::query_scalar(
      "SELECT state->'workspaces'->$1->'embedding_proxy' FROM af_weknora_sync_state WHERE singleton",
    )
    .bind(workspace.to_string())
    .fetch_optional(&state.pg_pool)
    .await?
    .flatten();
    let proxy = proxy.unwrap_or(Value::Null);
    let authorization = request
      .headers()
      .get("Authorization")
      .and_then(|v| v.to_str().ok())
      .unwrap_or("");
    let inference = embedding::prepare(&proxy, authorization, &payload)?;
    // Snapshot the live owner before inference; transfers affect only future requests.
    let owner = embedding::owner(&state.pg_pool, *workspace).await?;
    let response = embedding::infer(&client, &inference).await?;
    let tokens = embedding::tokens(&response)?;
    if tokens > 0 {
      record_usage(
        &state.pg_pool,
        owner,
        UsageRecordRequest {
          usage_type: UsageType::AiTokens,
          usage_count: tokens,
          usage_date: None,
        },
      )
      .await?;
    }
    embedding::response(&proxy, &inference, &response, tokens)
  }
  .await;
  match result {
    Ok(data) => HttpResponse::Ok()
      .insert_header(("Cache-Control", "no-store"))
      .json(data),
    Err(error) => failure(library::status(&error)),
  }
}
