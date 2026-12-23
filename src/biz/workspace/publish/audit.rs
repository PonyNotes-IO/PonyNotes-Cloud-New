use super::{check_collab_publish_name, check_view_id_publish_name_conflict};
use crate::{biz::collab::utils::collab_from_doc_state, state::AppState};
use app_error::AppError;
use collab::core::collab::default_client_id;
use collab_document::blocks::DocumentData;
use collab_document::document::Document;
use database_entity::dto::PublishCollabItem;
use futures_util::{stream, StreamExt, TryStreamExt};
use reqwest::{redirect::Policy, Client, StatusCode};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::{
  collections::{HashMap, HashSet},
  sync::LazyLock,
  time::Duration,
};
use uuid::Uuid;

mod database;
mod formats;
mod links;
pub(crate) mod media;

const MAX_TEXT_BYTES: usize = 32_000;
type Item = PublishCollabItem<Value, Vec<u8>>;

#[derive(Default)]
struct DocumentAssets {
  links: links::Links,
  images: Vec<(String, String)>,
  files: Vec<FileBlock>,
  databases: Vec<(String, Uuid)>,
  document: Option<DocumentData>,
}
struct FileBlock {
  block: String,
  url: String,
  name: String,
}

pub(super) async fn check_batch(
  state: &AppState,
  storage: &media::MediaStorage,
  workspace: &Uuid,
  uid: i64,
  items: Vec<Item>,
  job_id: Uuid,
) -> Result<Vec<Item>, AppError> {
  let pool = &state.pg_pool;
  for item in &items {
    let meta = &item.meta;
    check_collab_publish_name(&meta.publish_name)?;
    check_view_id_publish_name_conflict(pool, workspace, &meta.view_id, &meta.publish_name).await?;
  }

  // Failed submissions have no public snapshot. Only keep a bounded title for the console.
  let titles: Vec<_> = items
    .iter()
    .map(|item| {
      item.meta.metadata["view"]["name"]
        .as_str()
        .filter(|name| !name.trim().is_empty())
        .unwrap_or(&item.meta.publish_name)
        .chars()
        .filter(|c| !c.is_control())
        .take(256)
        .collect::<String>()
    })
    .collect();
  let views: Vec<_> = items.iter().map(|item| item.meta.view_id).collect();
  sqlx::query(
    "UPDATE af_publish_attempt a SET title = t.title
     FROM unnest($2::uuid[], $3::text[]) AS t(view_id, title)
     WHERE a.job_id = $1 AND a.view_id = t.view_id",
  )
  .bind(job_id)
  .bind(&views)
  .bind(&titles)
  .execute(pool)
  .await?;

  // Stop polling the provider when another Cloud worker withdraws the note.
  let review = tokio::time::timeout(
    Duration::from_secs(1750),
    audit_items(state, storage, workspace, uid, items),
  );
  tokio::select! {
    result = review => result.map_err(|_| unavailable())?,
    result = wait_for_cancellation(pool, job_id) => {
      result?;
      Err(AppError::InvalidRequest("发布审核已取消，请查看发布状态".into()))
    },
  }
}

async fn wait_for_cancellation(pool: &PgPool, job_id: Uuid) -> Result<(), AppError> {
  loop {
    tokio::time::sleep(Duration::from_secs(2)).await;
    let pending: bool = sqlx::query_scalar(
      "SELECT EXISTS (SELECT 1 FROM af_publish_job WHERE job_id = $1 AND status = 'pending')",
    )
    .bind(job_id)
    .fetch_one(pool)
    .await?;
    if !pending {
      return Ok(());
    }
  }
}

async fn audit_items(
  state: &AppState,
  storage: &media::MediaStorage,
  workspace: &Uuid,
  uid: i64,
  items: Vec<Item>,
) -> Result<Vec<Item>, AppError> {
  let pool = &state.pg_pool;
  let (mut items, mut text, mut assets) = tokio::task::spawn_blocking(move || {
    let mut text = String::new();
    let mut assets = Vec::new();
    let mut items = items;
    for item in &mut items {
      let start = text.len();
      append_title(&mut text, item)?;
      let (mut refs, database) = match item.meta.metadata["view"]["layout"].as_i64() {
        Some(0) => (append_document(&mut text, item)?, None),
        Some(1..=3) => (
          DocumentAssets::default(),
          Some(database::build(&mut text, item.meta.view_id, &item.data)?),
        ),
        _ => {
          return Err(AppError::InvalidRequest(
            "发布审核暂不支持此笔记类型".into(),
          ))
        },
      };
      enforce_text_limit(&text)?;
      refs.links.scan(&text[start..])?;
      if let Some(database) = database {
        let view = &item.meta.metadata["view"];
        item.meta.metadata = serde_json::json!({
          "view": {
            "view_id": item.meta.view_id,
            "name": view["name"],
            "layout": view["layout"],
            "created_at": view["created_at"].as_i64().unwrap_or_default(),
            "last_edited_time": view["last_edited_time"].as_i64().unwrap_or_default(),
          },
          "child_views": [],
          "ancestor_views": [],
          "audited_database": database,
        });
        // The original CRDT contains hidden cells and is also exposed through a public blob API.
        item.data = Vec::new();
        item.duplicate_enabled = false;
      } else {
        let metadata = item
          .meta
          .metadata
          .as_object_mut()
          .ok_or_else(invalid_document)?;
        metadata.retain(|key, _| !key.starts_with("audited_") && key != "adminRevoke");
      }
      assets.push(refs);
    }
    Ok::<_, AppError>((items, text, assets))
  })
  .await??;
  for (item, refs) in items.iter_mut().zip(&mut assets) {
    if !refs.databases.is_empty() {
      let start = text.len();
      item.meta.metadata["audited_databases"] =
        database::load_inline(state, *workspace, uid, &refs.databases, &mut text).await?;
      refs.links.scan(&text[start..])?;
      item.duplicate_enabled = false;
    }
  }
  check_text(&text).await?;
  let mut targets = links::Links::default();
  for refs in &assets {
    for url in &refs.links.0 {
      targets.add(url)?;
    }
  }
  let (skipped, restricted) = targets.review(state).await?;
  for (item, refs) in items.iter_mut().zip(assets) {
    let mut hosts = refs.links.skipped_hosts(&restricted);
    if !hosts.is_empty() {
      item.meta.metadata["audited_restricted_hosts"] = json!(hosts);
    }
    hosts.extend(refs.links.skipped_hosts(&skipped));
    if !hosts.is_empty() {
      item.meta.metadata["audited_unverified_hosts"] = json!(hosts);
    }
    let view = item.meta.view_id;
    let mut budget = formats::Budget::default();
    let mut files = Vec::new();
    let mut sources = HashMap::new();
    let mut blocks = HashMap::<String, Vec<usize>>::new();
    let mut pictures = Vec::new();
    let mut metadata = json!({"blocks":{},"files":{}});
    for (block, src) in refs.images {
      let index = pictures.len();
      let name = format!("图片 {}", index + 1);
      let asset = storage
        .inspect(*workspace, &src, &name, true, &mut budget)
        .await
        .map_err(|e| named(&name, e))?;
      pictures.push(asset.id);
      blocks.entry(block).or_default().push(index);
      sources.insert(src, asset.id);
      files.push(asset);
    }
    for file in refs.files {
      let asset = storage
        .inspect(*workspace, &file.url, &file.name, false, &mut budget)
        .await
        .map_err(|e| named(&file.name, e))?;
      metadata["blocks"][file.block] =
        json!({"id":asset.id,"format":asset.format,"kind":asset.kind,"name":asset.name});
      sources.insert(file.url, asset.id);
      files.push(asset);
    }
    let mut known = HashMap::new();
    if let Some(db) = item.meta.metadata.get_mut("audited_database") {
      database_assets(storage, *workspace, db, &mut files, &mut budget, &mut known).await?;
    }
    if let Some(databases) = item
      .meta
      .metadata
      .get_mut("audited_databases")
      .and_then(Value::as_object_mut)
    {
      for db in databases.values_mut() {
        database_assets(storage, *workspace, db, &mut files, &mut budget, &mut known).await?;
      }
    }
    for asset in &files {
      metadata["files"][asset.id.to_string()] = json!(true);
    }
    if !pictures.is_empty() {
      item.meta.metadata["audited_images"] = json!({"pictures":pictures,"blocks":blocks});
    }
    if !files.is_empty() {
      item.meta.metadata["audited_assets"] = metadata;
    }
    let workspace = *workspace;
    if let Some(document) = refs.document {
      item.data =
        tokio::task::spawn_blocking(move || public_document(document, &sources, workspace, view))
          .await??;
    }
    stream::iter(files)
      .map(|mut file| async move {
        file.register(pool, workspace, view).await?;
        if file.kind != "other" {
          review(pool, &file)
            .await
            .map_err(|err| named(&file.name, err))?;
        }
        Ok::<_, AppError>(())
      })
      .buffer_unordered(8)
      .try_collect::<()>()
      .await?;
  }
  Ok(items)
}

async fn database_assets(
  storage: &media::MediaStorage,
  workspace: Uuid,
  database: &mut Value,
  files: &mut Vec<media::Asset>,
  budget: &mut formats::Budget,
  known: &mut HashMap<String, HashMap<String, Value>>,
) -> Result<(), AppError> {
  let Some(views) = database["views"].as_array_mut() else {
    return Ok(());
  };
  for view in views {
    let Some(rows) = view["rows"].as_array_mut() else { continue };
    for row in rows {
      let Some(cells) = row.get_mut("media").and_then(Value::as_object_mut) else { continue };
      for cell in cells.values_mut() {
        for pending in cell.as_array_mut().ok_or_else(invalid_asset)? {
          let url = pending["url"].as_str().ok_or_else(invalid_asset)?;
          let name = pending["name"].as_str().ok_or_else(invalid_asset)?;
          let public = if let Some(value) = known.get(url).and_then(|by_name| by_name.get(name)) {
            value.clone()
          } else {
            let asset = storage.inspect(workspace, url, name, false, budget).await
              .map_err(|err| named(name, err))?;
            let public = json!({"id":asset.id,"kind":asset.kind,"format":asset.format,"name":asset.name});
            known.entry(url.to_owned()).or_default().insert(name.to_owned(), public.clone());
            files.push(asset);
            public
          };
          *pending = public;
        }
      }
    }
  }
  Ok(())
}

// Rebuild instead of editing the old Yjs update: its history can contain original storage URLs.
fn public_document(
  mut data: DocumentData,
  sources: &HashMap<String, Uuid>,
  workspace: Uuid,
  view: Uuid,
) -> Result<Vec<u8>, AppError> {
  let base = std::env::var("APPFLOWY_BASE_URL").map_err(|_| unavailable())?;
  let replace = |url: &mut Value| -> Result<(), AppError> {
    let id = url
      .as_str()
      .and_then(|s| sources.get(s))
      .ok_or_else(invalid_asset)?;
    *url = json!(format!(
      "{}/api/publish-assets/public/{workspace}/{view}/{id}",
      base.trim_end_matches('/')
    ));
    Ok(())
  };
  for block in data.blocks.values_mut() {
    match block.ty.as_str() {
      "image" | "file" | "audio" | "video" => {
        let key = if block.data.contains_key("url") {
          "url"
        } else {
          "src"
        };
        replace(block.data.get_mut(key).ok_or_else(invalid_asset)?)?;
        if key == "url" {
          block.data.remove("src");
        }
      },
      "multi_image" => {
        let raw = block.data.get_mut("images").ok_or_else(invalid_image)?;
        let encoded = raw.is_string();
        if let Some(s) = raw.as_str() {
          *raw = serde_json::from_str(s).map_err(|_| invalid_image())?;
        }
        for image in raw.as_array_mut().ok_or_else(invalid_image)? {
          replace(&mut image["url"])?;
        }
        if encoded {
          *raw = Value::String(raw.to_string());
        }
      },
      "grid" | "board" | "calendar" => {
        block.data.remove("view_id");
        block.data.remove("parent_id");
      },
      _ => (),
    }
  }
  Document::create(&view.to_string(), data, default_client_id())
    .map_err(|_| invalid_document())?
    .encode_collab()
    .map(|c| c.doc_state.to_vec())
    .map_err(|_| invalid_document())
}

fn append_title(out: &mut String, item: &Item) -> Result<(), AppError> {
  out.push_str(&item.meta.publish_name);
  out.push('\n');
  out.push_str(
    item.meta.metadata["view"]["name"]
      .as_str()
      .ok_or_else(invalid_document)?,
  );
  out.push('\n');
  Ok(())
}

fn enforce_text_limit(text: &str) -> Result<(), AppError> {
  if text.len() > MAX_TEXT_BYTES {
    return Err(AppError::InvalidRequest(
      "发布审核文本过长，请分篇发布".into(),
    ));
  }
  Ok(())
}

fn invalid_document() -> AppError {
  AppError::InvalidRequest("发布审核无法读取笔记正文，请检查内容后重试".into())
}

fn append_delta(out: &mut String, delta: &Value, links: &mut links::Links) -> Result<(), AppError> {
  for op in delta.as_array().ok_or_else(invalid_document)? {
    let insert = op["insert"].as_str().ok_or_else(invalid_document)?;
    if let Some(href) = op["attributes"].get("href") {
      links.add(href.as_str().ok_or_else(invalid_document)?)?;
    } else if op.get("attributes").is_none() {
      links.markdown(insert)?;
    }
    out.push_str(insert);
  }
  out.push('\n');
  Ok(())
}

fn append_document(out: &mut String, item: &Item) -> Result<DocumentAssets, AppError> {
  let mut assets = DocumentAssets::default();
  let collab = collab_from_doc_state(item.data.clone(), &item.meta.view_id, default_client_id())
    .map_err(|_| invalid_document())?;
  let doc = Document::open(collab).map_err(|_| invalid_document())?;
  let mut data = doc.get_document_data().map_err(|_| invalid_document())?;

  let body_start = out.len();
  let mut has_structure = false;
  let mut stack = vec![(&data.page_id, 0)];
  let mut seen = HashSet::new();
  while let Some((id, depth)) = stack.pop() {
    if depth > 256 || !seen.insert(id.clone()) {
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
        assets.images.push((id.clone(), url.to_owned()));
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
        has_structure = true;
        for image in list.as_array().ok_or_else(invalid_image)? {
          let url = image["url"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(invalid_image)?;
          assets.images.push((id.clone(), url.to_owned()));
          if let Some(name) = image["name"].as_str() {
            out.push_str(name);
            out.push('\n');
          }
        }
      },
      "link_preview" | "link_embed" | "bookmark" | "embed" | "iframe" => {
        let url = block.data.get("url").or_else(|| block.data.get("src"))
          .and_then(Value::as_str).ok_or_else(invalid_document)?;
        assets.links.add(url)?;
        has_structure = true;
      },
      "simple_table" | "table" => has_structure = true,
      "grid" | "board" | "calendar" => {
        let view_id = block.data.get("view_id").and_then(Value::as_str)
          .and_then(|id| Uuid::parse_str(id).ok())
          .ok_or_else(|| AppError::InvalidRequest("文档内数据库引用无效，请重新插入该视图".into()))?;
        assets.databases.push((id.clone(), view_id));
        if assets.databases.len() > 100 {
          return Err(AppError::InvalidRequest("每篇文档最多发布 100 个数据库块".into()));
        }
        has_structure = true;
      },
      "video" | "audio" | "file" => {
        let url = block
          .data
          .get("url")
          .and_then(Value::as_str)
          .filter(|url| !url.trim().is_empty())
          .ok_or_else(invalid_asset)?;
        let name = block
          .data
          .get("name")
          .and_then(Value::as_str)
          .filter(|s| !s.trim().is_empty())
          .unwrap_or("附件");
        let name = name.chars().filter(|c| !c.is_control()).collect::<String>();
        assets.files.push(FileBlock {
          block: id.clone(),
          url: url.to_owned(),
          name,
        });
      },
      _ => (),
    }
    if assets.images.len() > formats::MAX_IMAGES
      || assets.images.len() + assets.files.len() > formats::MAX_IMAGES + formats::MAX_FILES
    {
      return Err(AppError::InvalidRequest(
        "发布审核每篇最多 100 张图片和 50 个其他附件".into(),
      ));
    }
    // Match the editor: an existing text entry overrides the block's inline delta.
    let external = block.external_id.as_ref().filter(|id| !id.is_empty());
    let inline = block.data.get("delta");
    let key = external.or_else(|| inline.is_none().then_some(id));
    if let Some(delta) = key.and_then(|key| data.meta.text_map.as_ref()?.get(key)) {
      let ops = serde_json::from_str(delta).map_err(|_| invalid_document())?;
      append_delta(out, &ops, &mut assets.links)?;
    } else if let Some(delta) = inline.or_else(|| block.data.get("text")) {
      if let Some(raw) = delta.as_str().filter(|_| inline.is_none()) {
        if let Ok(ops @ Value::Array(_)) = serde_json::from_str(raw) {
          append_delta(out, &ops, &mut assets.links)?;
        } else {
          assets.links.markdown(raw)?;
          out.push_str(raw);
          out.push('\n');
        }
      } else {
        append_delta(out, delta, &mut assets.links)?;
      }
    }
    for key in ["name", "icon"] {
      if let Some(value) = block.data.get(key).and_then(Value::as_str) {
        out.push_str(value);
        out.push('\n');
      }
    }
    enforce_text_limit(out)?;
    if let Some(children) = data.meta.children_map.get(&block.children) {
      stack.extend(children.iter().rev().map(|child| (child, depth + 1)));
    }
  }
  if !has_structure && assets.images.is_empty() && assets.files.is_empty()
    && out[body_start..].trim().is_empty()
  {
    return Err(invalid_document());
  }
  if !assets.images.is_empty() || !assets.files.is_empty() || !assets.databases.is_empty() {
    data.blocks.retain(|id, _| seen.contains(id));
    assets.document = Some(data);
  }
  Ok(assets)
}

fn invalid_image() -> AppError {
  AppError::InvalidRequest("发布审核无法读取图片，请确认图片已上传".into())
}

fn invalid_asset() -> AppError {
  AppError::InvalidRequest("文件无法读取或版本已改变，请确认文件已上传".into())
}

fn named(name: &str, error: AppError) -> AppError {
  let msg = match &error {
    AppError::InvalidRequest(msg) => msg.as_str(),
    _ => "文件无法读取，请确认已上传",
  };
  let name = name.chars().take(128).collect::<String>();
  if let Some(reason) = msg.strip_prefix("发布审核未通过：") {
    AppError::InvalidRequest(format!("发布审核未通过：{name}：{reason}"))
  } else {
    AppError::InvalidRequest(format!(
      "发布审核：{name}：{}",
      msg.trim_start_matches("发布审核").trim_start_matches('：')
    ))
  }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Verdict {
  decision: String,
  domains: Option<links::DomainPolicy>,
  #[serde(default)]
  labels: Vec<String>,
  task_id: Option<String>,
  request_id: Option<String>,
  reason: Option<String>,
}

fn rejected(labels: &[String]) -> AppError {
  const GENERIC: &str = "内容未通过安全审核，请检查并修改后重新发布";
  let mut reasons = Vec::new();
  for label in labels {
    let reason = match label.as_str() {
      "image" => "图片未通过安全审核，请更换后重试",
      "audio" => "音频未通过安全审核，请更换后重试",
      "video" => "视频未通过安全审核，请更换后重试",
      "file" => "附件未通过安全审核，请修改后重试",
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
  if text.trim().is_empty() {
    return Err(unavailable());
  }
  decide(&check_content(&json!({"text":text})).await?)
}

fn decide(result: &Verdict) -> Result<(), AppError> {
  match result.decision.as_str() {
    "pass" => Ok(()),
    "reject" | "review" => Err(rejected(&result.labels)),
    "error" if result.reason.is_some() => Err(AppError::InvalidRequest(format!(
      "发布审核：{}",
      result.reason.as_deref().unwrap_or_default()
    ))),
    _ => Err(unavailable()),
  }
}

async fn review(pool: &PgPool, file: &media::Asset) -> Result<(), AppError> {
  let mut params = json!({"kind":file.kind,"format":file.format,"url":file.url});
  if let Some(value) = file.has_audio {
    params["hasAudio"] = json!(value);
  }
  let start = std::time::Instant::now();
  loop {
    let result = check_content(&params).await;
    let (decision, task, request, reason) = match &result {
      Ok(v) => (
        v.decision.as_str(),
        v.task_id.as_deref(),
        v.request_id.as_deref(),
        v.reason.as_deref(),
      ),
      Err(_) => ("error", None, None, Some("审核服务不可用")),
    };
    sqlx::query("UPDATE af_publish_asset SET decision=$2,task_id=coalesce($3,task_id),request_id=coalesce($4,request_id),reason=$5,has_audio=$6,updated_at=now() WHERE id=$1")
      .bind(file.id).bind(decision).bind(task).bind(request).bind(reason).bind(file.has_audio).execute(pool).await?;
    tracing::info!(asset=%file.id,kind=file.kind,task,request,decision,elapsed_ms=start.elapsed().as_millis() as u64,"publication review");
    if decision != "pending" {
      return decide(&result?);
    }
    let first = params.get("url").is_some();
    if first {
      let task = task.filter(|t| !t.is_empty()).ok_or_else(unavailable)?;
      params = json!({"kind":file.kind,"format":file.format,"taskId":task});
      if let Some(value) = file.has_audio {
        params["hasAudio"] = json!(value);
      }
    } else if task.is_some_and(|t| params["taskId"] != t) {
      return Err(unavailable());
    }
    if start.elapsed() > Duration::from_secs(900) {
      return Err(AppError::InvalidRequest("审核超时，请稍后重试".into()));
    }
    tokio::time::sleep(Duration::from_secs(if first { 30 } else { 10 })).await;
  }
}

async fn check_content(content: &Value) -> Result<Verdict, AppError> {
  static CLIENT: LazyLock<Result<Client, reqwest::Error>> = LazyLock::new(|| {
    Client::builder()
      .redirect(Policy::none())
      .no_proxy()
      .connect_timeout(Duration::from_secs(3))
      .timeout(Duration::from_secs(90))
      .build()
  });
  let url = std::env::var("PONYNOTES_PUBLISH_AUDIT_URL").map_err(|_| unavailable())?;
  let token = std::env::var("PONYNOTES_PUBLISH_AUDIT_TOKEN").map_err(|_| unavailable())?;
  request_verdict(
    CLIENT.as_ref().map_err(|_| unavailable())?,
    &url,
    &token,
    content,
  )
  .await
}

async fn request_verdict(
  client: &Client,
  url: &str,
  token: &str,
  content: &Value,
) -> Result<Verdict, AppError> {
  if token.trim().is_empty() {
    return Err(unavailable());
  }
  let response = client
    .post(url)
    .header("X-Publish-Audit-Token", token)
    .json(content)
    .send()
    .await
    .map_err(|_| unavailable())?;
  if response.status() != StatusCode::OK {
    return Err(unavailable());
  }
  response.json::<Verdict>().await.map_err(|_| unavailable())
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
    let item = note("paragraph", "连续内容");
    append_title(&mut text, &item).unwrap();
    append_document(&mut text, &item).unwrap();
    assert_eq!(text.trim(), "note-url\n真实标题\n正文连续内容");
  }

  #[test]
  fn reads_inline_news_blocks_and_prefers_edited_external_text() {
    let attrs = json!({"delta":[
      {"insert":"新闻", "attributes":{"bold":true}},
      {"insert":"来源", "attributes":{"href":"https://example.org"}}
    ]});
    let mut text = String::new();
    let refs = append_document(
      &mut text,
      &snapshot("bulleted_list", attrs.clone(), json!({})),
    )
    .unwrap();
    assert!(refs.links.0.contains("https://example.org/"));
    assert_eq!(text, "新闻来源\n");
    text.clear();
    let edited = json!({"body":json!([{"insert":"新版正文"}]).to_string()});
    let refs = append_document(&mut text, &snapshot("heading", attrs, edited)).unwrap();
    assert!(refs.links.0.is_empty());
    assert_eq!(text, "新版正文\n");
  }

  #[test]
  fn captures_embed_and_external_rich_text_targets() {
    let item = snapshot(
      "link_preview",
      json!({"url":"https://example.org/#/embed", "preview_type":"embed"}),
      json!({"body":json!([{"insert":"来源","attributes":{"href":"https://example.org/news"}}]).to_string()}),
    );
    let refs = append_document(&mut String::new(), &item).unwrap();
    assert!(refs.links.0.contains("https://example.org/#/embed"));
    assert!(refs.links.0.contains("https://example.org/news"));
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
  fn captures_embedded_database_references_and_allows_native_empty_blocks() {
    let view_id = Uuid::from_u128(41);
    for kind in ["grid", "board", "calendar"] {
      let item = snapshot(kind, json!({"view_id":view_id}), json!({}));
      let refs = append_document(&mut String::new(), &item).unwrap();
      assert_eq!(refs.databases, [("p".to_string(), view_id)]);
      let invalid = snapshot(kind, json!({"view_id":"bad"}), json!({}));
      assert!(append_document(&mut String::new(), &invalid).is_err());
    }
    for (kind, data) in [("simple_table", json!({})), ("multi_image", json!({"images":[]}))] {
      assert!(append_document(&mut String::new(), &snapshot(kind, data, json!({}))).is_ok());
    }
  }

  #[test]
  fn images_are_required_even_with_no_text() {
    let url = "https://example.org/p.png";
    for attrs in [json!({"url":url}), json!({"src":url})] {
      let image = snapshot("image", attrs, json!({}));
      assert_eq!(
        append_document(&mut String::new(), &image).unwrap().images,
        [("p".to_string(), url.to_string())]
      );
    }
    let group = json!([{"url":url,"name":"图一"},{"url":url}]);
    for images in [group.clone(), json!(group.to_string())] {
      let mut text = String::new();
      let item = snapshot("multi_image", json!({"images":images}), json!({}));
      assert_eq!(append_document(&mut text, &item).unwrap().images.len(), 2);
      assert!(text.contains("图一"));
    }
    for kind in ["multi_image", "audio", "video", "file"] {
      assert!(append_document(&mut String::new(), &note(kind, "有正文")).is_err());
    }
  }

  #[test]
  fn ordinary_file_keeps_original_name_for_routing_and_errors() {
    for name in ["演示.MP4", "app.exe", "补丁.zip", "录音.m4a"] {
      let item = snapshot("file", json!({"url":"/media", "name":name}), json!({}));
      let files = append_document(&mut String::new(), &item).unwrap().files;
      assert_eq!(files[0].name, name);
      assert!(named(name, invalid_asset()).to_string().contains(name));
    }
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
    decide(
      &request_verdict(&client, &url, "test-only", &json!({"text":"pass"}))
        .await
        .unwrap(),
    )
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
      let error = request_verdict(&client, &url, "test-only", &json!({"text":decision}))
        .await
        .and_then(|v| decide(&v))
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
      assert!(
        request_verdict(&client, &url, token, &json!({"text":"pass"}))
          .await
          .is_err()
      );
    }
    handle.stop(false).await;
  }
}
