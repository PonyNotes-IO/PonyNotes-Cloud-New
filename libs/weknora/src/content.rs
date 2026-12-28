use crate::library::{base_id, load, read_base, require, status, uuid, Rejected, Session};
use crate::{managed, text, Client};
use anyhow::{anyhow, ensure, Result};
use reqwest::{multipart, Method};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Postgres, Transaction};
use std::collections::HashSet;
use uuid::Uuid;

const NOTE_CHANNEL: &str = "pn-note:";
const MANUAL_CHANNEL: &str = "pn-manual:";
const MAX_MARKDOWN: usize = 200_000;

struct Target {
  workspace: String,
  // The default library uses the workspace ID in PonyNotes and a separate ID in WeKnora.
  client_base: String,
  base: String,
  key: String,
  private: bool,
}

async fn target(pool: &PgPool, session: &Session, payload: &Value) -> Result<Target> {
  Ok(target_state(pool, session, payload, true).await?.0)
}

async fn target_state(
  pool: &PgPool,
  session: &Session,
  payload: &Value,
  write: bool,
) -> Result<(Target, Value)> {
  let workspace = uuid(payload, "workspace_id")?.to_string();
  let base = base_id(payload, &workspace)?;
  let mut connection = pool.acquire().await?;
  let (state, config) = load(&mut connection, false).await?;
  let (info, mapping) = read_base(session, &workspace, &base, &state, &config)?;
  require(!write || info["can_write"] == true, 403)?;
  require(mapping["ready"] == true, 503)?;
  Ok((
    Target {
      workspace,
      client_base: base,
      base: text(mapping, "id")?.to_owned(),
      key: text(&state["service"], "api_key")?.to_owned(),
      private: info["visibility"] == "private",
    },
    state,
  ))
}

pub async fn upload_file(
  pool: &PgPool,
  client: &Client,
  session: &Session,
  payload: &Value,
  file: tokio::fs::File,
  size: u64,
) -> Result<Value> {
  use crate::web_import::{file_catalog, image_pipelines, load_base, validate_for, validate_tags};
  let (target, state) = target_state(pool, session, payload, true).await?;
  require(size > 0, 400)?;
  require(size <= 50 * 1024 * 1024, 413)?;
  let name = payload["name"]
    .as_str()
    .ok_or_else(|| anyhow!(Rejected(400)))?;
  require(
    (1..=255).contains(&name.chars().count())
      && !name.contains(['/', '\\', ':'])
      && !name.chars().any(char::is_control),
    400,
  )?;
  require(
    name
      .rsplit_once('.')
      .is_some_and(|(stem, extension)| !stem.is_empty() && !extension.is_empty()),
    415,
  )?;
  let part =
    multipart::Part::stream_with_length(reqwest::Body::from(file), size).file_name(name.to_owned());
  let mut form = multipart::Form::new().part("file", part);
  if let Some(options) = payload.get("options").filter(|o| !o.is_null()) {
    let ext = name.rsplit_once('.').unwrap().1.to_ascii_lowercase();
    let (base, mut catalog) = tokio::try_join!(
      load_base(client, &target.key, &target.base),
      file_catalog(client, &state, &target.workspace),
    )?;
    require(
      catalog["max_file_bytes"]
        .as_u64()
        .is_some_and(|limit| size <= limit),
      413,
    )?;
    if options["process_config"].get("image_pipeline").is_some() {
      let login = crate::base_settings::tenant_login(client, &state).await?;
      catalog["image_pipelines"] = image_pipelines(client, &login).await?;
    }
    let format = crate::array(&catalog["formats"])?
      .iter()
      .find(|f| f["extension"] == ext)
      .ok_or_else(|| anyhow!(Rejected(415)))?;
    let process = validate_for(&options["process_config"], &base, &catalog, Some(format))?;
    if format["kind"] == "audio" {
      crate::web_import::validate_audio_file(
        &catalog,
        &process["asr_config"]["model_id"],
        &ext,
        size,
      )?;
    }
    let tags = validate_tags(client, &target.key, &target.base, &options["tag_ids"]).await?;
    form = form.text("process_config", process.to_string());
    if !tags.is_empty() {
      form = form.text("tag_ids", tags.join(","));
    }
  }
  if let Some(folder) = payload["relative_path"].as_str() {
    require(valid_folder_path(folder), 400)?;
    form = form.text("fileName", format!("{folder}/{name}"));
  }
  let response = client
    .http
    .post(format!(
      "{}knowledge-bases/{}/knowledge/file",
      client.base, target.base
    ))
    .headers(client.api_headers(&target.key)?)
    .multipart(form)
    .send()
    .await
    .map_err(|_| anyhow!("knowledge upstream unavailable"))?;
  let entry = Client::decode_response(response).await?;
  ensure!(
    entry["data"]["knowledge_base_id"] == target.base,
    "upload base mismatch"
  );
  Ok(json!({"document_id":text(&entry["data"], "id")?}))
}

const MAX_FOLDER_ARCHIVE: u64 = 200 * 1024 * 1024;

pub struct FolderUpload(Target);

impl FolderUpload {
  pub async fn authorize(pool: &PgPool, session: &Session, payload: &Value) -> Result<Self> {
    Ok(Self(target(pool, session, payload).await?))
  }

  pub async fn send(
    self,
    client: &Client,
    manifest: Value,
    archive: tokio::fs::File,
    size: u64,
  ) -> Result<Value> {
    let target = self.0;
    require(size > 0, 400)?;
    require(size <= MAX_FOLDER_ARCHIVE, 413)?;
    uuid(&manifest, "request_id")?;
    let name = manifest["name"]
      .as_str()
      .ok_or_else(|| anyhow!(Rejected(400)))?;
    require(
      name.len() <= 128 && name.trim() == name && !name.contains('/') && valid_folder_path(name),
      400,
    )?;
    let entries = manifest["entries"]
      .as_array()
      .ok_or_else(|| anyhow!(Rejected(400)))?;
    require(entries.len() <= 1000, 413)?;
    let labels = manifest["tag_ids"]
      .as_array()
      .ok_or_else(|| anyhow!(Rejected(400)))?;
    require(labels.len() <= 100, 400)?;
    if !labels.is_empty() {
      let tags = crate::web_import::tags(client, &target.key, &target.base).await?;
      require(
        labels
          .iter()
          .all(|id| id.is_string() && tags.iter().any(|tag| tag["id"] == *id)),
        400,
      )?;
    }
    let archive = multipart::Part::stream_with_length(reqwest::Body::from(archive), size)
      .file_name("folder.zip")
      .mime_str("application/zip")?;
    let response = client
      .http
      .post(format!(
        "{}knowledge-bases/{}/folder-imports",
        client.base, target.base
      ))
      .headers(client.api_headers(&target.key)?)
      .timeout(std::time::Duration::from_secs(300))
      .multipart(
        multipart::Form::new()
          .text("manifest", manifest.to_string())
          .part("archive", archive),
      )
      .send()
      .await
      .map_err(|_| anyhow!("knowledge folder upload upstream unavailable"))?;
    let result = Client::decode_response(response).await?;
    folder_import_result(result, &target)
  }
}

fn folder_import_result(result: Value, target: &Target) -> Result<Value> {
  let mut folder = result["data"].clone();
  map_folder_base(&mut folder, target)?;
  Ok(folder)
}

fn map_folder_base(folder: &mut Value, target: &Target) -> Result<()> {
  ensure!(
    folder["knowledge_base_id"] == target.base,
    "folder import base mismatch"
  );
  folder["knowledge_base_id"] = Value::String(target.client_base.clone());
  Ok(())
}

fn folder_import_list(mut result: Value, target: &Target) -> Result<Value> {
  let folders = result
    .get_mut("data")
    .and_then(Value::as_array_mut)
    .ok_or_else(|| anyhow!("invalid folder import list"))?;
  for folder in folders.iter_mut() {
    map_folder_base(folder, target)?;
  }
  Ok(json!({"folders":folders}))
}

pub(crate) async fn folder_imports(
  pool: &PgPool,
  client: &Client,
  session: &Session,
  action: &str,
  payload: &Value,
) -> Result<Value> {
  let (target, _) = target_state(pool, session, payload, action != "folder_imports").await?;
  let path = format!("knowledge-bases/{}/folder-imports", target.base);
  match action {
    "folder_import_options" => {
      Ok(json!({"tags":crate::web_import::tags(client, &target.key, &target.base).await?}))
    },
    "folder_imports" => {
      let result = client
        .weknora(&target.key, &path, Method::GET, None)
        .await?;
      folder_import_list(result, &target)
    },
    "retry_folder_import" => {
      let folder = uuid(payload, "folder_id")?;
      let result = client
        .weknora(
          &target.key,
          &format!("{path}/{folder}/retry"),
          Method::POST,
          None,
        )
        .await?;
      folder_import_result(result, &target)
    },
    _ => unreachable!(),
  }
}

fn valid_folder_path(path: &str) -> bool {
  !path.is_empty()
    && path.len() <= 1024
    && path.split('/').all(|part| {
      !matches!(part, "" | "." | "..")
        && !part.contains(['\\', ':'])
        && !part.chars().any(char::is_control)
    })
}

pub(crate) fn note_id(entry: &Value) -> Option<Uuid> {
  Uuid::parse_str(entry["channel"].as_str()?.strip_prefix(NOTE_CHANNEL)?).ok()
}

pub(crate) fn authored_in_editor(entry: &Value) -> bool {
  entry["type"] == "manual"
    && entry["channel"]
      .as_str()
      .and_then(|channel| channel.strip_prefix(MANUAL_CHANNEL))
      .is_some_and(|id| Uuid::parse_str(id).is_ok())
}

pub(crate) fn editable_manual(entry: &Value) -> bool {
  entry["type"] == "manual"
    && entry["parse_status"] != "deleting"
    && note_id(entry).is_none()
    && !managed(entry["channel"].as_str().unwrap_or(""))
}

fn uploaded_markdown(entry: &Value) -> bool {
  entry["type"] == "file"
    && entry["parse_status"] != "deleting"
    && matches!(entry["channel"].as_str(), None | Some("" | "web" | "api"))
    && entry["source"].as_str().unwrap_or_default().is_empty()
    && entry["metadata"]["datasource_id"]
      .as_str()
      .unwrap_or_default()
      .is_empty()
    && entry["file_path"].as_str().is_some_and(|p| !p.is_empty())
    && entry["file_hash"].as_str().is_some_and(|s| !s.is_empty())
    && entry["file_type"]
      .as_str()
      .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
    && entry["file_name"]
      .as_str()
      .is_some_and(|name| name.to_ascii_lowercase().ends_with(".md"))
}

pub(crate) fn editable_document(entry: &Value) -> bool {
  editable_manual(entry) || uploaded_markdown(entry)
}

pub(crate) async fn create_manual(
  client: &Client,
  key: &str,
  base: &str,
  payload: &Value,
) -> Result<Value> {
  let result = client
    .weknora(
      key,
      &format!("knowledge-bases/{base}/knowledge/manual"),
      Method::POST,
      Some(payload),
    )
    .await?;
  ensure!(
    result["data"]["knowledge_base_id"] == base,
    "manual base mismatch"
  );
  Ok(result["data"].clone())
}

fn can_import_note(view: &Value, target: &Target) -> bool {
  view["view_id"] != target.workspace
    && view["is_space"] != true
    && view["layout"].as_i64() == Some(0)
    && (target.private || view["is_private"] == false)
}

fn selected_note(notes: &[(Value, String)], id: Uuid) -> Result<&Value> {
  let id = id.to_string();
  notes
    .iter()
    .find(|(view, _)| view["view_id"] == id)
    .map(|(view, _)| view)
    .ok_or_else(|| anyhow!(Rejected(403)))
}

fn validate_note_source(payload: &Value, workspace: Uuid) -> Result<()> {
  if payload.get("source_workspace_id").is_some() {
    require(uuid(payload, "source_workspace_id")? == workspace, 400)?;
  }
  Ok(())
}

pub(crate) async fn execute(
  pool: &PgPool,
  client: &Client,
  session: &Session,
  token: &str,
  action: &str,
  payload: &Value,
) -> Result<Value> {
  if matches!(action, "note_import_options" | "import_notes") {
    validate_note_source(payload, uuid(payload, "workspace_id")?)?;
  }
  let target = target(pool, session, payload).await?;
  match action {
    "note_import_options" | "import_notes" => {
      let notes = client.views(token, &target.workspace).await?;
      let notes: Vec<_> = notes
        .into_iter()
        .filter(|(view, _)| can_import_note(view, &target))
        .collect();
      if action == "note_import_options" {
        let mut entries: Vec<_> = notes
          .iter()
          .map(|(view, path)| {
            json!({
              "id": view["view_id"],
              "title": view["name"],
              "path": path,
              "is_private": view["is_private"],
              "space_name": view["space_name"],
            })
          })
          .collect();
        entries.sort_by(|a, b| a["path"].as_str().cmp(&b["path"].as_str()));
        return Ok(json!({"notes":entries}));
      }
      import_notes(pool, client, token, &target, &notes, payload).await
    },
    "manual_edit" => {
      let id = uuid(payload, "document_id")?;
      let entry = editable_entry(client, &target, id).await?;
      if entry["type"] == "file" {
        let content = markdown_source(client, &target, id, &entry).await?;
        return Ok(json!({
          "title":entry["file_name"], "content":content, "revision":revision(&entry),
          "uploaded_markdown":true,
        }));
      }
      Ok(json!({
        "title":entry["title"],"content":entry["metadata"]["content"],"revision":revision(&entry),
      }))
    },
    "save_manual" => save_manual(pool, client, session.uid, &target, payload).await,
    _ => Err(anyhow!(Rejected(404))),
  }
}

async fn edit_lock(pool: &PgPool, key: &str) -> Result<Transaction<'static, Postgres>> {
  let mut transaction = pool.begin().await?;
  sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
    .bind(key)
    .execute(&mut *transaction)
    .await?;
  Ok(transaction)
}

async fn editable_entry(client: &Client, target: &Target, id: Uuid) -> Result<Value> {
  let response = client
    .weknora(&target.key, &format!("knowledge/{id}"), Method::GET, None)
    .await?;
  let entry = &response["data"];
  require(
    entry["id"] == id.to_string() && entry["knowledge_base_id"] == target.base,
    403,
  )?;
  require(editable_document(entry), 403)?;
  Ok(entry.clone())
}

async fn markdown_source(
  client: &Client,
  target: &Target,
  id: Uuid,
  entry: &Value,
) -> Result<String> {
  const BYTE_LIMIT: usize = MAX_MARKDOWN * 4;
  let size = entry["file_size"].as_u64();
  require(size.is_none_or(|n| n <= BYTE_LIMIT as u64), 413)?;
  let mut response = client
    .http
    .get(format!("{}knowledge/{id}/download", client.base))
    .headers(client.api_headers(&target.key)?)
    .send()
    .await?;
  ensure!(
    response.status() == reqwest::StatusCode::OK,
    "Markdown source unavailable"
  );
  let mut bytes = Vec::new();
  while let Some(chunk) = response.chunk().await? {
    require(bytes.len() + chunk.len() <= BYTE_LIMIT, 413)?;
    bytes.extend_from_slice(&chunk);
  }
  ensure!(
    size.is_none_or(|n| n == bytes.len() as u64),
    "incomplete Markdown source"
  );
  let content = String::from_utf8(bytes).map_err(|_| anyhow!(Rejected(415)))?;
  require(!content.contains('\0'), 415)?;
  require(content.chars().count() <= MAX_MARKDOWN, 413)?;
  Ok(content)
}

pub(crate) fn revision(entry: &Value) -> String {
  if entry["type"] == "file" {
    let source = json!([
      entry["id"],
      entry["file_name"],
      entry["file_hash"],
      entry["file_path"]
    ]);
    return format!("{:x}", Sha256::digest(source.to_string()));
  }
  let data = json!([
    entry["title"],
    entry["metadata"]["content"],
    entry["metadata"]["status"],
    entry["metadata"]["version"]
  ]);
  format!("{:x}", Sha256::digest(data.to_string()))
}

async fn save_manual(
  pool: &PgPool,
  client: &Client,
  user: Uuid,
  target: &Target,
  payload: &Value,
) -> Result<Value> {
  let title = payload["title"].as_str().unwrap_or_default().trim();
  let content = payload["content"].as_str().unwrap_or_default();
  let state = payload["status"].as_str();
  require(
    matches!(state, Some("draft" | "publish")) && !content.trim().is_empty(),
    400,
  )?;
  require(content.chars().count() <= MAX_MARKDOWN, 413)?;
  if payload["uploaded_markdown"] == true {
    require(state == Some("publish") && !content.contains('\0'), 400)?;
    let id = uuid(payload, "document_id")?;
    let transaction = edit_lock(pool, &format!("weknora:manual:{id}")).await?;
    let entry = editable_entry(client, target, id).await?;
    require(uploaded_markdown(&entry), 403)?;
    require(payload["revision"] == revision(&entry), 409)?;
    replace_markdown(client, target, id, &entry, content).await?;
    transaction.commit().await?;
    return Ok(json!({"document_id":id}));
  }
  require(
    (1..=100).contains(&title.chars().count()) && !title.chars().any(char::is_control),
    400,
  )?;
  let mut body = json!({"title":title,"content":content,"status":state});
  if payload["document_id"].is_null() {
    let request_id = uuid(payload, "request_id")?;
    let input = format!("{request_id}:{body}");
    let id = Uuid::new_v5(&user, input.as_bytes());
    let channel = format!("{MANUAL_CHANNEL}{id}");
    let transaction =
      edit_lock(pool, &format!("weknora:manual-create:{}:{id}", target.base)).await?;
    let existing = client
      .weknora(
        &target.key,
        &format!(
          "knowledge-bases/{}/knowledge?source={channel}&page_size=10",
          target.base
        ),
        Method::GET,
        None,
      )
      .await?;
    for entry in crate::optional_array(&existing["data"])? {
      if entry["channel"] == channel
        && entry["knowledge_base_id"] == target.base
        && editable_manual(entry)
      {
        transaction.commit().await?;
        return Ok(json!({"document_id":text(entry, "id")?}));
      }
    }
    body["channel"] = json!(channel);
    let entry = create_manual(client, &target.key, &target.base, &body).await?;
    transaction.commit().await?;
    return Ok(json!({"document_id":text(&entry, "id")?}));
  }
  let id = uuid(payload, "document_id")?;
  let transaction = edit_lock(pool, &format!("weknora:manual:{id}")).await?;
  let entry = editable_entry(client, target, id).await?;
  require(editable_manual(&entry), 403)?;
  require(payload["revision"] == revision(&entry), 409)?;
  update_manual(client, target, &id.to_string(), &body).await?;
  transaction.commit().await?;
  Ok(json!({"document_id":id}))
}

async fn replace_markdown(
  client: &Client,
  target: &Target,
  id: Uuid,
  entry: &Value,
  content: &str,
) -> Result<()> {
  let file = multipart::Part::bytes(content.as_bytes().to_vec()).file_name("document.md");
  let form = multipart::Form::new()
    .text("kb_id", target.base.clone())
    .text("expected_hash", text(entry, "file_hash")?.to_owned())
    .part("file", file);
  let response = client
    .http
    .put(format!("{}knowledge/{id}/markdown", client.base))
    .headers(client.api_headers(&target.key)?)
    .multipart(form)
    .send()
    .await?;
  let result = Client::decode_response(response).await?;
  ensure!(
    result["data"]["id"] == id.to_string() && result["data"]["knowledge_base_id"] == target.base,
    "Markdown replacement mismatch"
  );
  Ok(())
}

async fn update_manual(client: &Client, target: &Target, id: &str, payload: &Value) -> Result<()> {
  let result = client
    .weknora(
      &target.key,
      &format!("knowledge/manual/{id}"),
      Method::PUT,
      Some(payload),
    )
    .await?;
  ensure!(
    result["data"]["id"] == id && result["data"]["knowledge_base_id"] == target.base,
    "manual update mismatch"
  );
  Ok(())
}

fn existing_note<'a>(entries: &'a [Value], target: &Target, id: Uuid) -> Option<&'a Value> {
  let candidates = entries.iter().filter(|entry| {
    entry["knowledge_base_id"] == target.base
      && entry["type"] == "manual"
      && entry["parse_status"] != "deleting"
  });
  if let Some(entry) = candidates.clone().find(|entry| note_id(entry) == Some(id)) {
    return Some(entry);
  }
  // Legacy channels encode the document and part number. Never overwrite one
  // part of a split archive with the entire document.
  let channel = |part: usize| {
    let identity = format!("{}/document/{id}/{part}", target.workspace);
    format!("pn:{:x}", Sha256::digest(identity.as_bytes()))[..43].to_owned()
  };
  let first = channel(0);
  let second = channel(1);
  let mut legacy =
    candidates.filter(|entry| entry["channel"] == first || entry["channel"] == second);
  let entry = legacy.next()?;
  (entry["channel"] == first && legacy.next().is_none()).then_some(entry)
}

async fn import_notes(
  pool: &PgPool,
  client: &Client,
  token: &str,
  target: &Target,
  notes: &[(Value, String)],
  payload: &Value,
) -> Result<Value> {
  let ids = payload["note_ids"]
    .as_array()
    .ok_or_else(|| anyhow!(Rejected(400)))?;
  require((1..=20).contains(&ids.len()), 400)?;
  let ids = ids
    .iter()
    .map(|id| {
      id.as_str()
        .and_then(|s| Uuid::parse_str(s).ok())
        .ok_or_else(|| anyhow!(Rejected(400)))
    })
    .collect::<Result<Vec<_>>>()?;
  require(ids.iter().collect::<HashSet<_>>().len() == ids.len(), 400)?;
  // Separate imports for the same base share a lock so a retry can find a
  // WeKnora entry created by an earlier request whose response was lost.
  let transaction = edit_lock(pool, &format!("weknora:note:{}", target.base)).await?;
  let entries = client.entries(&target.key, &target.base).await?;
  let mut results = Vec::with_capacity(ids.len());
  for id in ids {
    let result = async {
      let view = selected_note(notes, id)?;
      let doc = client
        .cloud(
          token,
          &format!(
            "workspace/v1/{}/collab/{id}/json?collab_type=0",
            target.workspace
          ),
        )
        .await?;
      let markdown = crate::notes::document_markdown(&doc["collab"]["document"])?;
      require(!markdown.trim().is_empty(), 400)?;
      require(markdown.chars().count() <= MAX_MARKDOWN, 413)?;
      let title: String = text(view, "name")?
        .chars()
        .filter(|c| !c.is_control())
        .take(100)
        .collect();
      let title = if title.trim().is_empty() {
        "未命名笔记"
      } else {
        title.trim()
      };
      let mut body = json!({"title":title,"content":markdown,"status":"publish",
        "channel":format!("{NOTE_CHANNEL}{id}")});
      if let Some(entry) = existing_note(&entries, target, id) {
        if managed(entry["channel"].as_str().unwrap_or("")) {
          // PUT keeps the old channel. Preserve its source link for permission checks.
          let old = entry["metadata"]["content"].as_str().unwrap_or("");
          let mut parts = old.splitn(4, "\n\n");
          let header = parts.by_ref().take(3).collect::<Vec<_>>().join("\n\n");
          let selected = HashSet::from([id.to_string()]);
          require(
            parts.next().is_some()
              && crate::source_url(&header, &target.workspace, &selected)
                .is_some_and(|url| !url.is_empty()),
            403,
          )?;
          let content = format!("{header}\n\n{markdown}");
          require(content.chars().count() <= MAX_MARKDOWN, 413)?;
          body["content"] = json!(content);
          body["channel"] = entry["channel"].clone();
        }
        if entry["title"] == body["title"]
          && entry["metadata"]["content"] == body["content"]
          && !matches!(entry["parse_status"].as_str(), Some("failed" | "draft"))
        {
          return Ok("unchanged");
        }
        let document_id = uuid(entry, "id")?.to_string();
        update_manual(client, target, &document_id, &body).await?;
        return Ok("updated");
      }
      create_manual(client, &target.key, &target.base, &body).await?;
      Ok("created")
    }
    .await;
    results.push(match result {
      Ok(outcome) => json!({"id":id,"outcome":outcome}),
      Err(error) => {
        let status = status(&error);
        tracing::warn!(workspace = %target.workspace, note_id = %id, status, %error, "knowledge note import failed");
        json!({"id":id,"error":status})
      },
    });
  }
  transaction.commit().await?;
  Ok(json!({"results":results}))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn note_import_rejects_a_different_or_invalid_source_workspace() {
    let workspace = Uuid::new_v4();
    assert!(validate_note_source(&json!({}), workspace).is_ok());
    assert!(validate_note_source(&json!({"source_workspace_id": workspace}), workspace).is_ok());
    for source in [json!(Uuid::new_v4()), json!(null), json!("invalid")] {
      let error =
        validate_note_source(&json!({"source_workspace_id": source}), workspace).unwrap_err();
      assert_eq!(status(&error), 400);
    }
  }

  #[test]
  fn note_import_rejects_ids_outside_the_filtered_workspace_folder() {
    let root = Uuid::new_v4();
    let public = Uuid::new_v4();
    let private = Uuid::new_v4();
    let mut target = Target {
      workspace: root.to_string(),
      client_base: root.to_string(),
      base: "base".into(),
      key: String::new(),
      private: false,
    };
    let folder = [
      json!({"view_id":root,"layout":0,"is_private":false}),
      json!({"view_id":public,"layout":0,"is_private":false}),
      json!({"view_id":private,"layout":0,"is_private":true}),
      json!({"view_id":Uuid::new_v4(),"layout":0,"is_space":true,"is_private":false}),
      json!({"view_id":Uuid::new_v4(),"layout":1,"is_private":false}),
    ];
    let notes: Vec<_> = folder
      .iter()
      .filter(|view| can_import_note(view, &target))
      .map(|view| (view.clone(), String::new()))
      .collect();
    assert_eq!(notes.len(), 1);
    assert!(selected_note(&notes, public).is_ok());
    for disallowed in [root, private, Uuid::new_v4()] {
      assert_eq!(status(&selected_note(&notes, disallowed).unwrap_err()), 403);
    }
    target.private = true;
    assert!(can_import_note(&folder[2], &target));
  }

  #[tokio::test]
  async fn folder_upload_forwards_one_archive_to_the_target_library() {
    let base = Uuid::new_v4().to_string();
    let request = Uuid::new_v4();
    let (client, server, recorded) = crate::tests::mock_recorded(vec![(
      format!("POST /api/v1/knowledge-bases/{base}/folder-imports "),
      200,
      json!({"success":true,"data":{"knowledge_base_id":base,"id":request,"status":"queued"}}),
    )]);
    let target = FolderUpload(Target {
      workspace: Uuid::new_v4().to_string(),
      client_base: base.clone(),
      base,
      key: "test-key".into(),
      private: false,
    });
    let lock = std::env::temp_dir().join(format!("ponynotes-folder-test-{request}.zip"));
    tokio::fs::write(&lock, b"archive").await.unwrap();
    let archive = tokio::fs::File::open(&lock).await.unwrap();
    let result = target
      .send(
        &client,
        json!({"request_id":request,"name":"Empty","tag_ids":[],"entries":[]}),
        archive,
        7,
      )
      .await;
    tokio::fs::remove_file(&lock).await.unwrap();
    assert_eq!(result.unwrap()["status"], "queued");
    server.join().unwrap();
    let requests = recorded.lock().unwrap();
    assert_eq!(requests.len(), 1);
    let body = requests[0].1["raw_body"].as_str().unwrap();
    assert!(body.contains("name=\"manifest\"") && body.contains("name=\"archive\""));
  }

  #[test]
  fn folder_paths_are_relative() {
    assert!(valid_folder_path("资料/2026"));
    for path in [
      "",
      "/docs",
      "../docs",
      "docs/./hidden",
      "docs//notes",
      "C:/docs",
      "a\\b",
    ] {
      assert!(!valid_folder_path(path), "{path}");
    }
  }

  #[test]
  fn imported_notes_retain_source_document_permissions() {
    let id = Uuid::new_v4();
    let entry = json!({"type":"manual","knowledge_base_id":"kb","title":"Note",
      "channel":format!("{NOTE_CHANNEL}{id}")});
    assert!(!editable_manual(&entry));
    assert!(
      crate::library::entry_source(&entry, "kb", "workspace", "user", &HashSet::new()).is_none()
    );
    let visible = HashSet::from([id.to_string()]);
    let source = crate::library::entry_source(&entry, "kb", "workspace", "user", &visible).unwrap();
    assert_eq!(
      source["url"],
      format!("ponynotes://open?viewId={id}&workspaceId=workspace")
    );
  }
}
