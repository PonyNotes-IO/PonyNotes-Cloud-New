//! Shared WeKnora integration used by the existing Cloud and Worker processes.
pub mod agent;
pub mod agent_catalog;
pub mod agent_library;
pub mod attachments;
pub mod automation_notifications;
pub mod base_settings;
mod content;
pub mod conversations;
pub mod data_source;
mod document_actions;
pub mod embedding;
mod gallery;
mod identity;
pub use identity::SessionAuth;
pub mod knowledge_chat;
pub mod library;
pub mod faq;
mod models;
pub use models::configure_builtin_media;
pub mod note_source;
mod notes;
pub mod references;
pub mod sync;
mod web_import;
mod wiki_graph;
mod wiki_store;

use anyhow::{anyhow, ensure, Result};
use reqwest::{Client as HttpClient, Method, StatusCode};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::time::Duration;
use uuid::Uuid;

pub fn enabled() -> bool {
  std::env::var("PONYNOTES_WEKNORA_ENABLED").as_deref() == Ok("true")
}

#[derive(Clone)]
pub struct Client {
  external: Option<std::sync::Arc<identity::ExternalConfig>>,
  wiki_db: Option<sqlx::PgPool>,
  http: HttpClient,
  base: String,
  cloud: String,
  ollama: String,
}

impl Client {
  pub async fn agent_file(&self, auth: SessionAuth<'_>, path: &str) -> Result<reqwest::Response> {
    let response = self
      .session_http(auth, Method::GET, &(self.base.clone() + path))?
      .timeout(Duration::from_secs(600))
      .send()
      .await
      .map_err(|_| anyhow!("knowledge upstream unavailable"))?;
    ensure!(response.status().is_success(), "artifact unavailable");
    Ok(response)
  }

  /// Authenticated JSON calls stay on the configured internal WeKnora origin.
  pub async fn agent_request(
    &self,
    token: &str,
    path: &str,
    method: Method,
    payload: Option<&Value>,
  ) -> Result<Value> {
    self
      .request(
        &(self.base.clone() + path),
        method,
        Some(("Authorization", &format!("Bearer {token}"))),
        payload,
      )
      .await
  }

  pub async fn agent_stream(
    &self,
    auth: SessionAuth<'_>,
    path: &str,
    method: Method,
    payload: Option<&Value>,
    request_id: Option<Uuid>,
  ) -> Result<reqwest::Response> {
    let mut request = self
      .session_http(auth, method, &(self.base.clone() + path))?
      .timeout(Duration::from_secs(600));
    if let Some(id) = request_id {
      request = request.header("X-Request-ID", id.to_string());
    }
    if let Some(payload) = payload {
      request = request.json(payload);
    }
    let response = request
      .send()
      .await
      .map_err(|_| anyhow!("knowledge upstream unavailable"))?;
    ensure!(response.status().is_success(), "agent request rejected");
    ensure!(
      response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| s.starts_with("text/event-stream")),
      "invalid agent stream"
    );
    Ok(response)
  }

  pub async fn test_shared_chat(&self, model: &Value, api_key: &str) -> Result<bool> {
    models::test_shared_chat(self, model, api_key).await
  }

  pub fn model_base_url(&self) -> String {
    std::env::var("PONYNOTES_WEKNORA_MODEL_BASE_URL")
      .unwrap_or_else(|_| format!("{}/api/ai/agent", self.cloud))
  }
  pub fn from_env() -> Result<Self> {
    let mut client = Self::new(
      std::env::var("PONYNOTES_WEKNORA_URL")
        .unwrap_or_else(|_| "http://ponynotes-weknora-api:8080/api/v1/".into()),
      std::env::var("PONYNOTES_WEKNORA_CLOUD_URL").unwrap_or_else(|_| "http://nginx".into()),
    )?;
    client.external = identity::ExternalConfig::load()?.map(std::sync::Arc::new);
    client.ollama = std::env::var("PONYNOTES_WEKNORA_OLLAMA_URL")
      .unwrap_or_else(|_| "http://host.docker.internal:11434".into());
    if let Some(url) = std::env::var_os("PONYNOTES_WIKI_DATABASE_URL") {
      let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(4)
        .connect_lazy(
          url
            .to_str()
            .ok_or_else(|| anyhow!("invalid Wiki database URL"))?,
        )
        .map_err(|_| anyhow!("invalid Wiki database URL"))?;
      client.wiki_db = Some(pool);
    }
    Ok(client)
  }

  pub fn new(base: String, cloud: String) -> Result<Self> {
    Ok(Self {
      external: None,
      wiki_db: None,
      http: HttpClient::builder()
        .timeout(Duration::from_secs(90))
        .redirect(reqwest::redirect::Policy::none())
        .build()?,
      base: base.trim_end_matches('/').to_owned() + "/",
      cloud: cloud.trim_end_matches('/').to_owned(),
      ollama: "http://host.docker.internal:11434".into(),
    })
  }

  async fn request(
    &self,
    url: &str,
    method: Method,
    auth: Option<(&str, &str)>,
    payload: Option<&Value>,
  ) -> Result<Value> {
    let mut request = self.http.request(method, url);
    match auth {
      Some(("X-API-Key", key)) => request = request.headers(self.api_headers(key)?),
      Some((header, value)) => request = request.header(header, value),
      None => {},
    }
    Self::send_json(request, payload).await
  }

  async fn send_json(
    mut request: reqwest::RequestBuilder,
    payload: Option<&Value>,
  ) -> Result<Value> {
    if let Some(payload) = payload {
      request = request.json(payload);
    }
    // Never propagate URLs, HTTP bodies or credentials through errors or tracing.
    let response = request
      .send()
      .await
      .map_err(|_| anyhow!("knowledge upstream unavailable"))?;
    Self::decode_response(response).await
  }

  async fn decode_response(response: reqwest::Response) -> Result<Value> {
    let status = response.status();
    if !status.is_success() {
      return Err(anyhow!(UpstreamStatus(status)));
    }
    if status == StatusCode::NO_CONTENT {
      return Ok(Value::Null);
    }
    let result: Value = response
      .json()
      .await
      .map_err(|_| anyhow!("invalid upstream response"))?;
    ensure!(
      result.is_object() || result.is_array(),
      "invalid upstream response"
    );
    ensure!(
      result.get("success") != Some(&json!(false)) && result.get("code").is_none_or(|v| v == 0),
      "upstream rejected request"
    );
    Ok(result)
  }

  pub(crate) async fn weknora(
    &self,
    key: &str,
    path: &str,
    method: Method,
    payload: Option<&Value>,
  ) -> Result<Value> {
    self
      .request(
        &(self.base.clone() + path),
        method,
        Some(("X-API-Key", key)),
        payload,
      )
      .await
  }

  pub(crate) async fn weknora_with_actor(
    &self,
    key: &str,
    path: &str,
    actor: uuid::Uuid,
  ) -> Result<Value> {
    let response = self
      .http
      .post(self.base.clone() + path)
      .headers(self.api_headers(key)?)
      .header("X-PonyNotes-Audit-Actor", actor.to_string())
      .json(&json!({}))
      .send()
      .await
      .map_err(|_| anyhow!("knowledge upstream unavailable"))?;
    Self::decode_response(response).await
  }

  pub(crate) async fn knowledge_batch(
    &self,
    key: &str,
    ids: &[&str],
    kb: Option<&str>,
  ) -> Result<Vec<Value>> {
    let mut entries = Vec::new();
    // Keep each query below common proxy URL size limits.
    for batch in ids.chunks(100) {
      let mut url = reqwest::Url::parse(&(self.base.clone() + "knowledge/batch"))?;
      if let Some(kb) = kb {
        url.query_pairs_mut().append_pair("kb_id", kb);
      }
      url
        .query_pairs_mut()
        .extend_pairs(batch.iter().map(|id| ("ids", id)));
      let response = self
        .request(url.as_str(), Method::GET, Some(("X-API-Key", key)), None)
        .await?;
      for entry in optional_array(&response["data"])? {
        if batch.contains(&text(entry, "id")?) {
          entries.push(entry.clone());
        }
      }
    }
    Ok(entries)
  }

  async fn cloud(&self, token: &str, path: &str) -> Result<Value> {
    let result = self
      .request(
        &format!("{}/api/{path}", self.cloud),
        Method::GET,
        Some(("Authorization", &format!("Bearer {token}"))),
        None,
      )
      .await?;
    result
      .get("data")
      .cloned()
      .ok_or_else(|| anyhow!("missing cloud response data"))
  }

  async fn views(&self, token: &str, wid: &str) -> Result<Vec<(Value, String)>> {
    // Cloud returns up to ten levels. Re-fetch only roots at the depth limit,
    // where an empty children array can mean the subtree was truncated.
    const MAX_FOLDER_DEPTH: u32 = 10;
    let mut pending = vec![(
      json!({"view_id": wid}),
      String::new(),
      None,
      String::new(),
      0,
    )];
    let mut visited = HashSet::new();
    let mut views = Vec::new();
    while let Some((mut node, parent, parent_private, parent_space, mut depth_left)) = pending.pop()
    {
      let oid = text(&node, "view_id")?.to_owned();
      ensure!(visited.insert(oid.clone()), "cyclic folder");
      if depth_left == 0 {
        node = self
          .cloud(
            token,
            &format!("workspace/{wid}/folder?depth={MAX_FOLDER_DEPTH}&root_view_id={oid}"),
          )
          .await?;
        ensure!(text(&node, "view_id")? == oid, "folder root mismatch");
        depth_left = MAX_FOLDER_DEPTH;
      }
      let path = format!(
        "{parent}{}{}",
        if parent.is_empty() { "" } else { " / " },
        text(&node, "name")?
      );
      // A subtree request restarts Cloud's inherited flag at its root. Keep the
      // private ancestor discovered during this authorized workspace traversal.
      let is_private = node["is_private"]
        .as_bool()
        .map(|private| private || parent_private == Some(true))
        .or(parent_private);
      let space_name = if oid == wid || node["is_space"] == true {
        text(&node, "name")?.to_owned()
      } else {
        parent_space
      };
      if let Some(is_private) = is_private {
        node["is_private"] = json!(is_private);
      }
      node["space_name"] = json!(space_name);
      let children = node["children"]
        .as_array_mut()
        .ok_or_else(|| anyhow!("invalid folder children"))?;
      for child in children.drain(..) {
        Uuid::parse_str(text(&child, "view_id")?)?;
        pending.push((
          child,
          path.clone(),
          is_private,
          space_name.clone(),
          depth_left - 1,
        ));
      }
      views.push((node, path));
    }
    Ok(views)
  }

  async fn entries(&self, key: &str, kb: &str) -> Result<Vec<Value>> {
    let mut entries = Vec::new();
    let mut seen = HashSet::new();
    for page in 1.. {
      let result = self
        .weknora(
          key,
          &format!("knowledge-bases/{kb}/knowledge?page={page}&page_size=100"),
          Method::GET,
          None,
        )
        .await?;
      let batch = optional_array(&result["data"])?;
      let total = result["total"]
        .as_u64()
        .ok_or_else(|| anyhow!("missing knowledge total"))? as usize;
      for entry in &batch {
        ensure!(
          seen.insert(text(entry, "id")?.to_owned()),
          "unstable knowledge pagination"
        );
        entries.push((*entry).clone());
      }
      if entries.len() == total {
        return Ok(entries);
      }
      ensure!(
        !batch.is_empty() && entries.len() < total,
        "incomplete knowledge pagination"
      );
    }
    unreachable!()
  }
}

#[derive(Debug)]
pub struct UpstreamStatus(pub StatusCode);
impl std::fmt::Display for UpstreamStatus {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    write!(f, "upstream status {}", self.0.as_u16())
  }
}
impl std::error::Error for UpstreamStatus {}
fn not_found(error: &anyhow::Error) -> bool {
  error
    .downcast_ref::<UpstreamStatus>()
    .is_some_and(|e| e.0 == StatusCode::NOT_FOUND)
}

fn text<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
  value
    .get(key)
    .and_then(Value::as_str)
    .ok_or_else(|| anyhow!("missing string field {key}"))
}
fn array(value: &Value) -> Result<&Vec<Value>> {
  value.as_array().ok_or_else(|| anyhow!("missing array"))
}
fn optional_array(value: &Value) -> Result<Vec<&Value>> {
  if value.is_null() {
    Ok(Vec::new())
  } else {
    Ok(array(value)?.iter().collect())
  }
}
fn managed(channel: &str) -> bool {
  channel.len() == 43
    && channel.starts_with("pn:")
    && channel[3..]
      .bytes()
      .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

fn source_url(content: &str, wid: &str, visible: &HashSet<String>) -> Option<String> {
  if let Some(start) = content.find("ponynotes://open?viewId=") {
    let link = content[start..].split([')', '\n', ' ', '\r']).next()?;
    let ids = link.strip_prefix("ponynotes://open?viewId=")?;
    let (view, workspace) = ids.split_once("&workspaceId=")?;
    if workspace == wid && Uuid::parse_str(view).is_ok() && visible.contains(view) {
      return Some(link.to_owned());
    }
    None
  } else if content.starts_with("来源：小马笔记\n\n目录：随手记\n") {
    Some(String::new())
  } else {
    None
  }
}

#[cfg(test)]
mod tests;
