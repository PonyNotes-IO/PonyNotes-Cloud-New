use appflowy_proto::Rid;
use collab::preclude::{
  Change, Collab, DeepObservable, EntryChange, Event, Map, MapExt, MapRef, PathSegment,
  Subscription,
};
use collab_document::document::DocumentBody;
use database::collab::BlockEdit;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use uuid::Uuid;

#[derive(Default)]
struct Changed {
  blocks: HashSet<String>,
  deleted: HashSet<String>,
  texts: HashSet<String>,
}

/// Observe the changes actually applied by each replay, not the entire contents of the update.
#[derive(Default)]
pub(crate) struct BlockHistory {
  subscription: Option<Subscription>,
  changed: Arc<Mutex<Changed>>,
  text_owners: HashMap<String, String>,
  block_types: HashMap<String, String>,
  pub edits: Vec<BlockEdit>,
}

impl BlockHistory {
  pub fn observe(&mut self, collab: &Collab) {
    let Some(body) = DocumentBody::from_collab(collab) else {
      return;
    };
    let txn = collab.transact();
    if let Some(blocks) = body.root.get_with_txn::<_, MapRef>(&txn, "blocks") {
      for (id, value) in blocks.iter(&txn) {
        if let Ok(block) = value.cast::<MapRef>() {
          if let Some(ty) = block.get_with_txn::<_, String>(&txn, "ty") {
            self.block_types.insert(id.to_owned(), ty);
          }
          if let Some(text) = block.get_with_txn::<_, String>(&txn, "external_id") {
            self.text_owners.insert(text, id.to_owned());
          }
        }
      }
    }
    let changed = self.changed.clone();
    self.subscription = Some(body.root.observe_deep(move |txn, events| {
      let mut changed = changed.lock().unwrap();
      for event in events.iter() {
        let path = event.path();
        let keys: Vec<_> = path
          .iter()
          .filter_map(|part| match part {
            PathSegment::Key(key) => Some(key.as_ref()),
            _ => None,
          })
          .collect();
        match (keys.as_slice(), event) {
          (["blocks"], Event::Map(map)) => {
            for (id, change) in map.keys(txn) {
              changed.blocks.insert(id.to_string());
              if matches!(change, EntryChange::Removed(_)) {
                changed.deleted.insert(id.to_string());
              }
            }
          },
          (["blocks", id, ..], _) => {
            changed.blocks.insert(id.to_string());
          },
          (["meta", "text_map"], Event::Map(map)) => {
            changed
              .texts
              .extend(map.keys(txn).keys().map(ToString::to_string));
          },
          (["meta", "text_map", id], _) => {
            changed.texts.insert(id.to_string());
          },
          (["meta", "children_map", _], Event::Array(array)) => {
            for change in array.delta(txn) {
              if let Change::Added(ids) = change {
                changed
                  .blocks
                  .extend(ids.iter().filter_map(|id| id.clone().cast::<String>().ok()));
              }
            }
          },
          _ => {},
        }
      }
    }));
  }

  pub fn record(&mut self, collab: &Collab, oid: Uuid, rid: Rid, uid: Option<i64>) {
    if self.subscription.is_none() {
      self.observe(collab);
      return;
    }
    let Changed {
      mut blocks,
      deleted,
      texts,
    } = std::mem::take(&mut *self.changed.lock().unwrap());
    if !blocks.is_empty() {
      if let Some(body) = DocumentBody::from_collab(collab) {
        let txn = collab.transact();
        for id in &blocks {
          if let Some(block) = body.block_operation.get_block_with_txn(&txn, id) {
            self.block_types.insert(id.clone(), block.ty);
            if let Some(text) = block.external_id {
              self.text_owners.insert(text, id.clone());
            }
          }
        }
      }
    }
    let Some(editor_uid) = uid else { return };
    blocks.extend(
      texts
        .iter()
        .filter_map(|key| self.text_owners.get(key).cloned()),
    );
    // Keep one action per kind and sender, with just the IDs needed to reveal
    // the touched locations in the full document snapshot.
    let mut actions = HashMap::<_, Vec<String>>::new();
    for id in blocks {
      let removed = deleted.contains(&id);
      let kind = self
        .block_types
        .get(&id)
        .map(String::as_str)
        .filter(|s| s.len() <= 64)
        .unwrap_or_default();
      if kind != "page" && (1..=512).contains(&id.len()) {
        actions.entry((kind, removed)).or_default().push(id);
      }
    }
    for ((kind, deleted), block_ids) in actions {
      self.edits.push(BlockEdit {
        oid,
        block_type: kind.to_owned(),
        block_ids,
        editor_uid,
        edit_ms: rid.timestamp as i64,
        edit_seq: i32::from(rid.seq_no),
        deleted,
      });
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use collab::core::collab::default_client_id;
  use collab_document::{document::Document, document_data::default_document_data};
  use serde_json::json;
  use yrs::{updates::decoder::Decode, ReadTxn, Update};

  #[test]
  fn replay_attributes_each_kind_once_per_sender_and_update() {
    let oid = Uuid::new_v4();
    let id = oid.to_string();
    let data = default_document_data(&id);
    let first = data.meta.children_map[&data.page_id][0].clone();
    let mut other = data.blocks[&first].clone();
    let text_id = other.external_id.clone().unwrap();
    other.id = "second".into();
    other.children = "nested".into();
    other.external_id = Some("other-text".into());
    let mut source = Document::create(&id, data, default_client_id()).unwrap();
    let mut replica = Collab::new_with_options(
      collab::core::origin::CollabOrigin::Server,
      collab::core::collab::CollabOptions::new(id, default_client_id())
        .with_data_source(source.encode_collab().unwrap().into()),
    )
    .unwrap();
    let mut history = BlockHistory::default();
    history.observe(&replica);
    let mut sync = |doc: &Document, uid, ms| {
      let sv = replica.transact().state_vector();
      let update = doc.transact().encode_diff_v1(&sv);
      replica
        .transact_mut()
        .apply_update(Update::decode_v1(&update).unwrap())
        .unwrap();
      history.record(&replica, oid, Rid::new(ms, 0), uid);
    };
    source.apply_text_delta(&text_id, r#"[{"insert":"first edit"}]"#.into());
    sync(&source, Some(41), 100);
    source.insert_block(other, Some(first.clone())).unwrap();
    source.apply_text_delta("other-text", r#"[{"insert":"second edit"}]"#.into());
    source.apply_text_delta(&text_id, r#"[{"insert":"same update"}]"#.into());
    sync(&source, Some(42), 101);
    source
      .update_block(&first, [("level".into(), json!(2))].into())
      .unwrap();
    sync(&source, Some(42), 102);
    sync(&source, Some(41), 103);
    source.delete_block("second").unwrap();
    sync(&source, Some(41), 104);
    source.apply_text_delta(&text_id, r#"[{"insert":"server"}]"#.into());
    sync(&source, None, 105);
    assert_eq!(
      history.edits[1]
        .block_ids
        .iter()
        .map(String::as_str)
        .collect::<HashSet<_>>(),
      HashSet::from([first.as_str(), "second"])
    );
    assert_eq!(history.edits[3].block_ids, ["second"]);
    assert_eq!(
      history
        .edits
        .iter()
        .map(|e| (e.block_type.as_str(), e.editor_uid, e.edit_ms, e.deleted))
        .collect::<Vec<_>>(),
      vec![
        ("paragraph", 41, 100, false),
        ("paragraph", 42, 101, false),
        ("paragraph", 42, 102, false),
        ("paragraph", 41, 104, true)
      ]
    );
  }
}
