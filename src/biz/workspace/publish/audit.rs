use super::{check_collab_publish_name, check_view_id_publish_name_conflict};
use crate::biz::collab::utils::collab_from_doc_state;
use app_error::AppError;
use base64::{engine::general_purpose::STANDARD, Engine};
use collab::core::collab::default_client_id;
use collab_document::document::Document;
use database_entity::dto::PublishCollabItem;
use reqwest::{redirect::Policy, Client, StatusCode};
use serde::Deserialize;
use serde_json::Value;
use sqlx::PgPool;
use std::{collections::HashSet, sync::LazyLock, time::Duration};
use uuid::Uuid;

type Item = PublishCollabItem<Value, Vec<u8>>;

const MAX_TEXT_BYTES: usize = 32_000;

pub(super) async fn check_batch(
  pool: &PgPool,
  workspace: &Uuid,
  items: Vec<Item>,
) -> Result<Vec<Item>, AppError> {
  for item in &items {
    let meta = &item.meta;
    check_collab_publish_name(&meta.publish_name)?;
    check_view_id_publish_name_conflict(pool, workspace, &meta.view_id, &meta.publish_name).await?;
  }

  // Finish the whole batch before the first write, including uploads to an existing S3 key.
  let (mut items, text, images) = tokio::task::spawn_blocking(move || {
    let mut text = String::new();
    let mut images = Vec::new();
    let mut count = 0;
    for item in &items {
      let refs = append_document(&mut text, item)?;
      count += refs.len();
      if count > MAX_IMAGES {
        return Err(too_many_images());
      }
      images.push(refs);
    }
    Ok::<_, AppError>((items, text, images))
  })
  .await??;
  check_text(&text).await?;
  // Pin the audited bytes, not a mutable remote URL or a client-supplied approval.
  let mut remaining = 3 * 1024 * 1024;
  for (item, refs) in items.iter_mut().zip(images) {
    let metadata = item
      .meta
      .metadata
      .as_object_mut()
      .ok_or_else(invalid_document)?;
    metadata.remove("audited_images");
    if refs.is_empty() {
      continue;
    }
    let mut sources = Vec::new();
    let mut pictures = Vec::new();
    let mut blocks = std::collections::HashMap::<String, Vec<usize>>::new();
    for (block, source) in refs {
      let index = match sources.iter().position(|url| url == &source) {
        Some(i) => i,
        None => {
          let bytes = download_image(&source, workspace, remaining).await?;
          let mime = image_type(&bytes)?;
          remaining -= bytes.len();
          check_content(Content::Image(&bytes)).await?;
          pictures.push(format!("data:{mime};base64,{}", STANDARD.encode(bytes)));
          sources.push(source);
          pictures.len() - 1
        },
      };
      blocks.entry(block).or_default().push(index);
    }
    metadata.insert(
      "audited_images".into(),
      serde_json::json!({"blocks":blocks,"pictures":pictures}),
    );
  }
  Ok(items)
}

fn invalid_document() -> AppError {
  AppError::InvalidRequest("发布审核无法读取笔记正文，请检查内容后重试".into())
}

fn append_delta(out: &mut String, delta: &Value) -> Result<(), AppError> {
  // Join formatting runs before moderation, not the serialized JSON or link metadata.
  for op in delta.as_array().ok_or_else(invalid_document)? {
    out.push_str(op["insert"].as_str().ok_or_else(invalid_document)?);
  }
  out.push('\n');
  Ok(())
}

fn append_document(out: &mut String, item: &Item) -> Result<Vec<(String, String)>, AppError> {
  let mut images = Vec::new();
  let view = &item.meta.metadata["view"];
  if view["layout"] != 0 {
    return Err(AppError::InvalidRequest(
      "发布审核目前仅支持文档笔记".into(),
    ));
  }
  let title = view["name"].as_str().ok_or_else(invalid_document)?;
  let collab = collab_from_doc_state(item.data.clone(), &item.meta.view_id, default_client_id())
    .map_err(|_| invalid_document())?;
  let doc = Document::open(collab).map_err(|_| invalid_document())?;
  let data = doc.get_document_data().map_err(|_| invalid_document())?;

  out.push_str(&item.meta.publish_name);
  out.push('\n');
  out.push_str(title);
  out.push('\n');
  let body_start = out.len();
  let mut stack = vec![(&data.page_id, 0)];
  let mut seen = HashSet::new();
  while let Some((id, depth)) = stack.pop() {
    if depth > 256 || !seen.insert(id) {
      return Err(invalid_document());
    }
    let block = data.blocks.get(id).ok_or_else(invalid_document)?;
    match block.ty.as_str() {
      "image" => {
        let url = block
          .data
          .get("url")
          .or_else(|| block.data.get("src"))
          .and_then(Value::as_str)
          .filter(|s| !s.trim().is_empty())
          .ok_or_else(invalid_image)?;
        images.push((id.clone(), url.to_owned()));
      },
      "multi_image" => {
        let raw = block.data.get("images").ok_or_else(invalid_image)?;
        let decoded;
        let list = if let Some(s) = raw.as_str() {
          decoded = serde_json::from_str::<Value>(s).map_err(|_| invalid_image())?;
          &decoded
        } else {
          raw
        };
        for image in list
          .as_array()
          .filter(|a| !a.is_empty())
          .ok_or_else(invalid_image)?
        {
          let url = image["url"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(invalid_image)?;
          images.push((id.clone(), url.to_owned()));
          if let Some(name) = image["name"].as_str() {
            out.push_str(name);
            out.push('\n');
          }
        }
      },
      "video" | "audio" | "file" => {
        return Err(AppError::InvalidRequest(
          "发布审核暂不支持音视频或附件，请移除后重试".into(),
        ))
      },
      _ => (),
    }
    if images.len() > MAX_IMAGES {
      return Err(too_many_images());
    }
    // Match the editor: an existing text entry overrides the block's inline delta.
    let external = block.external_id.as_ref().filter(|id| !id.is_empty());
    let inline = block.data.get("delta");
    let key = external.or_else(|| inline.is_none().then_some(id));
    if let Some(delta) = key.and_then(|key| data.meta.text_map.as_ref()?.get(key)) {
      let ops = serde_json::from_str(delta).map_err(|_| invalid_document())?;
      append_delta(out, &ops)?;
    } else if let Some(delta) = inline {
      append_delta(out, delta)?;
    }
    for key in ["name", "icon"] {
      if let Some(value) = block.data.get(key).and_then(Value::as_str) {
        out.push_str(value);
        out.push('\n');
      }
    }
    if out.len() > MAX_TEXT_BYTES {
      return Err(AppError::InvalidRequest(
        "发布审核文本过长，请分篇发布".into(),
      ));
    }
    if let Some(children) = data.meta.children_map.get(&block.children) {
      stack.extend(children.iter().rev().map(|child| (child, depth + 1)));
    }
  }
  if images.is_empty() && out[body_start..].trim().is_empty() {
    return Err(invalid_document());
  }
  Ok(images)
}

const MAX_IMAGES: usize = 12;

fn invalid_image() -> AppError {
  AppError::InvalidRequest("无法读取发布图片，请确认图片已上传且为 PNG、JPEG 或 WebP 格式".into())
}

fn too_many_images() -> AppError {
  AppError::InvalidRequest("每次发布最多支持 12 张图片，图片总大小不能超过 3 MiB".into())
}

fn image_type(bytes: &[u8]) -> Result<&'static str, AppError> {
  if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
    Ok("image/png")
  } else if bytes.starts_with(b"\xff\xd8\xff") {
    Ok("image/jpeg")
  } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
    Ok("image/webp")
  } else {
    Err(invalid_image())
  }
}

async fn download_image(source: &str, workspace: &Uuid, limit: usize) -> Result<Vec<u8>, AppError> {
  use reqwest::Url;
  let site = std::env::var("APPFLOWY_BASE_URL")
    .ok()
    .and_then(|s| Url::parse(&s).ok());
  let url = Url::options()
    .base_url(site.as_ref())
    .parse(source)
    .map_err(|_| invalid_image())?;
  let own = site.as_ref().is_some_and(|s| s.origin() == url.origin());
  if !url.username().is_empty()
    || url.password().is_some()
    || url.port().is_some()
    || !(url.scheme() == "https" || (own && url.scheme() == "http"))
  {
    return Err(invalid_image());
  }
  if own || url.path().starts_with("/api/file_storage/") {
    let prefix = format!("/api/file_storage/{workspace}/");
    let path = url.path().strip_prefix(&prefix).ok_or_else(invalid_image)?;
    if !own || !(path.starts_with("v1/blob/") || path.starts_with("blob/")) || url.query().is_some()
    {
      return Err(invalid_image());
    }
  }
  let host = url.host_str().ok_or_else(invalid_image)?;
  let addresses: Vec<_> =
    tokio::net::lookup_host((host, url.port_or_known_default().unwrap_or(443)))
      .await
      .map_err(|_| invalid_image())?
      .collect();
  if addresses.is_empty()
    || addresses
      .iter()
      .any(|a| !crate::api::util::public_ip(a.ip()))
  {
    return Err(invalid_image());
  }
  let client = Client::builder()
    .no_proxy()
    .redirect(Policy::none())
    .resolve_to_addrs(host, &addresses)
    .timeout(Duration::from_secs(8))
    .build()
    .map_err(|_| unavailable())?;
  let mut response = client.get(url).send().await.map_err(|_| invalid_image())?;
  if response.status() != StatusCode::OK {
    return Err(invalid_image());
  }
  let mut bytes = Vec::new();
  while let Some(chunk) = response.chunk().await.map_err(|_| invalid_image())? {
    if bytes.len() + chunk.len() > limit {
      return Err(too_many_images());
    }
    bytes.extend_from_slice(&chunk);
  }
  Ok(bytes)
}

#[derive(Deserialize)]
struct Verdict {
  decision: String,
  #[serde(default)]
  labels: Vec<String>,
}

fn rejected(labels: &[String]) -> AppError {
  const GENERIC: &str = "内容未通过安全审核，请检查并修改后重新发布";
  let mut reasons = Vec::new();
  for label in labels {
    let reason = match label.as_str() {
      "image" => "图片未通过安全审核，请更换后重试",
      "political_content" => "可能包含政治敏感内容",
      "violence" => "可能包含暴力或恐怖内容",
      "sexual_content" => "可能包含色情或性暗示内容",
      "contraband" => "可能包含违禁内容",
      "profanity" => "可能包含粗俗或辱骂性言论",
      "religion" => "可能包含宗教敏感内容",
      "cyberbullying" => "可能涉及网络欺凌",
      "ad" => "可能包含广告推广内容",
      "ad_compliance" => "广告内容可能不符合规范",
      "nonsense" => "可能包含无意义文本",
      "negative_content" => "可能包含负面内容",
      "c_customized" => "内容触发了自定义审核规则",
      _ => GENERIC,
    };
    if !reasons.contains(&reason) {
      reasons.push(reason);
    }
  }
  if reasons.is_empty() {
    reasons.push(GENERIC);
  }
  AppError::InvalidRequest(format!("发布审核未通过：{}", reasons.join("\n")))
}

fn unavailable() -> AppError {
  AppError::InvalidRequest("发布审核服务暂不可用，请稍后重试".into())
}

pub(super) async fn check_text(text: &str) -> Result<(), AppError> {
  check_content(Content::Text(text)).await
}

enum Content<'a> {
  Text(&'a str),
  Image(&'a [u8]),
}

async fn check_content(content: Content<'_>) -> Result<(), AppError> {
  static CLIENT: LazyLock<Result<Client, reqwest::Error>> = LazyLock::new(|| {
    Client::builder()
      .redirect(Policy::none())
      .no_proxy()
      .connect_timeout(Duration::from_secs(3))
      .timeout(Duration::from_secs(45))
      .build()
  });
  let url = std::env::var("PONYNOTES_PUBLISH_AUDIT_URL").map_err(|_| unavailable())?;
  let token = std::env::var("PONYNOTES_PUBLISH_AUDIT_TOKEN").map_err(|_| unavailable())?;
  let client = CLIENT.as_ref().map_err(|_| unavailable())?;
  request_verdict(client, &url, &token, content).await
}

async fn request_verdict(
  client: &Client,
  url: &str,
  token: &str,
  content: Content<'_>,
) -> Result<(), AppError> {
  if token.trim().is_empty() {
    return Err(unavailable());
  }
  let request = client.post(url).header("X-Publish-Audit-Token", token);
  let response = match content {
    Content::Text(text) if !text.trim().is_empty() => {
      request.json(&serde_json::json!({ "text": text }))
    },
    Content::Image(bytes) => request
      .header("Content-Type", "application/octet-stream")
      .body(bytes.to_owned()),
    _ => return Err(unavailable()),
  }
  .send()
  .await
  .map_err(|_| unavailable())?;
  if response.status() != StatusCode::OK {
    return Err(unavailable());
  }
  let result = response
    .json::<Verdict>()
    .await
    .map_err(|_| unavailable())?;
  match result.decision.as_str() {
    "pass" => Ok(()),
    "reject" | "review" => Err(rejected(&result.labels)),
    _ => Err(unavailable()),
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use actix_web::{web, App, HttpRequest, HttpResponse, HttpServer};
  use database_entity::dto::PublishCollabMetadata;
  use serde_json::json;
  use std::net::TcpListener;

  fn note(kind: &str, text: &str) -> Item {
    snapshot(
      kind,
      json!({}),
      json!({
        "body":json!([{"insert":"正文", "attributes":{"bold":true}}, {"insert":text}]).to_string()
      }),
    )
  }

  fn snapshot(kind: &str, attributes: Value, texts: Value) -> Item {
    let id = Uuid::new_v4();
    let data = serde_json::from_value(json!({
      "page_id":"root", "blocks": {
        "root":{"id":"root", "ty":"page", "parent":"", "children":"children", "data":{}},
        "p":{"id":"p", "ty":kind, "parent":"root", "children":"nested", "data":attributes,
             "external_id":"body", "external_type":"text"}
      }, "meta":{"children_map":{"children":["p"],"nested":[]}, "text_map":texts}
    }))
    .unwrap();
    let doc = Document::create(&id.to_string(), data, default_client_id()).unwrap();
    Item {
      meta: PublishCollabMetadata {
        view_id: id,
        publish_name: "note-url".into(),
        metadata: json!({"view":{"name":"真实标题", "layout":0}}),
      },
      data: doc.encode_collab().unwrap().doc_state.to_vec(),
      comments_enabled: false,
      duplicate_enabled: false,
    }
  }

  #[test]
  fn reads_snapshot_not_slug_or_formatting_boundaries() {
    let mut text = String::new();
    append_document(&mut text, &note("paragraph", "连续内容")).unwrap();
    assert_eq!(text.trim(), "note-url\n真实标题\n正文连续内容");
  }

  #[test]
  fn reads_inline_news_blocks_and_prefers_edited_external_text() {
    let attrs = json!({"delta":[
      {"insert":"新闻", "attributes":{"bold":true}},
      {"insert":"来源", "attributes":{"href":"https://example.org"}}
    ]});
    let mut text = String::new();
    append_document(
      &mut text,
      &snapshot("bulleted_list", attrs.clone(), json!({})),
    )
    .unwrap();
    assert_eq!(text, "note-url\n真实标题\n新闻来源\n");
    text.clear();
    let edited = json!({"body":json!([{"insert":"新版正文"}]).to_string()});
    append_document(&mut text, &snapshot("heading", attrs, edited)).unwrap();
    assert_eq!(text, "note-url\n真实标题\n新版正文\n");
  }

  #[test]
  fn invalid_or_empty_inline_content_never_passes_as_title_only() {
    for delta in [
      json!([]),
      json!([{"insert":"  "}]),
      json!([{"insert":"开头"},{"insert":{"image":"x"}}]),
      json!("invalid"),
    ] {
      let item = snapshot("paragraph", json!({"delta":delta}), json!({}));
      assert!(append_document(&mut String::new(), &item).is_err());
    }
  }

  #[test]
  fn refuses_unreviewable_content_instead_of_only_checking_title() {
    let mut broken = note("paragraph", "内容");
    broken.data.clear();
    assert!(append_document(&mut String::new(), &broken).is_err());
    assert!(append_document(&mut String::new(), &note("image", "图片")).is_err());
    assert!(append_document(
      &mut String::new(),
      &note("paragraph", &"a".repeat(MAX_TEXT_BYTES))
    )
    .is_err());
  }

  #[test]
  fn images_are_required_even_with_no_text() {
    let url = "https://example.org/p.png";
    for attrs in [json!({"url":url}), json!({"src":url})] {
      let image = snapshot("image", attrs, json!({}));
      assert_eq!(
        append_document(&mut String::new(), &image).unwrap(),
        [("p".to_string(), url.to_string())]
      );
    }
    let group = json!([{"url":url,"name":"图一"},{"url":url}]);
    for images in [group.clone(), json!(group.to_string())] {
      let mut text = String::new();
      let item = snapshot("multi_image", json!({"images":images}), json!({}));
      assert_eq!(append_document(&mut text, &item).unwrap().len(), 2);
      assert!(text.contains("图一"));
    }
    for kind in ["multi_image", "audio", "video", "file"] {
      assert!(append_document(&mut String::new(), &note(kind, "有正文")).is_err());
    }
    assert!(image_type(b"<svg/>").is_err());
  }

  #[actix_web::test]
  async fn only_explicit_approval_allows_publication() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!(
      "http://{}/internal/publish-audit",
      listener.local_addr().unwrap()
    );
    let server = HttpServer::new(|| {
      App::new().route(
        "/internal/publish-audit",
        web::post().to(|request: HttpRequest, body: web::Json<Value>| async move {
          if request.headers().get("X-Publish-Audit-Token").unwrap() != "test-only" {
            return HttpResponse::Forbidden().finish();
          }
          match body["text"].as_str().unwrap() {
            "offline" => HttpResponse::ServiceUnavailable().json(json!({"decision":"pass"})),
            "invalid" => HttpResponse::Ok().json(json!({"code":200})),
            "categories" => HttpResponse::Ok().json(json!({
              "decision":"reject", "labels":["ad", "violence", "ad", "private\ntext", "unknown"],
              "riskWords":["secret"]
            })),
            "empty" => HttpResponse::Ok().json(json!({"decision":"review", "labels":[]})),
            decision => HttpResponse::Ok().json(json!({"decision":decision})),
          }
        }),
      )
    })
    .workers(1)
    .listen(listener)
    .unwrap()
    .run();
    let handle = server.handle();
    actix_web::rt::spawn(server);
    let client = Client::builder().no_proxy().build().unwrap();
    request_verdict(&client, &url, "test-only", Content::Text("pass"))
      .await
      .unwrap();
    for decision in [
      "reject",
      "review",
      "empty",
      "categories",
      "unknown",
      "offline",
      "invalid",
    ] {
      let error = request_verdict(&client, &url, "test-only", Content::Text(decision))
        .await
        .unwrap_err();
      let expected = match decision {
        "categories" => concat!(
          "发布审核未通过：可能包含广告推广内容\n可能包含暴力或恐怖内容\n",
          "内容未通过安全审核，请检查并修改后重新发布"
        ),
        "reject" | "review" | "empty" => {
          "发布审核未通过：内容未通过安全审核，请检查并修改后重新发布"
        },
        _ => "发布审核服务暂不可用，请稍后重试",
      };
      assert!(matches!(error, AppError::InvalidRequest(message) if message == expected));
    }
    for token in ["", "wrong"] {
      assert!(request_verdict(&client, &url, token, Content::Text("pass"))
        .await
        .is_err());
    }
    handle.stop(false).await;
  }
}
