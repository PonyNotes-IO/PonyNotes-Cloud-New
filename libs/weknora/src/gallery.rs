//! The native gallery is scoped to the documents PonyNotes lets the caller read.
use crate::library::{entry_source, require, uuid, visible_views, Rejected};
use crate::{optional_array, Client, UpstreamStatus};
use anyhow::{anyhow, Result};
use reqwest::{Method, Url};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};

const DOCUMENTS_PER_BATCH: usize = 1000;
const IMAGES_PER_PAGE: usize = 24;
const MAX_IMAGE_BYTES: usize = 16 * 1024 * 1024;

pub(crate) async fn list(
  client: &Client,
  key: &str,
  kb: &str,
  wid: &str,
  uid: &str,
  visible: &HashSet<String>,
  payload: &Value,
) -> Result<Value> {
  let number = |field: &str, default: u64, min: u64| {
    payload.get(field).map_or(Ok(default), |value| {
      value
        .as_u64()
        .filter(|number| (min..=100_000).contains(number))
        .ok_or_else(|| anyhow!(Rejected(400)))
    })
  };
  let batch = number("batch", 0, 0)? as usize;
  let page = number("page", 1, 1)? as usize;
  let document = payload
    .get("document_id")
    .map(|_| uuid(payload, "document_id").map(|id| id.to_string()))
    .transpose()?;
  let documents = client.entries(key, kb).await?;
  let mut allowed: BTreeMap<_, _> = documents
    .iter()
    .filter_map(|entry| {
      let id = entry["id"].as_str()?;
      let source = entry_source(entry, kb, wid, uid, visible)?;
      Some((id, source["title"].as_str().unwrap_or_default().to_owned()))
    })
    .collect();
  if let Some(id) = &document {
    require(batch == 0, 400)?;
    require(allowed.contains_key(id.as_str()), 403)?;
    allowed.retain(|entry_id, _| *entry_id == id.as_str());
  }
  let offset = batch * DOCUMENTS_PER_BATCH;
  let ids: Vec<_> = allowed
    .keys()
    .skip(offset)
    .take(DOCUMENTS_PER_BATCH)
    .collect();
  if ids.is_empty() {
    return Ok(json!({"images":[]}));
  }
  let response = client
    .weknora(
      key,
      &format!("knowledge-bases/{kb}/images"),
      Method::POST,
      Some(&json!({
        "knowledge_ids":ids,"page":page,"page_size":IMAGES_PER_PAGE,"is_enabled":true
      })),
    )
    .await?;
  let total = response["total"]
    .as_u64()
    .ok_or_else(|| anyhow!("missing gallery total"))? as usize;
  let ids: HashSet<_> = ids.into_iter().copied().collect();
  let images: Vec<_> = optional_array(&response["data"])?
    .into_iter()
    .filter_map(|asset| {
      let source_id = asset["knowledge_id"].as_str()?;
      let id = asset["id"].as_str()?;
      if !ids.contains(source_id) || !is_storage_reference(asset["url"].as_str()?) {
        return None;
      }
      Some(json!({
        "id":id,"document_id":source_id,"title":allowed[source_id],
        "caption":asset["caption"].as_str().unwrap_or_default(),
        "ocr_text":asset["ocr_text"].as_str().unwrap_or_default(),
        "created_at":asset["created_at"].as_str(),
        "is_enabled":asset["is_enabled"].as_bool()
      }))
    })
    .collect();
  let next = if page * IMAGES_PER_PAGE < total {
    json!({"batch":batch,"page":page + 1})
  } else if offset + DOCUMENTS_PER_BATCH < allowed.len() {
    json!({"batch":batch + 1,"page":1})
  } else {
    Value::Null
  };
  let mut result = json!({"images":images,"next":next,"status":"ready"});
  if let Some(id) = document {
    result["document_id"] = json!(id);
  }
  Ok(result)
}

pub(crate) async fn image(
  client: &Client,
  key: &str,
  kb: &str,
  wid: &str,
  uid: &str,
  token: &str,
  payload: &Value,
) -> Result<(&'static str, Vec<u8>)> {
  let doc = uuid(payload, "document_id")?.to_string();
  let image_id = payload["image_id"]
    .as_str()
    .ok_or_else(|| anyhow!(Rejected(400)))?;
  let inline_reference = payload["reference"]
    .as_str()
    .filter(|url| is_storage_reference(url));
  let (chunk, index) = match image_id.split_once('#') {
    Some((chunk, index)) => (
      chunk,
      Some(index.parse::<usize>().map_err(|_| Rejected(400))?),
    ),
    None if inline_reference.is_some() => (image_id, None),
    None => return Err(Rejected(400).into()),
  };
  let chunk_id = uuid::Uuid::parse_str(chunk)
    .map_err(|_| Rejected(400))?
    .to_string();
  let response = client
    .weknora(key, &format!("knowledge/{doc}"), Method::GET, None)
    .await?;
  let entry = &response["data"];
  require(entry["id"] == doc && entry["knowledge_base_id"] == kb, 403)?;
  let visible = if crate::managed(entry["channel"].as_str().unwrap_or_default()) {
    visible_views(client, token, wid).await?
  } else {
    HashSet::new()
  };
  require(entry_source(entry, kb, wid, uid, &visible).is_some(), 403)?;
  let response = client
    .weknora(key, &format!("chunks/by-id/{chunk_id}"), Method::GET, None)
    .await?;
  let chunk = &response["data"];
  require(
    chunk["id"] == chunk_id && chunk["knowledge_base_id"] == kb && chunk["knowledge_id"] == doc,
    403,
  )?;
  require(chunk["is_enabled"] == true, 404)?;
  let images: Value;
  let reference = if let Some(index) = index {
    images = serde_json::from_str(chunk["image_info"].as_str().unwrap_or("[]"))?;
    images[index]["url"]
      .as_str()
      .filter(|url| is_storage_reference(url))
  } else {
    // Extracted images can be present in parsed text before OCR/caption creates image_info.
    inline_reference.filter(|reference| {
      chunk["content"].as_str().is_some_and(|content| {
        content.match_indices(reference).any(|(start, matched)| {
          let before = content[..start].trim_end_matches([' ', '\t']);
          let after = &content[start + matched.len()..];
          (before.ends_with("](") && after.starts_with([')', ' ', '\t']))
            || (before.ends_with("](<") && after.starts_with('>'))
        })
      })
    })
  }
  .ok_or_else(|| anyhow!(Rejected(404)))?;

  let mut url = Url::parse(&format!("{}knowledge-bases/{kb}/files", client.base))?;
  url.query_pairs_mut().append_pair("file_path", reference);
  let mut response = client
    .http
    .get(url)
    .headers(client.api_headers(key)?)
    .send()
    .await
    .map_err(|_| anyhow!("gallery image unavailable"))?;
  if !response.status().is_success() {
    return Err(UpstreamStatus(response.status()).into());
  }
  require(
    response
      .content_length()
      .is_none_or(|length| length <= MAX_IMAGE_BYTES as u64),
    413,
  )?;
  let mut bytes = Vec::new();
  while let Some(chunk) = response
    .chunk()
    .await
    .map_err(|_| anyhow!("incomplete gallery image"))?
  {
    require(bytes.len() + chunk.len() <= MAX_IMAGE_BYTES, 413)?;
    bytes.extend_from_slice(&chunk);
  }
  let mime = image_type(&bytes).ok_or_else(|| anyhow!(Rejected(415)))?;
  Ok((mime, bytes))
}

fn is_storage_reference(value: &str) -> bool {
  let value = if let Some(scoped) = value.strip_prefix("storage://") {
    let Some((backend, path)) = scoped.split_once('/') else {
      return false;
    };
    if backend.is_empty()
      || !backend
        .bytes()
        .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
    {
      return false;
    }
    path
  } else {
    value
  };
  value.split_once("://").is_some_and(|(scheme, path)| {
    matches!(
      scheme,
      "resource" | "local" | "minio" | "cos" | "tos" | "s3" | "oss" | "ks3" | "obs"
    ) && !path.is_empty()
      && !path.chars().any(char::is_whitespace)
  })
}

fn image_type(bytes: &[u8]) -> Option<&'static str> {
  match bytes {
    [0x89, b'P', b'N', b'G', 13, 10, 26, 10, ..] => Some("image/png"),
    [0xff, 0xd8, 0xff, ..] => Some("image/jpeg"),
    [b'G', b'I', b'F', b'8', b'7' | b'9', b'a', ..] => Some("image/gif"),
    [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => Some("image/webp"),
    [b'B', b'M', ..] => Some("image/bmp"),
    _ => None,
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::{library, tests::mock_recorded};
  use uuid::Uuid;

  #[tokio::test]
  async fn listing_only_sends_visible_sources_and_hides_storage_metadata() {
    let doc = Uuid::new_v4();
    let private = Uuid::new_v4();
    let hidden = json!({
      "id":private,"knowledge_base_id":"kb","type":"manual","title":"private source",
      "channel":format!("pn:{}", "a".repeat(40)),
      "metadata":{"content":"来源：小马笔记\n\n目录：随手记\n\n所属用户：another-user\n\nprivate"}
    });
    let (client, task, requests) = mock_recorded(vec![
      (
        "GET /api/v1/knowledge-bases/kb/knowledge?page=1&page_size=100 ".into(),
        200,
        json!({"total":2,"data":[
          hidden,
          {"id":doc,"knowledge_base_id":"kb","type":"file","title":"Guide"}
        ]}),
      ),
      (
        "POST /api/v1/knowledge-bases/kb/images ".into(),
        200,
        json!({"total":25,"data":[
          {"id":"asset","knowledge_id":doc,"url":"resource://stored-image","caption":"Diagram","ocr_text":"Page 1",
            "created_at":"2026-10-30T07:38:35Z","is_enabled":true},
          {"id":"private","knowledge_id":private,"url":"resource://private"},
          {"id":"remote","knowledge_id":doc,"url":"https://example.com/tracker.jpg"}
        ]}),
      ),
    ]);
    let result = list(
      &client,
      "key",
      "kb",
      "workspace",
      "user",
      &HashSet::new(),
      &json!({}),
    )
    .await
    .unwrap();
    task.join().unwrap();
    assert_eq!(requests.lock().unwrap()[1].1["knowledge_ids"], json!([doc]));
    assert_eq!(
      result,
      json!({
        "images":[{"id":"asset","document_id":doc,"title":"Guide","caption":"Diagram","ocr_text":"Page 1",
            "created_at":"2026-10-30T07:38:35Z","is_enabled":true}],
        "next":{"batch":0,"page":2},"status":"ready"
      })
    );
  }

  #[tokio::test]
  async fn file_gallery_only_requests_images_from_the_selected_document() {
    let doc = Uuid::new_v4();
    let other = Uuid::new_v4();
    let (client, task, requests) = mock_recorded(vec![
      (
        "GET /api/v1/knowledge-bases/kb/knowledge?page=1&page_size=100 ".into(),
        200,
        json!({"total":2,"data":[
          {"id":doc,"knowledge_base_id":"kb","type":"file","title":"Guide"},
          {"id":other,"knowledge_base_id":"kb","type":"file","title":"Other"}
        ]}),
      ),
      (
        "POST /api/v1/knowledge-bases/kb/images ".into(),
        200,
        json!({"total":2,"data":[
          {"id":"asset","knowledge_id":doc,"url":"resource://guide-image"},
          {"id":"other","knowledge_id":other,"url":"resource://other-image"}
        ]}),
      ),
    ]);
    let result = list(
      &client,
      "key",
      "kb",
      "workspace",
      "user",
      &HashSet::new(),
      &json!({"document_id":doc}),
    )
    .await
    .unwrap();
    task.join().unwrap();
    assert_eq!(requests.lock().unwrap()[1].1["knowledge_ids"], json!([doc]));
    assert_eq!(result["document_id"], json!(doc));
    assert_eq!(result["images"].as_array().unwrap().len(), 1);
    assert_eq!(result["images"][0]["id"], "asset");
  }

  #[tokio::test]
  async fn previews_check_the_parent_and_fetch_only_the_stored_image_reference() {
    let doc = Uuid::new_v4();
    let chunk = Uuid::new_v4();
    let entry = (
      format!("GET /api/v1/knowledge/{doc} "),
      200,
      json!({"data":{"id":doc,"knowledge_base_id":"kb","type":"file"}}),
    );
    let chunk_path = format!("GET /api/v1/chunks/by-id/{chunk} ");
    let (client, task, requests) = mock_recorded(vec![
      entry.clone(),
      (
        chunk_path.clone(),
        200,
        json!({"data":{"id":chunk,"knowledge_base_id":"kb","knowledge_id":Uuid::new_v4()}}),
      ),
      entry.clone(),
      (
        chunk_path.clone(),
        200,
        json!({"data":{"id":chunk,"knowledge_base_id":"kb","knowledge_id":doc,"is_enabled":true,
          "image_info":"[{\"url\":\"resource://confirmed-image\"}]"}}),
      ),
      (
        "GET /api/v1/knowledge-bases/kb/files?file_path=resource%3A%2F%2Fconfirmed-image ".into(),
        200,
        json!({"untrusted":"not an image"}),
      ),
      entry.clone(),
      (
        chunk_path.clone(),
        200,
        json!({"data":{"id":chunk,"knowledge_base_id":"kb","knowledge_id":doc,"is_enabled":true,
          "content":"![Page 1](resource://page-image)"}}),
      ),
      entry,
      (
        chunk_path,
        200,
        json!({"data":{"id":chunk,"knowledge_base_id":"kb","knowledge_id":doc,"is_enabled":true,
          "content":"![Page 1](resource://page-image)"}}),
      ),
      (
        "GET /api/v1/knowledge-bases/kb/files?file_path=resource%3A%2F%2Fpage-image ".into(),
        200,
        json!({"untrusted":"not an image"}),
      ),
    ]);
    let payload =
      json!({"document_id":doc,"image_id":format!("{chunk}#0"),"file_path":"resource://forged"});
    for status in [403, 415] {
      let error = image(&client, "key", "kb", "workspace", "user", "token", &payload)
        .await
        .unwrap_err();
      assert_eq!(library::status(&error), status);
    }
    for (reference, status) in [("resource://page", 404), ("resource://page-image", 415)] {
      let payload = json!({"document_id":doc,"image_id":chunk,"reference":reference});
      let error = image(&client, "key", "kb", "workspace", "user", "token", &payload)
        .await
        .unwrap_err();
      assert_eq!(library::status(&error), status);
    }
    task.join().unwrap();
    assert_eq!(requests.lock().unwrap().len(), 10);
    assert_eq!(image_type(b"\x89PNG\r\n\x1a\n"), Some("image/png"));
  }
}
