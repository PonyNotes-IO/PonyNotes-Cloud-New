//! Per-library aliases for models configured in PonyNotes settings.
use crate::{
  library::{require, Rejected},
  sync, text, Client,
};
use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use sqlx::PgConnection;
use uuid::Uuid;

pub const WORKSPACE_MODEL: &str = "m.workspace_id=$1 AND m.share_with_workspace AND m.creator_uid=w.owner_uid AND w.deleted_at IS NULL";

pub async fn options(
  db: &mut PgConnection,
  workspace: &str,
  uid: i64,
  private: bool,
  builtins: &[Value],
) -> Result<Vec<Value>> {
  let mut options = Vec::new();
  for m in builtins {
    options.push(json!({"id":format!("agent:{}",text(m,"id")?),"name":m["name"],"type":"KnowledgeQA","is_builtin":true}));
  }
  let rows: Vec<(Uuid,Value)> = sqlx::query_as(&format!("SELECT m.id,m.config FROM af_agent_custom_models m LEFT JOIN af_workspace w ON w.workspace_id=m.workspace_id WHERE ($3 AND m.creator_uid=$2) OR ({WORKSPACE_MODEL}) ORDER BY m.created_at,m.id"))
    .bind(Uuid::parse_str(workspace)?).bind(uid).bind(private).fetch_all(db).await?;
  for (id, config) in rows {
    options.push(json!({"id":format!("custom:{id}"),"type":"KnowledgeQA","name":config["name"],"display_name":config["display_name"],"parameters":{"context_window":config["parameters"]["context_window"]}}));
  }
  Ok(options)
}

pub(crate) const FIELDS: [&str; 2] = ["summary_model_id", "wiki_config.synthesis_model_id"];

pub(crate) fn alias<'a>(links: &'a Value, native: &Value) -> Option<&'a str> {
  links
    .as_object()?
    .iter()
    .find(|(_, link)| native.is_string() && link["id"] == *native)
    .map(|(key, _)| key.as_str())
}

pub(crate) async fn bind(
  client: &Client,
  login: &Value,
  workspace: &str,
  base: &str,
  uid: i64,
  option: &Value,
  links: &mut Value,
) -> Result<Value> {
  let alias = text(option, "id")?;
  if links[alias]["uid"] == uid && links[alias]["id"].is_string() {
    return Ok(links[alias]["id"].clone());
  }
  let token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
  let root = std::env::var("PONYNOTES_WEKNORA_EMBEDDING_URL")
    .unwrap_or_else(|_| "http://appflowy_cloud:8000/internal/knowledge".into());
  let marker = format!("PonyNotes knowledge chat {workspace}/{base}/{uid}/{alias}");
  let body = json!({"type":"KnowledgeQA","source":"remote","name":alias,"display_name":option["display_name"].as_str().unwrap_or(text(option,"name")?),"description":marker,
    "parameters":{"provider":"generic","interface_type":"openai","base_url":format!("{}/{workspace}/{base}/v1",root.trim_end_matches('/')),"api_key":token}});
  // A previous engine write can survive a rolled-back Cloud transaction.
  let all = sync::admin(client, login, "models", reqwest::Method::GET, None).await?;
  let existing = crate::array(&all["data"])?
    .iter()
    .find(|m| m["description"] == marker);
  let saved = crate::models::save_model(
    client,
    login,
    &body,
    existing.and_then(|m| m["id"].as_str()),
    workspace,
  )
  .await?;
  let id = text(&saved["model"], "id")?;
  links[alias] = json!({"id":id,"token":token,"uid":uid});
  Ok(json!(id))
}

pub async fn authorize(
  pool: &sqlx::PgPool,
  workspace: Uuid,
  base: Uuid,
  alias: &str,
  bearer: &str,
) -> Result<(i64, bool)> {
  let group = if base == workspace {
    "workspaces"
  } else {
    "bases"
  };
  require(!bearer.is_empty(), 401)?;
  let row: Option<(i64,bool)> = sqlx::query_as(
    "SELECT u.uid, COALESCE(record->>'visibility'='private',false)
     FROM af_weknora_sync_state
     CROSS JOIN LATERAL (SELECT settings->$1::text->$2::text AS record) r
     CROSS JOIN LATERAL (SELECT record->'knowledge_chat'->$3::text AS link) l
     JOIN af_workspace w ON w.workspace_id=$5 AND w.deleted_at IS NULL
     JOIN af_user u ON u.uid=(link->>'uid')::bigint
     JOIN af_workspace_feature_roles wm ON wm.workspace_id=w.workspace_id AND wm.uid=u.uid AND wm.knowledge_role IN ('none','member','admin')
     WHERE singleton AND link->>'token'=$4 AND COALESCE(record->>'deleted','false')!='true'
       AND ($1='workspaces' OR record->>'workspace_id'=w.workspace_id::text)
       AND ((COALESCE(record->>'visibility','shared')='shared' AND wm.knowledge_role='admin')
         OR (record->>'visibility'='private' AND
           (($1='workspaces' AND w.owner_uid=u.uid)
           OR ($1='bases' AND record->>'owner_uuid'=u.uuid::text))))")
    .bind(group).bind(base.to_string()).bind(alias).bind(bearer).bind(workspace).fetch_optional(pool).await?;
  row.ok_or_else(|| anyhow!(Rejected(403)))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[tokio::test]
  #[ignore = "requires TEST_DATABASE_URL, uses session-local temporary tables"]
  async fn model_selection_and_runtime_scope() -> Result<()> {
    let pool = sqlx::postgres::PgPoolOptions::new()
      .max_connections(1)
      .connect(&std::env::var("TEST_DATABASE_URL")?)
      .await?;
    let mut db = pool.acquire().await?;
    sqlx::raw_sql("CREATE TEMP TABLE af_workspace(workspace_id uuid,owner_uid bigint,deleted_at timestamptz);
      CREATE TEMP TABLE af_agent_custom_models(id uuid,workspace_id uuid,creator_uid bigint,config jsonb,share_with_workspace bool,created_at timestamptz);
      CREATE TEMP TABLE af_user(uid bigint,uuid uuid);
      CREATE TEMP TABLE af_workspace_feature_roles(workspace_id uuid,uid bigint,knowledge_role text);
      CREATE TEMP TABLE af_weknora_sync_state(singleton bool,settings jsonb);").execute(&mut *db).await?;
    let wid = Uuid::new_v4();
    let own = Uuid::new_v4();
    let shared = Uuid::new_v4();
    sqlx::query("INSERT INTO af_workspace VALUES($1,1,NULL)")
      .bind(wid)
      .execute(&mut *db)
      .await?;
    sqlx::query("INSERT INTO af_agent_custom_models VALUES($1,$3,2,'{}',false,now()),($2,$3,1,'{}',true,now())")
      .bind(own).bind(shared).bind(wid).execute(&mut *db).await?;
    let builtin = [json!({"id":"builtin","name":"Chat"})];
    let catalog = options(&mut db, &wid.to_string(), 2, true, &builtin).await?;
    assert_eq!(catalog.len(), 3);
    assert!(catalog.iter().any(|m| m["id"] == format!("custom:{own}")));
    let catalog = options(&mut db, &wid.to_string(), 2, false, &builtin).await?;
    assert_eq!(catalog.len(), 2);
    assert!(catalog
      .iter()
      .any(|m| m["id"] == format!("custom:{shared}")));
    sqlx::query("UPDATE af_agent_custom_models SET share_with_workspace=false")
      .execute(&mut *db)
      .await?;
    assert_eq!(
      options(&mut db, &wid.to_string(), 2, false, &builtin)
        .await?
        .len(),
      1
    );
    let links = json!({"agent:builtin":{"id":"native","uid":1,"token":"secret"}});
    assert_eq!(alias(&links, &json!("native")), Some("agent:builtin"));
    let user = Uuid::new_v4();
    sqlx::query("INSERT INTO af_user VALUES(1,$1)")
      .bind(user)
      .execute(&mut *db)
      .await?;
    sqlx::query("INSERT INTO af_workspace_feature_roles VALUES($1,1,'admin')")
      .bind(wid)
      .execute(&mut *db)
      .await?;
    let base = Uuid::new_v4();
    sqlx::query("INSERT INTO af_weknora_sync_state VALUES(true,$1)")
      .bind(json!({
        "workspaces":{wid.to_string():{"knowledge_chat":links}},
        "bases":{base.to_string():{"workspace_id":wid,"owner_uuid":user,
          "visibility":"private","knowledge_chat":links}}
      }))
      .execute(&mut *db)
      .await?;
    drop(db);
    assert_eq!(
      authorize(&pool, wid, wid, "agent:builtin", "secret").await?,
      (1, false)
    );
    assert!(authorize(&pool, wid, wid, "agent:builtin", "wrong")
      .await
      .is_err());
    assert!(
      authorize(&pool, wid, Uuid::new_v4(), "agent:builtin", "secret")
        .await
        .is_err()
    );
    sqlx::query("UPDATE af_workspace SET owner_uid=2")
      .execute(&pool)
      .await?;
    assert!(authorize(&pool, wid, wid, "agent:builtin", "secret")
      .await
      .is_ok());
    for role in ["member", "none"] {
      sqlx::query("UPDATE af_workspace_feature_roles SET knowledge_role=$1")
        .bind(role)
        .execute(&pool)
        .await?;
      assert!(authorize(&pool, wid, wid, "agent:builtin", "secret")
        .await
        .is_err());
      assert_eq!(
        authorize(&pool, wid, base, "agent:builtin", "secret").await?,
        (1, true)
      );
    }
    sqlx::query("UPDATE af_user SET uuid=$1")
      .bind(Uuid::new_v4())
      .execute(&pool)
      .await?;
    assert!(authorize(&pool, wid, base, "agent:builtin", "secret")
      .await
      .is_err());
    sqlx::query("UPDATE af_user SET uuid=$1")
      .bind(user)
      .execute(&pool)
      .await?;
    sqlx::query("DELETE FROM af_workspace_feature_roles")
      .execute(&pool)
      .await?;
    assert!(authorize(&pool, wid, base, "agent:builtin", "secret")
      .await
      .is_err());
    Ok(())
  }
}
