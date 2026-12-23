mod discovery;
mod oauth;
mod tools;

use crate::state::AppState;
use actix_web::{http::StatusCode, web, HttpRequest, HttpResponse, Result, Scope};
use serde_json::{json, Value};
use sqlx::PgPool;

const SCOPE: &str = "notes.read";
const MODERN: &str = "2026-07-28";
const LEGACY: &str = "2025-11-25";
const VERSIONS: [&str; 4] = [MODERN, LEGACY, "2025-06-18", "2025-03-26"];

pub use discovery::routes as discovery_routes;

fn unavailable() -> actix_web::Error {
  actix_web::error::ErrorServiceUnavailable("连接器暂时不可用")
}

pub fn scope() -> Scope {
  web::scope("/api/mcp")
    .app_data(web::Data::new(oauth::Settings(oauth::Client::configured())))
    .app_data(web::JsonConfig::default().limit(32 * 1024))
    .route("", web::post().to(rpc))
    .route("", web::get().to(get))
    .route("/oauth/register", web::post().to(oauth::register))
    .route("/oauth/authorize", web::get().to(oauth::authorize))
    .route("/oauth/consent", web::post().to(oauth::consent))
    .route("/oauth/token", web::post().to(oauth::token))
    .route("/oauth/connections", web::get().to(oauth::manage))
    .route("/oauth/connections", web::delete().to(oauth::revoke))
    .route(
      "/oauth/consent.js",
      web::get().to(|| async {
        HttpResponse::Ok()
          .content_type("application/javascript")
          .body(include_str!("consent.js"))
      }),
    )
    .route(
      "/oauth/consent.css",
      web::get().to(|| async {
        HttpResponse::Ok()
          .content_type("text/css")
          .body(include_str!("consent.css"))
      }),
    )
}

fn header<'a>(req: &'a HttpRequest, key: &str) -> Option<&'a str> {
  req.headers().get(key)?.to_str().ok()
}
fn reply(status: StatusCode, id: &Value, field: &str, value: Value) -> HttpResponse {
  HttpResponse::build(status)
    .insert_header(("Cache-Control", "no-store"))
    .json(json!({"jsonrpc":"2.0","id":id,(field):value}))
}
fn invalid(id: &Value, code: i32, message: &str) -> HttpResponse {
  reply(
    StatusCode::BAD_REQUEST,
    id,
    "error",
    json!({"code":code,"message":message}),
  )
}

async fn rpc(
  req: HttpRequest,
  state: web::Data<AppState>,
  pool: web::Data<PgPool>,
  settings: web::Data<oauth::Settings>,
  body: web::Json<Value>,
) -> Result<HttpResponse> {
  if req.headers().contains_key("Origin") {
    let expected = std::env::var("APPFLOWY_BASE_URL").unwrap_or_default();
    if expected.is_empty() || header(&req, "Origin") != Some(expected.trim_end_matches('/')) {
      return Ok(HttpResponse::Forbidden().finish());
    }
  }
  let token = header(&req, "Authorization").and_then(|v| v.strip_prefix("Bearer "));
  let user = match token {
    Some(t) => oauth::access_user(&pool, t, settings.0.as_ref()).await?,
    None => None,
  };
  let Some(user) = user else {
    return Ok(unauthorized());
  };
  let id = &body["id"];
  if body["jsonrpc"] != "2.0"
    || !(id.is_string() || id.is_i64() || id.is_u64() || body.get("id").is_none())
  {
    return Ok(invalid(&Value::Null, -32600, "Invalid request"));
  }
  let Some(method) = body["method"].as_str() else {
    return Ok(invalid(id, -32600, "Invalid request"));
  };
  let params = &body["params"];
  let header_version = header(&req, "MCP-Protocol-Version");
  let meta_version = params["_meta"]["io.modelcontextprotocol/protocolVersion"].as_str();
  if matches!((header_version, meta_version), (Some(h), Some(m)) if h != m) {
    return Ok(invalid(id, -32600, "MCP protocol version mismatch"));
  }
  let version = header_version.or(meta_version);
  if let Some(version) = version {
    if !VERSIONS.contains(&version) {
      return Ok(reply(
        StatusCode::BAD_REQUEST,
        id,
        "error",
        json!({"code":-32022,"message":"Unsupported protocol version","data":{"supported":VERSIONS,"requested":version}}),
      ));
    }
  }
  let modern = version == Some(MODERN);
  if modern
    && (meta_version != header_version
      || header(&req, "Mcp-Method") != Some(method)
      || (method == "tools/call" && header(&req, "Mcp-Name") != params["name"].as_str()))
  {
    return Ok(invalid(id, -32600, "MCP request metadata mismatch"));
  }
  if body.get("id").is_none() {
    return Ok(if method.starts_with("notifications/") {
      HttpResponse::Accepted().finish()
    } else {
      invalid(id, -32600, "Missing request ID")
    });
  }
  let info = json!({"name":"ponynotes","version":"1.0.0"});
  let mut result = match method {
    "initialize" if !modern => {
      let proposed = params["protocolVersion"].as_str().unwrap_or(LEGACY);
      let version = if VERSIONS[1..].contains(&proposed) {
        proposed
      } else {
        LEGACY
      };
      json!({"protocolVersion":version,"capabilities":{"tools":{}},"serverInfo":info})
    },
    "server/discover" if modern => {
      json!({"supportedVersions":VERSIONS,"capabilities":{"tools":{}},"_meta":{"io.modelcontextprotocol/serverInfo":info}})
    },
    "ping" => json!({}),
    "tools/list" => json!({"tools":tools::catalog()}),
    "tools/call" => {
      let Some(tool) = tools::Tool::parse(params) else {
        return Ok(invalid(id, -32602, "Unknown tool or invalid arguments"));
      };
      match tools::call(&state, user, tool).await {
        Ok(data) => json!({"content":[{"type":"text","text":data.to_string()}],"isError":false}),
        Err(message) => json!({"content":[{"type":"text","text":message}],"isError":true}),
      }
    },
    _ => return Ok(invalid(id, -32601, "Method not found")),
  };
  if modern {
    result["resultType"] = json!("complete");
    if matches!(method, "server/discover" | "tools/list") {
      result["cacheScope"] = json!("private");
      result["ttlMs"] = json!(0);
    }
  }
  Ok(reply(StatusCode::OK, id, "result", result))
}

fn unauthorized() -> HttpResponse {
  HttpResponse::Unauthorized()
    .insert_header(("WWW-Authenticate", discovery::challenge()))
    .insert_header(("Cache-Control", "no-store"))
    .finish()
}

async fn get(
  req: HttpRequest,
  pool: web::Data<PgPool>,
  settings: web::Data<oauth::Settings>,
) -> Result<HttpResponse> {
  if let Some(token) = header(&req, "Authorization").and_then(|v| v.strip_prefix("Bearer ")) {
    if oauth::access_user(&pool, token, settings.0.as_ref())
      .await?
      .is_some()
    {
      return Ok(
        HttpResponse::MethodNotAllowed()
          .insert_header(("Allow", "POST"))
          .finish(),
      );
    }
  }
  Ok(unauthorized())
}
