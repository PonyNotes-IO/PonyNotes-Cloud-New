use super::{check_collab_publish_name, check_view_id_publish_name_conflict};
use crate::biz::collab::utils::collab_from_doc_state;
use app_error::AppError;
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
  let (items, text) = tokio::task::spawn_blocking(move || {
    let mut text = String::new();
    for item in &items {
      append_document(&mut text, item)?;
    }
    Ok::<_, AppError>((items, text))
  })
  .await??;
  check_text(&text).await?;
  Ok(items)
}

fn invalid_document() -> AppError {
  AppError::InvalidRequest("发布审核无法读取笔记正文，请检查内容后重试".into())
}

fn append_document(out: &mut String, item: &Item) -> Result<(), AppError> {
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
    if matches!(block.ty.as_str(), "image" | "video" | "audio" | "file") {
      return Err(AppError::InvalidRequest(
        "发布审核暂不支持图片、音视频或附件，请移除后重试".into(),
      ));
    }
    // Rich-text formatting can split a word across adjacent inserts.
    let key = block
      .external_id
      .as_ref()
      .filter(|s| !s.is_empty())
      .unwrap_or(id);
    if let Some(delta) = data.meta.text_map.as_ref().and_then(|map| map.get(key)) {
      let ops: Vec<Value> = serde_json::from_str(delta).map_err(|_| invalid_document())?;
      for op in ops {
        out.push_str(op["insert"].as_str().ok_or_else(invalid_document)?);
      }
      out.push('\n');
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
  if out[body_start..].trim().is_empty() {
    return Err(invalid_document());
  }
  Ok(())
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
  request_verdict(client, &url, &token, text).await
}

async fn request_verdict(
  client: &Client,
  url: &str,
  token: &str,
  text: &str,
) -> Result<(), AppError> {
  if token.trim().is_empty() || text.trim().is_empty() {
    return Err(unavailable());
  }
  let response = client
    .post(url)
    .header("X-Publish-Audit-Token", token)
    .json(&serde_json::json!({ "text": text }))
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
    let id = Uuid::new_v4();
    let data = serde_json::from_value(json!({
      "page_id":"root", "blocks": {
        "root":{"id":"root", "ty":"page", "parent":"", "children":"children", "data":{}},
        "p":{"id":"p", "ty":kind, "parent":"root", "children":"nested", "data":{},
             "external_id":"body", "external_type":"text"}
      }, "meta":{"children_map":{"children":["p"],"nested":[]}, "text_map":{
        "body":json!([{"insert":"正文", "attributes":{"bold":true}}, {"insert":text}]).to_string()
      }}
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
    request_verdict(&client, &url, "test-only", "pass")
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
      let error = request_verdict(&client, &url, "test-only", decision)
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
      assert!(request_verdict(&client, &url, token, "pass").await.is_err());
    }
    handle.stop(false).await;
  }
}
