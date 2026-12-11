//! Library-scoped access to WeKnora's native connectors and sync jobs.
use crate::library::{require, uuid, Rejected};
use crate::{array, not_found, note_source, optional_array, Client};
use anyhow::{anyhow, Result};
use reqwest::Method;
use serde_json::{json, Value};
use std::collections::HashSet;
use uuid::Uuid;

// Same credential names as WeKnora v0.9.0's DataSourceEditorDialog.
fn fields(kind: &str) -> &'static [(&'static str, &'static str, bool, bool)] {
  match kind {
    "feishu" | "lark" | "feishu_drive" | "lark_drive" => &[
      ("app_id", "App ID", true, false),
      ("app_secret", "App Secret", true, true),
      ("base_url", "API 地址（可选）", false, false),
    ],
    "notion" => &[("api_key", "Integration Token", true, true)],
    "confluence" => &[
      ("edition", "版本：server 或 cloud", true, false),
      ("base_url", "Confluence 地址", true, false),
      ("username", "用户名或邮箱", false, false),
      ("token", "Server/DC PAT（可选）", false, true),
      ("password", "Server/DC 密码（可选）", false, true),
      ("api_token", "Cloud API Token（可选）", false, true),
    ],
    "yuque" => &[
      ("api_token", "API Token", true, true),
      ("base_url", "API 地址（可选）", false, false),
    ],
    "dingtalk" => &[
      ("client_id", "Client ID", true, false),
      ("client_secret", "Client Secret", true, true),
      ("operator_id", "操作用户 ID", true, false),
    ],
    "ima" => &[
      ("client_id", "Client ID", true, true),
      ("api_key", "API Key", true, true),
      ("base_url", "API 地址（可选）", false, false),
    ],
    "rss" => &[(
      "auth_headers",
      "认证请求头（可选，每行 Name: Value）",
      false,
      true,
    )],
    "gitlab" => &[
      ("base_url", "GitLab 地址", true, false),
      ("access_token", "Access Token", true, true),
    ],
    "seafile" => &[
      ("base_url", "Seafile 地址", true, false),
      ("api_token", "API Token", true, true),
    ],
    _ => &[],
  }
}

const SETTINGS: &[&str] = &[
  "parse_mode",
  "folder_mode",
  "toc_only",
  "include_uploaded_files",
  "edition",
  "base_url",
  "username",
  "feed_urls",
  "projects",
  "ponynotes_note_scope",
];

fn pick(value: &Value, fields: &[&str]) -> Value {
  Value::Object(
    fields
      .iter()
      .map(|key| ((*key).into(), value[*key].clone()))
      .collect(),
  )
}

fn log_info(log: &Value) -> Value {
  let mut result = pick(
    log,
    &[
      "id",
      "status",
      "started_at",
      "finished_at",
      "items_total",
      "items_created",
      "items_updated",
      "items_deleted",
      "items_skipped",
      "items_failed",
    ],
  );
  if let Some(details) = log["result"]["errors"].as_array() {
    result["result"]["errors"] = json!(details
      .iter()
      .take(20)
      .map(|item| pick(item, &["title", "code"]))
      .collect::<Vec<_>>());
  }
  // Upstream error messages and cursors can contain credentials.
  result["has_error"] = json!(log["error_message"].as_str().is_some_and(|s| !s.is_empty()));
  result
}

fn source_info(source: &Value) -> Value {
  let mut result = pick(
    source,
    &[
      "id",
      "name",
      "type",
      "status",
      "sync_schedule",
      "sync_mode",
      "conflict_strategy",
      "sync_deletions",
      "last_sync_at",
      "total_items_synced",
    ],
  );
  let settings = source["config"]["settings"]
    .as_object()
    .into_iter()
    .flatten()
    .filter(|(key, value)| {
      SETTINGS.contains(&key.as_str()) && (value.is_string() || value.is_boolean())
    })
    .map(|(key, value)| (key.clone(), value.clone()))
    .collect();
  result["config"] = json!({
    "resource_ids":source["config"].get("resource_ids").filter(|v|v.is_array()).cloned().unwrap_or(json!([])),
    "settings":Value::Object(settings),
  });
  if source["type"] == "gitlab" {
    // Return only the public project scope, never arbitrary connector metadata.
    if let Some(projects) = source["config"]["settings"]["projects"].as_array() {
      result["config"]["settings"]["projects"] = json!(projects
        .iter()
        .filter_map(|project| {
          let id = project["project_id"].as_str()?;
          let branch = project["ref"].as_str().unwrap_or("");
          let paths: Vec<_> = project["paths"]
            .as_array()?
            .iter()
            .filter_map(Value::as_str)
            .collect();
          Some(json!({"project_id":id, "ref":branch, "paths":paths}))
        })
        .collect::<Vec<_>>());
    }
  }
  result["credentials_configured"] =
    json!(source["credentials"]["credentials"]["configured"] == true);
  result["latest_sync_log"] = if source["latest_sync_log"].is_object() {
    log_info(&source["latest_sync_log"])
  } else {
    Value::Null
  };
  result
}

fn credentials(kind: &str, payload: &Value) -> Result<Value> {
  let fields = fields(kind);
  require(!fields.is_empty(), 400)?;
  let values = payload.get("credentials").cloned().unwrap_or(json!({}));
  let values = values.as_object().ok_or_else(|| anyhow!(Rejected(400)))?;
  require(
    values.iter().all(|(key, value)| {
      fields.iter().any(|field| key == field.0)
        && value.as_str().is_some_and(|s| s.chars().count() <= 4096)
    }),
    400,
  )?;
  require(
    fields.iter().all(|(key, _, required, _)| {
      !required
        || values
          .get(*key)
          .and_then(Value::as_str)
          .is_some_and(|s| !s.trim().is_empty())
    }),
    400,
  )?;
  Ok(json!(values))
}

fn config(payload: &Value) -> Result<Value> {
  let settings = payload.get("settings").cloned().unwrap_or(json!({}));
  require(
    settings
      .as_object()
      .is_some_and(|s| s.keys().all(|k| SETTINGS.contains(&k.as_str()))),
    400,
  )?;
  let ids = payload.get("resource_ids").cloned().unwrap_or(json!([]));
  let ids = ids.as_array().ok_or_else(|| anyhow!(Rejected(400)))?;
  let mut unique = HashSet::new();
  require(
    ids.len() <= 50
      && ids.iter().all(|id| {
        id.as_str().is_some_and(|s| {
          (1..=2048).contains(&s.chars().count())
            && !s.chars().any(char::is_control)
            && unique.insert(s)
        })
      }),
    400,
  )?;
  // Connector-specific settings and scope validation belong to WeKnora.
  Ok(json!({"settings":settings,"resource_ids":ids}))
}

pub(crate) fn import_types(result: Value) -> Result<Value> {
  let mut types = array(&result["types"])?.clone();
  types.retain(|kind| note_source::supported(&kind["type"]));
  for kind in &mut types {
    if kind["type"] != "gitlab" {
      if let Some(fields) = kind["fields"].as_array_mut() {
        fields.retain(|field| field["key"] != "base_url");
      }
    }
  }
  Ok(json!({"types":types}))
}

pub(crate) fn prepare_import_setup(payload: &mut Value) -> Result<()> {
  require(note_source::supported(&payload["type"]), 400)?;
  if payload["type"] == "gitlab" {
    if payload["operation"] == "test" && payload["settings"].get("projects").is_none() {
      payload["credentials"]["base_url"] = json!(note_source::gitlab_base_url(payload)?);
    } else {
      note_source::gitlab_scope(payload).map_err(|_| anyhow!(Rejected(400)))?;
    }
  }
  Ok(())
}

const INTERVALS: [(i32, &str, &str); 5] = [
  (30, "@every 30m", "0 */30 * * * *"),
  (60, "@every 1h", "0 0 * * * *"),
  (360, "@every 6h", "0 0 */6 * * *"),
  (720, "@every 12h", "0 0 */12 * * *"),
  (1440, "@every 24h", "0 0 0 * * *"),
];

pub fn import_interval(payload: &Value) -> Result<Option<i32>> {
  let Some(interval) = payload.get("sync_interval_minutes") else {
    return Ok(None);
  };
  INTERVALS
    .iter()
    .find(|(minutes, _, _)| interval.as_i64() == Some(i64::from(*minutes)))
    .map(|(minutes, _, _)| Some(*minutes))
    .ok_or_else(|| anyhow!(Rejected(400)))
}

fn import_log(log: &Value, last_sync: &Value) -> Value {
  let finished = log["finished_at"].as_str().or_else(|| last_sync.as_str());
  let issues = log["result"]["errors"]
    .as_array()
    .into_iter()
    .flatten()
    .take(20)
    .map(|issue| {
      let reason = match issue["code"].as_str() {
        Some("deletion_lookup_failed" | "deletion_failed") => "delete_failed",
        Some("ingest_failed") => "save_failed",
        _ => "read_failed",
      };
      json!({"title":issue["title"].as_str().unwrap_or(""), "reason":reason})
    })
    .collect::<Vec<_>>();
  json!({
    "status":log["status"].as_str().unwrap_or(if finished.is_some() {"success"} else {"idle"}),
    "finished_at":finished,
    "deleted":log["items_deleted"],
    "failed":log["items_failed"].as_u64().unwrap_or(0).max(u64::from(log["status"] == "failed")),
    "issues":issues,
  })
}

fn import_source(source: &mut Value, log: &Value) {
  source["sync_interval_minutes"] =
    json!(INTERVALS.iter().find_map(|(minutes, schedule, legacy)| {
      (source["sync_schedule"] == *schedule || source["sync_schedule"] == *legacy)
        .then_some(*minutes)
    }));
  source["note_sync"] = import_log(log, &source["last_sync_at"]);
}

// Keep native ingestion/indexing attached to the resolved knowledge base.
pub(crate) async fn execute_import(
  client: &Client,
  key: &str,
  kb: &str,
  actor: Uuid,
  payload: &Value,
) -> Result<Value> {
  let operation = payload["operation"]
    .as_str()
    .ok_or_else(|| anyhow!(Rejected(400)))?;
  let mut input = payload.clone();
  match operation {
    "types" => return import_types(execute(client, key, kb, &input).await?),
    "list" => {
      let mut result = execute(client, key, kb, &input).await?;
      if let Some(sources) = result["sources"].as_array_mut() {
        sources.retain(|source| note_source::supported(&source["type"]));
        for source in sources {
          let log = source["latest_sync_log"].clone();
          import_source(source, &log);
        }
      }
      return Ok(result);
    },
    "test" | "create" => {
      if input["type"] != "gitlab" {
        require(
          input["credentials"].get("base_url").is_none()
            && input["settings"].get("base_url").is_none(),
          400,
        )?;
      }
      prepare_import_setup(&mut input)?;
      // The wizard starts with credentials only; existing API callers keep their native scope.
      if operation == "create" {
        if input["type"] != "gitlab" {
          require(
            input["resource_ids"].as_array().is_none_or(Vec::is_empty),
            400,
          )?;
        }
        input["settings"]["ponynotes_note_scope"] = json!(true);
      }
      return execute(client, key, kb, &input).await;
    },
    "save" | "resources" | "credentials" | "validate" | "delete" | "note_sync" => (),
    _ => return Err(anyhow!(Rejected(400))),
  }
  let sid = uuid(&input, "source_id")?;
  let path = format!("datasource/{sid}");
  let source = client.weknora(key, &path, Method::GET, None).await?;
  require(source["knowledge_base_id"] == kb, 403)?;
  require(note_source::supported(&source["type"]), 400)?;
  if operation == "credentials" {
    if let Some(base_url) = input["credentials"].get("base_url") {
      require(
        source["type"] == "gitlab" && base_url == &source["config"]["settings"]["base_url"],
        400,
      )?;
    }
  }
  if matches!(operation, "save" | "note_sync" | "delete") {
    ensure_idle(client, key, &path).await?;
  }
  if operation == "note_sync" {
    require(
      source["config"]["resource_ids"]
        .as_array()
        .is_some_and(|ids| !ids.is_empty()),
      400,
    )?;
    let log = client
      .weknora_with_actor(key, &format!("{path}/sync"), actor)
      .await?;
    return Ok(import_log(&log, &source["last_sync_at"]));
  }
  if operation == "save" {
    let minutes = import_interval(&input)?.ok_or_else(|| anyhow!(Rejected(400)))?;
    let schedule = INTERVALS.iter().find(|it| it.0 == minutes).unwrap().1;
    input["sync_schedule"] = json!(schedule);
    // Knowledge documents currently have no recoverable trash destination.
    require(input["sync_deletions"] == false, 400)?;
    if source["type"] == "notion" {
      require(
        array(&input["resource_ids"])?
          .iter()
          .all(|id| id.as_str().is_some_and(|id| Uuid::parse_str(id).is_ok())),
        400,
      )?;
    }
    let mut result =
      execute_for_source(client, key, &path, operation, source, &input, true).await?;
    require(
      result["source"]["config"]["settings"]["ponynotes_note_scope"] == true,
      426,
    )?;
    if result["source"]["status"] == "paused" {
      execute(
        client,
        key,
        kb,
        &json!({"operation":"resume", "source_id":sid}),
      )
      .await?;
      result["source"]["status"] = json!("active");
    }
    let log = result["source"]["latest_sync_log"].clone();
    import_source(&mut result["source"], &log);
    return Ok(result);
  }
  execute_for_source(client, key, &path, operation, source, &input, true).await
}

async fn ensure_idle(client: &Client, key: &str, path: &str) -> Result<()> {
  let logs = client
    .weknora(
      key,
      &format!("{path}/logs?limit=1&offset=0"),
      Method::GET,
      None,
    )
    .await?;
  require(
    optional_array(&logs)?
      .first()
      .is_none_or(|log| log["status"] != "running"),
    409,
  )
}

pub(crate) async fn execute(
  client: &Client,
  key: &str,
  kb: &str,
  payload: &Value,
) -> Result<Value> {
  let operation = payload["operation"]
    .as_str()
    .ok_or_else(|| anyhow!(Rejected(400)))?;
  if operation == "types" {
    let result = client
      .weknora(key, "datasource/types", Method::GET, None)
      .await?;
    let types = optional_array(&result)?
      .into_iter()
      .filter_map(|item| {
        let fields = fields(item["type"].as_str()?);
        if fields.is_empty() {
          return None;
        }
        let mut result = pick(item, &["type", "name", "description", "capabilities"]);
        result["fields"] = json!(fields.iter().map(|(key, label, required, secret)|
        json!({"key":key,"label":label,"required":required,"secret":secret})).collect::<Vec<_>>());
        Some(result)
      })
      .collect::<Vec<_>>();
    return Ok(json!({"types":types}));
  }
  if operation == "list" {
    let mut url = reqwest::Url::parse("http://internal/datasource")?;
    url.query_pairs_mut().append_pair("kb_id", kb);
    let result = client
      .weknora(
        key,
        &format!("datasource?{}", url.query().unwrap()),
        Method::GET,
        None,
      )
      .await?;
    let sources = optional_array(&result)?
      .into_iter()
      .filter(|s| s["knowledge_base_id"] == kb)
      .map(source_info)
      .collect::<Vec<_>>();
    return Ok(json!({"sources":sources}));
  }
  if matches!(operation, "test" | "create") {
    let kind = payload["type"]
      .as_str()
      .ok_or_else(|| anyhow!(Rejected(400)))?;
    let mut credentials = credentials(kind, payload)?;
    let mut config = config(payload)?;
    if operation == "test" {
      // The credentials-only native validator expects RSS URLs in this bag.
      if kind == "rss" {
        credentials["feed_urls"] = config["settings"]["feed_urls"].clone();
      }
      client
        .weknora(
          key,
          "datasource/validate-credentials",
          Method::POST,
          Some(&json!({"type":kind,"credentials":credentials})),
        )
        .await?;
      return Ok(json!({"connected":true}));
    }
    let name = payload["name"]
      .as_str()
      .ok_or_else(|| anyhow!(Rejected(400)))?;
    require(
      (1..=100).contains(&name.trim().chars().count()) && !name.chars().any(char::is_control),
      400,
    )?;
    let request_id = uuid(payload, "request_id")?;
    let sid = Uuid::new_v5(
      &Uuid::NAMESPACE_URL,
      format!("ponynotes:datasource:{kb}:{request_id}").as_bytes(),
    );
    // A stable native ID recovers a successful create whose response was lost.
    let source = match client
      .weknora(key, &format!("datasource/{sid}"), Method::GET, None)
      .await
    {
      Ok(source) => source,
      Err(error) if not_found(&error) => {
        config["credentials"] = credentials;
        config["type"] = json!(kind);
        client
          .weknora(
            key,
            "datasource",
            Method::POST,
            Some(&json!({
              "id":sid,"knowledge_base_id":kb,"type":kind,"name":name.trim(),"config":config,
              "status":"paused","sync_schedule":"","sync_mode":"incremental",
              "conflict_strategy":"overwrite","sync_deletions":false,
            })),
          )
          .await?
      },
      Err(error) => return Err(error),
    };
    require(
      source["knowledge_base_id"] == kb && source["type"] == kind,
      403,
    )?;
    return Ok(json!({"source":source_info(&source)}));
  }
  require(
    matches!(
      operation,
      "save"
        | "credentials"
        | "resources"
        | "validate"
        | "sync"
        | "pause"
        | "resume"
        | "logs"
        | "delete"
    ),
    400,
  )?;
  let sid = uuid(payload, "source_id")?;
  let path = format!("datasource/{sid}");
  let source = client.weknora(key, &path, Method::GET, None).await?;
  require(source["knowledge_base_id"] == kb, 403)?;
  execute_for_source(client, key, &path, operation, source, payload, false).await
}

async fn execute_for_source(
  client: &Client,
  key: &str,
  path: &str,
  operation: &str,
  source: Value,
  payload: &Value,
  import_flow: bool,
) -> Result<Value> {
  if operation == "save" {
    let config = config(payload)?;
    require(!array(&config["resource_ids"])?.is_empty(), 400)?;
    if payload.get("sync_interval_minutes").is_some() && source["type"] == "gitlab" {
      require(
        config["resource_ids"] == source["config"]["resource_ids"],
        400,
      )?;
    }
    let schedule = payload.get("sync_schedule").cloned().unwrap_or(json!(""));
    require(
      schedule.as_str().is_some_and(|s| s.chars().count() <= 100)
        && matches!(payload["sync_mode"].as_str(), Some("incremental" | "full"))
        && matches!(
          payload["conflict_strategy"].as_str(),
          Some("overwrite" | "skip")
        )
        && payload["sync_deletions"].is_boolean(),
      400,
    )?;
    let mut body = json!({
      "resource_ids":config["resource_ids"],"sync_schedule":schedule,"sync_mode":payload["sync_mode"],
      "conflict_strategy":payload["conflict_strategy"],"sync_deletions":payload["sync_deletions"],
    });
    if import_flow {
      body["ponynotes_note_scope"] = json!(true);
    }
    let result = client
      .weknora(
        key,
        &format!("{path}/sync-settings"),
        Method::PATCH,
        Some(&body),
      )
      .await?;
    return Ok(json!({"source":source_info(&result)}));
  }
  if operation == "credentials" {
    let values = credentials(source["type"].as_str().unwrap_or(""), payload)?;
    client
      .weknora(
        key,
        &format!("{path}/credentials"),
        Method::PUT,
        Some(&json!({"credentials":values})),
      )
      .await?;
    return Ok(json!({"updated":true}));
  }
  if operation == "resources" {
    let parent = payload.get("parent_id").cloned().unwrap_or(json!(""));
    let parent = parent.as_str().ok_or_else(|| anyhow!(Rejected(400)))?;
    require(
      parent.chars().count() <= 2048 && !parent.chars().any(char::is_control),
      400,
    )?;
    let mut url = reqwest::Url::parse("http://internal/resources")?;
    url.query_pairs_mut().append_pair("parent_id", parent);
    let result = client
      .weknora(
        key,
        &format!("{path}/resources?{}", url.query().unwrap()),
        Method::GET,
        None,
      )
      .await?;
    let resources = optional_array(&result)?
      .into_iter()
      .map(|item| {
        pick(
          item,
          &["external_id", "name", "type", "parent_id", "has_children"],
        )
      })
      .collect::<Vec<_>>();
    return Ok(json!({"resources":resources}));
  }
  if operation == "logs" {
    let result = client
      .weknora(
        key,
        &format!("{path}/logs?limit=20&offset=0"),
        Method::GET,
        None,
      )
      .await?;
    return Ok(
      json!({"logs":optional_array(&result)?.into_iter().map(log_info).collect::<Vec<_>>()}),
    );
  }
  if matches!(operation, "sync" | "resume") {
    require(
      source["config"]["resource_ids"]
        .as_array()
        .is_some_and(|ids| !ids.is_empty()),
      400,
    )?;
  }
  if operation == "sync" {
    ensure_idle(client, key, path).await?;
  }
  if operation == "delete" {
    client.weknora(key, path, Method::DELETE, None).await?;
    return Ok(json!({"deleted":true}));
  }
  let result = client
    .weknora(
      key,
      &format!("{path}/{operation}"),
      Method::POST,
      Some(&json!({})),
    )
    .await?;
  Ok(if operation == "sync" {
    json!({"log":log_info(&result)})
  } else {
    json!({"updated":true})
  })
}
