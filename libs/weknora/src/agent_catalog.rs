//! Agent identities come from the caller's WeKnora tenant and verified shares.
use crate::{array, not_found, text, Client};
use anyhow::{ensure, Result};
use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

const WORKSPACE_AGENT_MARKER: &str = "PonyNotes workspace agent:";

pub fn workspace_agent_description(agent: &Value) -> &str {
  let description = agent["description"].as_str().unwrap_or("");
  if description.starts_with(WORKSPACE_AGENT_MARKER) {
    let body = description.split_once('\n').map_or("", |(_, text)| text);
    if body.starts_with("小马笔记创建者：")
      && body
        .lines()
        .nth(1)
        .is_some_and(|line| line.starts_with("小马笔记工作区："))
    {
      return body.splitn(3, '\n').nth(2).unwrap_or("");
    }
    return body;
  }
  description
}

/// A caller chooses its PonyNotes row UUID. A rolled-back POST in a common tenant
/// can only be recovered by the original creator in the original workspace.
pub fn service_template_marker(id: Uuid, owner: Uuid, workspace: Uuid) -> Uuid {
  Uuid::new_v5(
    &id,
    &[owner.as_bytes().as_slice(), workspace.as_bytes().as_slice()].concat(),
  )
}

pub fn attributed_description(creator: &str, workspace: Uuid, description: &str) -> String {
  let creator = creator.replace(['\n', '\r'], " ");
  format!("小马笔记创建者：{creator}\n小马笔记工作区：{workspace}\n{description}")
}

pub fn marked_workspace_description(id: Uuid, description: &str) -> String {
  // Keep the lost-response recovery marker alongside the editable description.
  format!("{WORKSPACE_AGENT_MARKER}{id}\n{description}")
}

fn internal_agent(agent: &Value) -> bool {
  let description = agent["description"].as_str().unwrap_or("");
  description.starts_with("PonyNotes conversation:")
    || description.starts_with(WORKSPACE_AGENT_MARKER)
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct Selection {
  pub id: String,
  #[serde(default)]
  pub source_tenant_id: Option<u64>,
}

fn is_builtin_id(id: &str) -> bool {
  matches!(
    id,
    "builtin-quick-answer"
      | "builtin-smart-reasoning"
      | "builtin-wiki-researcher"
      | "builtin-data-analyst"
      | "builtin-deep-researcher"
      | "builtin-knowledge-graph-expert"
      | "builtin-document-assistant"
  )
}

impl Selection {
  pub fn valid(&self) -> bool {
    (Uuid::parse_str(&self.id).is_ok() || is_builtin_id(&self.id))
      && self.source_tenant_id != Some(0)
  }
}

/// Explicit references are handled separately by Cloud. Implicit retrieval
/// follows the selected agent's KB scope within Cloud's authorized documents.
pub fn permits_document(config: &Value, source: &Value, managed_base: Option<&str>) -> bool {
  match config["kb_selection_mode"].as_str().unwrap_or("none") {
    "all" => true,
    "selected" => [source["base_id"].as_str(), managed_base]
      .into_iter()
      .flatten()
      .any(|base| {
        config["knowledge_bases"]
          .as_array()
          .is_some_and(|bases| bases.iter().any(|id| id == base))
      }),
    _ => false,
  }
}

pub fn metadata(agent: &Value, source: Option<u64>) -> Result<Value> {
  let selection = Selection {
    id: text(agent, "id")?.to_owned(),
    source_tenant_id: source,
  };
  ensure!(selection.valid(), "invalid agent identity");
  let cfg = &agent["config"];
  ensure!(
    matches!(
      cfg["agent_mode"].as_str(),
      Some("quick-answer" | "smart-reasoning")
    ),
    "invalid agent mode"
  );
  let name = match selection.id.as_str() {
    "builtin-quick-answer" => "快速问答",
    "builtin-smart-reasoning" => "智能推理",
    "builtin-wiki-researcher" => "维基问答",
    "builtin-data-analyst" => "数据分析师",
    _ => text(agent, "name")?,
  };
  Ok(json!({"id":selection.id,"source_tenant_id":source,
    "name":name,"description":agent["description"].as_str().unwrap_or(""),
    "updated_at":agent["updated_at"].as_str().filter(|time| *time != "0001-01-01T00:00:00Z"),
    "mode":cfg["agent_mode"],"group":if source.is_some(){"shared"}else if agent["is_builtin"]==true{"builtin"}else{"private"},
    "agent_type":cfg["agent_type"].as_str(),
    "knowledge_scope":cfg["kb_selection_mode"].as_str().unwrap_or("none"),
    "multi_turn":cfg["multi_turn_enabled"]==true,"web_search":cfg["web_search_enabled"]==true,
    "history_turns":cfg["history_turns"].as_u64(),
    "rewrite_questions":cfg["enable_rewrite"].as_bool(),
    "memory_enabled":cfg["memory_enabled"].as_bool(),
    "starter_suggestions":suggestion_count(&cfg["question_suggestions"]["starters"]),
    "follow_up_suggestions":suggestion_count(&cfg["question_suggestions"]["follow_ups"]),
    "image_upload":cfg["image_upload_enabled"]==true}))
}

fn suggestion_count(config: &Value) -> Option<u64> {
  if config["enabled"].as_bool()? {
    config["count"].as_u64()
  } else {
    Some(0)
  }
}

pub fn merge_workspace_agent_config(
  config: &mut serde_json::Map<String, Value>,
  mut fields: serde_json::Map<String, Value>,
) {
  if let Some(suggestions) = fields.remove("question_suggestions") {
    // WeKnora applies these boolean defaults only when the object is absent.
    let mut merged = config
      .get("question_suggestions")
      .and_then(Value::as_object)
      .cloned()
      .unwrap_or_else(|| {
        serde_json::Map::from_iter([
          ("starters".into(), json!({"enabled":true})),
          (
            "follow_ups".into(),
            json!({
              "enabled":false,"suppress_on_fallback":true,
              "suppress_when_answer_asks_question":true,"knowledge_fallback":true,
              "allow_regenerate":false
            }),
          ),
        ])
      });
    for (kind, patch) in suggestions.as_object().into_iter().flatten() {
      let mut section = merged
        .get(kind)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
      section.extend(
        patch
          .as_object()
          .into_iter()
          .flatten()
          .map(|(k, v)| (k.clone(), v.clone())),
      );
      merged.insert(kind.clone(), Value::Object(section));
    }
    config.insert("question_suggestions".into(), Value::Object(merged));
  }
  config.extend(fields);
}

impl Client {
  pub async fn workspace_agent_models(&self, token: &str, workspace: Uuid) -> Result<Vec<Value>> {
    let response = self
      .agent_request(token, "models", Method::GET, None)
      .await?;
    let wid = workspace.to_string();
    let models = crate::optional_array(&response["data"])?;
    Ok(models.into_iter()
      .filter(|model| model["status"].as_str().unwrap_or("active") == "active"
        && crate::models::visible(model, &wid, &Value::Null))
      .map(|model| json!({
        "id":model["id"], "type":model["type"],
        "name":model["display_name"].as_str().filter(|n| !n.is_empty()).or(model["name"].as_str())
      }))
      .collect())
  }

  pub async fn workspace_agent_options(
    &self,
    token: &str,
    kind: &str,
    sandbox: Option<Uuid>,
  ) -> Result<Vec<Value>> {
    let path = match kind {
      "prompts" => "tenants/kv/prompt-templates",
      "web" => "web-search-providers",
      "mcp" => "mcp-services",
      "skills" => "skills",
      "sandboxes" => "sandbox-configs",
      "tools" => "agents/tools",
      "parsers" => "system/parser-engines",
      "storage" => "system/storage-engine-status",
      _ => anyhow::bail!("invalid agent settings catalog"),
    };
    let path = if kind == "skills" {
      let Some(id) = sandbox else {
        return Ok(Vec::new());
      };
      format!("{path}?sandbox_config_id={id}")
    } else {
      path.to_owned()
    };
    let response = self.agent_request(token, &path, Method::GET, None).await?;
    let mut items = Vec::new();
    let data = &response["data"];
    let rows = match kind {
      "tools" => &data["tools"],
      "storage" => &data["engines"],
      _ => data,
    };
    if kind == "prompts" {
      for group in [
        "agent_system_prompt",
        "system_prompt",
        "context_template",
        "rewrite",
        "fallback",
      ] {
        for row in data[group].as_array().into_iter().flatten() {
          if let (Some(id), Some(content)) = (row["id"].as_str(), row["content"].as_str()) {
            items.push(json!({"id":id,"name":row["name"].as_str().unwrap_or(id),
              "content":content,"group":group,"default":row["default"]==true,
              "user":row["user"],"mode":row["mode"]}));
          }
        }
      }
      return Ok(items);
    }
    if rows.is_null() && response["success"] == true {
      return Ok(items);
    }
    for row in array(rows)? {
      let item = match kind {
        "web" => json!({"id":row["id"],"name":row["name"]}),
        "mcp"
          if row["enabled"] == true
            && !row["name"]
              .as_str()
              .unwrap_or("")
              .starts_with("小马笔记工具-")
            && !row["url"]
              .as_str()
              .unwrap_or("")
              .trim_end_matches('/')
              .ends_with("/note-tools") =>
        {
          json!({"id":row["id"],"name":row["name"]})
        },
        "skills" => json!({"id":row["name"],"name":row["name"],"description":row["description"]}),
        "sandboxes"
          if matches!(
            row["sandbox_type"].as_str(),
            Some("cube" | "e2b" | "docker")
          ) =>
        {
          json!({"id":row["id"],"name":row["name"]})
        },
        "parsers" if row["Available"] == true => {
          json!({"id":row["Name"],"name":row["Name"],"file_types":row["FileTypes"]})
        },
        "storage" if row["available"] == true => json!({"id":row["name"],"name":row["name"]}),
        "tools" => json!({"id":row["name"],"name":row["label"],"description":row["description"],
          "group":row["group"],"danger":row["danger"],
          "default":data["default_tools"].as_array().is_some_and(|tools| tools.contains(&row["name"]))}),
        _ => continue,
      };
      if item["id"].as_str().is_some_and(|id| !id.is_empty()) {
        items.push(item);
      }
    }
    Ok(items)
  }

  pub async fn agent_model_names(&self, token: &str) -> HashMap<String, String> {
    let Ok(response) = self.agent_request(token, "models", Method::GET, None).await else {
      return HashMap::new();
    };
    response["data"]
      .as_array()
      .into_iter()
      .flatten()
      .filter(|model| !crate::models::runtime_model(model))
      .filter_map(|model| {
        let id = model["id"].as_str()?;
        let name = model["display_name"]
          .as_str()
          .filter(|name| !name.is_empty())
          .or(model["name"].as_str())?;
        Some((id.to_owned(), name.to_owned()))
      })
      .collect()
  }

  pub async fn agent_catalog(
    &self,
    token: &str,
    runtime_ids: &[String],
  ) -> Result<Vec<Value>> {
    self.fetch_agent_catalog(token, runtime_ids, false).await
  }

  pub async fn builtin_agent_catalog(&self, token: &str) -> Result<Vec<Value>> {
    self.fetch_agent_catalog(token, &[], true).await
  }

  async fn fetch_agent_catalog(
    &self,
    token: &str,
    runtime_ids: &[String],
    builtin_only: bool,
  ) -> Result<Vec<Value>> {
    let path = if builtin_only {
      "agents?builtin_only=true"
    } else {
      "agents"
    };
    let own = self.agent_request(token, path, Method::GET, None).await?;
    let mut result = Vec::new();
    let mut seen = HashSet::new();
    let mut models = None;
    for agent in array(&own["data"])? {
      // Older engines ignore the query parameter. Enforce the same allowlist here.
      if builtin_only {
        let Some(id) = agent["id"].as_str() else {
          continue;
        };
        if agent["is_builtin"] != true || !is_builtin_id(id) {
          continue;
        }
      }
      let id = text(agent, "id")?;
      if runtime_ids.iter().any(|runtime| runtime == id)
        || own["disabled_own_agent_ids"]
          .as_array()
          .is_some_and(|ids| ids.iter().any(|v| v == id))
        || internal_agent(agent)
      {
        continue;
      }
      if seen.insert((id.to_owned(), None)) {
        let mut item = metadata(agent, None)?;
        if let Some(model_id) = agent["config"]["model_id"]
          .as_str()
          .filter(|id| !id.is_empty() && item["group"] == "builtin")
        {
          if models.is_none() {
            models = Some(self.agent_model_names(token).await);
          }
          item["model_configured"] = json!(true);
          item["model_name"] = json!(models.as_ref().and_then(|names| names.get(model_id)));
        }
        result.push(item);
      }
    }
    if builtin_only {
      return Ok(result);
    }
    let shared = self
      .agent_request(token, "shared-agents", Method::GET, None)
      .await?;
    for item in array(&shared["data"])? {
      if item["disabled_by_me"] == true {
        continue;
      }
      let source = item["source_tenant_id"].as_u64();
      ensure!(
        source.is_some_and(|id| id > 0),
        "invalid shared agent source"
      );
      let agent = &item["agent"];
      if runtime_ids.iter().any(|id| agent["id"] == id.as_str()) || internal_agent(agent) {
        continue;
      }
      if seen.insert((text(agent, "id")?.to_owned(), source)) {
        result.push(metadata(agent, source)?);
      }
    }
    Ok(result)
  }

  /// Resolve shared configuration only in WeKnora at execution time: its list
  /// intentionally withholds the owner's prompts and cannot be copied faithfully.
  pub async fn selected_agent(&self, token: &str, selection: &Selection) -> Result<Value> {
    ensure!(selection.valid(), "invalid agent selection");
    if let Some(source) = selection.source_tenant_id {
      let shared = self
        .agent_request(token, "shared-agents", Method::GET, None)
        .await?;
      let item = array(&shared["data"])?.iter().find(|item| {
        item["agent"]["id"] == selection.id
          && item["source_tenant_id"] == source
          && item["disabled_by_me"] != true
          && !internal_agent(&item["agent"])
      });
      ensure!(item.is_some(), "shared agent unavailable");
      return Ok(item.unwrap()["agent"].clone());
    }
    let path = if is_builtin_id(&selection.id) {
      "agents?builtin_only=true"
    } else {
      "agents"
    };
    let own = self.agent_request(token, path, Method::GET, None).await?;
    ensure!(
      !own["disabled_own_agent_ids"]
        .as_array()
        .is_some_and(|ids| ids.iter().any(|id| id == &selection.id)),
      "agent disabled"
    );
    ensure!(
      array(&own["data"])?
        .iter()
        .any(|agent| agent["id"] == selection.id && !internal_agent(agent)),
      "agent unavailable"
    );
    let agent = self
      .agent_request(
        token,
        &format!("agents/{}", selection.id),
        Method::GET,
        None,
      )
      .await?;
    Ok(agent["data"].clone())
  }

  pub async fn service_agent_token(&self, tenant: &Value) -> Result<String> {
    let login = crate::sync::admin_login(self).await?;
    ensure!(
      !tenant.is_null() && login["active_tenant"]["id"] == *tenant,
      "service tenant mismatch"
    );
    Ok(text(&login, "token")?.to_owned())
  }

  pub async fn workspace_agent(&self, token: &str, id: Uuid) -> Result<Option<Value>> {
    match self
      .agent_request(token, &format!("agents/{id}"), Method::GET, None)
      .await
    {
      Ok(body) => {
        ensure!(native_id(&body["data"])? == id, "agent identity mismatch");
        Ok(Some(body["data"].clone()))
      },
      Err(err) if not_found(&err) => Ok(None),
      Err(err) => Err(err),
    }
  }

  pub async fn agent_type_presets(&self, token: &str) -> Result<Vec<Value>> {
    let response = self
      .agent_request(token, "agents/type-presets", Method::GET, None)
      .await?;
    Ok(array(&response["data"])?.clone())
  }

  pub async fn agent_prompt_template(&self, token: &str, id: &str) -> Result<Option<String>> {
    let response = self
      .agent_request(token, "tenants/kv/prompt-templates", Method::GET, None)
      .await?;
    Ok(
      response["data"]["agent_system_prompt"]
        .as_array()
        .and_then(|templates| {
          let template = templates.iter().find(|template| template["id"] == id)?;
          template["content"].as_str().map(str::to_owned)
        }),
    )
  }

  /// Recover a successful POST after a lost response using its workspace row UUID.
  pub async fn find_workspace_agent(&self, token: &str, id: Uuid) -> Result<Option<Uuid>> {
    let response = self
      .agent_request(token, "agents", Method::GET, None)
      .await?;
    let marker = format!("{WORKSPACE_AGENT_MARKER}{id}");
    let mut matching = array(&response["data"])?.iter().filter(|agent| {
      agent["description"]
        .as_str()
        .and_then(|text| text.lines().next())
        == Some(marker.as_str())
    });
    let found = matching.next().map(native_id).transpose()?;
    ensure!(
      matching.next().is_none(),
      "multiple WeKnora agents for workspace agent"
    );
    Ok(found)
  }

  pub async fn create_workspace_agent(
    &self,
    token: &str,
    id: Uuid,
    settings: &Value,
  ) -> Result<Uuid> {
    let mut config = json!({
      "agent_mode": "smart-reasoning",
      "kb_selection_mode": "all",
      "multi_turn_enabled": true,
      "web_search_enabled": false,
      "enable_rewrite": true,
      "faq_priority_enabled": true,
      "faq_direct_answer_threshold": 0.9,
      "faq_score_boost": 1.2,
      "mcp_selection_mode": "none",
      "skills_selection_mode": "none"
    });
    let mut fields = settings.as_object().cloned().unwrap_or_default();
    let name = fields.remove("name");
    let description = fields.remove("description");
    merge_workspace_agent_config(config.as_object_mut().unwrap(), fields);
    let payload = json!({
      "name": name,
      "description": marked_workspace_description(id, description.as_ref().and_then(Value::as_str).unwrap_or("")),
      "config": config,
    });
    let body = self
      .agent_request(token, "agents", Method::POST, Some(&payload))
      .await?;
    native_id(&body["data"])
  }

  pub async fn update_workspace_agent(
    &self,
    token: &str,
    id: Uuid,
    settings: &Value,
  ) -> Result<()> {
    self
      .write_workspace_agent(token, id, Method::PATCH, settings)
      .await
  }

  pub async fn replace_workspace_agent_settings(
    &self,
    token: &str,
    current: &Value,
    settings: &Value,
  ) -> Result<()> {
    let mut fields = settings.as_object().cloned().unwrap_or_default();
    let name = fields
      .remove("name")
      .unwrap_or_else(|| current["name"].clone());
    let description = fields
      .remove("description")
      .unwrap_or_else(|| current["description"].clone());
    let mut config = current["config"]
      .as_object()
      .cloned()
      .ok_or_else(|| anyhow::anyhow!("invalid agent config"))?;
    merge_workspace_agent_config(&mut config, fields);
    self
      .write_workspace_agent(
        token,
        native_id(current)?,
        Method::PUT,
        &json!({
          "name":name,"description":description,"config":config,
        }),
      )
      .await
  }

  async fn write_workspace_agent(
    &self,
    token: &str,
    id: Uuid,
    method: Method,
    settings: &Value,
  ) -> Result<()> {
    let body = self
      .agent_request(token, &format!("agents/{id}"), method, Some(settings))
      .await?;
    ensure!(native_id(&body["data"])? == id, "agent identity mismatch");
    Ok(())
  }

  pub async fn delete_workspace_agent(&self, token: &str, id: Uuid) -> Result<()> {
    match self
      .agent_request(token, &format!("agents/{id}"), Method::DELETE, None)
      .await
    {
      Ok(_) => Ok(()),
      Err(err) if not_found(&err) => Ok(()),
      Err(err) => Err(err),
    }
  }
}

fn native_id(agent: &Value) -> Result<Uuid> {
  ensure!(agent["is_builtin"] == false, "expected a custom agent");
  Ok(Uuid::parse_str(text(agent, "id")?)?)
}
