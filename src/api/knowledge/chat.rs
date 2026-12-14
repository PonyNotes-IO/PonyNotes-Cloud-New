use super::*;
use crate::api::agent;
use actix_web::error;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use futures_util::StreamExt;
use hmac::Mac;
use ponynotes_weknora::conversations::Visibility;
use secrecy::ExposeSecret;
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

// Resolve once and pin the public addresses for the HTTPS connection.
fn public_ip(ip: IpAddr) -> bool {
  match ip {
    IpAddr::V4(v) => {
      let [a, b, c, _] = v.octets();
      !(a == 0
        || a == 10
        || a == 127
        || a >= 224
        || (a == 100 && (64..128).contains(&b))
        || (a == 169 && b == 254)
        || (a == 172 && (16..32).contains(&b))
        || (a == 192 && (b == 168 || b == 0 || (b == 88 && c == 99)))
        || (a == 198 && (b == 18 || b == 19 || b == 51))
        || (a == 203 && b == 0 && c == 113))
    },
    IpAddr::V6(v) => {
      let [a, b, ..] = v.segments();
      (0x2000..0x4000).contains(&a) && a != 0x2002 && !(a == 0x2001 && (b < 0x200 || b == 0xdb8))
    },
  }
}

pub(super) async fn completion(
  request: HttpRequest,
  path: web::Path<(Uuid, Uuid)>,
  payload: web::Json<Value>,
  state: web::Data<AppState>,
) -> actix_web::Result<HttpResponse> {
  if !ponynotes_weknora::enabled() {
    return Ok(failure(503));
  }
  let (workspace, base) = path.into_inner();
  let mut body = payload.into_inner();
  let alias = body["model"]
    .as_str()
    .ok_or_else(|| error::ErrorBadRequest("missing model"))?
    .to_owned();
  let token = bearer(&request)?;
  let (uid, private) = match ponynotes_weknora::knowledge_chat::authorize(
    &state.pg_pool,
    workspace,
    base,
    &alias,
    token,
  )
  .await
  {
    Ok(scope) => scope,
    Err(e) => return Ok(failure(library::status(&e))),
  };
  if let Some(name) = alias.strip_prefix("agent:") {
    body["model"] = json!(name);
    return agent::builtin_completion(&state, uid, Some(&workspace.to_string()), body).await;
  }
  let id = alias
    .strip_prefix("custom:")
    .and_then(|s| Uuid::parse_str(s).ok())
    .ok_or_else(|| error::ErrorBadRequest("invalid model"))?;
  custom_completion(&state, workspace, uid, private, id, body).await
}

fn bearer(request: &HttpRequest) -> actix_web::Result<&str> {
  request
    .headers()
    .get("authorization")
    .and_then(|v| v.to_str().ok())
    .and_then(|s| s.strip_prefix("Bearer "))
    .ok_or_else(|| error::ErrorUnauthorized("missing model credential"))
}

pub(super) async fn agent_model_completion(
  request: HttpRequest,
  path: web::Path<(Uuid, i64, Visibility)>,
  payload: web::Json<Value>,
  state: web::Data<AppState>,
) -> actix_web::Result<HttpResponse> {
  if !ponynotes_weknora::enabled() {
    return Ok(failure(503));
  }
  let (workspace, uid, visibility) = path.into_inner();
  let id = payload["model"]
    .as_str()
    .and_then(|s| s.strip_prefix("custom:"))
    .and_then(|s| Uuid::parse_str(s).ok())
    .ok_or_else(|| error::ErrorBadRequest("invalid model"))?;
  let token = URL_SAFE_NO_PAD
    .decode(bearer(&request)?)
    .map_err(|_| error::ErrorUnauthorized("invalid model credential"))?;
  agent::custom_models::workspace_agent_model_mac(
    state.config.gotrue.jwt_secret.expose_secret(),
    workspace,
    uid,
    visibility,
    id,
  )
  .verify_slice(&token)
  .map_err(|_| error::ErrorUnauthorized("invalid model credential"))?;
  let active: bool = sqlx::query_scalar(
    "SELECT EXISTS(SELECT 1 FROM af_workspace_member m JOIN af_workspace w USING(workspace_id)
     WHERE m.workspace_id=$1 AND m.uid=$2 AND w.deleted_at IS NULL)",
  )
  .bind(workspace)
  .bind(uid)
  .fetch_one(&state.pg_pool)
  .await
  .map_err(|_| error::ErrorServiceUnavailable("model unavailable"))?;
  if !active {
    return Err(error::ErrorForbidden("workspace access denied"));
  }
  custom_completion(
    &state,
    workspace,
    uid,
    visibility == Visibility::Private,
    id,
    payload.into_inner(),
  )
  .await
}

async fn custom_completion(
  state: &AppState,
  workspace: Uuid,
  uid: i64,
  private: bool,
  id: Uuid,
  mut body: Value,
) -> actix_web::Result<HttpResponse> {
  let shared = agent::custom_models::resolve(state, uid, workspace, id, false).await;
  let (config, key) = match shared {
    Err(e) if private && e.as_response_error().status_code().as_u16() == 403 => {
      agent::custom_models::resolve(state, uid, workspace, id, true).await?
    },
    result => result?,
  };
  let endpoint = config["parameters"]["base_url"]
    .as_str()
    .ok_or_else(|| error::ErrorBadGateway("missing provider"))?
    .trim_end_matches('/')
    .trim_end_matches("/chat/completions");
  let url = reqwest::Url::parse(&format!("{endpoint}/chat/completions"))
    .map_err(|_| error::ErrorBadGateway("invalid provider"))?;
  let host = url
    .host_str()
    .filter(|_| url.scheme() == "https")
    .ok_or_else(|| error::ErrorBadGateway("invalid provider"))?;
  let addresses: Vec<SocketAddr> = tokio::net::lookup_host((
    host.trim_matches(&['[', ']'][..]),
    url.port_or_known_default().unwrap_or(443),
  ))
  .await
  .map_err(|_| error::ErrorBadGateway("provider unavailable"))?
  .collect();
  if addresses.is_empty() || addresses.iter().any(|a| !public_ip(a.ip())) {
    return Err(error::ErrorBadRequest(
      "model provider requires a public HTTPS endpoint",
    ));
  }
  let client = reqwest::Client::builder()
    .no_proxy()
    .redirect(reqwest::redirect::Policy::none())
    .resolve_to_addrs(host, &addresses)
    .timeout(Duration::from_secs(600))
    .build()
    .map_err(|_| error::ErrorBadGateway("provider unavailable"))?;
  body["model"] = config["name"].clone();
  let response = client
    .post(url)
    .bearer_auth(key)
    .json(&body)
    .send()
    .await
    .map_err(|_| error::ErrorBadGateway("model provider unavailable"))?;
  if !response.status().is_success() {
    return Err(error::ErrorBadGateway("model provider rejected request"));
  }
  Ok(
    HttpResponse::Ok()
      .content_type(if body["stream"] == true {
        "text/event-stream"
      } else {
        "application/json"
      })
      .streaming(
        response
          .bytes_stream()
          .map(|part| part.map_err(|_| error::ErrorBadGateway("model stream interrupted"))),
      ),
  )
}

#[cfg(test)]
mod tests {
  use super::*;
  #[test]
  fn provider_addresses_exclude_local_and_transition_networks() {
    for ip in [
      "127.0.0.1",
      "169.254.169.254",
      "100.64.0.1",
      "::ffff:127.0.0.1",
      "2002:7f00:1::",
      "::1",
    ] {
      assert!(!public_ip(ip.parse().unwrap()));
    }
    assert!(public_ip("8.8.8.8".parse().unwrap()));
  }
}
