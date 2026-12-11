mod additions;
mod schedule;
mod toggles;
pub(crate) use schedule::run;
pub(super) use schedule::{interval, remove_schedule, save_schedule, schedule_minutes};

use crate::biz::collab::utils::get_latest_collab_document;
use crate::biz::workspace::page_view::{
  ensure_sync_source_space, is_owned_private_page, is_synced_private_page, move_page_to_trash,
  place_synced_private_page, store_document_page, update_page_collab_data, DocumentPlacement,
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
use std::collections::HashMap;
use std::time::Duration;
use uuid::Uuid;

// Keep the stored key for pages already imported by the Feishu MVP.
const WORKSPACE_SYNC_REVISION: &str = "ponynotes_feishu_revision";
const NOTION_SOURCE_BLOCKS: &str = "ponynotes_notion_source_blocks";

#[derive(Debug)]
enum NoteSyncConflict {
  InTrash,
  Moved,
  LocalEdit,
  ParentUnavailable,
}

impl NoteSyncConflict {
  fn code(&self) -> &'static str {
    match self {
      Self::InTrash => "in_trash",
      Self::Moved => "moved",
      Self::LocalEdit => "local_edit",
      Self::ParentUnavailable => "parent_unavailable",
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
    if !is_owned_private_page(&folder, uid, workspace, id) {
      result.as_object_mut().unwrap().remove("view_id");
    }
  }
  Ok(result)
}

pub(super) async fn start(
  state: &AppState,
  user: RealtimeUser,
  source: WorkspaceNoteSource,
) -> Result<Value> {
  let workspace = source.workspace_id();
  let source_id = source.source_id();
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
      let mut result =
        match tokio::time::timeout(Duration::from_secs(600), sync(&state, user, source)).await {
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

async fn sync(state: &AppState, user: RealtimeUser, source: WorkspaceNoteSource) -> Result<Value> {
  let workspace = source.workspace_id();
  state
    .workspace_access_control
    .enforce_action(&user.uid, &workspace, Action::Write)
    .await?;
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
  let mut first_page = None;
  let mut saved = 0;
  let mut unchanged = 0;
  let mut issues = Vec::new();
  let issue = |note: &WorkspaceNote, reason: &str| {
    let title: String = note.title.chars().take(255).collect();
    json!({"title": title, "reason": reason})
  };
  let hierarchy = if source.is_notion() && !notes.is_empty() {
    Some(source.notion_hierarchy().await?)
  } else {
    None
  };
  let mut planned: Vec<_> = notes
    .into_iter()
    .map(|note| {
      let position = match &hierarchy {
        Some(tree) => tree.position(&note.external_id),
        None => Some((0, None)),
      };
      (note, position)
    })
    .collect();
  planned.sort_by_key(|(_, position)| position.map_or(usize::MAX, |(depth, _)| depth));
  // Child IDs stay unchanged; only the destination of source roots changes.
  let space = source.destination_space_id(user.uid);
  if planned.iter().any(|(_, position)| position.is_some()) {
    source.check_scope().await?;
    state
      .workspace_access_control
      .enforce_action(&user.uid, &workspace, Action::Write)
      .await?;
    ensure_sync_source_space(state, user.clone(), workspace, space, source.name()).await?;
  }
  let mut placed = HashMap::new();
  let mut notes = planned.into_iter();
  while let Some((note, position)) = notes.next() {
    if source.check_scope().await.is_err() {
      issues.extend(
        std::iter::once(note)
          .chain(notes.map(|(note, _)| note))
          .map(|note| issue(&note, "scope_unavailable")),
      );
      break;
    }
    let parent = position.and_then(|(_, parent)| match parent {
      None => Some(space),
      Some(parent) => placed.get(&parent).copied(),
    });
    let Some(parent) = parent else {
      issues.push(issue(&note, NoteSyncConflict::ParentUnavailable.code()));
      continue;
    };
    let Ok(markdown) = source.markdown(&note).await else {
      issues.push(issue(&note, "read_failed"));
      continue;
    };
    if source.check_scope().await.is_err() {
      issues.extend(
        std::iter::once(note)
          .chain(notes.map(|(note, _)| note))
          .map(|note| issue(&note, "scope_unavailable")),
      );
      break;
    }
    let id = source.document_id(user.uid, &note.external_id);
    match save_note(state, &user, id, parent, &note, markdown, &source).await {
      Ok(written) => {
        if let Ok(external_id) = Uuid::parse_str(&note.external_id) {
          placed.insert(external_id, id);
        }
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
      let id = source.document_id(user.uid, &note.external_id);
      match trash_note(state, &user, workspace, space, id, &note.title).await {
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
  space: Uuid,
  id: Uuid,
  source_title: &str,
) -> Result<bool> {
  state
    .workspace_access_control
    .enforce_action(&user.uid, &workspace, Action::Write)
    .await?;
  let folder = state.ws_server.get_folder(workspace).await?;
  let view_id = id.to_string();
  if !is_synced_private_page(&folder, user.uid, workspace, space, &view_id) {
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
  id: Uuid,
  parent: Uuid,
  note: &WorkspaceNote,
  markdown: String,
  source: &WorkspaceNoteSource,
) -> Result<bool> {
  let workspace = source.workspace_id();
  let space = source.destination_space_id(user.uid);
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
    let notion = source.is_notion();
    ensure!(
      is_synced_private_page(&folder, user.uid, workspace, space, &id_string),
      NoteSyncConflict::Moved
    );
    let document = get_latest_collab_document(
      &state.collab_storage,
      GetCollabOrigin::User { uid: user.uid },
      workspace,
      id,
    )
    .await?;
    let snapshot: Option<String> = document
      .data
      .get_with_txn(&document.transact(), WORKSPACE_SYNC_SNAPSHOT);
    ensure!(snapshot.is_some(), NoteSyncConflict::Moved);
    let moved =
      place_synced_private_page(state, user.clone(), workspace, space, id, parent).await?;
    if source.skip_existing() {
      return Ok(moved);
    }
    let Some(update) = refresh_document(document, id, original, revision, notion)? else {
      return Ok(moved);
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
    let data = document.get_document_data()?;
    let hash = digest_data(&data)?;
    let root = document.data.clone();
    {
      let mut txn = document.transact_mut();
      root.insert(&mut txn, WORKSPACE_SYNC_SNAPSHOT, hash);
      root.insert(&mut txn, WORKSPACE_SYNC_REVISION, revision);
      if source.is_notion() {
        root.insert(&mut txn, NOTION_SOURCE_BLOCKS, additions::snapshot(&data)?);
      }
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
      &parent,
      id,
      Some(&title),
      params,
      DocumentPlacement::Synced { space },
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
  merge_notion: bool,
) -> Result<Option<Vec<u8>>> {
  let (mut collab, mut body) = document.split();
  let root = collab.data.clone();
  let mut txn = collab.transact_mut();
  let previous: String = root
    .get_with_txn(&txn, WORKSPACE_SYNC_REVISION)
    .unwrap_or_default();
  let same_source = revision == previous;
  if same_source && !markdown.contains("<details") {
    return Ok(None);
  }
  let expected: Option<String> = root.get_with_txn(&txn, WORKSPACE_SYNC_SNAPSHOT);
  let current = body.get_document_data(&txn)?;
  let clean = expected.as_deref() == Some(digest_data(&current)?.as_str());
  let has_toggles = |data: &DocumentData| {
    data.blocks.values().any(|block| block.ty == BlockType::ToggleList.as_str())
  };
  if same_source && (!clean || has_toggles(&current)) {
    return Ok(None);
  }
  let incoming = parse(id, markdown)?;
  if same_source && !has_toggles(&incoming) {
    return Ok(None);
  }
  let source_blocks = if clean {
    body.reset_with_data(&mut txn, Some(incoming))?;
    let updated = body.get_document_data(&txn)?;
    root.insert(&mut txn, WORKSPACE_SYNC_SNAPSHOT, digest_data(&updated)?);
    if merge_notion {
      Some(additions::snapshot(&updated)?)
    } else {
      None
    }
  } else {
    ensure!(
      merge_notion && expected.is_some() && !previous.is_empty(),
      NoteSyncConflict::LocalEdit
    );
    let baseline: Option<String> = root.get_with_txn(&txn, NOTION_SOURCE_BLOCKS);
    // Normalize rich text the same way as the persisted document before comparing blocks.
    let incoming =
      Document::create(&id.to_string(), incoming, default_client_id())?.get_document_data()?;
    let source_blocks =
      additions::append(&body, &mut txn, &current, &incoming, baseline.as_deref())?;
    // Keep the clean snapshot unchanged: a later run must still protect local edits and deletion.
    Some(source_blocks)
  };
  if let Some(source_blocks) = source_blocks {
    root.insert(&mut txn, NOTION_SOURCE_BLOCKS, source_blocks);
  }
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
  let mut data = toggles::import(&id.to_string(), markdown)?;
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
  fn re_sync_upgrades_unchanged_legacy_toggles_and_preserves_local_edits() {
    let id = Uuid::new_v4();
    let markdown = "<details><summary>Links</summary>\n\n- Child\n\n</details>";
    let legacy = collab_document::importer::md_importer::MDImporter::new(None)
      .import(&id.to_string(), markdown.into())
      .unwrap();
    let mut note = Document::create(&id.to_string(), legacy, default_client_id()).unwrap();
    let snapshot = digest_data(&note.get_document_data().unwrap()).unwrap();
    let root = note.data.clone();
    {
      let mut txn = note.transact_mut();
      root.insert(&mut txn, WORKSPACE_SYNC_SNAPSHOT, snapshot);
      root.insert(&mut txn, WORKSPACE_SYNC_REVISION, digest(markdown));
    }
    let encoded = note.encode_collab().unwrap();
    let open = || {
      Document::open_with_options(
        CollabOrigin::Empty,
        encoded.clone().into(),
        &id.to_string(),
        default_client_id(),
      ).unwrap()
    };
    let mut edited = open();
    let data = edited.get_document_data().unwrap();
    edited.delete_block(&data.meta.children_map[&data.blocks[&data.page_id].children][0]).unwrap();
    assert!(refresh_document(edited, id, markdown.into(), digest(markdown), true).unwrap().is_none());
    let update = refresh_document(open(), id, markdown.into(), digest(markdown), true).unwrap().unwrap();
    note.transact_mut().apply_update(Update::decode_v1(&update).unwrap()).unwrap();
    assert!(note.get_document_data().unwrap().blocks.values().any(|block| block.ty == "toggle_list"));
    assert!(refresh_document(note, id, markdown.into(), digest(markdown), true).unwrap().is_none());
  }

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
      refresh_document(open(), id, original.into(), digest(original), false)
        .unwrap()
        .is_none()
    );
    let changed = "# Changed\n\n[Unsafe](javascript:alert%281%29)";
    let update = refresh_document(open(), id, changed.into(), digest(changed), false)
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
      refresh_document(replica, id, changed.into(), digest(changed), false)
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
      refresh_document(edited, id, original.into(), digest(original), false)
        .unwrap()
        .is_none()
    );
    let mut edited = open();
    edited.delete_block(&first).unwrap();
    let error = refresh_document(edited, id, changed.into(), digest(changed), false).unwrap_err();
    assert_eq!(save_failure_reason(&error), "local_edit");
  }

  #[test]
  fn notion_sync_adds_missing_blocks_without_overwriting_local_content() {
    let id = Uuid::new_v4();
    let id_string = id.to_string();
    let original = "Before\n\nAlready here";
    let mut document = Document::create(
      &id_string,
      parse(id, original.into()).unwrap(),
      default_client_id(),
    )
    .unwrap();
    let data = document.get_document_data().unwrap();
    let snapshot = digest_data(&data).unwrap();
    let root = document.data.clone();
    {
      let mut txn = document.transact_mut();
      root.insert(&mut txn, WORKSPACE_SYNC_SNAPSHOT, snapshot.clone());
      root.insert(&mut txn, WORKSPACE_SYNC_REVISION, digest(original));
    }
    // Simulate an older note without a source-block baseline and with a local paragraph.
    let (mut collab, body) = document.split();
    {
      let mut txn = collab.transact_mut();
      let local = parse(id, "Only in PonyNotes".into()).unwrap();
      additions::append(&body, &mut txn, &data, &local, None).unwrap();
    }
    let mut replica = Document::open(collab).unwrap();
    let apply = |replica: &mut Document, markdown: &str| {
      let editable = Document::open_with_options(
        CollabOrigin::Empty,
        replica.encode_collab().unwrap().into(),
        &id_string,
        default_client_id(),
      )
      .unwrap();
      if let Some(update) =
        refresh_document(editable, id, markdown.into(), digest(markdown), true).unwrap()
      {
        replica
          .transact_mut()
          .apply_update(Update::decode_v1(&update).unwrap())
          .unwrap();
        true
      } else {
        false
      }
    };

    let changed = "Before\n\nAlready here\n\nFrom **Notion**\n\n- Parent\n  - Child";
    assert!(apply(&mut replica, changed));
    assert!(!apply(&mut replica, changed));
    let markdown = replica.to_markdown_text().join("\n");
    assert!(markdown.contains("Only in PonyNotes"));
    assert!(markdown.contains("From **Notion**"));
    assert!(markdown.contains("Parent") && markdown.contains("Child"));
    assert_eq!(markdown.matches("Already here").count(), 1);

    let data = replica.get_document_data().unwrap();
    let texts = data.meta.text_map.as_ref().unwrap();
    let parent = data
      .blocks
      .values()
      .find(|block| {
        texts
          .get(block.external_id.as_ref().unwrap_or(&block.id))
          .is_some_and(|delta| delta.contains("Parent"))
      })
      .unwrap();
    assert_eq!(data.meta.children_map[&parent.children].len(), 1);
    let first = &data.meta.children_map[&data.blocks[&data.page_id].children][0];
    replica.delete_block(first).unwrap();
    let next = format!("{changed}\n\nAnother Notion paragraph");
    assert!(apply(&mut replica, &next));
    let markdown = replica.to_markdown_text().join("\n");
    assert!(!markdown.contains("Before"));
    assert!(markdown.contains("Another Notion paragraph"));
    assert_eq!(markdown.matches("From **Notion**").count(), 1);
    let stored: Option<String> = replica
      .data
      .get_with_txn(&replica.transact(), WORKSPACE_SYNC_SNAPSHOT);
    assert_eq!(stored, Some(snapshot));
  }
}
