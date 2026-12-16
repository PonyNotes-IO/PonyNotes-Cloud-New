//! Per-library settings. The client never selects an upstream tenant, path or credential.
use crate::{
  array,
  library::{self, require, Rejected, Session},
  models, sync, text, Client,
};
use anyhow::{anyhow, ensure, Result};
use reqwest::Method;
use serde_json::{json, Value};
use sqlx::PgPool;

// Paths here are the editable projection of the native record. In particular, do not
// serialize storage_config or the connection parameters embedded in legacy vlm_config.
const EDITABLE: &[&str] = &[
  "name",
  "description",
  "indexing_strategy.vector_enabled",
  "indexing_strategy.keyword_enabled",
  "indexing_strategy.wiki_enabled",
  "indexing_strategy.graph_enabled",
  "wiki_config.extraction_granularity",
  "wiki_config.content_instructions",
  "wiki_config.extraction_instructions",
  "wiki_config.synthesis_model_id",
  "wiki_config.max_pages_per_ingest",
  "embedding_model_id",
  "summary_model_id",
  "storage_backend_id",
  "chunking_config.parser_engine_rules",
  "chunking_config.chunk_size",
  "chunking_config.chunk_overlap",
  "chunking_config.separators",
  "chunking_config.strategy",
  "chunking_config.token_limit",
  "chunking_config.languages",
  "chunking_config.enable_parent_child",
  "chunking_config.child_chunk_size",
  "chunking_config.parent_chunk_size",
  "chunking_config.table_metadata_instructions",
  "image_processing_config.image_attrs_enabled",
  "image_processing_config.image_pipeline",
  "image_processing_config.image_vector_enabled",
  "image_processing_config.image_pipeline_params",
  "image_processing_config.image_actions",
  "vlm_config.enabled",
  "vlm_config.model_id",
  "vlm_config.description_language",
  "vlm_config.custom_instructions",
  "asr_config.enabled",
  "asr_config.model_id",
  "asr_config.language",
  "extract_config.enabled",
  "extract_config.text",
  "extract_config.tags",
  "extract_config.nodes",
  "extract_config.relations",
  "extract_config.custom_instructions",
  "question_generation_config.enabled",
  "question_generation_config.question_count",
  "question_generation_config.custom_instructions",
  "auto_tag_config.enabled",
  "auto_tag_config.max_tags",
  "auto_tag_config.skip_if_tagged",
  "auto_tag_config.model_id",
  "profile_config.enabled",
  "profile_config.custom_instructions",
  "profile_config.model_id",
  "faq_config.index_mode",
  "faq_config.question_index_mode",
];

fn field<'a>(base: &'a Value, path: &str) -> &'a Value {
  match path.split_once('.') {
    Some((section, key)) => &base[section][key],
    None => &base[path],
  }
}

fn project(base: &Value) -> Value {
  let mut values = json!({});
  for path in EDITABLE.iter().copied().chain([
    "id",
    "type",
    "vector_store_id",
    "vector_store_name",
    "vector_store_engine_type",
    "vector_store_status",
    "vector_store_source",
    "storage_provider_config.provider",
  ]) {
    values[path] = field(base, path).clone();
  }
  values
}

fn activity_query(input: &Value) -> Result<String> {
  let mut query = format!(
    "limit=50&after_id={}",
    input["after_id"].as_u64().unwrap_or(0)
  );
  for key in ["action", "outcome"] {
    if let Some(value) = input.get(key) {
      let value = value.as_str().ok_or_else(|| anyhow!(Rejected(400)))?;
      require(
        !value.is_empty()
          && value.len() <= 100
          && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_')),
        400,
      )?;
      query.push_str(&format!("&{key}={value}"));
    }
  }
  Ok(query)
}

fn activity_event(event: &Value) -> Value {
  let parsed = event["details"]
    .as_str()
    .and_then(|s| serde_json::from_str::<Value>(s).ok());
  let details = parsed.as_ref().unwrap_or(&event["details"]);
  // A KB-scoped audit row alone does not establish access to a note or wiki page.
  let title = match event["target_type"].as_str() {
    Some("knowledge_base" | "data_source" | "knowledge_tag") => ["title", "name", "type"]
      .iter()
      .find_map(|key| details[*key].as_str().filter(|s| !s.trim().is_empty())),
    _ => None,
  };
  json!({
    "action": event["action"], "outcome": event["outcome"], "created_at": event["created_at"],
    "actor_user_id": event["actor_user_id"], "actor_name": event["actor_name"],
    "target_type": event["target_type"], "target_name": title,
    "item_count": details["total"].as_u64().or_else(|| details["count"].as_u64()),
  })
}

fn patch(base: &Value, input: &Value, locked: bool) -> Result<Value> {
  let changes = input["changes"]
    .as_object()
    .ok_or_else(|| anyhow!(Rejected(400)))?;
  require(!changes.is_empty() && changes.len() <= EDITABLE.len(), 400)?;
  let mut body = json!({});
  for (path, value) in changes {
    require(EDITABLE.contains(&path.as_str()) && !value.is_null(), 400)?;
    let original = input["original"]
      .get(path)
      .ok_or_else(|| anyhow!(Rejected(400)))?;
    require(
      field(base, path) == original || field(base, path) == value,
      409,
    )?;
    if matches!(path.as_str(), "embedding_model_id" | "storage_backend_id") {
      require(!locked || field(base, path) == value, 409)?;
    }
    if let Some((section, key)) = path.split_once('.') {
      if section == "indexing_strategy" && body[section].is_null() {
        // IndexingStrategy has a custom Go decoder which replaces omitted flags.
        body[section] = base[section].clone();
        ensure!(body[section].is_object(), "missing indexing strategy");
      }
      body[section][key] = value.clone();
    } else {
      body[path] = value.clone();
    }
  }
  if body.get("name").is_some() {
    body["name"] = json!(library::base_name(&body)?);
  }
  if let Some(strategy) = body.get("indexing_strategy") {
    require(
      strategy
        .as_object()
        .is_some_and(|s| s.values().all(Value::is_boolean) && s.values().any(|v| v == true)),
      400,
    )?;
  }
  Ok(body)
}

// Native Go structs omit optional zero values and trim text. An engine which
// accepts an unknown PATCH field must not make the dialog report a successful save.
fn verify_update(updated: &Value, body: &Value, changes: &Value) -> Result<()> {
  for path in changes
    .as_object()
    .ok_or_else(|| anyhow!(Rejected(400)))?
    .keys()
  {
    let actual = field(updated, path);
    let expected = field(body, path);
    let omitted_zero = actual.is_null()
      && (expected == false
        || expected == ""
        || expected.as_u64() == Some(0)
        || expected.as_array().is_some_and(Vec::is_empty)
        || expected.as_object().is_some_and(|o| o.is_empty()));
    let normalized = expected
      .as_str()
      .is_some_and(|s| actual.as_str() == Some(s.trim()));
    // Go merges image parameter maps over existing slots; each requested slot must be applied.
    let slots = path == "image_processing_config.image_pipeline_params"
      && expected
        .as_object()
        .is_some_and(|o| o.iter().all(|(key, val)| actual.get(key) == Some(val)));
    ensure!(
      actual == expected || normalized || omitted_zero || slots,
      "engine did not apply knowledge base setting {path}"
    );
  }
  Ok(())
}

pub(crate) async fn tenant_login(client: &Client, state: &Value) -> Result<Value> {
  let login = sync::admin_login(client).await?;
  require(
    !state["service"]["tenant_id"].is_null()
      && login["active_tenant"]["id"] == state["service"]["tenant_id"],
    403,
  )?;
  Ok(login)
}

pub(crate) async fn model_options(
  client: &Client,
  state: &Value,
  wid: &str,
  kind: Option<&str>,
) -> Result<Vec<Value>> {
  let login = tenant_login(client, state).await?;
  let response = sync::admin(client, &login, "models", Method::GET, None).await?;
  Ok(
    array(&response["data"])?
      .iter()
      .filter(|item| kind.is_none_or(|kind| item["type"] == kind))
      .filter(|item| {
        models::visible(item, wid, state) && item["status"].as_str().unwrap_or("active") == "active"
      })
      .map(|item| {
        let name = item["display_name"]
          .as_str()
          .filter(|name| !name.is_empty())
          .or(item["name"].as_str());
        json!({"id":item["id"],"name":name,"type":item["type"]})
      })
      .collect(),
  )
}

async fn catalog(
  client: &Client,
  state: &Value,
  wid: &str,
  kind: &str,
  bound_storage: &str,
) -> Result<Value> {
  if kind == "models" {
    return Ok(json!({"options":model_options(client, state, wid, None).await?}));
  }
  let login = tenant_login(client, state).await?;
  let path = match kind {
    "storage" => "storage-backends",
    "parsers" => "system/parser-engines",
    "graph" => "system/info",
    "image" => "image-pipelines",
    _ => return Err(anyhow!(Rejected(400))),
  };
  let response = sync::admin(client, &login, path, Method::GET, None).await?;
  if kind == "graph" {
    let engine = text(&response["data"], "graph_database_engine")?;
    return Ok(json!({"options":[{"name":engine,"enabled":engine != "Not Enabled"}]}));
  }
  let mut options = Vec::new();
  for item in array(&response["data"])? {
    match kind {
      "image" => options.push(json!({"id":item["id"],"name":item["name"],"fields":item["fields"]})),
      "parsers" if item["Available"] == true =>
        options.push(json!({"id":item["Name"],"file_types":item["FileTypes"]})),
      // These instances are provisioned in the service tenant. Only infrastructure
      // defaults or the already-bound instance are known to belong to this library.
      "storage" if item["status"] == "active" && (item["source"] == "env" || item["id"] == bound_storage || item["id"] == response["default_storage_backend_id"]) =>
        options.push(json!({"id":item["id"],"name":item["name"],"provider":item["provider"]})),
      _ => {},
    }
  }
  Ok(json!({"options":options}))
}

async fn apply_update(
  client: &Client,
  key: &str,
  kb: &str,
  body: &Value,
  changes: &Value,
) -> Result<Value> {
  let updated = client
    .weknora(
      key,
      &format!("knowledge-bases/{kb}"),
      Method::PATCH,
      Some(body),
    )
    .await?;
  ensure!(
    updated["data"]["id"] == kb,
    "knowledge base update mismatch"
  );
  verify_update(&updated["data"], body, changes)?;
  Ok(updated["data"].clone())
}

async fn preview_chunking(client: &Client, key: &str, input: &Value) -> Result<Value> {
  let sample = input["text"]
    .as_str()
    .ok_or_else(|| anyhow!(Rejected(400)))?;
  require(!sample.trim().is_empty(), 400)?;
  require(sample.chars().count() <= 65536, 413)?;
  let config = input["chunking_config"]
    .as_object()
    .ok_or_else(|| anyhow!(Rejected(400)))?;
  let body = json!({"text":sample,"chunking_config":config});
  let result = client
    .weknora(key, "chunker/preview", Method::POST, Some(&body))
    .await?;
  ensure!(result["data"]["chunks"].is_array(), "invalid chunk preview");
  Ok(result["data"].clone())
}

pub async fn execute(
  pool: &PgPool,
  client: &Client,
  session: &Session,
  action: &str,
  input: &Value,
  builtins: &[Value],
) -> Result<Value> {
  use crate::knowledge_chat as chat;
  let wid = library::uuid(input, "workspace_id")?.to_string();
  if input["creating"] == true && matches!(action, "settings_catalog" | "preview_chunking") {
    session.can_write(&wid)?;
    let mut connection = pool.acquire().await?;
    let (state, _) = library::load(&mut connection, false).await?;
    drop(connection);
    if action == "settings_catalog" {
      return catalog(client, &state, &wid, text(input, "kind")?, "").await;
    }
    return preview_chunking(client, text(&state["service"], "api_key")?, input).await;
  }
  let bid = library::base_id(input, &wid)?;
  let write = action == "save_base_settings";
  if write {
    session.can_write(&wid)?;
  }
  let mut tx = pool.begin().await?;
  let (state, mut config) = library::load(&mut tx, write).await?;
  let info = session.accessible(&wid, &bid, &config, &state)?;
  require(info["can_manage"] == true, 403)?;
  require(info["ready"] == true, 409)?;
  let kb = if wid == bid {
    text(&state["workspaces"][&wid], "id")?
  } else {
    &bid
  };
  let path = format!("knowledge-bases/{kb}");
  let key = text(&state["service"], "api_key")?;
  let group = if wid == bid { "workspaces" } else { "bases" };
  let private = info["visibility"] == "private";
  if action == "preview_chunking" {
    tx.commit().await?;
    return preview_chunking(client, key, input).await;
  }
  if action == "models" {
    let options = chat::options(&mut tx, &wid, session.user_id, private, builtins).await?;
    tx.commit().await?;
    let mut catalog = models::execute(pool, client, session, action, input).await?;
    catalog["models"]
      .as_array_mut()
      .ok_or_else(|| anyhow!("invalid model catalog"))?
      .extend(options);
    return Ok(catalog);
  }
  if action == "base_activity" {
    tx.commit().await?;
    let query = activity_query(input)?;
    let login = tenant_login(client, &state).await?;
    let response = sync::admin(
      client,
      &login,
      &format!("{path}/activity?{query}"),
      Method::GET,
      None,
    )
    .await?;
    let mut events = crate::optional_array(&response["data"])?
      .into_iter()
      .filter(|v| v["scope_type"] == "knowledge_base" && v["scope_id"] == kb)
      .map(|v| {
        let mut event = activity_event(&v);
        if let Some(id) = v["actor_user_id"].as_str() {
          if let Some(name) = response["actor_names"].get(id) {
            event["actor_name"] = name.clone();
          }
        }
        event
      })
      .collect::<Vec<_>>();
    let ids: Vec<uuid::Uuid> = events
      .iter()
      .filter_map(|event| event["actor_user_id"].as_str()?.parse().ok())
      .collect();
    if !ids.is_empty() {
      let users: std::collections::HashMap<uuid::Uuid, String> =
        sqlx::query_as::<_, (uuid::Uuid, String)>(
          "SELECT uuid, name FROM af_user WHERE uuid = ANY($1) AND deleted_at IS NULL AND btrim(name) <> ''",
        )
        .bind(&ids)
        .fetch_all(pool)
        .await?
        .into_iter()
        .collect();
      for event in &mut events {
        if let Some(name) = event["actor_user_id"]
          .as_str()
          .and_then(|id| id.parse::<uuid::Uuid>().ok())
          .and_then(|id| users.get(&id))
        {
          event["actor_name"] = json!(name);
        }
      }
    }
    return Ok(json!({"events":events,"next_cursor":response["next_cursor"]}));
  }
  let response = client.weknora(key, &path, Method::GET, None).await?;
  let base = &response["data"];
  ensure!(base["id"] == kb, "knowledge base binding mismatch");
  let storage = base["storage_backend_id"].as_str().unwrap_or("");
  if action == "settings_catalog" {
    return catalog(client, &state, &wid, text(input, "kind")?, storage).await;
  }
  let locked = base["knowledge_count"].as_u64().unwrap_or(1) > 0;
  let links = &mut config[group][&bid]["knowledge_chat"];
  if !write {
    let mut values = project(base);
    for path in chat::FIELDS {
      if let Some(alias) = chat::alias(links, &values[path]) {
        values[path] = json!(alias);
      }
    }
    return Ok(json!({"values":values,"locked":locked}));
  }
  let mut input = input.clone();
  let mut resolved = Vec::new();
  for path in chat::FIELDS {
    if input["changes"].get(path).is_none() {
      continue;
    }
    if let Some(original) = input["original"][path].as_str() {
      if let Some(id) = links[original].get("id") {
        input["original"][path] = id.clone();
      }
    }
    if let Some(alias) = input["changes"][path]
      .as_str()
      .filter(|s| s.starts_with("custom:") || s.starts_with("agent:"))
    {
      let options = chat::options(&mut tx, &wid, session.user_id, private, builtins).await?;
      let option = options
        .iter()
        .find(|m| m["id"] == alias)
        .ok_or_else(|| anyhow!(Rejected(403)))?;
      let login = tenant_login(client, &state).await?;
      input["changes"][path] =
        chat::bind(client, &login, &wid, &bid, session.user_id, option, links).await?;
      resolved.push(path);
    }
  }
  let changes = &input["changes"];
  let body = patch(base, &input, locked)?;
  if changes.get("indexing_strategy.graph_enabled") == Some(&Value::Bool(true))
    || changes.get("extract_config.enabled") == Some(&Value::Bool(true))
  {
    let graph = catalog(client, &state, &wid, "graph", storage).await?;
    require(graph["options"][0]["enabled"] == true, 409)?;
  }
  if body.get("storage_backend_id").is_some() {
    let options = catalog(client, &state, &wid, "storage", storage).await?;
    require(
      array(&options["options"])?
        .iter()
        .any(|v| v["id"] == body["storage_backend_id"]),
      403,
    )?;
  }
  let model_fields = [
    ("embedding_model_id", "Embedding"),
    ("summary_model_id", "KnowledgeQA"),
    ("wiki_config.synthesis_model_id", "KnowledgeQA"),
    ("auto_tag_config.model_id", "KnowledgeQA"),
    ("profile_config.model_id", "KnowledgeQA"),
    ("vlm_config.model_id", "VLLM"),
    ("asr_config.model_id", "ASR"),
  ];
  if model_fields.iter().any(|(k, _)| changes.get(k).is_some()) {
    let options = catalog(client, &state, &wid, "models", storage).await?;
    for (path, kind) in model_fields {
      if resolved.contains(&path) {
        continue;
      }
      if let Some(value) = changes.get(path) {
        require(
          value.is_string()
            && ((value == "" && path != "embedding_model_id")
              || array(&options["options"])?
                .iter()
                .any(|m| m["id"] == *value && m["type"] == kind)),
          403,
        )?;
      }
    }
  }
  let updated = apply_update(client, key, kb, &body, changes).await?;
  if let Some(links) = links.as_object_mut() {
    links.retain(|_, link| {
      chat::FIELDS
        .iter()
        .any(|path| field(&updated, path) == &link["id"])
    });
  }
  let record = &mut config[group][&bid];
  if let Some(name) = body.get("name") {
    record["name"] = name.clone();
  }
  for (native, stored) in [
    ("embedding_model_id", "embedding_model_id"),
    ("summary_model_id", "summary_model_id"),
    ("vlm_config.model_id", "vlm_model_id"),
    ("asr_config.model_id", "asr_model_id"),
  ] {
    if changes.get(native).is_some()
      || (native == "vlm_config.model_id" && body.get("vlm_config").is_some())
    {
      record["model_bindings"][stored] = field(&updated, native).clone();
    }
  }
  library::save(&mut tx, &config).await?;
  tx.commit().await?;
  Ok(json!({"updated":true}))
}

#[cfg(test)]
mod activity_tests {
  use super::*;

  #[test]
  fn filters_and_native_sync_record() {
    let params = json!({"outcome":"success","action":"datasource.sync_completed","after_id":9});
    assert_eq!(
      activity_query(&params).unwrap(),
      "limit=50&after_id=9&action=datasource.sync_completed&outcome=success"
    );
    assert!(activity_query(&json!({"action":"kb.updated&scope_id=other"})).is_err());
    let mut event = json!({"action":"datasource.sync_completed","outcome":"success","actor_user_id":"","target_type":"data_source","details":{"name":"Notion","total":1,"sync_log_id":"private"}});
    let row = activity_event(&event);
    assert_eq!(row["target_name"], "Notion");
    assert_eq!(row["item_count"], 1);
    assert_eq!(row["actor_user_id"], "");
    assert!(row.get("details").is_none());
    event["details"] = json!(event["details"].to_string());
    assert_eq!(activity_event(&event), row);
    event["target_type"] = json!("knowledge");
    assert!(activity_event(&event)["target_name"].is_null());
  }
}

#[cfg(test)]
mod indexing_tests {
  use super::*;

  #[test]
  fn populated_base_can_switch_indexes_and_must_keep_one() {
    let base = json!({"indexing_strategy": {
      "vector_enabled":true,"keyword_enabled":true,"wiki_enabled":false,"graph_enabled":false
    }});
    let mut input = json!({
      "changes":{"indexing_strategy.vector_enabled":false,"indexing_strategy.keyword_enabled":false},
      "original":{"indexing_strategy.vector_enabled":true,"indexing_strategy.keyword_enabled":true}
    });
    assert!(patch(&base, &input, true).is_err());
    input["original"]["indexing_strategy.wiki_enabled"] = json!(false);
    input["changes"]["indexing_strategy.wiki_enabled"] = json!(true);
    let updated = patch(&base, &input, true).unwrap();
    assert_eq!(
      updated["indexing_strategy"],
      json!({
        "vector_enabled":false,"keyword_enabled":false,"wiki_enabled":true,"graph_enabled":false
      })
    );
  }
}
