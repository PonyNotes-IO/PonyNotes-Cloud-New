//! Maintain pre-migration indexes for history and permission checks only.
use super::{reconcile, user_token};
use crate::{array, not_found, text, Client};
use anyhow::{anyhow, Context, Result};
use reqwest::Method;
use serde_json::{json, Value};
use sqlx::PgConnection;
use std::collections::HashSet;
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

async fn persist(connection: &mut PgConnection, uid: &str, record: &Value) -> Result<()> {
  super::persist(connection, "users", Some(uid), record).await
}

async fn remove_workspace(client: &Client, key: &str, record: &mut Value, wid: &str) -> Result<()> {
  let id = text(&record["workspaces"][wid], "id")?;
  if let Err(error) = client
    .weknora(key, &format!("knowledge-bases/{id}"), Method::DELETE, None)
    .await
  {
    if !not_found(&error) {
      return Err(error);
    }
  }
  record["workspaces"]
    .as_object_mut()
    .ok_or_else(|| anyhow!("invalid workspace mapping"))?
    .remove(wid);
  Ok(())
}

async fn sync_user(
  client: &Client,
  connection: &mut PgConnection,
  user: &Value,
  record: &mut Value,
  report: &mut Value,
) -> Result<()> {
  let uid = text(user, "uuid")?;
  let token = user_token(user)?;
  let workspaces = client.cloud(&token, "workspace").await?;
  let workspaces = array(&workspaces)?;
  let allowed = workspaces
    .iter()
    .map(|w| text(w, "workspace_id").map(str::to_owned))
    .collect::<Result<HashSet<_>>>()?;

  let key = text(record, "api_key")?.to_owned();
  let stale = record["workspaces"]
    .as_object()
    .ok_or_else(|| anyhow!("invalid workspace mapping"))?
    .keys()
    .filter(|w| !allowed.contains(*w))
    .cloned()
    .collect::<Vec<_>>();
  for wid in stale {
    remove_workspace(client, &key, record, &wid).await?;
    persist(connection, uid, record).await?;
  }
  for workspace in workspaces {
    let wid = text(workspace, "workspace_id")?;
    Uuid::parse_str(wid)?;
    let Some(id) = record["workspaces"][wid]["id"].as_str().map(str::to_owned) else {
      continue;
    };
    let result: Result<Value> = async {
      let desired = client.scan(&token, wid, uid).await?;
      let kb = client
        .weknora(&key, &format!("knowledge-bases/{id}"), Method::GET, None)
        .await?["data"]
        .clone();
      let counts = reconcile(client, &key, &kb, &desired).await?;
      record["workspaces"][wid]["notes"] =
        Value::Object(desired.keys().map(|c| (c.clone(), json!({}))).collect());
      persist(connection, uid, record).await?;
      Ok(json!({"user":uid,"workspace":wid,"parts":desired.len(),"sync":counts}))
    }.await;
    match result {
      Ok(result) => report["workspaces"].as_array_mut().unwrap().push(result),
      Err(_) => report["errors"]
        .as_array_mut()
        .unwrap()
        .push(json!({"user":uid,"workspace":wid,"error":"sync_failed"})),
    }
  }
  Ok(())
}

pub(super) async fn run(connection: &mut PgConnection, client: &Client) -> Result<Value> {
  let enabled: bool =
    sqlx::query_scalar("SELECT to_regclass('public.af_weknora_agent_sessions') IS NOT NULL")
      .fetch_one(&mut *connection)
      .await?;
  if !enabled {
    return Ok(json!({"workspaces":[],"errors":[]}));
  }
  let state: Value = sqlx::query_scalar("SELECT state FROM af_weknora_sync_state WHERE singleton")
    .fetch_one(&mut *connection)
    .await
    .context("sync state missing; import original mapping before enabling")?;
  let mut accounts = match &state["users"] {
    Value::Null => Default::default(),
    Value::Object(accounts) => accounts.clone(),
    _ => return Err(anyhow!("invalid sync state")),
  };
  // A partially provisioned account is not evidence that its indexes are stale.
  accounts.retain(|uid, account| {
    Uuid::parse_str(uid).is_ok_and(|id| id.to_string() == *uid)
      && account["user_id"].as_str().is_some_and(|id| !id.is_empty())
      && account["api_key"]
        .as_str()
        .is_some_and(|key| !key.is_empty())
      && account["workspaces"]
        .as_object()
        .is_some_and(|m| !m.is_empty())
  });
  // Only maintain existing personal indexes. New members read notes through Cloud.
  let users: Vec<Value> = sqlx::query_scalar(
    "SELECT jsonb_build_object('uuid',u.uuid,'email',u.email)
       FROM af_user u
       JOIN auth.users a ON a.id=u.uuid
      WHERE u.uuid = ANY($1::text[]::uuid[]) AND a.deleted_at IS NULL
        AND (a.banned_until IS NULL OR a.banned_until<now())",
  )
  .bind(accounts.keys().cloned().collect::<Vec<_>>())
  .fetch_all(&mut *connection)
  .await?;
  let mut report = json!({"at":SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs(),"users":users.len(),"workspaces":[],"errors":[]});
  let active = users
    .iter()
    .map(|u| text(u, "uuid").map(str::to_owned))
    .collect::<Result<HashSet<_>>>()?;
  for user in users {
    let uid = text(&user, "uuid")?;
    let record = accounts.get_mut(uid).context("legacy account missing")?;
    if sync_user(client, connection, &user, record, &mut report)
      .await
      .is_err()
    {
      report["errors"]
        .as_array_mut()
        .unwrap()
        .push(json!({"user":uid,"error":"sync_failed"}));
    }
  }
  for (uid, record) in &mut accounts {
    if active.contains(uid) {
      continue;
    }
    let key = text(record, "api_key")?.to_owned();
    let stale = record["workspaces"]
      .as_object()
      .ok_or_else(|| anyhow!("invalid mapping"))?
      .keys()
      .cloned()
      .collect::<Vec<_>>();
    for wid in stale {
      if remove_workspace(client, &key, record, &wid).await.is_ok() {
        persist(connection, uid, record).await?;
      } else {
        report["errors"]
          .as_array_mut()
          .unwrap()
          .push(json!({"user":uid,"workspace":wid,"error":"cleanup_failed"}));
      }
    }
  }
  super::persist(connection, "agent_last_run", None, &report).await?;
  Ok(report)
}
