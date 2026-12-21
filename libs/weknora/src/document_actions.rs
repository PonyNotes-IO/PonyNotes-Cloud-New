use crate::library::{
  base_id, bases, entry_source, load, read_base, require, save, uuid, Rejected,
  Session,
};
use crate::{optional_array, text, Client};
use anyhow::{anyhow, Result};
use reqwest::Method;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::collections::HashSet;
use uuid::Uuid;

pub(super) async fn manage(
  pool: &PgPool,
  client: &Client,
  session: &Session,
  token: &str,
  action: &str,
  payload: &Value,
) -> Result<Value> {
  let wid = uuid(payload, "workspace_id")?.to_string();
  let bid = base_id(payload, &wid)?;
  let op = payload["operation"].as_str().unwrap_or("");
  let mut tx = pool.begin().await?;
  let (state, mut config) = load(&mut tx, matches!(op, "delete" | "move")).await?;
  let (info, mapping) = read_base(session, &wid, &bid, &state, &config)?;
  require(info["can_write"] == true, 403)?;
  require(mapping["ready"] == true, 503)?;
  let key = text(&state["service"], "api_key")?;
  let kb = text(mapping, "id")?;
  if action == "document_move_targets" {
    let response = client
      .weknora(
        key,
        &format!("knowledge-bases/{kb}/move-targets"),
        Method::GET,
        None,
      )
      .await?;
    let native = optional_array(&response["data"])?;
    let mut targets = Vec::new();
    for base in bases(session, &state, &config)? {
      if base["workspace_id"] == wid
        && base["can_write"] == true
        && base["ready"] == true
        && base["id"] != bid
      {
        let (_, dest) = read_base(session, &wid, text(&base, "id")?, &state, &config)?;
        if native.iter().any(|v| v["id"] == dest["id"]) {
          targets.push(base);
        }
      }
    }
    return Ok(json!({"bases":targets}));
  }
  require(matches!(op, "move" | "delete" | "rebuild"), 400)?;
  let ids = document_ids(payload)?;
  let visible = session.visible_note_ids(client, token, &wid).await?;
  let entries = client.knowledge_batch(key, &ids, Some(kb)).await?;
  let uid = session.uid.to_string();
  let allowed: HashSet<_> = entries
    .iter()
    .filter(|entry| entry_source(entry, kb, &wid, &uid, &visible).is_some())
    .filter_map(|e| e["id"].as_str())
    .collect();
  require(ids.iter().all(|id| allowed.contains(id)), 403)?;
  let (path, body) = if op == "move" {
    let target = uuid(payload, "target_base_id")?.to_string();
    let (target_info, dest) = read_base(session, &wid, &target, &state, &config)?;
    require(target_info["can_write"] == true, 403)?;
    require(
      target != bid && dest["ready"] == true && dest["id"] != kb,
      400,
    )?;
    (
      "knowledge/move",
      json!({"source_kb_id":kb,"target_kb_id":text(dest,"id")?,"knowledge_ids":ids,"mode":"reuse_vectors"}),
    )
  } else {
    (
      if op == "delete" {
        "knowledge/batch-delete"
      } else {
        "knowledge/batch-reparse"
      },
      json!({"kb_id":kb,"ids":ids}),
    )
  };
  let response = client.weknora(key, path, Method::POST, Some(&body)).await?;
  if op != "rebuild" {
    let mut changed = false;
    for entry in &entries {
      let channel = entry["channel"].as_str().unwrap_or("");
      if crate::managed(channel) {
        if bid == wid {
          config["workspaces"][&wid]["excluded_documents"][channel] = entry["id"].clone();
          changed = true;
        } else if payload["target_base_id"] == wid && op == "move" {
          if let Some(excluded) = config["workspaces"][&wid]["excluded_documents"].as_object_mut() {
            changed |= excluded.remove(channel).is_some();
          }
        }
      }
    }
    if changed {
      save(&mut tx, &config).await?;
    }
  }
  tx.commit().await?;
  Ok(json!({"submitted":true,"task_id":response["data"]["task_id"]}))
}

// A service-space graph can also contain other members' private notes.
// Only return evidence and edges belonging to visible documents.
pub(crate) fn visible_graph(graph: &Value, allowed: &HashSet<&str>) -> Result<Value> {
  let visible = |item: &&Value| {
    item["knowledge_id"]
      .as_str()
      .is_some_and(|id| allowed.contains(id))
  };
  let chunks: Vec<_> = optional_array(&graph["source_chunks"])?
    .into_iter()
    .filter(visible)
    .collect();
  let sources: std::collections::HashMap<_, _> = chunks
    .iter()
    .filter_map(|chunk| Some((chunk["id"].as_str()?, chunk["knowledge_id"].as_str()?)))
    .collect();
  let mut entities = Vec::new();
  let mut docs = std::collections::HashMap::new();
  let clean = |item: &Value, doc: &str| {
    let mut row = item.clone();
    if let Some(ids) = row["source_chunk_ids"].as_array_mut() {
      ids.retain(|id| id.as_str().and_then(|key| sources.get(key)).copied() == Some(doc));
    }
    row
  };
  for entity in optional_array(&graph["entities"])?
    .into_iter()
    .filter(visible)
  {
    let doc = text(entity, "knowledge_id")?;
    docs.insert(text(entity, "id")?, doc);
    entities.push(clean(entity, doc));
  }
  let mut relationships = Vec::new();
  for edge in optional_array(&graph["relationships"])? {
    if let Some(doc) = docs.get(text(edge, "source_id")?) {
      if docs.get(text(edge, "target_id")?) == Some(doc) {
        relationships.push(clean(edge, doc));
      }
    }
  }
  Ok(
    json!({"entities":entities,"relationships":relationships,"source_chunks":chunks,
    "truncated":graph["meta"]["truncated"] == true}),
  )
}

#[test]
fn graph_excludes_hidden_sources_and_dangling_edges() {
  let graph = json!({
    "entities":[{"id":"a","knowledge_id":"ok","source_chunk_ids":["1","2"]},
      {"id":"b","knowledge_id":"ok"},{"id":"c","knowledge_id":"hidden"}],
    "relationships":[{"source_id":"a","target_id":"b"},{"source_id":"b","target_id":"c"}],
    "source_chunks":[{"id":"1","knowledge_id":"ok"},{"id":"2","knowledge_id":"hidden"}]
  });
  let result = visible_graph(&graph, &HashSet::from(["ok"])).unwrap();
  assert_eq!(result["entities"][0]["source_chunk_ids"], json!(["1"]));
  assert_eq!(result["relationships"].as_array().unwrap().len(), 1);
  assert!(!result.to_string().contains("hidden"));
  assert_eq!(
    visible_graph(&graph, &HashSet::new()).unwrap()["entities"],
    json!([])
  );
}

fn document_ids(payload: &Value) -> Result<Vec<&str>> {
  let values = payload["document_ids"]
    .as_array()
    .ok_or_else(|| anyhow!(Rejected(400)))?;
  require((1..=200).contains(&values.len()), 400)?;
  let mut seen = HashSet::new();
  values
    .iter()
    .map(|v| {
      let id = v.as_str().ok_or_else(|| anyhow!(Rejected(400)))?;
      require(Uuid::parse_str(id).is_ok() && seen.insert(id), 400)?;
      Ok(id)
    })
    .collect()
}

#[cfg(test)]
mod tests {
  use super::*;
  #[test]
  fn batches_require_distinct_valid_documents() {
    let id = Uuid::new_v4().to_string();
    for ids in [json!([]), json!(["invalid"]), json!([id, id])] {
      assert!(document_ids(&json!({"document_ids":ids})).is_err());
    }
    assert_eq!(
      document_ids(&json!({"document_ids":[id]})).unwrap(),
      vec![id.as_str()]
    );
  }
}
