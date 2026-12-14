use crate::{biz::authentication::jwt::UserUuid, state::AppState};
use actix_web::cookie::{time::Duration as CookieDuration, Cookie, SameSite};
use actix_web::error::{ErrorBadGateway, ErrorBadRequest, ErrorServiceUnavailable};
use actix_web::middleware::DefaultHeaders;
use actix_web::{web, HttpRequest, HttpResponse, Result, Scope};
use chrono::{TimeDelta, Utc};
use infra::env_util::get_env_var_opt;
use redis::AsyncCommands;
use serde::Deserialize;
use serde_json::json;
use std::time::Duration;
use uuid::Uuid;

const COOKIE: &str = "__Host-workbuddy-oauth";
const STATE_TTL: u64 = 600;

pub fn workbuddy_scope() -> Scope {
  web::scope("/api/integrations/workbuddy")
    .route("/authorize-url", web::post().to(authorize_url))
    .service(
      web::resource("/callback")
        .wrap(
          DefaultHeaders::new()
            .add(("Cache-Control", "no-store"))
            .add(("Referrer-Policy", "no-referrer")),
        )
        .route(web::get().to(callback)),
    )
}

struct Config {
  client_id: String,
  client_secret: String,
  redirect_uri: String,
}

impl Config {
  fn from_env() -> Result<Self> {
    let required =
      |key| get_env_var_opt(key).ok_or_else(|| ErrorServiceUnavailable("WorkBuddy OAuth 未配置"));
    Ok(Self {
      client_id: required("WORKBUDDY_CLIENT_ID")?,
      client_secret: required("WORKBUDDY_CLIENT_SECRET")?,
      redirect_uri: required("WORKBUDDY_REDIRECT_URI")?,
    })
  }
}

fn state_key(browser: Uuid, state: Uuid) -> String {
  format!("workbuddy:oauth:{browser}:{state}")
}

async fn authorize_url(user: UserUuid, app: web::Data<AppState>) -> Result<HttpResponse> {
  let config = Config::from_env()?;
  let uid = app.user_cache.get_user_uid(&user).await?;
  let browser = Uuid::new_v4();
  let state = Uuid::new_v4();
  let mut redis = app.redis_connection_manager.clone();
  let _: () = redis
    .set_ex(state_key(browser, state), uid, STATE_TTL)
    .await
    .map_err(|_| ErrorServiceUnavailable("暂时无法发起授权"))?;

  let url = reqwest::Url::parse_with_params(
    "https://www.workbuddy.cn/openapi/v2/authorize",
    &[
      ("response_type", "code"),
      ("client_id", &config.client_id),
      ("redirect_uri", &config.redirect_uri),
      ("state", &state.to_string()),
    ],
  )
  .expect("valid WorkBuddy authorize URL");
  let cookie = Cookie::build(COOKIE, browser.to_string())
    .secure(true)
    .http_only(true)
    .same_site(SameSite::Lax)
    .path("/")
    .max_age(CookieDuration::seconds(STATE_TTL as i64))
    .finish();
  Ok(
    HttpResponse::Ok()
      .insert_header(("Cache-Control", "no-store"))
      .cookie(cookie)
      .json(json!({ "url": url.as_str() })),
  )
}

#[derive(Deserialize)]
struct Callback {
  state: Uuid,
  code: Option<String>,
  error: Option<String>,
}

#[derive(Deserialize)]
struct Tokens {
  access_token: String,
  refresh_token: String,
  expires_in: i64,
  open_id: String,
  scope: String,
  token_type: String,
}

impl Tokens {
  fn expiry(&self) -> Result<chrono::DateTime<Utc>> {
    if self.access_token.trim().is_empty()
      || self.refresh_token.trim().is_empty()
      || self.open_id.trim().is_empty()
      || !self.token_type.eq_ignore_ascii_case("bearer")
      || self.expires_in <= 0
    {
      return Err(ErrorBadGateway("WorkBuddy 返回的凭据无效"));
    }
    TimeDelta::try_seconds(self.expires_in)
      .and_then(|ttl| Utc::now().checked_add_signed(ttl))
      .ok_or_else(|| ErrorBadGateway("WorkBuddy 返回的有效期无效"))
  }
}

async fn callback(
  req: HttpRequest,
  query: web::Query<Callback>,
  app: web::Data<AppState>,
) -> Result<HttpResponse> {
  let config = Config::from_env()?;
  let invalid_state = || ErrorBadRequest("授权请求无效或已过期，请重新发起授权");
  let browser = req
    .cookie(COOKIE)
    .and_then(|cookie| Uuid::parse_str(cookie.value()).ok())
    .ok_or_else(invalid_state)?;
  let mut redis = app.redis_connection_manager.clone();
  let uid: Option<i64> = redis
    .get_del(state_key(browser, query.state))
    .await
    .map_err(|_| ErrorServiceUnavailable("暂时无法校验授权请求"))?;
  let uid = uid.ok_or_else(invalid_state)?;
  if query.error.is_some() {
    return Err(ErrorBadRequest("WorkBuddy 未完成授权"));
  }
  let code = query
    .code
    .as_deref()
    .filter(|s| !s.trim().is_empty())
    .ok_or_else(|| ErrorBadRequest("缺少 WorkBuddy 授权码"))?;
  let tokens = exchange_code(&config, code, "https://www.workbuddy.cn/openapi/v2/token").await?;
  let expires_at = tokens.expiry()?;
  database::integrations::upsert_user_cloud_integration(
    &app.pg_pool,
    uid,
    "workbuddy",
    Some(&tokens.access_token),
    Some(&tokens.refresh_token),
    Some(expires_at),
    Some(&tokens.scope),
    Some(json!({ "open_id": tokens.open_id })),
  )
  .await?;
  Ok(
    HttpResponse::Ok()
      .content_type("text/plain; charset=utf-8")
      .body("WorkBuddy 授权成功，可以关闭此页面。"),
  )
}

async fn exchange_code(config: &Config, code: &str, token_url: &str) -> Result<Tokens> {
  let exchange_failed = |_| ErrorBadGateway("WorkBuddy 换取凭据失败，请重新发起授权");
  let response = reqwest::Client::builder()
    .redirect(reqwest::redirect::Policy::none())
    .timeout(Duration::from_secs(10))
    .build()
    .map_err(exchange_failed)?
    .post(token_url)
    .form(&[
      ("grant_type", "authorization_code"),
      ("code", code),
      ("client_id", &config.client_id),
      ("client_secret", &config.client_secret),
      ("redirect_uri", &config.redirect_uri),
    ])
    .send()
    .await
    .map_err(exchange_failed)?;
  if !response.status().is_success() {
    return Err(ErrorBadGateway("WorkBuddy 拒绝换取凭据，请重新发起授权"));
  }
  response.json().await.map_err(exchange_failed)
}
