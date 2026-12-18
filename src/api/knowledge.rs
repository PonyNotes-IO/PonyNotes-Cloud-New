use crate::biz::authentication::jwt::Authorization;

mod chat;
pub(crate) mod note_sync;
use crate::biz::subscription::ops::record_usage;
use crate::state::AppState;
use access_control::act::Action;
use actix_multipart::form::{tempfile::TempFile, text::Text, MultipartForm, MultipartFormConfig};
use actix_web::{web, HttpRequest, HttpResponse, Scope};
use ponynotes_weknora::{embedding, library, Client};
use serde_json::{json, Value};
use shared_entity::dto::subscription_dto::{UsageRecordRequest, UsageType};
use uuid::Uuid;

pub fn knowledge_scope() -> Scope {
  web::scope("/api/knowledge")
    .app_data(web::JsonConfig::default().limit(16384))
    .service(
      web::resource("/{action:save_answer|save_manual|wiki_create_page|wiki_update_page|faq_write}")
        .app_data(web::JsonConfig::default().limit(2 * 1024 * 1024))
        .route(web::post().to(knowledge)),
    )
    .service(
      web::resource("/{workspace_id}/{base_id}/upload_file")
        .app_data(MultipartFormConfig::default().total_limit(51 * 1024 * 1024))
        .route(web::post().to(upload_file)),
    )
    .service(
      web::resource("/{workspace_id}/{base_id}/upload_folder")
        .app_data(MultipartFormConfig::default().total_limit(202 * 1024 * 1024))
        .route(web::post().to(upload_folder)),
    )
    .route("/{action}", web::post().to(knowledge))
}

#[derive(MultipartForm)]
#[multipart(duplicate_field = "deny")]
struct KnowledgeUpload {
  #[multipart(limit = "50 MiB")]
  file: TempFile,
  #[multipart(limit = "1024 B")]
  name: Text<String>,
  #[multipart(limit = "1024 B")]
  relative_path: Option<Text<String>>,
  #[multipart(limit = "64 KiB")]
  options: Option<Text<String>>,
}

async fn upload_file(
  auth: Authorization,
  path: web::Path<(Uuid, Uuid)>,
  request: HttpRequest,
  payload: web::Payload,
  state: web::Data<AppState>,
  client: web::Data<Client>,
) -> actix_web::Result<HttpResponse> {
  use actix_web::FromRequest;

  if !ponynotes_weknora::enabled() {
    return Ok(failure(503));
  }
  let user = auth.uuid()?;
  let uid = state.user_cache.get_user_uid(&user).await?;
  let (workspace, base) = path.into_inner();
  if state
    .workspace_access_control
    .enforce_action(&uid, &workspace, Action::Write)
    .await
    .is_err()
  {
    return Ok(failure(403));
  }
  let session = match library::Session::authenticate(&client, user, uid, &auth.token).await {
    Ok(session) => session,
    Err(error) => return Ok(failure(library::status(&error))),
  };
  let MultipartForm(form) =
    match MultipartForm::<KnowledgeUpload>::from_request(&request, &mut payload.into_inner()).await
    {
      Ok(form) => form,
      Err(error) => return Ok(failure(error.as_response_error().status_code().as_u16())),
    };
  let options = match form.options {
    Some(value) => match serde_json::from_str::<Value>(&value.0) {
      Ok(value) if value.is_object() => Some(value),
      _ => return Ok(failure(400)),
    },
    None => None,
  };
  let result = async {
    let file = tokio::fs::File::from_std(form.file.file.reopen()?);
    library::upload_file(
      &state.pg_pool,
      &client,
      &session,
      &json!({"workspace_id":workspace,"base_id":base,"name":form.name.0,
        "relative_path":form.relative_path.map(|path| path.0),
        "options":options}),
      file,
      form.file.size as u64,
    )
    .await
  }
  .await;
  Ok(match result {
    Ok(data) => success(data),
    Err(error) => failure(library::status(&error)),
  })
}

#[derive(MultipartForm)]
#[multipart(duplicate_field = "deny")]
struct KnowledgeFolderUpload {
  #[multipart(limit = "200 MiB")]
  archive: TempFile,
  #[multipart(limit = "1 MiB")]
  manifest: Text<String>,
}

async fn upload_folder(
  auth: Authorization,
  path: web::Path<(Uuid, Uuid)>,
  request: HttpRequest,
  payload: web::Payload,
  state: web::Data<AppState>,
  client: web::Data<Client>,
) -> actix_web::Result<HttpResponse> {
  use actix_web::FromRequest;

  if !ponynotes_weknora::enabled() {
    return Ok(failure(503));
  }
  let user = auth.uuid()?;
  let uid = state.user_cache.get_user_uid(&user).await?;
  let (workspace, base) = path.into_inner();
  if state
    .workspace_access_control
    .enforce_action(&uid, &workspace, Action::Write)
    .await
    .is_err()
  {
    return Ok(failure(403));
  }
  let authorized = async {
    let session = library::Session::authenticate(&client, user, uid, &auth.token).await?;
    library::FolderUpload::authorize(
      &state.pg_pool,
      &session,
      &json!({"workspace_id":workspace,"base_id":base}),
    )
    .await
  }
  .await;
  let upload = match authorized {
    Ok(upload) => upload,
    Err(error) => return Ok(failure(library::status(&error))),
  };
  let MultipartForm(form) =
    match MultipartForm::<KnowledgeFolderUpload>::from_request(&request, &mut payload.into_inner())
      .await
    {
      Ok(form) => form,
      Err(error) => return Ok(failure(error.as_response_error().status_code().as_u16())),
    };
  let manifest: Value = match serde_json::from_str(&form.manifest.0) {
    Ok(manifest) => manifest,
    Err(_) => return Ok(failure(400)),
  };
  let result = async {
    let archive = tokio::fs::File::from_std(form.archive.file.reopen()?);
    upload
      .send(&client, manifest, archive, form.archive.size as u64)
      .await
  }
  .await;
  Ok(match result {
    Ok(data) => success(data),
    Err(error) => failure(library::status(&error)),
  })
}

fn success(data: Value) -> HttpResponse {
  HttpResponse::Ok()
    .insert_header(("Cache-Control", "no-store"))
    .json(json!({"success":true,"data":data}))
}

pub fn knowledge_embedding_scope() -> Scope {
  // Docker-only route: public Nginx explicitly denies /internal/knowledge/.
  web::scope("/internal/knowledge")
    .app_data(web::JsonConfig::default().limit(8000000))
    .route(
      "/{workspace_id}/{base_id}/v1/chat/completions",
      web::post().to(chat::completion),
    )
    .route(
      "/agent-model/{workspace_id}/{uid}/{visibility}/v1/chat/completions",
      web::post().to(chat::agent_model_completion),
    )
    .route("/{workspace_id}/v1/embeddings", web::post().to(embeddings))
}

fn failure(status: u16) -> HttpResponse {
  let message = match status {
    400 => "知识库参数错误。",
    401 => "登录已过期，请重新登录。",
    403 => "你没有此知识库的访问或管理权限。",
    404 => "知识库接口不存在。",
    406 => "所选语音识别模型不支持此音频格式。",
    409 => "操作冲突，请刷新知识库状态后重试。",
    413 => "内容超过大小限制。",
    415 => "暂不支持此文件格式。",
    422 => "请检查知识库的模型配置。",
    424 => "此文件格式的解析引擎不可用。",
    426 => "当前知识库服务版本不支持读取文件解析能力。",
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
  if action.as_str() != "bases" || payload.get("workspace_id").is_some() {
    let workspace = match library::uuid(&payload, "workspace_id") {
      Ok(id) => id,
      Err(_) => return Ok(failure(400)),
    };
    let permission = if matches!(
      action.as_str(),
      "create"
        | "create_configured"
        | "save_base_settings"
        | "faq_write"
        | "rename"
        | "icon"
        | "duplicate"
        | "delete"
        | "save_answer"
        | "note_import_options"
        | "import_notes"
        | "manual_edit"
        | "save_manual"
        | "regenerate_summary"
        | "edit_document_summary"
        | "edit_document_tags"
        | "manage_documents"
        | "rename_document"
        | "document_move_targets"
        | "add_document_tag"
        | "download_document"
        | "import_url"
        | "web_import_options"
        | "file_import_options"
        | "folder_import_options"
        | "retry_folder_import"
        | "data_source"
        | "base_sync"
        | "workspace_sync"
        | "wiki_enable"
        | "wiki_create_folder"
        | "wiki_create_page"
        | "wiki_update_page"
        | "wiki_delete_page"
        | "wiki_revert"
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
    if matches!(action.as_str(), "download_document" | "faq_export") {
      let file = if action.as_str() == "faq_export" {
        ponynotes_weknora::faq::export(&state.pg_pool, &client, &session, &payload).await?
      } else {
        library::download_document(&state.pg_pool, &client, &session, &auth.token, &payload).await?
      };
      let length = file.content_length();
      let mut response = HttpResponse::Ok();
      response
        .insert_header(("Cache-Control", "private, no-store"))
        .insert_header(("X-Content-Type-Options", "nosniff"))
        .insert_header(("Content-Disposition", "attachment"))
        .content_type("application/octet-stream");
      if let Some(size) = length {
        response.no_chunking(size);
      }
      return Ok(response.streaming(file.bytes_stream()));
    }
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
    let data = if action.as_str() == "save_base_settings"
      || (action.as_str() == "models" && payload.get("base_id").is_some())
    {
      ponynotes_weknora::base_settings::execute(
        &state.pg_pool,
        &client,
        &session,
        &action,
        &payload,
        &state.chat_client.agent_models(),
      )
      .await
    } else if action.as_str() == "workspace_sync" {
      let sources = ponynotes_weknora::note_source::WorkspaceNoteSources::open(
        &state.pg_pool,
        &client,
        &session,
        &payload,
      )
      .await?;
      let workspace = library::uuid(&payload, "workspace_id")?;
      match payload["operation"].as_str() {
        Some("note_sync") => {
          anyhow::ensure!(
            note_sync::allowed(&state),
            "workspace sync requires document access control"
          );
          let source = sources.source(&payload).await?;
          let user = super::util::realtime_user_for_web_request(request.headers(), uid)?;
          note_sync::start(&state, user, source).await
        },
        Some("save") => {
          let interval = note_sync::interval(&payload)?;
          if interval.is_some() {
            anyhow::ensure!(
              note_sync::allowed(&state),
              "workspace sync requires document access control"
            );
          }
          let source_id = library::uuid(&payload, "source_id")?;
          let mut result = sources.execute(&payload).await?;
          if let Some(minutes) = interval {
            note_sync::save_schedule(&state.pg_pool, workspace, uid, source_id, minutes).await?;
          }
          result["source"]["sync_interval_minutes"] =
            json!(note_sync::schedule_minutes(&state.pg_pool, workspace, uid, source_id).await?);
          Ok(result)
        },
        Some("delete") => {
          let result = sources.execute(&payload).await?;
          let id = library::uuid(&payload, "source_id")?;
          note_sync::remove_schedule(&state.pg_pool, workspace, uid, id).await?;
          Ok(result)
        },
        Some("list") => {
          let mut result = sources.execute(&payload).await?;
          if let Some(sources) = result["sources"].as_array_mut() {
            for source in sources {
              let id = library::uuid(source, "id")?;
              source["note_sync"] = note_sync::status(&state, uid, workspace, id).await?;
              source["sync_interval_minutes"] =
                json!(note_sync::schedule_minutes(&state.pg_pool, workspace, uid, id).await?);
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
    Ok(success(data))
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
