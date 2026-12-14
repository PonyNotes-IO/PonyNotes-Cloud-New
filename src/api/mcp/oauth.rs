use super::{unavailable, SCOPE};
use crate::{biz::authentication::jwt::Authorization, state::AppState};
use actix_web::{http::StatusCode, web, HttpResponse, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use hmac::{Hmac, Mac};
use rand::{rngs::OsRng, RngCore};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use uuid::Uuid;

pub struct Client {
  id: String,
  secret: String,
}

impl Client {
  pub fn configured() -> Option<Self> {
    let id = std::env::var("PONYNOTES_MCP_CLIENT_ID").ok()?;
    let secret = std::env::var("PONYNOTES_MCP_CLIENT_SECRET").ok()?;
    if id.is_empty() || secret.is_empty() {
      return None;
    }
    Some(Self { id, secret })
  }

  fn authenticates(&self, id: &str, secret: &str) -> bool {
    // Compare fixed-length MACs in constant time.
    let mut expected = Hmac::<Sha256>::new_from_slice(self.secret.as_bytes()).unwrap();
    expected.update(b"PonyNotes WorkBuddy OAuth client");
    let mut supplied = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
    supplied.update(b"PonyNotes WorkBuddy OAuth client");
    self.id == id
      && expected
        .verify_slice(&supplied.finalize().into_bytes())
        .is_ok()
  }
}

pub struct Settings(pub Option<Client>);

fn valid_callback(input: &str) -> bool {
  Url::parse(input).is_ok_and(|url| {
    url.scheme() == "https"
      && url.port_or_known_default() == Some(443)
      && url.username().is_empty()
      && url.password().is_none()
      && url.fragment().is_none()
      && url.host_str().is_some_and(|host| {
        host.ends_with(".workbuddy.cn")
          || host.ends_with(".codebuddy.cn")
          || host.ends_with(".workbuddy.ai")
          || host == "copilot.tencent.com"
          || host == "staging-codebuddy.tencent.com"
      })
  })
}

#[derive(Deserialize, Serialize)]
pub struct Request {
  client_id: String,
  redirect_uri: String,
  response_type: String,
  #[serde(default)]
  scope: Option<String>,
  state: Option<String>,
  code_challenge: String,
  code_challenge_method: String,
}

impl Request {
  fn valid(&self, client: &Client) -> bool {
    self.client_id == client.id
      && valid_callback(&self.redirect_uri)
      && self.response_type == "code"
      && self.scope.as_deref().unwrap_or(SCOPE) == SCOPE
      && self
        .state
        .as_ref()
        .map_or(true, |state| state.len() <= 4096)
      && self.code_challenge_method == "S256"
      && URL_SAFE_NO_PAD
        .decode(&self.code_challenge)
        .is_ok_and(|bytes| bytes.len() == 32)
  }

  fn redirect(&self, field: &str, value: &str) -> Url {
    let mut url = Url::parse(&self.redirect_uri).expect("validated redirect URI");
    url.query_pairs_mut().append_pair(field, value);
    if let Some(state) = &self.state {
      url.query_pairs_mut().append_pair("state", state);
    }
    url
  }
}

fn error(status: StatusCode, code: &str) -> HttpResponse {
  HttpResponse::build(status)
    .insert_header(("Cache-Control", "no-store"))
    .json(json!({"error":code}))
}

fn form_page() -> HttpResponse {
  HttpResponse::Ok()
    .insert_header(("Cache-Control","no-store"))
    .insert_header(("Referrer-Policy","no-referrer"))
    .insert_header(("Content-Security-Policy","default-src 'none'; script-src 'self'; connect-src 'self'; style-src 'self'; frame-ancestors 'none'; form-action 'none'; base-uri 'none'"))
    .content_type("text/html; charset=utf-8").body(include_str!("consent.html"))
}

pub async fn authorize(
  query: web::Query<Request>,
  settings: web::Data<Settings>,
) -> Result<HttpResponse> {
  let client = settings.0.as_ref().ok_or_else(unavailable)?;
  if !query.valid(client) {
    return Ok(error(StatusCode::BAD_REQUEST, "invalid_request"));
  }
  Ok(form_page())
}

pub async fn manage() -> HttpResponse {
  form_page()
}

#[derive(Deserialize)]
pub struct Decision {
  request: Request,
  approve: bool,
}

pub async fn consent(
  auth: Authorization,
  state: web::Data<AppState>,
  settings: web::Data<Settings>,
  body: web::Json<Decision>,
) -> Result<HttpResponse> {
  let client = settings.0.as_ref().ok_or_else(unavailable)?;
  let request = &body.request;
  if !request.valid(client) {
    return Ok(error(StatusCode::BAD_REQUEST, "invalid_request"));
  }
  let uuid = auth.uuid()?;
  let user = state
    .gotrue_client
    .user_info(&auth.token)
    .await
    .map_err(|_| actix_web::error::ErrorUnauthorized("请重新登录"))?;
  if user.id != uuid.to_string() {
    return Err(actix_web::error::ErrorUnauthorized("请重新登录"));
  }
  let redirect = if body.approve {
    let code = credential("code");
    sqlx::query("DELETE FROM af_workbuddy_mcp_grant WHERE expires_at <= now()")
      .execute(&state.pg_pool)
      .await
      .map_err(|_| unavailable())?;
    sqlx::query("INSERT INTO af_workbuddy_mcp_grant(user_uuid,client_id,redirect_uri,challenge,code_hash,expires_at)
      VALUES ($1,$2,$3,$4,$5,now()+interval '5 minutes')")
      .bind(uuid).bind(&client.id).bind(&request.redirect_uri).bind(&request.code_challenge).bind(hash(&code))
      .execute(&state.pg_pool).await.map_err(|_| unavailable())?;
    request.redirect("code", &code)
  } else {
    request.redirect("error", "access_denied")
  };
  Ok(
    HttpResponse::Ok()
      .insert_header(("Cache-Control", "no-store"))
      .json(json!({"redirect":redirect.as_str()})),
  )
}

pub async fn revoke(auth: Authorization, pool: web::Data<PgPool>) -> Result<HttpResponse> {
  sqlx::query("DELETE FROM af_workbuddy_mcp_grant WHERE user_uuid=$1")
    .bind(auth.uuid()?)
    .execute(pool.get_ref())
    .await
    .map_err(|_| unavailable())?;
  Ok(HttpResponse::NoContent().finish())
}

fn credential(kind: &str) -> String {
  let mut bytes = [0; 32];
  OsRng.fill_bytes(&mut bytes);
  format!("pnwb_{kind}_{}", URL_SAFE_NO_PAD.encode(bytes))
}
fn hash(value: &str) -> Vec<u8> {
  Sha256::digest(value.as_bytes()).to_vec()
}

#[derive(Deserialize)]
pub struct Exchange {
  grant_type: String,
  client_id: String,
  client_secret: String,
  code: Option<String>,
  redirect_uri: Option<String>,
  code_verifier: Option<String>,
  refresh_token: Option<String>,
  scope: Option<String>,
}

pub async fn token(
  form: web::Form<Exchange>,
  settings: web::Data<Settings>,
  pool: web::Data<PgPool>,
) -> Result<HttpResponse> {
  let client = settings.0.as_ref().ok_or_else(unavailable)?;
  if !client.authenticates(&form.client_id, &form.client_secret) {
    return Ok(error(StatusCode::UNAUTHORIZED, "invalid_client"));
  }
  if form.scope.as_deref().is_some_and(|scope| scope != SCOPE) {
    return Ok(error(StatusCode::BAD_REQUEST, "invalid_scope"));
  }
  let access = credential("access");
  let refresh = credential("refresh");
  let updated = match form.grant_type.as_str() {
    "authorization_code" => {
      let (Some(code),Some(verifier),Some(redirect)) = (&form.code,&form.code_verifier,&form.redirect_uri) else {
        return Ok(error(StatusCode::BAD_REQUEST,"invalid_request"));
      };
      if !(43..=128).contains(&verifier.len()) || !verifier.bytes().all(|c| c.is_ascii_alphanumeric() || b"-._~".contains(&c)) || !valid_callback(redirect) {
        return Ok(error(StatusCode::BAD_REQUEST,"invalid_grant"));
      }
      sqlx::query("UPDATE af_workbuddy_mcp_grant SET code_hash=NULL, access_hash=$1, refresh_hash=$2,
        access_expires_at=now()+interval '1 hour', expires_at=now()+interval '30 days'
        WHERE code_hash=$3 AND client_id=$4 AND expires_at>now() AND redirect_uri=$5 AND challenge=$6")
        .bind(hash(&access)).bind(hash(&refresh)).bind(hash(code)).bind(&client.id).bind(redirect)
        .bind(URL_SAFE_NO_PAD.encode(hash(verifier))).execute(pool.get_ref()).await
    },
    "refresh_token" => {
      let Some(previous) = &form.refresh_token else { return Ok(error(StatusCode::BAD_REQUEST,"invalid_request")); };
      sqlx::query("UPDATE af_workbuddy_mcp_grant SET access_hash=$1, refresh_hash=$2,
        access_expires_at=now()+interval '1 hour', expires_at=now()+interval '30 days'
        WHERE refresh_hash=$3 AND client_id=$4 AND expires_at>now()")
        .bind(hash(&access)).bind(hash(&refresh)).bind(hash(previous)).bind(&client.id).execute(pool.get_ref()).await
    },
    _ => return Ok(error(StatusCode::BAD_REQUEST,"unsupported_grant_type")),
  }.map_err(|_| unavailable())?;
  if updated.rows_affected() != 1 {
    return Ok(error(StatusCode::BAD_REQUEST, "invalid_grant"));
  }
  Ok(HttpResponse::Ok().insert_header(("Cache-Control","no-store")).insert_header(("Pragma","no-cache"))
    .json(json!({"access_token":access,"refresh_token":refresh,"token_type":"Bearer","scope":SCOPE,"expires_in":3600})))
}

pub async fn access_user(pool: &PgPool, token: &str, client: &Client) -> Result<Option<Uuid>> {
  sqlx::query_scalar(
    "SELECT g.user_uuid FROM af_workbuddy_mcp_grant g JOIN auth.users u ON u.id=g.user_uuid
    WHERE access_hash=$1 AND client_id=$2 AND access_expires_at>now() AND expires_at>now()
    AND u.deleted_at IS NULL AND (u.banned_until IS NULL OR u.banned_until<=now())",
  )
  .bind(hash(token))
  .bind(&client.id)
  .fetch_optional(pool)
  .await
  .map_err(|_| unavailable())
}
