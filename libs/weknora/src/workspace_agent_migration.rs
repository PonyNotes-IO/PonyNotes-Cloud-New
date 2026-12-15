//! Transfer workspace templates while keeping conversations and their indexes in their own tenants.
use crate::agent_catalog::{
  attributed_description, marked_workspace_description, workspace_agent_description,
};
use crate::{array, text, Client};
use anyhow::{ensure, Context, Result};
use reqwest::Method;
use serde_json::{json, Value};
use sqlx::{Connection, PgConnection};
use uuid::Uuid;

pub(super) async fn run(
  connection: &mut PgConnection,
  client: &Client,
  login: &Value,
  report: &mut Value,
) -> Result<()> {
  let ids: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM af_workspace_agent WHERE service_agent_id IS NULL AND deleted_at IS NULL ORDER BY id")
    .fetch_all(&mut *connection).await?;
  for id in ids {
    if let Err(err) = migrate_one(connection, client, text(login, "token")?, id).await {
      tracing::warn!(%id, error=%err, "workspace agent migration deferred");
      report["errors"]
        .as_array_mut()
        .unwrap()
        .push(json!({"agent":id,"error":"workspace_agent_migration_failed"}));
    }
  }
  Ok(())
}

async fn migrate_one(
  connection: &mut PgConnection,
  client: &Client,
  token: &str,
  id: Uuid,
) -> Result<()> {
  let mut tx = connection.begin().await?;
  sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
    .bind(format!("workspace-agent:{id}"))
    .execute(&mut *tx)
    .await?;
  let row: Option<(Uuid, Uuid, String, String, String, Option<Uuid>, Option<Value>)> = sqlx::query_as(
    "SELECT a.workspace_id,u.uuid,u.name,a.name,a.instructions,a.weknora_agent_id,s.state->'users'->u.uuid::text
     FROM af_workspace_agent a JOIN af_user u ON u.uid=a.uid CROSS JOIN af_weknora_sync_state s
     WHERE a.id=$1 AND a.service_agent_id IS NULL AND a.deleted_at IS NULL AND s.singleton")
    .bind(id).fetch_optional(&mut *tx).await?;
  let Some((workspace, owner, creator, name, prompt, legacy, account)) = row else {
    return Ok(());
  };
  let marker = crate::agent_catalog::service_template_marker(id, owner, workspace);
  let target = if let Some(target) = client.find_workspace_agent(token, marker).await? {
    target
  } else if let Some(legacy) = legacy {
    let own = client
      .agent_login(&account.context("missing source account")?)
      .await?;
    let source = client
      .workspace_agent(&own, legacy)
      .await?
      .context("missing source template")?;
    ensure!(source["is_builtin"] != true, "invalid source template");
    let mut config = source["config"].clone();
    // Materialize personal prompt text before moving its tenant-local template reference.
    for (group, field, content) in [
      ("agent_system_prompt", "system_prompt_id", "system_prompt"),
      (
        "context_template",
        "context_template_id",
        "context_template",
      ),
    ] {
      if let Some(key) = config[field].as_str().filter(|key| !key.is_empty()) {
        if config[content].as_str().unwrap_or("").is_empty() {
          let options = client
            .workspace_agent_options(&own, "prompts", None)
            .await?;
          let prompt = options
            .iter()
            .find(|p| p["id"] == key && p["group"] == group)
            .context("missing source prompt")?;
          config[content] = prompt["content"].clone();
        }
        config[field] = json!("");
      }
    }
    check_dependencies(client, token, &config).await?;
    let description =
      attributed_description(&creator, workspace, workspace_agent_description(&source));
    let payload = json!({"name":source["name"],"avatar":source["avatar"],"description":marked_workspace_description(marker,&description),"config":config});
    let created = client
      .agent_request(token, "agents", Method::POST, Some(&payload))
      .await?;
    Uuid::parse_str(text(&created["data"], "id")?)?
  } else {
    client
      .create_workspace_agent(
        token,
        marker,
        &json!({"name":name,"system_prompt":prompt,
      "description":attributed_description(&creator,workspace,"")}),
      )
      .await?
  };
  sqlx::query("UPDATE af_workspace_agent SET service_agent_id=$2 WHERE id=$1")
    .bind(id)
    .bind(target)
    .execute(&mut *tx)
    .await?;
  tx.commit().await?;
  Ok(())
}

// A model, connector or sandbox ID only has meaning in its own engine tenant.
// Leave the source usable if an administrator must map a custom dependency.
async fn check_dependencies(client: &Client, token: &str, config: &Value) -> Result<()> {
  for (path, fields) in [
    (
      "models",
      &[
        "/model_id",
        "/rerank_model_id",
        "/query_understand_model_id",
        "/asr_model_id",
        "/vlm_model_id",
        "/question_suggestions/follow_ups/model_id",
      ][..],
    ),
    ("web-search-providers", &["/web_search_provider_id"][..]),
    ("sandbox-configs", &["/sandbox_config_id"][..]),
    ("mcp-services", &["/mcp_services"][..]),
    ("knowledge-bases", &["/knowledge_bases"][..]),
  ] {
    let mut ids = Vec::new();
    for field in fields {
      if let Some(value) = config.pointer(field) {
        if let Some(id) = value.as_str().filter(|id| !id.is_empty()) {
          ids.push(id);
        } else if let Some(values) = value.as_array() {
          for id in values {
            ids.push(id.as_str().context("invalid source dependency")?);
          }
        }
      }
    }
    if ids.is_empty() {
      continue;
    }
    // Business KB IDs may be returned by a paginated listing. Verify by ID.
    if path == "knowledge-bases" {
      for id in ids {
        Uuid::parse_str(id)?;
        let item = client
          .agent_request(token, &format!("knowledge-bases/{id}"), Method::GET, None)
          .await?;
        ensure!(item["data"]["id"] == id, "knowledge base identity mismatch");
      }
    } else {
      let response = client.agent_request(token, path, Method::GET, None).await?;
      let items = array(&response["data"])?;
      ensure!(
        ids
          .iter()
          .all(|id| items.iter().any(|item| item["id"] == *id)),
        "source dependency requires mapping in target tenant: {path}"
      );
    }
  }
  Ok(())
}
