mod schedule;
pub(crate) use schedule::run;
pub(super) use schedule::{interval, remove_schedule, save_schedule, schedule_minutes};

use crate::biz::collab::utils::get_latest_collab_document;
use crate::biz::workspace::page_view::{
  is_private_root_page, move_page_to_trash, store_document_page, update_page_collab_data,
};
use crate::state::AppState;
use access_control::act::Action;

use anyhow::{ensure, Result};
use appflowy_collaborate::ws2::WorkspaceCollabInstanceCache;
use collab::core::collab::default_client_id;
use collab::preclude::Map;
use collab::util::MapExt;
use collab_document::{
  blocks::{BlockType, DocumentData},
  document::Document,
  importer::md_importer::MDImporter,
};
use collab_entity::CollabType;
use collab_rt_entity::user::RealtimeUser;
use database::collab::GetCollabOrigin;
use database_entity::dto::CollabParams;
use ponynotes_weknora::note_source::{
  confirmed_removals, WorkspaceNote, WorkspaceNoteSource, WORKSPACE_SYNC_SNAPSHOT,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::time::Duration;
use uuid::Uuid;

// Keep the stored key for pages already imported by the Feishu MVP.
const WORKSPACE_SYNC_REVISION: &str = "ponynotes_feishu_revision";

#[derive(Debug)]
enum NoteSyncConflict {
  InTrash,
  Moved,
  LocalEdit,
}

impl NoteSyncConflict {
  fn code(&self) -> &'static str {
    match self {
      Self::InTrash => "in_trash",
      Self::Moved => "moved",
      Self::LocalEdit => "local_edit",
    }
  }
}

impl std::fmt::Display for NoteSyncConflict {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.write_str(self.code())
  }
}

impl std::error::Error for NoteSyncConflict {}

fn save_failure_reason(error: &anyhow::Error) -> &'static str {
  error
    .downcast_ref::<NoteSyncConflict>()
    .map_or("save_failed", NoteSyncConflict::code)
}

pub(super) fn allowed(state: &AppState) -> bool {
  let access = &state.config.access_control;
  access.is_enabled
    && access.enable_collab_access_control
    && access.enable_workspace_access_control
    && access.enable_realtime_access_control
}

pub(super) async fn status(
  state: &AppState,
  uid: i64,
  workspace: Uuid,
  source: Uuid,
) -> Result<Value> {
  let result: Option<Value> = sqlx::query_scalar(
    "SELECT coalesce(result, CASE WHEN started_at > now() - interval '12 minutes' \
     THEN '{\"status\":\"running\"}'::jsonb ELSE '{\"status\":\"failed\"}'::jsonb END) \
     FROM af_weknora_note_sync WHERE workspace_id = $1 AND uid = $2 AND source_id = $3",
  )
  .bind(workspace)
  .bind(uid)
  .bind(source)
  .fetch_optional(&state.pg_pool)
  .await?;
  let mut result = result.unwrap_or_else(|| json!({"status":"idle"}));
  if let Some(id) = result["view_id"].as_str() {
    let folder = state.ws_server.get_folder(workspace).await?;
    if !is_private_root_page(&folder, uid, workspace, id) {
      result.as_object_mut().unwrap().remove("view_id");
    }
  }
  Ok(result)
}

pub(super) async fn start(
  state: &AppState,
  user: RealtimeUser,
  workspace: Uuid,
  source_id: Uuid,
  source: WorkspaceNoteSource,
) -> Result<Value> {
  let uid = user.uid;
  let run = Uuid::new_v4();
  let started = sqlx::query(
    "INSERT INTO af_weknora_note_sync (workspace_id, uid, source_id, run_id) VALUES ($1, $2, $3, $4) \
     ON CONFLICT (workspace_id, uid, source_id) DO UPDATE SET run_id = $4, result = NULL, started_at = now() \
     WHERE af_weknora_note_sync.result IS NOT NULL OR af_weknora_note_sync.started_at <= now() - interval '12 minutes'",
  ).bind(workspace).bind(uid).bind(source_id).bind(run).execute(&state.pg_pool).await?;
  if started.rows_affected() > 0 {
    let state = state.clone();
    actix_web::rt::spawn(async move {
      let mut result = match tokio::time::timeout(
        Duration::from_secs(600),
        sync(&state, user, workspace, source),
      )
      .await
      {
        Ok(Ok(result)) => result,
        Ok(Err(_)) => {
          tracing::warn!(%run, "note sync failed before pages could be saved");
          json!({"status":"failed"})
        },
        Err(_) => {
          tracing::warn!(%run, "note sync timed out");
          json!({"status":"failed"})
        },
      };
      result["finished_at"] = json!(chrono::Utc::now().to_rfc3339());
      if sqlx::query("UPDATE af_weknora_note_sync SET result = $2 WHERE run_id = $1")
        .bind(run)
        .bind(result)
        .execute(&state.pg_pool)
        .await
        .is_err()
      {
        tracing::warn!(%run, "could not save note sync result");
      }
    });
  }
  Ok(json!({"status":"running"}))
}

async fn sync(
  state: &AppState,
  user: RealtimeUser,
  workspace: Uuid,
  source: WorkspaceNoteSource,
) -> Result<Value> {
  let before = if source.sync_deletions() {
    source.notes().await?
  } else {
    Vec::new()
  };
  let native_deleted = source.refresh().await?;
  let notes = source.notes().await?;
  let removed = confirmed_removals(before, &notes, native_deleted);

  // ponytail: bound one manual run; use smaller selections for large sources.
  ensure!(notes.len() <= 100, "too many notes in one sync");
  let namespace = source.page_namespace(workspace, user.uid);
  let mut first_page = None;
  let mut saved = 0;
  let mut unchanged = 0;
  let mut issues = Vec::new();
  let issue = |note: &WorkspaceNote, reason: &str| {
    let title: String = note.title.chars().take(255).collect();
    json!({"title": title, "reason": reason})
  };
  let mut notes = notes.into_iter();
  while let Some(note) = notes.next() {
    if source.check_scope().await.is_err() {
      issues.extend(
        std::iter::once(note)
          .chain(notes)
          .map(|note| issue(&note, "scope_unavailable")),
      );
      break;
    }
    let Ok(markdown) = source.markdown(&note).await else {
      issues.push(issue(&note, "read_failed"));
      continue;
    };
    if source.check_scope().await.is_err() {
      issues.extend(
        std::iter::once(note)
          .chain(notes)
          .map(|note| issue(&note, "scope_unavailable")),
      );
      break;
    }
    let id = Uuid::new_v5(&namespace, note.external_id.as_bytes());
    match save_note(
      state,
      &user,
      workspace,
      id,
      &note,
      markdown,
      source.skip_existing(),
    )
    .await
    {
      Ok(written) => {
        first_page.get_or_insert(id);
        if written {
          saved += 1;
        } else {
          unchanged += 1;
        }
      },
      Err(error) => issues.push(issue(&note, save_failure_reason(&error))),
    }
  }
  let mut deleted = 0;
  if issues.is_empty() {
    for note in removed {
      if source.check_scope().await.is_err() {
        issues.push(issue(&note, "scope_unavailable"));
        break;
      }
      let id = Uuid::new_v5(&namespace, note.external_id.as_bytes());
      match trash_note(state, &user, workspace, id, &note.title).await {
        Ok(true) => deleted += 1,
        Ok(false) => (),
        Err(_) => issues.push(issue(&note, "trash_failed")),
      }
    }
  }
  let status = if issues.is_empty() {
    "success"
  } else if saved + unchanged + deleted == 0 {
    "failed"
  } else {
    "partial"
  };
  Ok(
    json!({"status":status, "saved":saved, "unchanged":unchanged, "failed":issues.len(), "issues":issues, "deleted":deleted, "view_id":first_page}),
  )
}

async fn trash_note(
  state: &AppState,
  user: &RealtimeUser,
  workspace: Uuid,
  id: Uuid,
  source_title: &str,
) -> Result<bool> {
  state
    .workspace_access_control
    .enforce_action(&user.uid, &workspace, Action::Write)
    .await?;
  let folder = state.ws_server.get_folder(workspace).await?;
  let view_id = id.to_string();
  if !is_private_root_page(&folder, user.uid, workspace, &view_id) {
    return Ok(false);
  }
  let Some(view) = folder.get_view(&view_id, user.uid) else {
    return Ok(false);
  };
  // Keep renamed notes and notes with nested pages; they may contain local work.
  if view.name.chars().ne(source_title.chars().take(255)) || !view.children.items.is_empty() {
    return Ok(false);
  }
  let document = get_latest_collab_document(
    &state.collab_storage,
    GetCollabOrigin::User { uid: user.uid },
    workspace,
    id,
  )
  .await?;
  let root = document.data.clone();
  let expected: Option<String> = root.get_with_txn(&document.transact(), WORKSPACE_SYNC_SNAPSHOT);
  if expected.as_deref() != Some(digest_data(&document.get_document_data()?)?.as_str()) {
    return Ok(false);
  }
  move_page_to_trash(state, user.clone(), workspace, &view_id).await?;
  Ok(true)
}

async fn save_note(
  state: &AppState,
  user: &RealtimeUser,
  workspace: Uuid,
  id: Uuid,
  note: &WorkspaceNote,
  markdown: String,
  skip_existing: bool,
) -> Result<bool> {
  state
    .workspace_access_control
    .enforce_action(&user.uid, &workspace, Action::Write)
    .await?;
  let folder = state.ws_server.get_folder(workspace).await?;
  let id_string = id.to_string();
  ensure!(
    !folder
      .get_all_trash_sections(user.uid)
      .iter()
      .any(|item| item.id == id_string),
    NoteSyncConflict::InTrash
  );
  let original = match &note.source_link {
    Some(link) => format!("{link}\n\n{markdown}"),
    None => markdown,
  };
  let revision = digest(&original);
  if folder.get_view(&id_string, user.uid).is_some() {
    ensure!(
      is_private_root_page(&folder, user.uid, workspace, &id_string),
      NoteSyncConflict::Moved
    );
    if skip_existing {
      return Ok(false);
    }
    let document = get_latest_collab_document(
      &state.collab_storage,
      GetCollabOrigin::User { uid: user.uid },
      workspace,
      id,
    )
    .await?;
    let Some(update) = refresh_document(document, id, original, revision)? else {
      return Ok(false);
    };
    update_page_collab_data(
      state,
      user.clone(),
      workspace,
      id,
      CollabType::Document,
      update,
    )
    .await?;
  } else {
    // ponytail: keep the native title after creation so sync cannot overwrite a local rename.
    let title: String = note.title.chars().take(255).collect();
    let mut document =
      Document::create(&id.to_string(), parse(id, original)?, default_client_id())?;
    let hash = digest_data(&document.get_document_data()?)?;
    let root = document.data.clone();
    {
      let mut txn = document.transact_mut();
      root.insert(&mut txn, WORKSPACE_SYNC_SNAPSHOT, hash);
      root.insert(&mut txn, WORKSPACE_SYNC_REVISION, revision);
    }
    let params = CollabParams {
      object_id: id,
      collab_type: CollabType::Document,
      updated_at: None,
      encoded_collab_v1: document.encode_collab()?.encode_to_bytes()?.into(),
    };
    store_document_page(
      state,
      user.clone(),
      workspace,
      &workspace,
      id,
      Some(&title),
      params,
      true,
    )
    .await?;
  }
  Ok(true)
}

fn refresh_document(
  document: Document,
  id: Uuid,
  markdown: String,
  revision: String,
) -> Result<Option<Vec<u8>>> {
  let (mut collab, mut body) = document.split();
  let root = collab.data.clone();
  let mut txn = collab.transact_mut();
  let previous: String = root
    .get_with_txn(&txn, WORKSPACE_SYNC_REVISION)
    .unwrap_or_default();
  if revision == previous {
    return Ok(None);
  }
  let expected: String = root
    .get_with_txn(&txn, WORKSPACE_SYNC_SNAPSHOT)
    .unwrap_or_default();
  ensure!(
    expected == digest_data(&body.get_document_data(&txn)?)?,
    NoteSyncConflict::LocalEdit
  );
  body.reset_with_data(&mut txn, Some(parse(id, markdown)?))?;
  let hash = digest_data(&body.get_document_data(&txn)?)?;
  root.insert(&mut txn, WORKSPACE_SYNC_SNAPSHOT, hash);
  root.insert(&mut txn, WORKSPACE_SYNC_REVISION, revision);
  Ok(Some(txn.encode_update_v1()))
}

fn digest(content: &str) -> String {
  format!("{:x}", Sha256::digest(content.as_bytes()))
}

fn digest_data(data: &DocumentData) -> Result<String> {
  let mut value = serde_json::to_value(data)?;
  if let Some(text_map) = value["meta"]
    .get_mut("text_map")
    .and_then(Value::as_object_mut)
  {
    // Text deltas are stored as JSON strings. Canonicalize their attributes as well.
    for delta in text_map.values_mut() {
      if let Some(text) = delta.as_str() {
        *delta = serde_json::from_str(text)?;
      }
    }
  }
  value.sort_all_objects();
  Ok(digest(&value.to_string()))
}

fn parse(id: Uuid, markdown: String) -> Result<DocumentData> {
  let mut data = MDImporter::new(None).import(&id.to_string(), markdown)?;
  for block in data
    .blocks
    .values_mut()
    .filter(|block| block.ty == BlockType::Image.to_string())
  {
    // ponytail: inline and remote images are left at the source until blob import is supported.
    block.ty = BlockType::Paragraph.to_string();
    block.data.clear();
  }
  if let Some(text_map) = &mut data.meta.text_map {
    for delta in text_map.values_mut() {
      let mut entries: Vec<Value> = serde_json::from_str(delta)?;
      for entry in &mut entries {
        if let Some(attributes) = entry.get_mut("attributes").and_then(Value::as_object_mut) {
          if attributes.get("href").is_some_and(|link| {
            !link
              .as_str()
              .and_then(|url| reqwest::Url::parse(url).ok())
              .is_some_and(|url| matches!(url.scheme(), "http" | "https" | "mailto"))
          }) {
            attributes.remove("href");
          }
        }
      }
      *delta = serde_json::to_string(&entries)?;
    }
  }
  Ok(data)
}

#[cfg(test)]
mod tests {
  use super::*;
  use collab::preclude::{updates::decoder::Decode, Update};
  use collab_folder::CollabOrigin;

  #[test]
  fn repeated_sync_updates_the_same_collab_and_rejects_local_edits() {
    let id = Uuid::new_v4();
    let original = "# Original\n\n[**Read more**](https://example.com)";
    let mut document = Document::create(
      &id.to_string(),
      parse(id, original.into()).unwrap(),
      default_client_id(),
    )
    .unwrap();
    let hash = digest_data(&document.get_document_data().unwrap()).unwrap();
    let root = document.data.clone();
    {
      let mut txn = document.transact_mut();
      root.insert(&mut txn, WORKSPACE_SYNC_SNAPSHOT, hash);
      root.insert(&mut txn, WORKSPACE_SYNC_REVISION, digest(original));
    }
    let snapshot = document.encode_collab().unwrap();
    let open = || {
      Document::open_with_options(
        CollabOrigin::Empty,
        snapshot.clone().into(),
        &id.to_string(),
        default_client_id(),
      )
      .unwrap()
    };
    assert!(open().paragraphs().join(" ").contains("Read more"));
    let (collab, _) = open().split();
    assert!(collab.to_json_value()[WORKSPACE_SYNC_SNAPSHOT].is_string());
    assert!(
      refresh_document(open(), id, original.into(), digest(original))
        .unwrap()
        .is_none()
    );
    let changed = "# Changed\n\n[Unsafe](javascript:alert%281%29)";
    let update = refresh_document(open(), id, changed.into(), digest(changed))
      .unwrap()
      .unwrap();
    let mut replica = open();
    replica
      .transact_mut()
      .apply_update(Update::decode_v1(&update).unwrap())
      .unwrap();
    assert!(replica.paragraphs().join(" ").contains("Changed"));
    assert!(!replica.paragraphs().join(" ").contains("Original"));
    assert!(replica.paragraphs().join(" ").contains("Unsafe"));
    assert!(!replica.to_markdown_text().join(" ").contains("javascript:"));
    assert!(
      refresh_document(replica, id, changed.into(), digest(changed))
        .unwrap()
        .is_none()
    );
    let mut edited = open();
    let first = edited
      .get_document_data()
      .unwrap()
      .blocks
      .values()
      .find(|block| block.parent == id.to_string())
      .unwrap()
      .id
      .clone();
    edited.delete_block(&first).unwrap();
    assert!(
      refresh_document(edited, id, original.into(), digest(original))
        .unwrap()
        .is_none()
    );
    let mut edited = open();
    edited.delete_block(&first).unwrap();
    let error = refresh_document(edited, id, changed.into(), digest(changed)).unwrap_err();
    assert_eq!(save_failure_reason(&error), "local_edit");
  }
}
