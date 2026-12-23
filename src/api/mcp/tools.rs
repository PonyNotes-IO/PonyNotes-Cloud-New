use crate::biz::{
  collab::{
    folder_view::{check_if_view_is_space, private_space_and_trash_view_ids},
    utils::get_latest_collab_document,
  },
  search::search_document,
  workspace::ops::get_all_user_workspaces,
};
use crate::state::AppState;
use access_control::act::Action;
use appflowy_collaborate::ws2::WorkspaceCollabInstanceCache;
use collab_folder::{Folder, ViewLayout};
use database_entity::dto::AFRole;
use serde::Deserialize;
use serde_json::{json, Value};
use shared_entity::dto::search_dto::SearchDocumentRequest;
use std::collections::HashSet;
use uuid::Uuid;

const DENIED: &str = "页面不存在或当前账号无权访问";
const UNAVAILABLE: &str = "笔记服务暂时不可用，请稍后重试";

pub fn catalog() -> Value {
  let uuid = json!({"type":"string","format":"uuid"});
  let specs = [
    (
      "list_workspaces",
      "列出当前账号的工作区 ID 和名称",
      json!({}),
      json!([]),
    ),
    (
      "search_notes",
      "在指定工作区内搜索可读笔记，返回标题、摘要和原文链接",
      json!({"workspace_id":uuid,"query":{"type":"string","minLength":1,"maxLength":1000},"limit":{"type":"integer","minimum":1,"maximum":25,"default":10}}),
      json!(["workspace_id", "query"]),
    ),
    (
      "get_page",
      "分页读取指定笔记的正文，offset 以 Unicode 字符计数",
      json!({"workspace_id":uuid,"page_id":uuid,"offset":{"type":"integer","minimum":0,"default":0}}),
      json!(["workspace_id", "page_id"]),
    ),
  ];
  Value::Array(specs.into_iter().map(|(name,description,properties,required)|json!({
    "name":name,"description":description,"inputSchema":{"type":"object","properties":properties,"required":required,"additionalProperties":false},
    "annotations":{"readOnlyHint":true,"destructiveHint":false,"openWorldHint":false}
  })).collect())
}

#[derive(Deserialize)]
#[serde(tag = "name", content = "arguments")]
pub enum Tool {
  #[serde(rename = "list_workspaces")]
  List(Empty),
  #[serde(rename = "search_notes")]
  Search(Search),
  #[serde(rename = "get_page")]
  Page(Page),
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Empty {}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Search {
  workspace_id: Uuid,
  query: String,
  limit: Option<u32>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Page {
  workspace_id: Uuid,
  page_id: Uuid,
  #[serde(default)]
  offset: usize,
}

impl Tool {
  pub fn parse(params: &Value) -> Option<Self> {
    let tool: Self = serde_json::from_value(json!({"name":params.get("name")?, "arguments":params.get("arguments").cloned().unwrap_or_else(||json!({}))})).ok()?;
    if let Self::Search(s) = &tool {
      if s.query.trim().is_empty()
        || s.query.chars().count() > 1000
        || !(1..=25).contains(&s.limit.unwrap_or(10))
      {
        return None;
      }
    }
    Some(tool)
  }
}

// Walk the same parent/child edges used by the workspace folder view. A caller can
// supply an arbitrary page ID to get_page, independently of the search results.
fn visible_title(folder: &Folder, uid: i64, workspace: Uuid, page: Uuid) -> Option<String> {
  let private = private_space_and_trash_view_ids(uid, folder).ok()?;
  let mut id = page;
  let mut seen = HashSet::new();
  let leaf = folder.get_view(&id.to_string(), uid)?;
  if leaf.layout != ViewLayout::Document || check_if_view_is_space(&leaf) {
    return None;
  }
  let title = leaf.name.clone();
  while id != workspace {
    if !seen.insert(id)
      || private.view_ids_in_trash.contains(&id)
      || private.other_private_space_ids.contains(&id)
    {
      return None;
    }
    let view = folder.get_view(&id.to_string(), uid)?;
    let parent: Uuid = view.parent_view_id.parse().ok()?;
    if parent == workspace
      && !check_if_view_is_space(&view)
      && !private.my_private_space_ids.contains(&id)
    {
      return None;
    }
    let parent_view = folder.get_view(&view.parent_view_id, uid)?;
    if !parent_view.children.iter().any(|child| child.id == view.id) {
      return None;
    }
    id = parent;
  }
  Some(title)
}

async fn readable(
  state: &AppState,
  uid: i64,
  workspace: Uuid,
  page: Uuid,
  role: &AFRole,
) -> Result<bool, &'static str> {
  let allowed = sqlx::query_scalar::<_, bool>(
    "SELECT EXISTS (SELECT FROM af_collab c
    WHERE c.oid=$1 AND c.workspace_id=$2 AND c.deleted_at IS NULL AND (
      EXISTS (SELECT FROM af_collab_member m WHERE m.oid=c.oid::text AND m.uid=$3)
      OR (NOT c.requires_explicit_access AND $4 AND ($5 OR NOT EXISTS
        (SELECT FROM af_collab_member_invite i WHERE i.oid=c.oid::text)))))",
  )
  .bind(page)
  .bind(workspace)
  .bind(uid)
  .bind(*role != AFRole::Guest)
  .bind(*role == AFRole::Owner)
  .fetch_one(&state.pg_pool)
  .await
  .map_err(|_| UNAVAILABLE)?;
  if !allowed {
    return Ok(false);
  }
  Ok(
    state
      .collab_access_control
      .enforce_action(&workspace, &uid, &page, Action::Read)
      .await
      .is_ok(),
  )
}

fn link(workspace: Uuid, page: Uuid) -> String {
  format!("ponynotes://open?viewId={page}&workspaceId={workspace}")
}

pub async fn call(state: &AppState, user: Uuid, tool: Tool) -> Result<Value, &'static str> {
  let spaces = get_all_user_workspaces(&state.pg_pool, &user, false, true, false)
    .await
    .map_err(|_| UNAVAILABLE)?;
  let workspace = match &tool {
    Tool::List(_) => {
      return Ok(
        json!({"workspaces":spaces.into_iter().map(|w|json!({"workspace_id":w.workspace_id,"name":w.workspace_name})).collect::<Vec<_>>()}),
      )
    },
    Tool::Search(s) => s.workspace_id,
    Tool::Page(p) => p.workspace_id,
  };
  let role = spaces
    .iter()
    .find(|w| w.workspace_id == workspace)
    .and_then(|w| w.role.as_ref())
    .ok_or(DENIED)?;
  let uid = state
    .user_cache
    .get_user_uid(&user)
    .await
    .map_err(|_| UNAVAILABLE)?;
  state
    .workspace_access_control
    .enforce_action(&uid, &workspace, Action::Read)
    .await
    .map_err(|_| DENIED)?;
  match tool {
    Tool::List(_) => unreachable!(),
    Tool::Search(s) => {
      let request: SearchDocumentRequest = serde_json::from_value(
        json!({"query":s.query.trim(),"limit":s.limit.unwrap_or(10),"preview_size":300}),
      )
      .map_err(|_| UNAVAILABLE)?;
      let results = search_document(
        &state.pg_pool,
        &state.ws_server,
        &state.indexer_scheduler,
        uid,
        workspace,
        request,
        &state.metrics.request_metrics,
      )
      .await
      .map_err(|_| UNAVAILABLE)?;
      let folder = state
        .ws_server
        .get_folder(workspace)
        .await
        .map_err(|_| UNAVAILABLE)?;
      let mut notes = Vec::new();
      for item in results {
        let page = item.object_id;
        if let Some(title) = visible_title(&folder, uid, workspace, page) {
          if readable(state, uid, workspace, page, role).await? {
            notes.push(json!({"page_id":page,"title":title,"preview":item.preview,"url":link(workspace,page)}));
          }
        }
      }
      Ok(json!({"workspace_id":workspace,"notes":notes}))
    },
    Tool::Page(p) => {
      let folder = state
        .ws_server
        .get_folder(workspace)
        .await
        .map_err(|_| UNAVAILABLE)?;
      let title = visible_title(&folder, uid, workspace, p.page_id).ok_or(DENIED)?;
      if !readable(state, uid, workspace, p.page_id, role).await? {
        return Err(DENIED);
      }
      let doc = get_latest_collab_document(&state.collab_storage, uid.into(), workspace, p.page_id)
        .await
        .map_err(|_| UNAVAILABLE)?;
      let full = doc.to_markdown_text().join("\n");
      let mut chars = full.chars().skip(p.offset);
      let body: String = chars.by_ref().take(16000).collect();
      let next = chars.next().map(|_| p.offset + 16000);
      Ok(
        json!({"workspace_id":workspace,"page_id":p.page_id,"title":title,"text":body,"next_offset":next,"url":link(workspace,p.page_id)}),
      )
    },
  }
}
