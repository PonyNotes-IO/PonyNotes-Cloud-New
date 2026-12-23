use super::{unavailable, SCOPE};
use actix_web::{web, HttpResponse, Result};
use reqwest::Url;
use serde_json::json;

const RESOURCE_METADATA_PATH: &str = "/.well-known/oauth-protected-resource/api/mcp";

pub fn routes(config: &mut web::ServiceConfig) {
  config
    .route(RESOURCE_METADATA_PATH, web::get().to(resource_metadata))
    .route(
      "/.well-known/oauth-protected-resource",
      web::get().to(resource_metadata),
    )
    .route(
      "/.well-known/oauth-authorization-server",
      web::get().to(authorization_metadata),
    );
}

pub fn issuer() -> Option<String> {
  let origin = std::env::var("APPFLOWY_BASE_URL").ok()?;
  let url = Url::parse(&origin).ok()?;
  let loopback = matches!(url.host_str(), Some("127.0.0.1" | "[::1]" | "localhost"));
  if (url.scheme() != "https" && !(loopback && url.scheme() == "http"))
    || url.path() != "/"
    || url.query().is_some()
    || url.fragment().is_some()
    || !url.username().is_empty()
    || url.password().is_some()
  {
    return None;
  }
  Some(url.origin().ascii_serialization())
}

pub fn challenge() -> String {
  match issuer() {
    Some(issuer) => {
      format!("Bearer resource_metadata=\"{issuer}{RESOURCE_METADATA_PATH}\", scope=\"{SCOPE}\"")
    },
    None => "Bearer realm=\"PonyNotes MCP\"".to_owned(),
  }
}

async fn resource_metadata() -> Result<HttpResponse> {
  let issuer = issuer().ok_or_else(unavailable)?;
  Ok(HttpResponse::Ok().json(json!({
    "resource": format!("{issuer}/api/mcp"),
    "authorization_servers": [&issuer],
    "scopes_supported": [SCOPE],
    "bearer_methods_supported": ["header"]
  })))
}

async fn authorization_metadata() -> Result<HttpResponse> {
  let issuer = issuer().ok_or_else(unavailable)?;
  Ok(HttpResponse::Ok().json(json!({
    "issuer": issuer,
    "authorization_endpoint": format!("{issuer}/api/mcp/oauth/authorize"),
    "token_endpoint": format!("{issuer}/api/mcp/oauth/token"),
    "registration_endpoint": format!("{issuer}/api/mcp/oauth/register"),
    "response_types_supported": ["code"],
    "grant_types_supported": ["authorization_code", "refresh_token"],
    "scopes_supported": [SCOPE],
    "code_challenge_methods_supported": ["S256"],
    "token_endpoint_auth_methods_supported": ["client_secret_post", "client_secret_basic", "none"]
  })))
}
