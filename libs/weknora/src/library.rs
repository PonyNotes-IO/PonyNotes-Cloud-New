//! Cloud-authenticated knowledge management. Only server-side mappings select a tenant/KB.
use crate::{array, not_found, optional_array, text, Client, UpstreamStatus};
use anyhow::{anyhow, ensure, Result};
use reqwest::Method;
use serde_json::{json, Value};
use sqlx::{PgConnection, PgPool};
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;
use uuid::Uuid;

pub const ACTIONS: &[&str] = &[
  "bases",
  "create",
  "create_configured",
  "save_answer",
  "note_import_options",
  "import_notes",
  "manual_edit",
  "save_manual",
  "base_settings",
  "preview_chunking",
  "save_base_settings",
  "settings_catalog",
  "base_activity",
  "faq_read",
  "faq_write",
  "faq_export",
  "visibility",
  "favorite",
  "rename",
  "icon",
  "duplicate",
  "delete",
  "documents",
  "document",
  "download_document",
  "add_document_tag",
  "edit_document_tags",
  "manage_documents",
  "rename_document",
  "graph_search",
  "document_move_targets",
  "regenerate_summary",
  "edit_document_summary",
  "sources",
  "wiki",
  "wiki_graph",
  "wiki_page",
  "wiki_update_page",
  "wiki_delete_page",
  "wiki_history",
  "wiki_revision",
  "wiki_revert",
  "wiki_enable",
  "wiki_create_folder",
  "wiki_create_page",
  "gallery",
  "gallery_image",
  "search",
  "web_import_options",
  "file_import_options",
  "folder_import_options",
  "folder_imports",
  "retry_folder_import",
  "import_url",
  "data_source",
  "base_sync",
  "workspace_sync",
  "models",
  "model_providers",
  "model_save",
  "model_test",
  "model_delete",
  "model_settings",
  "model_bind",
];

#[derive(Debug)]
pub struct Rejected(pub u16);
impl std::fmt::Display for Rejected {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    write!(f, "knowledge request rejected ({})", self.0)
  }
}
impl std::error::Error for Rejected {}
pub(crate) fn require(condition: bool, status: u16) -> Result<()> {
  ensure!(condition, Rejected(status));
  Ok(())
}
pub fn status(error: &anyhow::Error) -> u16 {
  if let Some(error) = error.downcast_ref::<Rejected>() {
    error.0
  } else if let Some(error) = error.downcast_ref::<UpstreamStatus>() {
    match error.0.as_u16() {
      status @ (400 | 401 | 403 | 404 | 409 | 413 | 415) => status,
      _ => 503,
    }
  } else {
    503
  }
}

pub fn uuid(payload: &Value, field: &str) -> Result<Uuid> {
  payload[field]
    .as_str()
    .and_then(|s| Uuid::parse_str(s).ok())
    .ok_or_else(|| anyhow!(Rejected(400)))
}

pub struct Session {
  pub(crate) uid: Uuid,
  pub(crate) user_id: i64,
  pub(crate) workspaces: Vec<Value>,
}
impl Session {
  pub async fn verify_identity(client: &Client, uid: Uuid, token: &str) -> Result<()> {
    require(!token.is_empty() && token.len() <= 16384, 401)?;
    // JWT verification is done by Cloud; GoTrue also rejects deleted/banned sessions.
    let user = client
      .request(
        &format!("{}/gotrue/user", client.cloud),
        Method::GET,
        Some(("Authorization", &format!("Bearer {token}"))),
        None,
      )
      .await
      .map_err(|error| {
        if error
          .downcast_ref::<UpstreamStatus>()
          .is_some_and(|e| matches!(e.0.as_u16(), 401 | 403))
        {
          anyhow!(Rejected(401))
        } else {
          error
        }
      })?;
    require(user["id"] == uid.to_string(), 401)
  }

  pub async fn authenticate(client: &Client, uid: Uuid, user_id: i64, token: &str) -> Result<Self> {
    Self::verify_identity(client, uid, token).await?;
    Self::load_workspaces(client, uid, user_id, token).await
  }

  /// Load workspace roles after the caller has verified the Cloud identity.
  pub async fn load_workspaces(
    client: &Client,
    uid: Uuid,
    user_id: i64,
    token: &str,
  ) -> Result<Self> {
    let workspaces = client.cloud(token, "feature-roles").await?;
    Ok(Self {
      uid,
      user_id,
      workspaces: array(&workspaces)?.clone(),
    })
  }

  pub(crate) fn workspace(&self, wid: &str) -> Result<&Value> {
    self
      .workspaces
      .iter()
      .find(|w| w["workspace_id"] == wid)
      .ok_or_else(|| anyhow!(Rejected(403)))
  }

  pub(crate) fn base_info(
    &self,
    workspace: &Value,
    bid: &str,
    config: &Value,
    state: &Value,
  ) -> Option<Value> {
    let wid = workspace["workspace_id"].as_str()?;
    let custom = bid != wid;
    let record = if custom {
      &config["bases"][bid]
    } else {
      &config["workspaces"][wid]
    };
    if custom && (record["workspace_id"] != wid || record["deleted"] == true) {
      return None;
    }
    let visibility = record["visibility"].as_str().unwrap_or("shared");
    if !workspace_can_read(workspace) {
      return None;
    }
    let owns_base = if custom {
      record["owner_uuid"] == self.uid.to_string()
    } else {
      workspace["owner_uid"].as_i64() == Some(self.user_id)
    };
    // Feature roles govern collaboration. Even a workspace administrator
    // cannot open someone else's private library.
    let can_manage = match visibility {
      "private" if owns_base => true,
      "shared" if workspace_can_read_shared(workspace) => workspace_can_write(workspace),
      _ => return None,
    };
    Some(json!({"id":bid,"workspace_id":wid,
      "name":record.get("name").unwrap_or(&workspace["workspace_name"]),
      "icon":record["icon"],
      "type":record["type"].as_str().unwrap_or("document"),
      "visibility":visibility,"can_manage":can_manage,"can_write":can_manage,
      "can_change_visibility":workspace_can_write(workspace) && owns_base,
      "is_favorite":config["favorites"][self.uid.to_string()].as_array().is_some_and(|a| a.iter().any(|id| id == bid)),
      "ready":if custom {record["ready"] == true} else {state["workspaces"][wid]["ready"] == true}}))
  }

  pub(crate) fn accessible(
    &self,
    wid: &str,
    bid: &str,
    config: &Value,
    state: &Value,
  ) -> Result<Value> {
    self
      .base_info(self.workspace(wid)?, bid, config, state)
      .ok_or_else(|| anyhow!(Rejected(403)))
  }

  pub fn authorize_knowledge(&self, workspace: Uuid, action: &str) -> Result<()> {
    let workspace = self.workspace(&workspace.to_string())?;
    // This is only the workspace gate. Per-base handlers must resolve the
    // stored owner and visibility before reading or mutating any content.
    require(workspace_can_read(workspace), 403)?;
    require(
      ACTIONS.contains(&action) || matches!(action, "upload_file" | "upload_folder"),
      403,
    )?;
    if matches!(
      action,
      "workspace_sync" | "visibility" | "model_save" | "model_test" | "model_delete"
    ) {
      require(workspace_can_write(workspace), 403)?;
    }
    Ok(())
  }

  pub(crate) fn can_create(&self, wid: &str, visibility: &str) -> Result<()> {
    let workspace = self.workspace(wid)?;
    match visibility {
      "private" => require(workspace_can_read(workspace), 403),
      "shared" => require(workspace_can_write(workspace), 403),
      _ => Err(anyhow!(Rejected(400))),
    }
  }

  pub(crate) async fn visible_note_ids(
    &self,
    client: &Client,
    token: &str,
    wid: &str,
  ) -> Result<HashSet<String>> {
    if self.workspace(wid)?["note_guest"] == true {
      return Ok(HashSet::new());
    }
    visible_views(client, token, wid).await
  }

  pub(crate) fn can_write(&self, wid: &str) -> Result<()> {
    require(workspace_can_write(self.workspace(wid)?), 403)
  }
}

pub(crate) fn workspace_can_read(workspace: &Value) -> bool {
  workspace["knowledge_role"] == "none" || workspace_can_read_shared(workspace)
}

pub(crate) fn workspace_can_read_shared(workspace: &Value) -> bool {
  matches!(
    workspace["knowledge_role"].as_str(),
    Some("member" | "admin")
  )
}

fn workspace_can_write(workspace: &Value) -> bool {
  workspace["knowledge_role"] == "admin"
}

pub(crate) async fn load(connection: &mut PgConnection, locked: bool) -> Result<(Value, Value)> {
  // ponytail: serialize settings on one row; split per-base rows if concurrent writes become frequent.
  let query = if locked {
    "SELECT state,settings FROM af_weknora_sync_state WHERE singleton FOR UPDATE"
  } else {
    "SELECT state,settings FROM af_weknora_sync_state WHERE singleton"
  };
  let (state, settings): (Value, Value) = sqlx::query_as(query).fetch_one(connection).await?;
  require(
    matches!(state["native_library_version"].as_u64(), Some(0 | 1)),
    503,
  )?;
  Ok((state, settings))
}
pub(crate) async fn save(connection: &mut PgConnection, settings: &Value) -> Result<()> {
  sqlx::query("UPDATE af_weknora_sync_state SET settings=$1,updated_at=now() WHERE singleton")
    .bind(settings)
    .execute(connection)
    .await?;
  Ok(())
}

pub async fn execute(
  pool: &PgPool,
  client: &Client,
  session: &Session,
  token: &str,
  action: &str,
  payload: &Value,
) -> Result<Value> {
  require(ACTIONS.contains(&action), 404)?;
  require(payload.is_object(), 400)?;
  if matches!(action, "faq_read" | "faq_write") {
    return crate::faq::execute(pool, client, session, action, payload).await;
  }
  if matches!(
    action,
    "folder_import_options" | "folder_imports" | "retry_folder_import"
  ) {
    return crate::content::folder_imports(pool, client, session, action, payload).await;
  }
  if matches!(
    action,
    "models"
      | "model_providers"
      | "model_save"
      | "model_test"
      | "model_delete"
      | "model_settings"
      | "model_bind"
  ) {
    return crate::models::execute(pool, client, session, action, payload).await;
  }
  if matches!(
    action,
    "note_import_options" | "import_notes" | "manual_edit" | "save_manual"
  ) {
    return crate::content::execute(pool, client, session, token, action, payload).await;
  }
  if matches!(action, "create" | "create_configured" | "duplicate") {
    return create(pool, client, session, payload, action == "duplicate").await;
  }
  if matches!(
    action,
    "base_settings"
      | "save_base_settings"
      | "settings_catalog"
      | "base_activity"
      | "preview_chunking"
  ) {
    return crate::base_settings::execute(pool, client, session, action, payload, &[]).await;
  }
  if action == "wiki_enable" {
    let wid = uuid(payload, "workspace_id")?.to_string();
    let bid = base_id(payload, &wid)?;
    let mut transaction = pool.begin().await?;
    let (state, mut config) = load(&mut transaction, true).await?;
    let result = read(client, session, token, action, payload, &state, &config).await?;
    config["wiki_backfills"][&bid] = json!(true);
    save(&mut transaction, &config).await?;
    transaction.commit().await?;
    return Ok(result);
  }
  if matches!(action, "rename" | "icon" | "delete") {
    return manage_base(pool, client, session, action, payload).await;
  }
  if matches!(action, "manage_documents" | "document_move_targets") {
    return crate::document_actions::manage(pool, client, session, token, action, payload).await;
  }
  if matches!(
    action,
    "regenerate_summary"
      | "edit_document_summary"
      | "add_document_tag"
      | "edit_document_tags"
      | "rename_document"
  ) {
    let id = uuid(payload, "document_id")?;
    let mut tx = pool.begin().await?;
    // Serialize native read/modify/write operations across Cloud replicas.
    let lock_key = match action {
      "regenerate_summary" | "edit_document_summary" | "rename_document" => {
        // Coordinate with save_manual, which also updates the document.
        format!("weknora:manual:{id}")
      },
      _ => format!(
        "document-tags:{}",
        base_id(payload, &uuid(payload, "workspace_id")?.to_string())?
      ),
    };
    let locked: bool =
      sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(lock_key)
        .fetch_one(&mut *tx)
        .await?;
    require(locked, 409)?;
    let (state, config) = load(&mut tx, false).await?;
    let result = read(client, session, token, action, payload, &state, &config).await?;
    tx.commit().await?;
    return Ok(result);
  }
  if matches!(action, "visibility" | "favorite") {
    let wid = uuid(payload, "workspace_id")?.to_string();
    let bid = base_id(payload, &wid)?;
    // Row locks work across Cloud replicas; recheck permissions under the same lock.
    let mut transaction = pool.begin().await?;
    let (state, mut config) = load(&mut transaction, true).await?;
    let info = session.accessible(&wid, &bid, &config, &state)?;
    if action == "visibility" {
      require(info["can_change_visibility"] == true, 403)?;
      require(
        matches!(payload["visibility"].as_str(), Some("private" | "shared")),
        400,
      )?;
      let group = if bid == wid { "workspaces" } else { "bases" };
      config[group][&bid]["visibility"] = payload["visibility"].clone();
    } else {
      let favorite = payload["is_favorite"]
        .as_bool()
        .ok_or_else(|| anyhow!(Rejected(400)))?;
      let uid = session.uid.to_string();
      let mut favorites = optional_array(&config["favorites"][&uid])?
        .into_iter()
        .cloned()
        .collect::<Vec<_>>();
      favorites.retain(|id| id != &bid);
      if favorite {
        favorites.push(json!(bid));
      }
      favorites.sort_by_key(Value::to_string);
      config["favorites"][uid] = json!(favorites);
    }
    save(&mut transaction, &config).await?;
    transaction.commit().await?;
    return Ok(json!({"updated":true}));
  }
  let mut connection = pool.acquire().await?;
  let (state, config) = load(&mut connection, false).await?;
  drop(connection);
  read(client, session, token, action, payload, &state, &config).await
}

pub(crate) fn base_id(payload: &Value, wid: &str) -> Result<String> {
  if payload.get("base_id").is_none() {
    Ok(wid.to_owned())
  } else {
    Ok(uuid(payload, "base_id")?.to_string())
  }
}

pub(crate) fn base_name(payload: &Value) -> Result<&str> {
  let name = payload["name"].as_str().unwrap_or_default().trim();
  require(
    (1..=100).contains(&name.chars().count()) && !name.chars().any(char::is_control),
    400,
  )?;
  Ok(name)
}

fn base_icon(payload: &Value) -> Result<Value> {
  static ICON: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"^(?:space_icon_(?:[1-9]|1[0-5])|[a-z_]+/[A-Za-z0-9_-]+)$").unwrap()
  });
  // One picker glyph: flags, keycaps, or pictographs joined with ZWJ (including skin tones).
  static EMOJI: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(concat!(
      r"^(?:\p{Regional_Indicator}{2}|[#*0-9]\u{FE0F}?\u{20E3}|",
      r"\u{1F3F4}[\u{E0061}-\u{E007A}]{5}\u{E007F}|",
      r"\p{Extended_Pictographic}\u{FE0F}?\p{Emoji_Modifier}?",
      r"(?:\u{200D}\p{Extended_Pictographic}\u{FE0F}?\p{Emoji_Modifier}?)*)$"
    ))
    .unwrap()
  });
  if payload.get("icon") == Some(&Value::Null) && payload["icon_color"].is_null() {
    return Ok(Value::Null);
  }
  let icon = payload["icon"].as_str().unwrap_or_default();
  require(icon.len() <= 128, 400)?;
  if payload["icon_color"].is_null() {
    require(EMOJI.is_match(icon), 400)?;
    return Ok(json!({"name":icon}));
  }
  let color = payload["icon_color"].as_str().unwrap_or_default();
  require(
    ICON.is_match(icon)
      && color.len() == 10
      && color.starts_with("0xFF")
      && color.as_bytes()[4..].iter().all(u8::is_ascii_hexdigit),
    400,
  )?;
  Ok(json!({"name":icon,"color":color}))
}

async fn manage_base(
  pool: &PgPool,
  client: &Client,
  session: &Session,
  action: &str,
  payload: &Value,
) -> Result<Value> {
  let wid = uuid(payload, "workspace_id")?.to_string();
  let bid = base_id(payload, &wid)?;
  let mut transaction = pool.begin().await?;
  let (state, mut config) = load(&mut transaction, true).await?;
  let custom = bid != wid;
  let group = if custom { "bases" } else { "workspaces" };
  if action == "delete"
    && custom
    && config[group][&bid]["deleted"] == true
    && config[group][&bid]["workspace_id"] == wid
    && config[group][&bid]["owner_uuid"] == session.uid.to_string()
  {
    return Ok(json!({"updated":true}));
  }
  let info = session.accessible(&wid, &bid, &config, &state)?;
  require(info["can_manage"] == true, 403)?;
  match action {
    "rename" => {
      let name = base_name(payload)?;
      if info["ready"] == true {
        let kb = if custom {
          &bid
        } else {
          text(&state["workspaces"][&wid], "id")?
        };
        client
          .weknora(
            text(&state["service"], "api_key")?,
            &format!("knowledge-bases/{kb}"),
            Method::PATCH,
            Some(&json!({"name":name})),
          )
          .await?;
      }
      config[group][&bid]["name"] = json!(name);
    },
    "icon" => config[group][&bid]["icon"] = base_icon(payload)?,
    "delete" => {
      // The Worker provisions the built-in knowledge base for workspace sync.
      require(custom, 403)?;
      let result = client
        .weknora(
          text(&state["service"], "api_key")?,
          &format!("knowledge-bases/{bid}"),
          Method::DELETE,
          None,
        )
        .await;
      if let Err(error) = result {
        if !not_found(&error) {
          return Err(error);
        }
      }
      // Keep the request ID reserved so a late retry of create cannot resurrect the library.
      config[group][&bid] = json!({"deleted":true,"workspace_id":wid,"owner_uuid":session.uid});
      if let Some(favorites) = config["favorites"].as_object_mut() {
        for ids in favorites.values_mut().filter_map(Value::as_array_mut) {
          ids.retain(|id| id != &bid);
        }
      }
      if let Some(backfills) = config["wiki_backfills"].as_object_mut() {
        backfills.remove(&bid);
      }
    },
    _ => unreachable!(),
  }
  save(&mut transaction, &config).await?;
  transaction.commit().await?;
  Ok(json!({"updated":true}))
}

fn create_base_settings(payload: &Value, faq: bool) -> Result<Value> {
  let mut settings = json!({});
  if let Some(description) = payload.get("description") {
    let description = description
      .as_str()
      .ok_or_else(|| anyhow!(Rejected(400)))?
      .trim();
    require(description.chars().count() <= 200, 400)?;
    settings["description"] = json!(description);
  }
  if let Some(strategy) = payload.get("indexing_strategy") {
    let rag = strategy["vector_enabled"].as_bool();
    let wiki = strategy["wiki_enabled"].as_bool();
    require(
      !faq
        && strategy.as_object().is_some_and(|fields| fields.len() == 3)
        && rag.is_some()
        && strategy["keyword_enabled"].as_bool() == rag
        && wiki.is_some()
        && (rag == Some(true) || wiki == Some(true)),
      400,
    )?;
    settings["indexing_strategy"] = strategy.clone();
    settings["indexing_strategy"]["graph_enabled"] = json!(false);
  }
  if let Some(config) = payload.get("faq_config") {
    require(
      faq
        && config.as_object().is_some_and(|fields| fields.len() == 2)
        && matches!(
          config["index_mode"].as_str(),
          Some("question_only" | "question_answer")
        )
        && matches!(
          config["question_index_mode"].as_str(),
          Some("combined" | "separate")
        ),
      400,
    )?;
    settings["faq_config"] = config.clone();
  }
  Ok(settings)
}

async fn create(
  pool: &PgPool,
  client: &Client,
  session: &Session,
  payload: &Value,
  duplicate: bool,
) -> Result<Value> {
  let wid = uuid(payload, "workspace_id")?.to_string();
  let name = base_name(payload)?;
  let visibility = if duplicate {
    &json!("private")
  } else {
    &payload["visibility"]
  };
  session.can_create(&wid, visibility.as_str().unwrap_or_default())?;
  let source = duplicate.then(|| base_id(payload, &wid)).transpose()?;
  let request_id = uuid(payload, "request_id")?;
  let bid = Uuid::new_v5(
    &Uuid::NAMESPACE_URL,
    format!("ponynotes:base:{}:{wid}:{request_id}", session.uid).as_bytes(),
  )
  .to_string();
  let mut expected = json!({"id":bid,"workspace_id":wid,"owner_uuid":session.uid,"name":name,"visibility":visibility});
  // Older clients and records omit the type for document bases.
  if !duplicate {
    match payload.get("type").and_then(Value::as_str) {
      Some("faq") => expected["type"] = json!("faq"),
      Some("document") => {},
      None if payload.get("type").is_none() => {},
      _ => require(false, 400)?,
    }
    let settings = create_base_settings(payload, expected["type"] == "faq")?;
    if settings != json!({}) {
      expected["create_settings"] = settings;
    }
  }
  if let Some(source) = &source {
    expected["copied_from"] = json!(source);
  }
  // Persist pending metadata first, so failed/lost remote responses retain both ID and owner.
  let mut transaction = pool.begin().await?;
  let (state, mut config) = load(&mut transaction, true).await?;
  if let Some(record) = config["bases"].get(&bid) {
    require(
      record.get("copied_from") == expected.get("copied_from")
        && (duplicate || record.get("type") == expected.get("type"))
        && record.get("create_settings") == expected.get("create_settings")
        && expected
          .as_object()
          .unwrap()
          .iter()
          .all(|(k, v)| record[k] == *v),
      400,
    )?;
  } else {
    require(
      state["workspaces"][&wid]["embedding_proxy"]["ready"] == true,
      503,
    )?;
    if let Some(source) = &source {
      let info = session.accessible(&wid, source, &config, &state)?;
      require(info["can_manage"] == true, 403)?;
      require(info["ready"] == true, 503)?;
      let group = if source == &wid {
        "workspaces"
      } else {
        "bases"
      };
      expected["icon"] = config[group][source]["icon"].clone();
      expected["model_bindings"] = config[group][source]["model_bindings"].clone();
      if crate::knowledge_chat::alias(
        &config[group][source]["knowledge_chat"],
        &expected["model_bindings"]["summary_model_id"],
      )
      .is_some()
      {
        expected["model_bindings"]["summary_model_id"] =
          state["service"]["summary_model_id"].clone();
      }
    }
    config["bases"][&bid] = expected;
    config["bases"][&bid]["ready"] = json!(false);
    save(&mut transaction, &config).await?;
  }
  transaction.commit().await?;
  let mut transaction = pool.begin().await?;
  let (state, mut config) = load(&mut transaction, true).await?;
  let info = session.accessible(&wid, &bid, &config, &state)?;
  require(info["can_manage"] == true, 403)?;
  if info["ready"] != true {
    let proxy = &state["workspaces"][&wid]["embedding_proxy"];
    require(proxy["ready"] == true, 503)?;
    let key = text(&state["service"], "api_key")?;
    let record = &config["bases"][&bid];
    let binding = &record["model_bindings"];
    let embedding = binding["embedding_model_id"]
      .as_str()
      .unwrap_or(text(proxy, "id")?);
    let kb = match client
      .weknora(key, &format!("knowledge-bases/{bid}"), Method::GET, None)
      .await
    {
      Ok(response) => response["data"].clone(),
      Err(error) if not_found(&error) => {
        let mut body = json!({"id":bid,"name":record["name"],"type":record["type"].as_str().unwrap_or("document"),
          "embedding_model_id":embedding,"summary_model_id":state["service"]["summary_model_id"].as_str().unwrap_or(""),
          "description":"小马笔记知识库"});
        if let Some(settings) = record["create_settings"].as_object() {
          body.as_object_mut().unwrap().extend(settings.clone());
        }
        if let Some(source) = &source {
          let info = session.accessible(&wid, source, &config, &state)?;
          require(info["can_manage"] == true, 403)?;
          require(info["ready"] == true, 503)?;
          let source_kb = if source == &wid {
            text(&state["workspaces"][&wid], "id")?
          } else {
            source
          };
          let original = client
            .weknora(
              key,
              &format!("knowledge-bases/{source_kb}"),
              Method::GET,
              None,
            )
            .await?;
          ensure!(
            original["data"]["id"] == source_kb,
            "knowledge base binding mismatch"
          );
          for field in [
            "type",
            "faq_config",
            "description",
            "chunking_config",
            "summary_model_id",
            "asr_config",
            "vlm_config",
            "extract_config",
            "question_generation_config",
            "profile_config",
            "wiki_config",
            "indexing_strategy",
          ] {
            if let Some(value) = original["data"].get(field).filter(|value| !value.is_null()) {
              body[field] = value.clone();
            }
          }
          // Proxy credentials belong to the source library.
          let group = if source == &wid {
            "workspaces"
          } else {
            "bases"
          };
          let links = &config[group][source]["knowledge_chat"];
          if crate::knowledge_chat::alias(links, &body["summary_model_id"]).is_some() {
            body["summary_model_id"] = state["service"]["summary_model_id"].clone();
          }
          if crate::knowledge_chat::alias(links, &body["wiki_config"]["synthesis_model_id"])
            .is_some()
          {
            body["wiki_config"]["synthesis_model_id"] = json!("");
          }
        }
        client
          .weknora(key, "knowledge-bases", Method::POST, Some(&body))
          .await?["data"]
          .clone()
      },
      Err(error) => return Err(error),
    };
    ensure!(
      kb["id"] == bid && kb["embedding_model_id"] == embedding,
      "knowledge base binding mismatch"
    );
    if let Some(settings) = record["create_settings"].as_object() {
      ensure!(
        settings.iter().all(|(field, value)| kb[field] == *value),
        "engine did not apply requested knowledge base settings"
      );
    }
    if duplicate && kb["type"] == "faq" {
      config["bases"][&bid]["type"] = json!("faq");
    }
    config["bases"][&bid]["ready"] = json!(true);
    save(&mut transaction, &config).await?;
  }
  let info = session.accessible(&wid, &bid, &config, &state)?;
  transaction.commit().await?;
  Ok(json!({"base":info}))
}

pub(crate) fn bases(session: &Session, state: &Value, config: &Value) -> Result<Vec<Value>> {
  let mut bases = Vec::new();
  for workspace in &session.workspaces {
    bases.extend(workspace_bases(session, workspace, state, config)?);
  }
  Ok(bases)
}

pub(crate) fn workspace_bases(
  session: &Session,
  workspace: &Value,
  state: &Value,
  config: &Value,
) -> Result<Vec<Value>> {
  let wid = text(workspace, "workspace_id")?;
  Ok(
    std::iter::once(wid)
      .chain(
        config["bases"]
          .as_object()
          .into_iter()
          .flat_map(|m| m.keys().map(String::as_str)),
      )
      .filter_map(|bid| session.base_info(workspace, bid, config, state))
      .collect(),
  )
}

pub(crate) fn read_base<'a>(
  session: &Session,
  wid: &str,
  bid: &str,
  state: &'a Value,
  config: &'a Value,
) -> Result<(Value, &'a Value)> {
  let info = session.accessible(wid, bid, config, state)?;
  let mapping = if bid == wid {
    &state["workspaces"][wid]
  } else {
    &config["bases"][bid]
  };
  Ok((info, mapping))
}

/// Resolve business library IDs against the caller's current workspace.
pub async fn workspace_agent_bases(
  connection: &mut PgConnection,
  session: &Session,
  workspace: Uuid,
) -> Result<Vec<(Value, String)>> {
  let (state, config) = load(connection, false).await?;
  agent_bases_with_state(session, workspace, &state, &config)
}

fn agent_bases_with_state(
  session: &Session,
  workspace: Uuid,
  state: &Value,
  config: &Value,
) -> Result<Vec<(Value, String)>> {
  let wid = workspace.to_string();
  let workspace = session.workspace(&wid)?;
  let mut items = Vec::new();
  for bid in std::iter::once(wid.as_str()).chain(
    config["bases"]
      .as_object()
      .into_iter()
      .flat_map(|bases| bases.keys().map(String::as_str)),
  ) {
    let Some(info) = session.base_info(workspace, bid, config, state) else {
      continue;
    };
    if info["ready"] != true {
      continue;
    }
    let (_, binding) = read_base(session, &wid, bid, state, config)?;
    let native_id = text(binding, "id")?;
    Uuid::parse_str(native_id)?;
    items.push((info, native_id.to_owned()));
  }
  Ok(items)
}

pub async fn workspace_agent_base_choices(
  pool: &PgPool,
  client: &Client,
  session: &Session,
  workspace: Uuid,
) -> Result<Vec<Value>> {
  let (state, config) = load(&mut *pool.acquire().await?, false).await?;
  let mut items = Vec::new();
  for (mut info, id) in agent_bases_with_state(session, workspace, &state, &config)? {
    let key = text(&state["service"], "api_key")?;
    match client
      .weknora(key, &format!("knowledge-bases/{id}"), Method::GET, None)
      .await
    {
      Ok(response) => {
        let base = &response["data"];
        ensure!(base["id"] == id, "knowledge base binding mismatch");
        let strategy = &base["indexing_strategy"];
        info["faq_enabled"] = json!(base["type"] == "faq");
        info["rag_enabled"] =
          json!(strategy["vector_enabled"] == true || strategy["keyword_enabled"] == true);
        info["wiki_enabled"] = json!(strategy["wiki_enabled"] == true || base["type"] == "wiki");
        if info["visibility"] == "private" {
          info["knowledge_count"] = base["knowledge_count"].clone();
        }
      },
      Err(err) if status(&err) == 404 => continue,
      Err(err) => return Err(err),
    }
    items.push(info);
  }
  Ok(items)
}

pub use crate::content::{upload_file, FolderUpload};

fn downloadable(entry: &Value) -> bool {
  entry["type"] == "manual"
    || (entry["type"] == "file" && entry["file_path"].as_str().is_some_and(|p| !p.is_empty()))
}

const DOCUMENT_PREVIEW_CHARS: usize = 200_000;

async fn notion_markdown_preview(client: &Client, key: &str, id: Uuid) -> Result<String> {
  // Read the original Markdown, because search chunks may split or repeat a fold.
  let mut response = client
    .http
    .get(format!("{}knowledge/{id}/preview", client.base))
    .headers(client.api_headers(key)?)
    .timeout(std::time::Duration::from_secs(3))
    .send()
    .await?
    .error_for_status()?;
  const BYTE_LIMIT: usize = (DOCUMENT_PREVIEW_CHARS + 1) * 4;
  let mut bytes = Vec::new();
  while let Some(chunk) = response.chunk().await? {
    let remaining = BYTE_LIMIT - bytes.len();
    bytes.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
    if bytes.len() == BYTE_LIMIT {
      // The byte cap may fall in the middle of the last UTF-8 character.
      if let Err(error) = std::str::from_utf8(&bytes) {
        if error.error_len().is_none() {
          bytes.truncate(error.valid_up_to());
        }
      }
      break;
    }
  }
  Ok(String::from_utf8(bytes)?)
}

pub async fn download_document(
  pool: &PgPool,
  client: &Client,
  session: &Session,
  token: &str,
  payload: &Value,
) -> Result<reqwest::Response> {
  let wid = uuid(payload, "workspace_id")?.to_string();
  let bid = base_id(payload, &wid)?;
  let id = uuid(payload, "document_id")?;
  let (state, config) = load(&mut *pool.acquire().await?, false).await?;
  let (info, mapping) = read_base(session, &wid, &bid, &state, &config)?;
  require(info["can_write"] == true, 403)?;
  require(mapping["ready"] == true, 503)?;
  let key = text(&state["service"], "api_key")?;
  let kb = text(mapping, "id")?;
  let visible = session.visible_note_ids(client, token, &wid).await?;
  let response = client
    .weknora(key, &format!("knowledge/{id}"), Method::GET, None)
    .await?;
  let entry = &response["data"];
  require(
    entry["id"] == id.to_string()
      && entry_source(entry, kb, &wid, &session.uid.to_string(), &visible).is_some(),
    403,
  )?;
  require(downloadable(entry), 404)?;
  let response = client
    .http
    .get(format!("{}knowledge/{id}/download", client.base))
    .headers(client.api_headers(key)?)
    .send()
    .await?;
  if !response.status().is_success() {
    return Err(anyhow!(UpstreamStatus(response.status())));
  }
  Ok(response)
}

pub async fn gallery_image(
  pool: &PgPool,
  client: &Client,
  session: &Session,
  token: &str,
  payload: &Value,
) -> Result<(&'static str, Vec<u8>)> {
  let wid = uuid(payload, "workspace_id")?.to_string();
  let bid = base_id(payload, &wid)?;
  let (state, config) = load(&mut *pool.acquire().await?, false).await?;
  let (_, mapping) = read_base(session, &wid, &bid, &state, &config)?;
  require(mapping["ready"] == true, 503)?;
  crate::gallery::image(
    client,
    text(&state["service"], "api_key")?,
    text(mapping, "id")?,
    &wid,
    &session.uid.to_string(),
    token,
    payload,
  )
  .await
}

/// Count visible libraries independently of indexing and document availability.
pub(crate) fn base_listing(mut bases: Vec<Value>, args: &Value) -> Result<Value> {
  if let Some(filter) = args.get("visibility") {
    require(matches!(filter.as_str(), Some("private" | "shared")), 400)?;
    bases.retain(|base| base["visibility"] == *filter);
  }
  let private = bases
    .iter()
    .filter(|b| b["visibility"] == "private")
    .count();
  let shared = bases.iter().filter(|b| b["visibility"] == "shared").count();
  Ok(json!({"total":bases.len(),"private_count":private,"shared_count":shared,"bases":bases}))
}

pub(crate) async fn read(
  client: &Client,
  session: &Session,
  token: &str,
  action: &str,
  payload: &Value,
  state: &Value,
  config: &Value,
) -> Result<Value> {
  if action == "bases" {
    let entries = if payload.get("workspace_id").is_some() {
      let wid = uuid(payload, "workspace_id")?.to_string();
      workspace_bases(session, session.workspace(&wid)?, state, config)?
    } else {
      bases(session, state, config)?
    };
    return base_listing(entries, payload);
  }
  let wid = uuid(payload, "workspace_id")?.to_string();
  let bid = base_id(payload, &wid)?;
  let (info, mapping) = read_base(session, &wid, &bid, state, config)?;
  let requires_write = matches!(
    action,
    "web_import_options"
      | "file_import_options"
      | "import_url"
      | "data_source"
      | "base_sync"
      | "save_answer"
      | "wiki_enable"
      | "wiki_create_folder"
      | "wiki_create_page"
      | "wiki_update_page"
      | "wiki_delete_page"
      | "wiki_revert"
      | "rename_document"
      | "regenerate_summary"
      | "edit_document_summary"
      | "add_document_tag"
      | "edit_document_tags"
  );
  if requires_write {
    require(info["can_write"] == true, 403)?;
  }
  if action == "search" {
    let query = payload["query"]
      .as_str()
      .ok_or_else(|| anyhow!(Rejected(400)))?;
    require((1..=2000).contains(&query.trim().chars().count()), 400)?;
  }
  if mapping["ready"] != true {
    require(!requires_write && action != "graph_search", 503)?;
    if action == "search" {
      return Ok(json!({"sources":[],"status":"awaiting_sync"}));
    }
    return Ok(json!({"documents":[],"sources":[],"pages":[],"status":"awaiting_sync"}));
  }
  let key = text(&state["service"], "api_key")?;
  let kb = text(mapping, "id")?;
  if action == "search" && info["type"] == "faq" {
    let results = crate::faq::search(
      client,
      key,
      kb,
      &json!({"query_text":payload["query"],"vector_threshold":crate::faq::SEARCH_THRESHOLD}),
    )
    .await?;
    let mut sources = Vec::new();
    let mut budget = 16000;
    for entry in optional_array(&results)? {
      let Ok(id) = uuid(entry, "knowledge_id") else {
        continue;
      };
      if let Some(content) = crate::faq::content(entry, kb, &id.to_string()) {
        let content = content.chars().take(3500.min(budget)).collect::<String>();
        budget -= content.chars().count();
        sources.push(json!({"type":"faq","title":info["name"],"content":content,
          "url":format!("ponynotes://knowledge-file?id={id}")}));
        if sources.len() == 5 || budget == 0 {
          break;
        }
      }
    }
    return Ok(
      json!({"status":if sources.is_empty(){"no_match"}else{"matched"},"sources":sources}),
    );
  }
  if matches!(action, "wiki_create_folder" | "wiki_create_page") {
    return create_wiki_item(
      crate::wiki_store::scope(client, state, kb)?.as_ref(),
      client,
      key,
      kb,
      &session.uid.to_string(),
      action,
      payload,
    )
    .await;
  }
  if action == "save_answer" {
    let title = payload["title"].as_str().unwrap_or_default().trim();
    let content = payload["content"].as_str().unwrap_or_default().trim();
    require(
      (1..=100).contains(&title.chars().count()) && !title.chars().any(char::is_control),
      400,
    )?;
    require((1..=256 * 1024).contains(&content.len()), 400)?;
    let entry = crate::content::create_manual(
      client,
      key,
      kb,
      &json!({"title":title,"content":content,"status":"publish"}),
    )
    .await?;
    return Ok(json!({"id":text(&entry, "id")?}));
  }
  if action == "base_sync" {
    return crate::data_source::execute_import(client, key, kb, session.uid, payload).await;
  }
  if action == "data_source" {
    return crate::data_source::execute(client, key, kb, payload).await;
  }
  if action == "file_import_options" {
    return crate::web_import::file_options(client, key, kb, state, &wid).await;
  }
  if matches!(action, "web_import_options" | "import_url") {
    return crate::web_import::execute(client, key, kb, state, action, payload).await;
  }
  if action == "sources" {
    let mut url = reqwest::Url::parse("http://internal/datasource")?;
    url.query_pairs_mut().append_pair("kb_id", kb);
    let response = client
      .weknora(
        key,
        &format!("datasource?{}", url.query().unwrap()),
        Method::GET,
        None,
      )
      .await?;
    let fields = [
      "id",
      "name",
      "type",
      "status",
      "last_sync_at",
      "total_items_synced",
    ];
    let sources = array(&response)?
      .iter()
      .filter(|s| s["knowledge_base_id"] == kb)
      .map(|s| {
        let mut info: serde_json::Map<String, Value> = fields
          .iter()
          .map(|k| (k.to_string(), s[k].clone()))
          .collect();
        info.insert("sync_status".into(), s["latest_sync_log"]["status"].clone());
        Value::Object(info)
      })
      .collect::<Vec<_>>();
    return Ok(json!({"sources":sources,"status":"ready"}));
  }
  let visible = session.visible_note_ids(client, token, &wid).await?;
  let uid = session.uid.to_string();
  if action == "gallery" {
    return crate::gallery::list(client, key, kb, &wid, &uid, &visible, payload).await;
  }
  if action == "wiki_enable" {
    let backfilled = config["wiki_backfills"][&bid] == true;
    if let Some(store) = crate::wiki_store::scope(client, state, kb)? {
      enable_wiki_with_store(
        Some(&store),
        client,
        key,
        kb,
        &wid,
        &uid,
        &visible,
        backfilled,
      )
      .await?;
    } else {
      enable_wiki(client, key, kb, &wid, &uid, &visible, backfilled).await?;
    }
    return Ok(json!({"updated":true}));
  }
  if action == "graph_search" {
    let query = payload["query"].as_str().unwrap_or_default().trim();
    require((1..=512).contains(&query.chars().count()), 400)?;
    let result = client
      .weknora(
        key,
        &format!("knowledge-bases/{kb}/graph-search"),
        Method::POST,
        Some(&json!({"query":query})),
      )
      .await?;
    let graph = &result["data"];
    require(graph["knowledge_base_id"] == kb, 403)?;
    let ids = optional_array(&graph["entities"])?
      .into_iter()
      .filter_map(|entity| entity["knowledge_id"].as_str())
      .collect::<HashSet<_>>();
    let ids = ids.into_iter().collect::<Vec<_>>();
    let entries = client.knowledge_batch(key, &ids, Some(kb)).await?;
    let allowed = entries
      .iter()
      .filter(|entry| entry_source(entry, kb, &wid, &uid, &visible).is_some())
      .filter_map(|entry| entry["id"].as_str())
      .collect();
    return crate::document_actions::visible_graph(graph, &allowed);
  }
  if action == "search" {
    return search(
      crate::wiki_store::scope(client, state, kb)?.as_ref(),
      client,
      key,
      kb,
      &wid,
      &uid,
      &visible,
      &crate::models::search_request(
        text(payload, "query")?,
        &config[if bid == wid { "workspaces" } else { "bases" }][&bid]["model_bindings"],
      ),
    )
    .await;
  }
  if matches!(
    action,
    "wiki"
      | "wiki_page"
      | "wiki_graph"
      | "wiki_update_page"
      | "wiki_delete_page"
      | "wiki_history"
      | "wiki_revision"
      | "wiki_revert"
  ) {
    let backfilled = config["wiki_backfills"][&bid] == true;
    return if let Some(store) = crate::wiki_store::scope(client, state, kb)? {
      wiki_with_store(
        Some(&store),
        client,
        key,
        kb,
        &wid,
        &uid,
        &visible,
        backfilled,
        action,
        payload,
      )
      .await
    } else {
      wiki(
        client, key, kb, &wid, &uid, &visible, backfilled, action, payload,
      )
      .await
    };
  }
  if matches!(
    action,
    "document"
      | "regenerate_summary"
      | "edit_document_summary"
      | "add_document_tag"
      | "edit_document_tags"
      | "rename_document"
  ) {
    let id = uuid(payload, "document_id")?;
    let response = client
      .weknora(key, &format!("knowledge/{id}"), Method::GET, None)
      .await?;
    let entry = &response["data"];
    let mut source =
      entry_source(entry, kb, &wid, &uid, &visible).ok_or_else(|| anyhow!(Rejected(403)))?;
    require(entry["id"] == id.to_string(), 403)?;
    if action == "rename_document" {
      let title = payload["title"].as_str().unwrap_or_default().trim();
      require(
        (1..=100).contains(&title.chars().count()) && !title.chars().any(char::is_control),
        400,
      )?;
      require(
        payload["expected_title"].is_string() && entry["title"] == payload["expected_title"],
        409,
      )?;
      let response = client
        .weknora(
          key,
          &format!("knowledge/{id}"),
          Method::PUT,
          Some(&json!({"title": title})),
        )
        .await?;
      let updated = &response["data"];
      require(
        updated["id"] == entry["id"]
          && updated["knowledge_base_id"] == kb
          && updated["title"] == title,
        409,
      )?;
      return Ok(json!({"document_id":id,"title":title}));
    }
    if matches!(action, "add_document_tag" | "edit_document_tags") {
      let current = optional_array(&entry["tags"])?;
      let current_names = current
        .iter()
        .map(|tag| text(tag, "name"))
        .collect::<Result<Vec<_>>>()?;
      let names = if action == "add_document_tag" {
        let mut names = current_names.clone();
        let name = text(payload, "name")?.trim();
        if !names.contains(&name) {
          names.push(name);
        }
        names
      } else {
        require(payload["expected_tags"] == json!(current_names), 409)?;
        payload["tags"]
          .as_array()
          .ok_or_else(|| anyhow!(Rejected(400)))?
          .iter()
          .map(|v| {
            v.as_str()
              .map(str::trim)
              .ok_or_else(|| anyhow!(Rejected(400)))
          })
          .collect::<Result<Vec<_>>>()?
      };
      require(
        names.len() <= 50
          && names.iter().all(|name| {
            (1..=64).contains(&name.chars().count()) && !name.chars().any(char::is_control)
          }),
        400,
      )?;
      if names != current_names {
        let catalog = crate::web_import::tags(client, key, kb).await?;
        let mut ids = Vec::new();
        for name in names {
          let id = if let Some(tag) = catalog.iter().find(|tag| tag["name"] == name) {
            text(tag, "id")?.to_owned()
          } else {
            require(info["can_manage"] == true, 403)?;
            let created = client
              .weknora(
                key,
                &format!("knowledge-bases/{kb}/tags"),
                Method::POST,
                Some(&json!({"name":name})),
              )
              .await?;
            text(&created["data"], "id")?.to_owned()
          };
          if !ids.contains(&id) {
            ids.push(id);
          }
        }
        client
          .weknora(
            key,
            "knowledge/tags",
            Method::PUT,
            Some(&json!({"kb_id":kb,"knowledge_ids":[id],"tag_ids":ids})),
          )
          .await?;
      }
      return Ok(json!({"document_id":id}));
    }
    let summary_busy = matches!(
      entry["summary_status"].as_str(),
      Some("pending" | "processing")
    );
    if action == "edit_document_summary" {
      let (Some(expected), Some(summary)) = (
        payload["expected_summary"].as_str(),
        payload["summary"].as_str(),
      ) else {
        return Err(anyhow!(Rejected(400)));
      };
      let summary = summary.trim();
      let current = entry["description"].as_str().unwrap_or_default();
      require(entry["parse_status"] == "completed" && !summary_busy, 409)?;
      let status = if summary.is_empty() {
        "none"
      } else {
        "completed"
      };
      if current != summary || entry["summary_status"] != status {
        require(current == expected, 409)?;
        let response = client
          .weknora(
            key,
            &format!("knowledge/{id}"),
            Method::PUT,
            Some(&json!({"description":summary})),
          )
          .await?;
        let updated = &response["data"];
        require(
          updated["id"] == entry["id"]
            && updated["knowledge_base_id"] == kb
            && updated["description"] == summary
            && updated["summary_status"] == status,
          409,
        )?;
      }
      return Ok(json!({"document_id":id,"summary":summary,"summary_status":status}));
    }
    if action == "regenerate_summary" {
      require(entry["parse_status"] == "completed", 409)?;
      if !summary_busy {
        let base = client
          .weknora(key, &format!("knowledge-bases/{kb}"), Method::GET, None)
          .await?;
        require(
          base["data"]["summary_model_id"]
            .as_str()
            .is_some_and(|id| !id.trim().is_empty()),
          422,
        )?;
        client
          .weknora(
            key,
            &format!("knowledge/{id}/regenerate-summary"),
            Method::POST,
            None,
          )
          .await?;
      }
      return Ok(json!({"document_id":id}));
    }
    if let Some(page) = payload.get("chunks_page") {
      let id = id.to_string();
      let page = page
        .as_u64()
        .filter(|page| (1..=u32::MAX as u64).contains(page))
        .ok_or_else(|| anyhow!(Rejected(400)))?;
      let response = client
        .weknora(
          key,
          &format!("chunks/{id}?page={page}&page_size=12"),
          Method::GET,
          None,
        )
        .await?;
      let chunks: Vec<_> = optional_array(&response["data"])?
        .into_iter()
        .filter(|chunk| chunk["knowledge_id"] == id && chunk["knowledge_base_id"] == kb)
        .filter_map(|chunk| {
          let content = chunk["content"].as_str()?;
          Some(json!({"id":chunk["id"],"index":chunk["chunk_index"],"content":content}))
        })
        .collect();
      return Ok(json!({
        "chunks":chunks,"total":response["total"],"page_size":response["page_size"]
      }));
    }
    for field in ["type", "file_type", "file_size", "summary_status"] {
      source[field] = entry[field].clone();
    }
    if entry["summary_status"] == "failed" {
      let path = format!("knowledge/{id}/spans");
      if let Ok(Ok(spans)) = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        client.weknora(key, &path, Method::GET, None),
      )
      .await
      {
        let data = &spans["data"];
        if data["knowledge_id"] == entry["id"] {
          if let Some(reason) = summary_failure_reason(&data["trace"]) {
            source["summary_failure_reason"] = json!(reason);
          }
        }
      }
    }
    source["file_name"] = entry["file_name"].clone();
    source["can_download"] = json!(info["can_write"] == true && downloadable(entry));
    source["status"] = entry["parse_status"].clone();
    if entry["parse_status"] == "failed" {
      let error = entry["error_message"]
        .as_str()
        .unwrap_or_default()
        .to_ascii_lowercase();
      let reason = if error.contains("unsupported file type") {
        "unsupported_format"
      } else if error.starts_with("document parsing service is not configured")
        || error.starts_with("cannot connect to the document parsing service")
      {
        "parser_unavailable"
      } else if error.starts_with("document parsing service timed out") {
        "parser_timeout"
      } else if error.starts_with("asr model is not configured")
        || error.starts_with("failed to get asr model")
      {
        "speech_model_unavailable"
      } else if error.starts_with("audio transcription failed") {
        "transcription_failed"
      } else {
        "failed"
      };
      source["parse_failure_reason"] = json!(reason);
    }
    source["can_generate_summary"] =
      json!(info["can_write"] == true && entry["parse_status"] == "completed");
    source["can_edit_summary"] = source["can_generate_summary"].clone();
    source["can_edit"] =
      json!(info["can_write"] == true && crate::content::editable_document(entry));
    if entry["type"] == "file" && source["can_edit"] == true {
      source["file_revision"] = json!(crate::content::revision(entry));
    }
    add_card_metadata(&mut source, entry);
    source["custom_metadata"] = entry["custom_metadata"].clone();
    source["has_chunks"] = json!(matches!(
      entry["parse_status"].as_str(),
      Some("completed" | "finalizing")
    ));
    let mut content = entry["metadata"]["content"].as_str().unwrap_or("");
    let original = if content.trim().is_empty()
      && entry["channel"] == "notion"
      && entry["file_type"] == "md"
      && entry["type"] == "file"
      && downloadable(entry)
    {
      match notion_markdown_preview(client, key, id).await {
        Ok(markdown) if markdown.contains("<details") => Some(markdown),
        Ok(_) => None,
        Err(_) => {
          tracing::debug!(document_id = %id, "Notion Markdown preview unavailable");
          None
        },
      }
    } else {
      None
    };
    if let Some(markdown) = original.as_deref() {
      content = markdown.trim_start_matches('\u{feff}');
    }
    if crate::managed(entry["channel"].as_str().unwrap_or(""))
      && content.starts_with("来源：小马笔记\n\n")
    {
      content = content.splitn(4, "\n\n").last().unwrap_or("");
    }
    source["content"] = json!(content
      .chars()
      .take(DOCUMENT_PREVIEW_CHARS)
      .collect::<String>());
    source["truncated"] = json!(content.chars().count() > DOCUMENT_PREVIEW_CHARS);
    return Ok(source);
  }
  require(action == "documents", 404)?;
  let mut documents = Vec::new();
  let entries = if let Some(ids) = payload.get("document_ids") {
    let ids = ids.as_array().ok_or_else(|| anyhow!(Rejected(400)))?;
    require(ids.len() <= 100, 400)?;
    let ids = ids
      .iter()
      .map(|id| {
        id.as_str()
          .filter(|id| Uuid::parse_str(id).is_ok())
          .ok_or_else(|| anyhow!(Rejected(400)))
      })
      .collect::<Result<Vec<_>>>()?;
    client.knowledge_batch(key, &ids, Some(kb)).await?
  } else {
    client.entries(key, kb).await?
  };
  for entry in entries {
    if let Some(mut source) = entry_source(&entry, kb, &wid, &uid, &visible) {
      source["id"] = entry["id"].clone();
      source["is_note"] = json!(
        crate::managed(entry["channel"].as_str().unwrap_or(""))
          || crate::content::note_id(&entry).is_some()
      );
      if crate::managed(entry["channel"].as_str().unwrap_or("")) {
        if let Some((location, _)) = entry["metadata"]["content"]
          .as_str()
          .and_then(|body| body.strip_prefix("来源：小马笔记\n\n目录："))
          .and_then(|rest| rest.split_once("\n\n"))
        {
          let (parent, leaf) = location.rsplit_once(" / ").unwrap_or(("", location));
          let title = entry["title"].as_str().unwrap_or("");
          let folder = if title == leaf
            || title
              .strip_prefix(leaf)
              .is_some_and(|suffix| suffix.starts_with('（') && suffix.ends_with('）'))
          {
            parent
          } else {
            location
          };
          source["note_directory"] = json!(folder.replace(" / ", "/"));
        }
      }
      source["folder_path"] = entry["folder_path"].clone();
      source["status"] = json!(entry["parse_status"].as_str().unwrap_or(""));
      source["summary_status"] = entry["summary_status"].clone();
      source["type"] = entry["type"].clone();
      source["file_type"] = entry["file_type"].clone();
      source["file_name"] = entry["file_name"].clone();
      source["can_download"] = json!(downloadable(&entry) && info["can_write"] == true);
      source["can_edit"] =
        json!(info["can_write"] == true && crate::content::editable_document(&entry));
      add_card_metadata(&mut source, &entry);
      source["summary"] = json!(entry["description"]
        .as_str()
        .map(|summary| summary.chars().take(300).collect::<String>()));
      documents.push(source);
    }
  }
  Ok(json!({"documents":documents,"status":"ready"}))
}

pub(crate) async fn visible_views(
  client: &Client,
  token: &str,
  wid: &str,
) -> Result<HashSet<String>> {
  client
    .views(token, wid)
    .await?
    .into_iter()
    .map(|(view, _)| text(&view, "view_id").map(str::to_owned))
    .collect()
}

fn add_card_metadata(source: &mut Value, entry: &Value) {
  source["summary"] = entry["description"].clone();
  source["tags"] = json!(entry["tags"]
    .as_array()
    .into_iter()
    .flatten()
    .filter_map(|tag| tag["name"].as_str())
    .collect::<Vec<_>>());
  source["created_at"] = entry["created_at"].clone();
}

pub(crate) fn entry_source(
  entry: &Value,
  kb: &str,
  wid: &str,
  uid: &str,
  visible: &HashSet<String>,
) -> Option<Value> {
  if entry["knowledge_base_id"] != kb {
    return None;
  }
  let content = entry["metadata"]["content"].as_str().unwrap_or("");
  let url = if let Some(note) = crate::content::note_id(entry) {
    if entry["type"] != "manual" || !visible.contains(&note.to_string()) {
      return None;
    }
    format!("ponynotes://open?viewId={note}&workspaceId={wid}")
  } else if !crate::managed(entry["channel"].as_str().unwrap_or("")) {
    if !matches!(entry["type"].as_str(), Some("file" | "url" | "manual"))
      || (!crate::content::authored_in_editor(entry) && content.starts_with("来源：小马笔记\n\n"))
    {
      return None;
    }
    String::new()
  } else if content.starts_with("来源：小马笔记\n\n目录：随手记\n\n") {
    if !content.starts_with(&format!(
      "来源：小马笔记\n\n目录：随手记\n\n所属用户：{uid}\n\n"
    )) {
      return None;
    }
    String::new()
  } else {
    crate::source_url(content, wid, visible)?
  };
  Some(json!({"title":entry["title"],"url":url}))
}

pub(crate) async fn search(
  store: Option<&crate::wiki_store::WikiStore<'_>>,
  client: &Client,
  key: &str,
  kb: &str,
  wid: &str,
  uid: &str,
  visible: &HashSet<String>,
  request: &Value,
) -> Result<Value> {
  let base = client
    .weknora(key, &format!("knowledge-bases/{kb}"), Method::GET, None)
    .await?;
  ensure!(
    base["data"]["embedding_model_id"]
      .as_str()
      .is_some_and(|s| !s.is_empty()),
    "embedding not configured"
  );
  let hits = client
    .weknora(
      key,
      &format!("knowledge-bases/{kb}/hybrid-search"),
      Method::POST,
      Some(request),
    )
    .await?;
  let hits = optional_array(&hits["data"])?;
  let native_entries = if let Some(store) = store {
    let ids: Vec<_> = hits
      .iter()
      .filter_map(|hit| hit["knowledge_id"].as_str())
      .collect();
    let entries = store.source_entries(Some(&ids)).await?;
    Some(
      entries
        .into_iter()
        .map(|entry| Ok((text(&entry, "id")?.to_owned(), entry)))
        .collect::<Result<HashMap<_, _>>>()?,
    )
  } else {
    None
  };
  let mut sources = Vec::new();
  let mut seen = HashSet::new();
  let mut budget = 16000;
  for hit in hits {
    let Some(kid) = hit["knowledge_id"].as_str() else {
      continue;
    };
    if seen.contains(kid) {
      continue;
    }
    let response;
    let entry = match &native_entries {
      Some(entries) => match entries.get(kid) {
        Some(entry) => entry,
        None => continue,
      },
      None => {
        response = client
          .weknora(key, &format!("knowledge/{kid}"), Method::GET, None)
          .await?;
        &response["data"]
      },
    };
    let Some(mut source) = entry_source(entry, kb, wid, uid, visible) else {
      continue;
    };
    let chunk = hit["content"].as_str().unwrap_or("");
    if chunk.trim().is_empty() {
      continue;
    }
    let chunk = chunk.chars().take(3500.min(budget)).collect::<String>();
    budget -= chunk.chars().count();
    source["content"] = json!(chunk);
    sources.push(source);
    seen.insert(kid.to_owned());
    if sources.len() == 5 || budget == 0 {
      break;
    }
  }
  Ok(json!({"status":if sources.is_empty(){"no_match"}else{"matched"},"sources":sources}))
}

fn summary_failure_reason(trace: &Value) -> Option<&'static str> {
  // WeKnora returns sibling spans in insertion order, including successive summary retries.
  let mut pending = vec![trace];
  while let Some(span) = pending.pop() {
    if span["name"] != "postprocess.summary" {
      if let Some(children) = span["children"].as_array() {
        pending.extend(children);
      }
      continue;
    }
    match span["output"]["skipped"].as_str() {
      Some("no_summary_model") => return Some("model_missing"),
      Some("no_text_chunks") => return Some("insufficient_text"),
      _ => {},
    }
    if span["status"] != "failed" {
      return None;
    }
    let message = span["error_message"].as_str()?.to_ascii_lowercase();
    return [
      ("insufficient_balance", "insufficient_balance"),
      ("insufficient balance", "insufficient_balance"),
      ("insufficient_quota", "quota_exceeded"),
      ("status 402", "payment_required"),
      ("invalid_api_key", "authentication"),
      ("status 401", "authentication"),
      ("status 429", "rate_limited"),
      ("deadline exceeded", "timeout"),
      ("timed out", "timeout"),
      ("insufficient text content", "insufficient_text"),
    ]
    .into_iter()
    .find_map(|(pattern, reason)| message.contains(pattern).then_some(reason));
  }
  None
}

fn wiki_edit_source(value: &Value) -> Option<&str> {
  match value.as_str()? {
    "" => Some("pipeline"),
    source @ ("user" | "agent" | "pipeline" | "revert") => Some(source),
    _ => None,
  }
}

fn wiki_source_id(reference: &Value) -> Option<&str> {
  let reference = reference.as_str()?;
  Some(reference.split_once('|').map_or(reference, |(id, _)| id))
}

pub(crate) fn wiki_readable(page: &Value, kb: &str, allowed: &HashSet<String>) -> bool {
  page["knowledge_base_id"] == kb
    && page["page_type"] != "index"
    && page["status"] == "published"
    && page["source_refs"].as_array().is_some_and(|refs| {
      !refs.is_empty()
        && refs
          .iter()
          .all(|reference| wiki_source_id(reference).is_some_and(|id| allowed.contains(id)))
    })
}

fn wiki_manual_signature(key: &str, kb: &str, page: &Value) -> hmac::Hmac<sha2::Sha256> {
  use hmac::Mac;
  let mut signature = hmac::Hmac::<sha2::Sha256>::new_from_slice(key.as_bytes()).unwrap();
  signature.update(
    json!([
      "PonyNotes Wiki manual page",
      kb,
      page["slug"],
      page["title"],
      page["content"],
      page["page_type"],
      page["summary"].as_str().unwrap_or("")
    ])
    .to_string()
    .as_bytes(),
  );
  signature
}

fn wiki_manual_readable(page: &Value, key: &str, kb: &str, slug: &str) -> bool {
  use hmac::Mac;
  let signature = page["page_metadata"]["ponynotes_manual"].as_array();
  let bytes = signature.and_then(|values| {
    (values.len() == 32).then_some(())?;
    values
      .iter()
      .map(|byte| u8::try_from(byte.as_u64()?).ok())
      .collect::<Option<Vec<_>>>()
  });
  page["knowledge_base_id"] == kb
    && page["slug"] == slug
    && page["status"] == "published"
    && matches!(page["page_type"].as_str(), Some("concept" | "summary"))
    && (page["source_refs"].is_null() || page["source_refs"].as_array().is_some_and(Vec::is_empty))
    && bytes.is_some_and(|bytes| {
      wiki_manual_signature(key, kb, page)
        .verify_slice(&bytes)
        .is_ok()
    })
}

async fn create_wiki_item(
  store: Option<&crate::wiki_store::WikiStore<'_>>,
  client: &Client,
  key: &str,
  kb: &str,
  uid: &str,
  action: &str,
  payload: &Value,
) -> Result<Value> {
  use hmac::Mac;
  let title = payload["title"].as_str().unwrap_or_default().trim();
  require(
    (1..=100).contains(&title.chars().count()) && !title.chars().any(char::is_control),
    400,
  )?;
  let prefix = format!("knowledgebase/{kb}/wiki");
  if action == "wiki_create_folder" {
    require(
      !title.contains(['/', '\\', '｜', '|', '／']) && !matches!(title, "." | ".."),
      400,
    )?;
    let folder = if let Some(db) = store {
      db.create_folder(title).await?
    } else {
      client
        .weknora(
          key,
          &format!("{prefix}/folders"),
          Method::POST,
          Some(&json!({"name":title, "parent_id":""})),
        )
        .await?
    };
    ensure!(
      folder["knowledge_base_id"] == kb,
      "wiki folder knowledge base mismatch"
    );
    return Ok(json!({"id":text(&folder, "id")?}));
  }
  let slug = format!("manual/{}", uuid(payload, "request_id")?);
  let page_type = payload["page_type"].as_str().unwrap_or("concept");
  require(matches!(page_type, "concept" | "summary"), 400)?;
  let content = payload["content"]
    .as_str()
    .ok_or_else(|| anyhow!(Rejected(400)))?;
  require(content.chars().count() <= 200_000, 413)?;
  let content = crate::wiki_store::clean(content);
  let mut body =
    json!({"slug":slug,"title":title,"content":content,"page_type":page_type,"status":"published"});
  let signature = wiki_manual_signature(key, kb, &body)
    .finalize()
    .into_bytes();
  body["page_metadata"] = json!({"ponynotes_manual":signature.as_slice()});
  let page_path = format!("{prefix}/pages/{slug}");
  let page = if let Some(db) = store {
    db.create_page(&body, uid).await?
  } else {
    match client.weknora(key, &page_path, Method::GET, None).await {
      Ok(existing) => existing,
      Err(error) if not_found(&error) => match client
        .weknora(key, &format!("{prefix}/pages"), Method::POST, Some(&body))
        .await
      {
        Ok(created) => created,
        Err(error) => client
          .weknora(key, &page_path, Method::GET, None)
          .await
          .or(Err(error))?,
      },
      Err(error) => return Err(error),
    }
  };
  require(
    wiki_manual_readable(&page, key, kb, &slug)
      && page["title"] == title
      && page["content"] == content.as_ref()
      && page["page_type"] == page_type,
    409,
  )?;
  Ok(json!({"id":slug}))
}

fn wiki_has_model(base: &Value) -> bool {
  [
    &base["wiki_config"]["synthesis_model_id"],
    &base["summary_model_id"],
  ]
  .into_iter()
  .any(|id| id.as_str().is_some_and(|id| !id.trim().is_empty()))
}

pub(crate) async fn enable_wiki(
  client: &Client,
  key: &str,
  kb: &str,
  wid: &str,
  uid: &str,
  visible: &HashSet<String>,
  backfilled: bool,
) -> Result<()> {
  enable_wiki_with_store(None, client, key, kb, wid, uid, visible, backfilled).await
}

async fn enable_wiki_with_store(
  store: Option<&crate::wiki_store::WikiStore<'_>>,
  client: &Client,
  key: &str,
  kb: &str,
  wid: &str,
  uid: &str,
  visible: &HashSet<String>,
  backfilled: bool,
) -> Result<()> {
  let path = format!("knowledge-bases/{kb}");
  let base = match store {
    Some(db) => db.base().await?,
    None => client.weknora(key, &path, Method::GET, None).await?["data"].take(),
  };
  ensure!(base["id"] == kb, "wiki knowledge base mismatch");
  let enabled = base["indexing_strategy"]["wiki_enabled"] == true;
  if enabled && backfilled {
    return Ok(());
  }
  require(wiki_has_model(&base), 422)?;
  if !enabled {
    let mut strategy = base["indexing_strategy"].clone();
    ensure!(strategy.is_object(), "missing indexing strategy");
    strategy["wiki_enabled"] = json!(true);
    let updated = client
      .weknora(
        key,
        &path,
        Method::PATCH,
        Some(&json!({"indexing_strategy":strategy})),
      )
      .await?;
    ensure!(
      updated["data"]["id"] == kb && updated["data"]["indexing_strategy"] == strategy,
      "wiki indexing strategy update failed"
    );
  }
  let entries = client.entries(key, kb).await?;
  let ids = entries
    .iter()
    .filter(|entry| {
      entry["parse_status"] == "completed"
        && entry["enable_status"] != "disabled"
        && entry_source(entry, kb, wid, uid, visible).is_some()
    })
    .map(|entry| text(entry, "id"))
    .collect::<Result<Vec<_>>>()?;
  // ponytail: a partial retry may reparse a completed batch; use a native Wiki-only, idempotent queue if one becomes available.
  for batch in ids.chunks(200) {
    client
      .weknora(
        key,
        "knowledge/batch-reparse",
        Method::POST,
        Some(&json!({"kb_id":kb,"ids":batch})),
      )
      .await?;
  }
  Ok(())
}
async fn wiki(
  client: &Client,
  key: &str,
  kb: &str,
  wid: &str,
  uid: &str,
  visible: &HashSet<String>,
  backfilled: bool,
  action: &str,
  payload: &Value,
) -> Result<Value> {
  wiki_with_store(
    None, client, key, kb, wid, uid, visible, backfilled, action, payload,
  )
  .await
}

async fn wiki_with_store(
  store: Option<&crate::wiki_store::WikiStore<'_>>,
  client: &Client,
  key: &str,
  kb: &str,
  wid: &str,
  uid: &str,
  visible: &HashSet<String>,
  backfilled: bool,
  action: &str,
  payload: &Value,
) -> Result<Value> {
  let document = payload
    .get("document_id")
    .map(|_| uuid(payload, "document_id").map(|id| id.to_string()))
    .transpose()?;
  let with_document = |mut result: Value| {
    if let Some(id) = &document {
      result["document_id"] = json!(id);
    }
    result
  };
  let base = match store {
    Some(db) => db.base().await?,
    None => client
      .weknora(key, &format!("knowledge-bases/{kb}"), Method::GET, None)
      .await?["data"]
      .take(),
  };
  ensure!(base["id"] == kb, "wiki knowledge base mismatch");
  let enabled = base["indexing_strategy"]["wiki_enabled"] == true;
  let status = if enabled && backfilled {
    "ready"
  } else if wiki_has_model(&base) {
    "wiki_setup"
  } else {
    "wiki_model_required"
  };
  if !enabled {
    require(matches!(action, "wiki" | "wiki_graph"), 404)?;
    return Ok(with_document(
      json!({"pages":[],"status":status,"wiki_enabled":false}),
    ));
  }
  let entries = match store {
    Some(db) => db.source_entries(None).await?,
    None => client.entries(key, kb).await?,
  };
  let sources = entries
    .iter()
    .filter_map(|entry| entry_source(entry, kb, wid, uid, visible).map(|source| (entry, source)))
    .map(|(entry, source)| Ok((text(entry, "id")?.to_owned(), source)))
    .collect::<Result<HashMap<_, _>>>()?;
  let allowed = sources.keys().cloned().collect::<HashSet<_>>();
  if let Some(id) = &document {
    require(allowed.contains(id), 403)?;
  }
  let readable = |page: &Value| {
    if document.is_none()
      && page["slug"].as_str().is_some_and(|slug| {
        slug.starts_with("manual/") && wiki_manual_readable(page, key, kb, slug)
      })
    {
      return true;
    }
    wiki_readable(page, kb, &allowed)
      && document.as_deref().is_none_or(|id| {
        page["source_refs"]
          .as_array()
          .into_iter()
          .flatten()
          .any(|reference| wiki_source_id(reference) == Some(id))
      })
  };
  if matches!(
    action,
    "wiki_page"
      | "wiki_update_page"
      | "wiki_delete_page"
      | "wiki_history"
      | "wiki_revision"
      | "wiki_revert"
  ) {
    let slug = payload["slug"]
      .as_str()
      .ok_or_else(|| anyhow!(Rejected(400)))?;
    require(
      (1..=255).contains(&slug.chars().count())
        && !slug.chars().any(|c| c.is_control() || c == '\\')
        && slug.split('/').all(|s| !matches!(s, "" | "." | "..")),
      400,
    )?;
    let mut url = reqwest::Url::parse("http://internal/")?;
    url
      .path_segments_mut()
      .unwrap()
      .extend(["knowledgebase", kb, "wiki", "pages"])
      .extend(slug.split('/'));
    let page = match store {
      Some(db) => db.page(slug).await?,
      None => {
        client
          .weknora(key, url.path().trim_start_matches('/'), Method::GET, None)
          .await?
      },
    };
    require(page["slug"] == slug && readable(&page), 403)?;
    let path = url.path().trim_start_matches('/');
    let signed_manual = wiki_manual_readable(&page, key, kb, slug);
    if matches!(action, "wiki_history" | "wiki_revision" | "wiki_revert") {
      let page_id = text(&page, "id")?;
      let eligible = |rev: &Value| {
        rev["page_id"] == page_id
          && rev["slug"] == slug
          && wiki_readable(rev, kb, &allowed)
          && document.as_deref().is_none_or(|id| {
            rev["source_refs"]
              .as_array()
              .is_some_and(|refs| refs.iter().any(|r| wiki_source_id(r) == Some(id)))
          })
      };
      let history_path = path.replacen("/wiki/pages/", "/wiki/revisions/", 1);
      if action != "wiki_history" {
        let version = payload["version"]
          .as_u64()
          .filter(|v| *v > 0)
          .ok_or_else(|| anyhow!(Rejected(400)))?;
        require(payload["page_id"] == page_id, 409)?;
        let latest = page["version"]
          .as_u64()
          .ok_or_else(|| anyhow!(Rejected(409)))?;
        require(version < latest, 409)?;
        let rev = match store {
          Some(db) => db.revision(&page, version).await?,
          None => {
            client
              .weknora(
                key,
                &format!("{history_path}?version={version}"),
                Method::GET,
                None,
              )
              .await?
          },
        };
        require(rev["version"] == version && eligible(&rev), 403)?;
        if action == "wiki_revert" {
          require(!signed_manual && payload["expected_version"] == latest, 409)?;
          let endpoint = format!("knowledgebase/{kb}/wiki/revert");
          let restored = match store {
            Some(db) => db.change(&page, &rev, true, uid).await?,
            None => client.weknora(key, &endpoint, Method::POST, Some(&json!({
              "slug":slug, "version":version, "expected_page_id":page_id, "expected_version":latest
            }))).await?,
          };
          require(
            restored["id"] == page_id
              && restored["knowledge_base_id"] == kb
              && restored["slug"] == slug
              && restored["version"].as_u64().is_some_and(|v| v > latest),
            409,
          )?;
          return Ok(json!({"id":slug,"version":restored["version"]}));
        }
        let body = rev["content"].as_str().unwrap_or("");
        return Ok(
          json!({"version":version,"title":rev["title"],"summary":rev["summary"],
          "content":body.chars().take(200000).collect::<String>(),"truncated":body.chars().count()>200000}),
        );
      }
      let history = match store {
        Some(db) => db.history(&page).await?,
        None => {
          client
            .weknora(key, &format!("{history_path}?limit=200"), Method::GET, None)
            .await?
        },
      };
      // The native list and page are separate reads. Avoid comparing two different heads.
      require(
        history["current_version"].is_null() || history["current_version"] == page["version"],
        409,
      )?;
      let content = page["content"].as_str().unwrap_or("");
      // Old engine rows have no source evidence. Keep metadata visible but never expose their text.
      let revisions: Vec<_> = optional_array(&history["revisions"])?
        .into_iter()
        .filter(|rev| {
          rev["knowledge_base_id"] == kb && rev["page_id"] == page["id"] && rev["slug"] == slug
        })
        .map(|rev| {
          json!({
            "version":rev["version"], "updated_at":rev["edited_at"],
            "edit_source":wiki_edit_source(&rev["edit_source"]), "snapshot_available":eligible(rev)
          })
        })
        .collect();
      return Ok(
        json!({"version":page["version"], "page_id":page_id, "updated_at":page["updated_at"],
          "title":page["title"],"summary":page["summary"],"content":content.chars().take(200000).collect::<String>(),
          "truncated":content.chars().count()>200000,
          "edit_source":wiki_edit_source(&page["last_edit_source"]), "revisions":revisions}),
      );
    }
    if matches!(action, "wiki_update_page" | "wiki_delete_page") {
      require(payload["version"].as_u64().is_some_and(|v| v > 0), 400)?;
      require(payload["version"] == page["version"], 409)?;
      if action == "wiki_delete_page" {
        if let Some(db) = store {
          db.delete(&page, uid).await?;
        } else {
          client.weknora(key, path, Method::DELETE, None).await?;
        }
      } else {
        // The native update API cannot replace a manual page's content-bound signature.
        require(!signed_manual, 409)?;
        let title = payload["title"].as_str().unwrap_or_default().trim();
        require(
          (1..=512).contains(&title.chars().count()) && !title.chars().any(char::is_control),
          400,
        )?;
        let content = payload["content"]
          .as_str()
          .ok_or_else(|| anyhow!(Rejected(400)))?;
        require(content.chars().count() <= 200000, 413)?;
        let mut update = json!({"title":title,"content":content,"version":page["version"]});
        if let Some(summary) = payload.get("summary") {
          require(summary.is_string(), 400)?;
          update["summary"] = summary.clone();
        }
        if let Some(db) = store {
          db.change(&page, &update, false, uid).await?;
        } else {
          client
            .weknora(key, path, Method::PUT, Some(&update))
            .await?;
        }
      }
      return Ok(json!({"id":slug}));
    }
    let content = page["content"].as_str().unwrap_or("");
    let mut seen = HashSet::new();
    let references = page["source_refs"]
      .as_array()
      .into_iter()
      .flatten()
      .filter_map(wiki_source_id)
      .filter(|id| seen.insert(*id))
      .filter_map(|id| {
        sources
          .get(id)
          .map(|source| json!({"id":id,"title":source["title"]}))
      })
      .collect::<Vec<_>>();
    return Ok(with_document(json!({
      "title":page["title"],
      "page_type":page["page_type"],
      "version":page["version"],
      "aliases":page["aliases"],
      "editable_content":!signed_manual,
      "updated_at":page["updated_at"],
      "summary":page["summary"],
      "sources":references,
      "content":content.chars().take(200000).collect::<String>(),
      "truncated":content.chars().count()>200000
    })));
  }
  let mut pages = if let Some(db) = store {
    db.pages().await?
  } else {
    let mut pages = Vec::new();
    let mut seen = HashSet::new();
    for number in 1.. {
      let response = client
        .weknora(
          key,
          &format!("knowledgebase/{kb}/wiki/pages?status=published&page={number}&page_size=100"),
          Method::GET,
          None,
        )
        .await?;
      let batch = optional_array(&response["pages"])?;
      let total = response["total"]
        .as_u64()
        .ok_or_else(|| anyhow!("missing wiki total"))? as usize;
      for page in &batch {
        ensure!(
          seen.insert(text(page, "slug")?.to_owned()),
          "unstable wiki pagination"
        );
        pages.push((*page).clone());
      }
      if pages.len() == total {
        break;
      }
      ensure!(
        !batch.is_empty() && pages.len() < total,
        "incomplete wiki listing"
      );
    }
    pages
  };
  pages.retain(readable);
  if action == "wiki_graph" {
    if store.is_some() {
      return crate::wiki_graph::render(&pages, status, payload);
    }
    let subjects = pages
      .iter()
      .map(|page| {
        Ok((
          text(page, "slug")?,
          json!({
            "id":page["slug"], "title":page["title"], "page_type":page["page_type"]
          }),
        ))
      })
      .collect::<Result<std::collections::BTreeMap<_, _>>>()?;
    let search_pages = subjects.values().collect::<Vec<_>>();
    let center = payload
      .get("center")
      .map(|_| text(payload, "center"))
      .transpose()?;
    let mut query = reqwest::Url::parse("http://internal/")?;
    if let Some(slug) = center {
      require(subjects.contains_key(slug), 404)?;
      query
        .query_pairs_mut()
        .append_pair("mode", "ego")
        .append_pair("center", slug);
    } else {
      query.query_pairs_mut().append_pair("mode", "overview");
    }
    if subjects.is_empty() {
      return Ok(json!({"status":status,"pages":[],"nodes":[],"edges":[]}));
    }
    query.query_pairs_mut().append_pair("limit", "500");
    let graph = client
      .weknora(
        key,
        &format!("knowledgebase/{kb}/wiki/graph?{}", query.query().unwrap()),
        Method::GET,
        None,
      )
      .await?;
    let nodes = array(&graph["nodes"])?
      .iter()
      .filter_map(|node| subjects.get(node["slug"].as_str()?))
      .collect::<Vec<_>>();
    let ids = nodes
      .iter()
      .filter_map(|node| node["id"].as_str())
      .collect::<HashSet<_>>();
    let edges = array(&graph["edges"])?
      .iter()
      .filter(|edge| {
        ["source", "target"]
          .iter()
          .all(|key| edge[*key].as_str().is_some_and(|slug| ids.contains(slug)))
      })
      .map(|edge| json!({"source":edge["source"],"target":edge["target"]}))
      .collect::<Vec<_>>();
    return Ok(
      json!({"status":status,"pages":search_pages,"nodes":nodes,"edges":edges,"center":center}),
    );
  }
  let slugs = pages
    .iter()
    .map(|p| text(p, "slug").map(str::to_owned))
    .collect::<Result<HashSet<_>>>()?;
  let pages = pages
    .iter()
    .map(|page| {
      let links = page["out_links"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|v| v.as_str().is_some_and(|s| slugs.contains(s)))
        .collect::<Vec<_>>();
      json!({
        "id": page["slug"],
        "title": page["title"],
        "page_type": page["page_type"],
        "category_path": page["category_path"],
        "summary": page["summary"].as_str().unwrap_or(""),
        "updated_at": page["updated_at"],
        "status": page["status"].as_str().unwrap_or(""),
        "out_links": links,
      })
    })
    .collect::<Vec<_>>();
  let mut result = json!({"pages":pages,"status":status,"wiki_enabled":true});
  if document.is_none() && payload["include_folders"] == true {
    if let Some(db) = store {
      result["empty_folders"] = json!(db.empty_folders().await?);
      return Ok(with_document(result));
    }
    let response = client
      .weknora(
        key,
        &format!(
          "knowledgebase/{kb}/wiki/folders?page_types=entity,concept,synthesis,comparison,summary"
        ),
        Method::GET,
        None,
      )
      .await?;
    // Derive nonempty folders and their counts from readable pages only.
    result["empty_folders"] = json!(array(&response["folders"])?
      .iter()
      .filter(|folder| folder["knowledge_base_id"] == kb && folder["page_count"] == 0)
      .filter_map(|folder| folder["name"].as_str())
      .collect::<Vec<_>>());
  }
  Ok(with_document(result))
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::tests::mock_recorded;

  #[test]
  fn base_icon_accepts_picker_values_and_only_explicit_removal() {
    for glyph in ["😀", "👩🏽‍💻", "🇨🇳", "1️⃣", "❤️"] {
      assert_eq!(
        base_icon(&json!({"icon":glyph})).unwrap(),
        json!({"name":glyph})
      );
    }
    for icon in ["space_icon_2", "interface_essential/home-3"] {
      let stored = base_icon(&json!({"icon":icon,"icon_color":"0xFFA34AFD"})).unwrap();
      assert_eq!(stored, json!({"name":icon,"color":"0xFFA34AFD"}));
    }
    assert_eq!(base_icon(&json!({"icon":null})).unwrap(), Value::Null);
    for invalid in [
      json!({}),
      json!({"icon":""}),
      json!({"icon":"😀😀"}),
      json!({"icon":"text"}),
      json!({"icon":"space_icon_16","icon_color":"0xFFA34AFD"}),
      json!({"icon":"../home-3","icon_color":"0xFFA34AFD"}),
      json!({"icon":"interface_essential/home-3","icon_color":"invalid"}),
    ] {
      assert_eq!(status(&base_icon(&invalid).unwrap_err()), 400);
    }
  }

  #[tokio::test]
  async fn scoped_bases_return_only_the_requested_workspace() {
    let a = Uuid::new_v4();
    let b = Uuid::new_v4();
    let session = Session {
      uid: Uuid::new_v4(),
      user_id: 1,
      workspaces: vec![
        json!({"knowledge_role":"member","workspace_id":a,"workspace_name":"A","role":"Member"}),
        json!({"knowledge_role":"member","workspace_id":b,"workspace_name":"B","role":"Member"}),
      ],
    };
    let config = json!({"bases":{
      "shared": {"workspace_id":b,"name":"B shared","visibility":"shared"},
      "private": {"workspace_id":b,"name":"Other user's private","visibility":"private"},
    }});
    let (client, task, _) = mock_recorded(vec![]);
    let state = json!({});
    let list = read(
      &client,
      &session,
      "",
      "bases",
      &json!({"workspace_id":b}),
      &state,
      &config,
    )
    .await
    .unwrap();
    let entries = list["bases"].as_array().unwrap();
    assert_eq!(entries.len(), 2);
    assert!(entries
      .iter()
      .all(|entry| entry["workspace_id"] == b.to_string()));
    let list = read(&client, &session, "", "bases", &json!({}), &state, &config)
      .await
      .unwrap();
    assert_eq!(list["bases"].as_array().unwrap().len(), 3);
    let error = read(
      &client,
      &session,
      "",
      "bases",
      &json!({"workspace_id":Uuid::new_v4()}),
      &state,
      &config,
    )
    .await
    .unwrap_err();
    assert_eq!(status(&error), 403);
    task.join().unwrap();
  }

  #[tokio::test]
  async fn file_wiki_excludes_other_pages_and_checks_the_scope_on_read() {
    let doc = Uuid::new_v4();
    let other = Uuid::new_v4();
    let base = (
      "GET /api/v1/knowledge-bases/kb ".into(),
      200,
      json!({"data":{"id":"kb","indexing_strategy":{"wiki_enabled":true}}}),
    );
    let docs = (
      "GET /api/v1/knowledge-bases/kb/knowledge?page=1&page_size=100 ".into(),
      200,
      json!({"total":2,"data":[
        {"id":doc,"knowledge_base_id":"kb","type":"file","title":"Guide"},
        {"id":other,"knowledge_base_id":"kb","type":"file","title":"Other"}
      ]}),
    );
    let first = json!({"slug":"guide","knowledge_base_id":"kb","title":"Guide",
      "source_refs":[format!("{doc}|Guide")],"status":"published","out_links":["other"]});
    let second = json!({"slug":"other","knowledge_base_id":"kb","title":"Other",
      "source_refs":[other],"status":"published"});
    let hidden = json!({"slug":"hidden","knowledge_base_id":"kb","title":"Hidden",
      "source_refs":[doc, Uuid::new_v4()],"status":"published"});
    let (client, task, _) = mock_recorded(vec![
      base.clone(),
      docs.clone(),
      (
        "GET /api/v1/knowledgebase/kb/wiki/pages?status=published&page=1&page_size=100 ".into(),
        200,
        json!({"total":3,"pages":[first, second, hidden]}),
      ),
      base,
      docs,
      (
        "GET /api/v1/knowledgebase/kb/wiki/pages/other ".into(),
        200,
        second,
      ),
    ]);
    let visible = HashSet::new();
    let listing = wiki(
      &client,
      "key",
      "kb",
      "workspace",
      "user",
      &visible,
      true,
      "wiki",
      &json!({"document_id":doc}),
    )
    .await
    .unwrap();
    assert_eq!(listing["document_id"], json!(doc));
    assert_eq!(
      listing["pages"],
      json!([
        {"id":"guide","title":"Guide","summary":"","status":"published","out_links":[],
         "page_type":null,"category_path":null,"updated_at":null}
      ])
    );
    let error = wiki(
      &client,
      "key",
      "kb",
      "workspace",
      "user",
      &visible,
      true,
      "wiki_page",
      &json!({"document_id":doc,"slug":"other"}),
    )
    .await
    .unwrap_err();
    assert_eq!(status(&error), 403);
    task.join().unwrap();
  }
}
