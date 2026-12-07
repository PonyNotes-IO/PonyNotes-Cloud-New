use super::digest;
use anyhow::{anyhow, ensure, Result};
use collab::preclude::TransactionMut;
use collab_document::{
  blocks::{Block, DocumentData},
  document::DocumentBody,
};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

fn block<'a>(data: &'a DocumentData, id: &str) -> Result<&'a Block> {
  data
    .blocks
    .get(id)
    .ok_or_else(|| anyhow!("missing document block"))
}

fn children<'a>(data: &'a DocumentData, block: &Block) -> &'a [String] {
  data
    .meta
    .children_map
    .get(&block.children)
    .map_or(&[], Vec::as_slice)
}

fn text_delta<'a>(data: &'a DocumentData, block: &Block) -> Option<&'a str> {
  let id = block.external_id.as_ref()?;
  data.meta.text_map.as_ref()?.get(id).map(String::as_str)
}

fn signature<'a>(
  data: &'a DocumentData,
  id: &'a str,
  visited: &mut HashSet<&'a str>,
  depth: usize,
) -> Result<String> {
  ensure!(
    depth < 64 && visited.insert(id),
    "invalid or deeply nested document block"
  );
  let node = block(data, id)?;
  let text = text_delta(data, node)
    .map(serde_json::from_str::<Value>)
    .transpose()?;
  let nested = children(data, node)
    .iter()
    .map(|id| signature(data, id, visited, depth + 1))
    .collect::<Result<Vec<_>>>()?;
  let mut value = json!([node.ty, node.data, node.external_type, text, nested]);
  value.sort_all_objects();
  Ok(digest(&value.to_string()))
}

fn keys(data: &DocumentData) -> Result<Vec<String>> {
  let mut visited = HashSet::new();
  children(data, block(data, &data.page_id)?)
    .iter()
    .map(|id| signature(data, id, &mut visited, 0))
    .collect()
}

pub(super) fn snapshot(data: &DocumentData) -> Result<String> {
  Ok(serde_json::to_string(&keys(data)?)?)
}

pub(super) fn append(
  body: &DocumentBody,
  txn: &mut TransactionMut,
  current: &DocumentData,
  incoming: &DocumentData,
  baseline: Option<&str>,
) -> Result<String> {
  fn counts(keys: Vec<String>) -> HashMap<String, usize> {
    let mut counts = HashMap::new();
    for key in keys {
      *counts.entry(key).or_default() += 1;
    }
    counts
  }
  let mut known = counts(keys(current)?);
  // shortcut: legacy notes have no per-block history; compare current blocks until the first new sync.
  if let Some(baseline) = baseline {
    for (key, count) in counts(serde_json::from_str(baseline)?) {
      let known_count = known.entry(key).or_default();
      *known_count = (*known_count).max(count);
    }
  }

  let incoming_keys = keys(incoming)?;
  let mut prev = children(current, block(current, &current.page_id)?)
    .last()
    .cloned();
  for (id, key) in children(incoming, block(incoming, &incoming.page_id)?)
    .iter()
    .zip(&incoming_keys)
  {
    if let Some(count) = known.get_mut(key).filter(|count| **count > 0) {
      *count -= 1;
      continue;
    }
    insert_subtree(body, txn, incoming, id, &current.page_id, prev)?;
    prev = Some(id.clone());
  }
  Ok(serde_json::to_string(&incoming_keys)?)
}

fn insert_subtree(
  body: &DocumentBody,
  txn: &mut TransactionMut,
  data: &DocumentData,
  id: &str,
  parent: &str,
  prev: Option<String>,
) -> Result<()> {
  let mut node = block(data, id)?.clone();
  node.parent = parent.to_owned();
  if let (Some(text_id), Some(delta)) = (&node.external_id, text_delta(data, &node)) {
    body
      .text_operation
      .apply_delta(txn, text_id, serde_json::from_str(delta)?);
  }
  let node = body.insert_block(txn, node, prev)?;
  let mut prev = None;
  for child in children(data, &node) {
    insert_subtree(body, txn, data, child, id, prev)?;
    prev = Some(child.clone());
  }
  Ok(())
}
