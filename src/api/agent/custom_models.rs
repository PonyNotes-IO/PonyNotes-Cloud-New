//! Personal model credentials, optionally shared by the current workspace owner.
use crate::{biz::authentication::jwt::Authorization, state::AppState};
use actix_web::{error, web, HttpResponse, Scope};
use aes_gcm::{
  aead::{Aead, KeyInit, Payload},
  Aes256Gcm, Nonce,
};
use hmac::{Hmac, Mac};
use ponynotes_weknora::conversations::Visibility;
use rand::RngCore;
use secrecy::ExposeSecret;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::Sha256;
use sqlx::Row;
use uuid::Uuid;

pub fn scope() -> Scope {
  web::scope("/custom-models/{workspace_id}")
    .app_data(web::JsonConfig::default().limit(32768))
    .route("", web::get().to(list))
    .route("", web::post().to(create))
    .route("/{id}/test", web::post().to(test_connection))
    .route("/{id}", web::put().to(update))
    .route("/{id}", web::delete().to(delete))
}

fn unavailable(_: impl std::fmt::Display) -> actix_web::Error {
  error::ErrorServiceUnavailable("自定义模型配置暂不可用，请稍后重试")
}

// Keep discovery and credential resolution on the same rule. Ownership of the
// conversation itself never grants permission to use or manage a model.
fn model_scope() -> String {
  format!(
    "(($3 AND m.creator_uid=$2) OR (NOT $3 AND {}))",
    ponynotes_weknora::knowledge_chat::WORKSPACE_MODEL
  )
}

async fn is_workspace_owner(
  state: &AppState,
  workspace: Uuid,
  uid: i64,
) -> actix_web::Result<bool> {
  sqlx::query_scalar(
    "SELECT owner_uid=$2 FROM af_workspace WHERE workspace_id=$1 AND deleted_at IS NULL",
  )
  .bind(workspace)
  .bind(uid)
  .fetch_one(&state.pg_pool)
  .await
  .map_err(unavailable)
}

fn share_setting(input: &Value) -> actix_web::Result<Option<bool>> {
  input
    .get("share_with_workspace")
    .map(|value| {
      value
        .as_bool()
        .ok_or_else(|| error::ErrorBadRequest("模型共享设置无效"))
    })
    .transpose()
}

fn can_reuse_credential(previous: &Value, config: &Value) -> bool {
  ["base_url", "provider"]
    .iter()
    .all(|field| previous["parameters"][field] == config["parameters"][field])
}

fn cipher(secret: &str) -> Aes256Gcm {
  let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(secret.as_bytes()).expect("HMAC key");
  mac.update(b"ponynotes.agent.custom-models.v1");
  Aes256Gcm::new(&mac.finalize().into_bytes())
}

pub(crate) fn workspace_agent_model_mac(
  secret: &str,
  workspace: Uuid,
  uid: i64,
  visibility: Visibility,
  model: Uuid,
) -> Hmac<Sha256> {
  let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(secret.as_bytes()).expect("HMAC key");
  mac.update(
    format!(
      "ponynotes.workspace-agent.model.v1/{workspace}/{uid}/{}/{model}",
      visibility.as_str()
    )
    .as_bytes(),
  );
  mac
}

fn encrypt(secret: &str, id: Uuid, key: &str) -> actix_web::Result<Vec<u8>> {
  let mut nonce = [0u8; 12];
  rand::rngs::OsRng.fill_bytes(&mut nonce);
  let mut encrypted = cipher(secret)
    .encrypt(
      Nonce::from_slice(&nonce),
      Payload {
        msg: key.as_bytes(),
        aad: id.as_bytes(),
      },
    )
    .map_err(unavailable)?;
  let mut result = nonce.to_vec();
  result.append(&mut encrypted);
  Ok(result)
}

fn decrypt(secret: &str, id: Uuid, value: &[u8]) -> actix_web::Result<String> {
  if value.len() < 28 {
    return Err(unavailable("invalid credential"));
  }
  let bytes = cipher(secret)
    .decrypt(
      Nonce::from_slice(&value[..12]),
      Payload {
        msg: &value[12..],
        aad: id.as_bytes(),
      },
    )
    .map_err(unavailable)?;
  String::from_utf8(bytes).map_err(unavailable)
}

fn validate(input: &Value) -> actix_web::Result<Value> {
  let name = input["name"].as_str().unwrap_or("").trim();
  let url = reqwest::Url::parse(input["parameters"]["base_url"].as_str().unwrap_or(""))
    .map_err(|_| error::ErrorBadRequest("请输入有效的模型地址"))?;
  if name.is_empty()
    || name.len() > 256
    || name.chars().count() > 200
    || name.chars().any(char::is_control)
    || url.scheme() != "https"
    || url.host_str().is_none()
    || !url.username().is_empty()
    || url.password().is_some()
    || url.query().is_some()
    || url.fragment().is_some()
    || input["type"] != "KnowledgeQA"
    || input["parameters"]["api_key"].as_str().unwrap_or("").len() > 16384
  {
    return Err(error::ErrorBadRequest(
      "问AI模型需要 HTTPS 地址、模型名称和 OpenAI 兼容接口",
    ));
  }
  let mut config = json!({"name":name,"display_name":input["display_name"].as_str().filter(|s| !s.is_empty()).unwrap_or(name),"type":"KnowledgeQA","source":"remote","status":"active","parameters":{}});
  if config["display_name"].as_str().unwrap().chars().count() > 200 {
    return Err(error::ErrorBadRequest("模型显示名称过长"));
  }
  for field in [
    "base_url",
    "provider",
    "interface_type",
    "context_window",
    "max_output_tokens",
    "supports_vision",
  ] {
    if let Some(value) = input["parameters"].get(field) {
      config["parameters"][field] = value.clone();
    }
  }
  if let Some(spec) = input["parameters"]["spec"].as_object() {
    config["parameters"]["spec"] = json!({});
    for field in ["api", "reasoning", "context_window", "max_output_tokens"] {
      if let Some(value) = spec.get(field) {
        config["parameters"]["spec"][field] = value.clone();
      }
    }
  }
  for field in ["context_window", "max_output_tokens"] {
    if config["parameters"]
      .get(field)
      .is_some_and(|v| v.as_u64().is_none_or(|n| n == 0 || n > 2_000_000))
    {
      return Err(error::ErrorBadRequest("模型上下文和输出上限无效"));
    }
  }
  // This model follows the existing Agent custom endpoint contract.
  if config["parameters"]["interface_type"]
    .as_str()
    .is_some_and(|v| v != "openai")
    || config["parameters"]["spec"]["api"]
      .as_str()
      .is_some_and(|v| v != "openai-completions")
  {
    return Err(error::ErrorBadRequest(
      "问AI自定义模型请使用 OpenAI 兼容接口",
    ));
  }
  Ok(config)
}

#[derive(Deserialize)]
struct ListQuery {
  #[serde(default)]
  personal: bool,
}

async fn list(
  auth: Authorization,
  path: web::Path<Uuid>,
  state: web::Data<AppState>,
  query: web::Query<ListQuery>,
) -> actix_web::Result<HttpResponse> {
  let workspace = *path;
  let uid = super::conversations::workspace_member(&auth, workspace, &state).await?;
  let can_share = is_workspace_owner(&state, workspace, uid).await?;
  let rows = sqlx::query(&format!("SELECT m.id,m.workspace_id,m.creator_uid,m.config,u.name AS creator_name,COALESCE(m.share_with_workspace AND m.creator_uid=w.owner_uid AND w.deleted_at IS NULL,FALSE) AS shared FROM af_agent_custom_models m JOIN af_user u ON u.uid=m.creator_uid LEFT JOIN af_workspace w ON w.workspace_id=m.workspace_id WHERE {} ORDER BY m.created_at,m.id",model_scope()))
    .bind(workspace).bind(uid).bind(query.personal).fetch_all(&state.pg_pool).await.map_err(unavailable)?;
  let models: Vec<Value> = rows
    .iter()
    .map(|row| {
      let id: Uuid = row.get("id");
      let creator: i64 = row.get("creator_uid");
      let mut model: Value = row.get("config");
      model["id"] = json!(format!("custom:{id}"));
      model["workspace_id"] = json!(row.get::<Option<Uuid>, _>("workspace_id"));
      model["creator_name"] = json!(row.get::<String, _>("creator_name"));
      model["show_creator"] = json!(creator != uid);
      model["is_builtin"] = json!(false);
      model["can_edit"] = json!(creator == uid);
      model["share_with_workspace"] = json!(row.get::<bool, _>("shared"));
      if creator != uid {
        model["parameters"]
          .as_object_mut()
          .unwrap()
          .remove("base_url");
      }
      model
    })
    .collect();
  Ok(
    HttpResponse::Ok()
      .insert_header(("Cache-Control", "no-store"))
      .json(json!({"models":models,"can_manage":true,"can_share":can_share})),
  )
}

async fn create(
  auth: Authorization,
  path: web::Path<Uuid>,
  state: web::Data<AppState>,
  input: web::Json<Value>,
) -> actix_web::Result<HttpResponse> {
  let workspace = *path;
  let uid = super::conversations::workspace_member(&auth, workspace, &state).await?;
  let shared = share_setting(&input)?.unwrap_or(false);
  if shared && !is_workspace_owner(&state, workspace, uid).await? {
    return Err(error::ErrorForbidden("只有工作区主人可以共享模型"));
  }
  let config = validate(&input)?;
  let key = input["parameters"]["api_key"].as_str().unwrap_or("").trim();
  if key.is_empty() {
    return Err(error::ErrorBadRequest("请输入 API Key"));
  }
  let id = Uuid::new_v4();
  let credential = encrypt(state.config.gotrue.jwt_secret.expose_secret(), id, key)?;
  sqlx::query("INSERT INTO af_agent_custom_models(id,workspace_id,creator_uid,config,credential,share_with_workspace) VALUES($1,$2,$3,$4,$5,$6)")
    .bind(id).bind(workspace).bind(uid).bind(config).bind(credential).bind(shared).execute(&state.pg_pool).await.map_err(unavailable)?;
  Ok(HttpResponse::Created().json(json!({"id":format!("custom:{id}")})))
}

async fn update(
  auth: Authorization,
  path: web::Path<(Uuid, Uuid)>,
  state: web::Data<AppState>,
  input: web::Json<Value>,
) -> actix_web::Result<HttpResponse> {
  let (workspace, id) = *path;
  let uid = super::conversations::workspace_member(&auth, workspace, &state).await?;
  let shared = share_setting(&input)?;
  if shared == Some(true) && !is_workspace_owner(&state, workspace, uid).await? {
    return Err(error::ErrorForbidden("只有工作区主人可以共享模型"));
  }
  let config = validate(&input)?;
  let key = input["parameters"]["api_key"].as_str().unwrap_or("").trim();
  let mut tx = state.pg_pool.begin().await.map_err(unavailable)?;
  let (previous, origin): (Value, Option<Uuid>) = sqlx::query_as(
    "SELECT config,workspace_id FROM af_agent_custom_models WHERE creator_uid=$1 AND id=$2 FOR UPDATE",
  )
  .bind(uid).bind(id).fetch_optional(&mut *tx).await.map_err(unavailable)?
  .ok_or_else(|| error::ErrorNotFound("模型不存在"))?;
  if shared == Some(true) && origin != Some(workspace) {
    return Err(error::ErrorForbidden("请在模型所属工作区开启共享"));
  }
  let credential = if key.is_empty() {
    if !can_reuse_credential(&previous, &config) {
      return Err(error::ErrorConflict(
        "修改接口地址或服务商时请重新填写 API Key",
      ));
    }
    None
  } else {
    Some(encrypt(
      state.config.gotrue.jwt_secret.expose_secret(),
      id,
      key,
    )?)
  };
  sqlx::query("UPDATE af_agent_custom_models SET config=$3,credential=COALESCE($4,credential),share_with_workspace=COALESCE($5,share_with_workspace) WHERE creator_uid=$1 AND id=$2")
    .bind(uid).bind(id).bind(config).bind(credential).bind(shared).execute(&mut *tx).await.map_err(unavailable)?;
  tx.commit().await.map_err(unavailable)?;
  Ok(HttpResponse::Ok().json(json!({"id":format!("custom:{id}")})))
}

async fn delete(
  auth: Authorization,
  path: web::Path<(Uuid, Uuid)>,
  state: web::Data<AppState>,
) -> actix_web::Result<HttpResponse> {
  let (workspace, id) = *path;
  let uid = super::conversations::workspace_member(&auth, workspace, &state).await?;
  let result = sqlx::query("DELETE FROM af_agent_custom_models WHERE creator_uid=$1 AND id=$2")
    .bind(uid)
    .bind(id)
    .execute(&state.pg_pool)
    .await
    .map_err(unavailable)?;
  if result.rows_affected() == 0 {
    return Err(error::ErrorNotFound("模型不存在"));
  }
  Ok(HttpResponse::NoContent().finish())
}

async fn test_connection(
  auth: Authorization,
  path: web::Path<(Uuid, Uuid)>,
  state: web::Data<AppState>,
  client: web::Data<ponynotes_weknora::Client>,
) -> actix_web::Result<HttpResponse> {
  if !ponynotes_weknora::enabled() {
    return Err(error::ErrorServiceUnavailable("模型测试服务未启用"));
  }
  let (workspace, id) = path.into_inner();
  let uid = super::conversations::workspace_member(&auth, workspace, &state).await?;
  let (model, key) = resolve(&state, uid, workspace, id, true).await?;
  let available = client.test_shared_chat(&model, &key).await.map_err(|err| {
    if ponynotes_weknora::library::status(&err) == 400 {
      error::ErrorBadRequest("模型配置无法测试，请检查接口地址")
    } else {
      error::ErrorServiceUnavailable("模型测试服务暂不可用，请稍后重试")
    }
  })?;
  Ok(
    HttpResponse::Ok()
      .insert_header(("Cache-Control", "no-store"))
      .json(json!({"available": available})),
  )
}

async fn scoped_model(
  state: &AppState,
  uid: i64,
  workspace: Uuid,
  id: Uuid,
  personal: bool,
  columns: &str,
) -> actix_web::Result<sqlx::postgres::PgRow> {
  sqlx::query(&format!("SELECT {columns} FROM af_agent_custom_models m LEFT JOIN af_workspace w ON w.workspace_id=m.workspace_id WHERE m.id=$4 AND {}",model_scope()))
    .bind(workspace).bind(uid).bind(personal).bind(id).fetch_optional(&state.pg_pool).await
    .map_err(unavailable)?
    .ok_or_else(|| error::ErrorForbidden("模型已删除、取消共享或不适用于当前对话，请重新选择"))
}

pub(crate) async fn resolve(
  state: &AppState,
  uid: i64,
  workspace: Uuid,
  id: Uuid,
  personal: bool,
) -> actix_web::Result<(Value, String)> {
  let row = scoped_model(state, uid, workspace, id, personal, "m.config,m.credential").await?;
  let key = decrypt(
    state.config.gotrue.jwt_secret.expose_secret(),
    id,
    &row.get::<Vec<u8>, _>("credential"),
  )?;
  Ok((row.get("config"), key))
}

pub(super) async fn check_access(
  state: &AppState,
  uid: i64,
  workspace: Uuid,
  id: Uuid,
  personal: bool,
) -> actix_web::Result<()> {
  scoped_model(state, uid, workspace, id, personal, "m.id").await?;
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;
  #[sqlx::test(migrations = false)]
  async fn model_scope_matches_workspace_sharing_and_live_ownership(pool: sqlx::PgPool) {
    sqlx::raw_sql("CREATE TABLE af_user(uid BIGINT PRIMARY KEY); CREATE TABLE af_workspace(workspace_id UUID PRIMARY KEY, owner_uid BIGINT NOT NULL, deleted_at TIMESTAMPTZ); INSERT INTO af_user VALUES (1), (2), (3);")
      .execute(&pool).await.unwrap();
    sqlx::raw_sql(include_str!(
      "../../../migrations/20261118000000_agent_custom_models.sql"
    ))
    .execute(&pool)
    .await
    .unwrap();
    let home = Uuid::new_v4();
    let other = Uuid::new_v4();
    sqlx::query("INSERT INTO af_workspace(workspace_id,owner_uid) VALUES ($1,1), ($2,3)")
      .bind(home)
      .bind(other)
      .execute(&pool)
      .await
      .unwrap();
    let owner_model = Uuid::new_v4();
    let personal = Uuid::new_v4();
    let owner_private = Uuid::new_v4();
    sqlx::query("INSERT INTO af_agent_custom_models(id,workspace_id,creator_uid,config,credential) VALUES ($1,$3,1,'{}',''), ($2,$3,2,'{}','')")
      .bind(owner_model).bind(personal).bind(home)
      .execute(&pool).await.unwrap();
    sqlx::raw_sql(include_str!(
      "../../../migrations/20261130000000_agent_custom_model_scope.sql"
    ))
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO af_agent_custom_models(id,workspace_id,creator_uid,config,credential) VALUES ($1,$2,1,'{}','')")
      .bind(owner_private).bind(home).execute(&pool).await.unwrap();

    let visible = |uid, workspace, personal| {
      let pool = pool.clone();
      async move {
        sqlx::query_scalar::<_, Uuid>(&format!("SELECT m.id FROM af_agent_custom_models m LEFT JOIN af_workspace w ON w.workspace_id=m.workspace_id WHERE {}",model_scope()))
          .bind(workspace).bind(uid).bind(personal).fetch_all(&pool).await.unwrap()
      }
    };
    assert_eq!(visible(2_i64, home, true).await, vec![personal]);
    assert_eq!(visible(2, other, true).await, vec![personal]);
    assert_eq!(visible(2, home, false).await, vec![owner_model]);
    assert_eq!(visible(1, home, false).await, vec![owner_model]);
    assert!(visible(2, other, false).await.is_empty());
    sqlx::query("UPDATE af_agent_custom_models SET share_with_workspace=false WHERE id=$1")
      .bind(owner_model)
      .execute(&pool)
      .await
      .unwrap();
    assert!(visible(2, home, false).await.is_empty());
    sqlx::query("UPDATE af_agent_custom_models SET share_with_workspace=true WHERE id=$1")
      .bind(owner_model)
      .execute(&pool)
      .await
      .unwrap();
    sqlx::query("UPDATE af_workspace SET owner_uid=2 WHERE workspace_id=$1")
      .bind(home)
      .execute(&pool)
      .await
      .unwrap();
    assert!(visible(2, home, false).await.is_empty());
    sqlx::query("DELETE FROM af_workspace WHERE workspace_id=$1")
      .bind(home)
      .execute(&pool)
      .await
      .unwrap();
    assert_eq!(visible(2, other, true).await, vec![personal]);
  }

  #[test]
  fn credentials_are_bound_to_model_and_key() {
    let id = Uuid::new_v4();
    let secret = "server-secret";
    let encrypted = encrypt(secret, id, "user-api-key").unwrap();
    assert_eq!(decrypt(secret, id, &encrypted).unwrap(), "user-api-key");
    assert!(decrypt("other-secret", id, &encrypted).is_err());
    assert!(decrypt(secret, Uuid::new_v4(), &encrypted).is_err());
    assert!(decrypt(secret, id, &encrypted[..5]).is_err());
    assert_ne!(encrypted, encrypt(secret, id, "user-api-key").unwrap());
  }
  #[test]
  fn public_config_never_contains_credentials() {
    let input = json!({"name":"reasoner","type":"KnowledgeQA","parameters":{"base_url":"https://model.example/v1","api_key":"private","custom_headers":{"secret":"private"},"spec":{"api":"openai-completions","reasoning":true,"compat":{"headers":{"Authorization":"private"}}}}});
    let config = validate(&input).unwrap();
    assert!(!config.to_string().contains("private"));
    let mut invalid = input;
    invalid["parameters"]["base_url"] = json!("http://localhost:11434");
    assert!(validate(&invalid).is_err());
  }

  #[test]
  fn changing_endpoint_or_provider_requires_a_new_key() {
    let original =
      json!({"parameters":{"base_url":"https://model.example/v1","provider":"generic"}});
    assert!(can_reuse_credential(&original, &original));
    let mut changed = original.clone();
    changed["parameters"]["base_url"] = json!("https://other.example/v1");
    assert!(!can_reuse_credential(&original, &changed));
    changed = original.clone();
    changed["parameters"]["provider"] = json!("other");
    assert!(!can_reuse_credential(&original, &changed));
  }
}
