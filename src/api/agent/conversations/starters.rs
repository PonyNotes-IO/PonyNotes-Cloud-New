use super::{
  AgentLookup, conversation_account, independent_access, resolve_agent, resource_access,
  unavailable, valid_references, workspace_agent_id, workspace_user,
};
use crate::{biz::authentication::jwt::Authorization, state::AppState};
use actix_web::{HttpResponse, error, web};
use ponynotes_weknora::{
  Client,
  agent_catalog::Selection,
  agent_library, attachments,
  conversations::Visibility,
  library,
  references::{Catalog, Reference},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};
use uuid::Uuid;

#[derive(Deserialize)]
pub(in crate::api::agent) struct Request {
  agent: Selection,
  conversation_id: Option<Uuid>,
  builtin_scope: Option<Visibility>,
  #[serde(default)]
  references: Vec<Reference>,
}

pub(in crate::api::agent) async fn list(
  auth: Authorization,
  workspace: web::Path<Uuid>,
  state: web::Data<AppState>,
  client: web::Data<Client>,
  request: web::Json<Request>,
) -> actix_web::Result<HttpResponse> {
  let Request {
    agent,
    conversation_id,
    builtin_scope,
    references,
  } = request.into_inner();
  if (!agent.valid() && workspace_agent_id(&agent).is_none()) || !valid_references(&references) {
    return Err(error::ErrorBadRequest("智能体或引用参数无效"));
  }
  let workspace = *workspace;
  let uid = workspace_user(&auth, workspace, &state).await?;
  if !ponynotes_weknora::enabled() {
    return Err(error::ErrorServiceUnavailable("知识库尚未启用"));
  }
  let access = match conversation_id {
    Some(id) => Some(
      independent_access(&state, workspace, id, uid)
        .await?
        .ok_or_else(|| error::ErrorNotFound("对话不存在"))?,
    ),
    None => None,
  };
  resource_access(&state.pg_pool, uid, workspace)
    .await?
    .check_agent_share(&agent)?;
  let shared = access.is_some_and(|access| access.shared);
  let account = conversation_account(&auth, &state, access).await?;
  let token = client.agent_login(&account).await.map_err(unavailable)?;
  let (profile, preset, managed) = resolve_agent(
    &state,
    &client,
    AgentLookup {
      uid,
      workspace,
      allow_private: !shared,
      in_shared: shared,
      external: account["service"] == true,
      token: &token,
    },
    &agent,
    builtin_scope,
  )
  .await?;
  let config = &preset["config"];
  let suggestions = &config["question_suggestions"];
  let starters = &suggestions["starters"];
  let enabled = starters["enabled"]
    .as_bool()
    .unwrap_or(suggestions.is_null());
  if !enabled {
    return Ok(response(false, Vec::new()));
  }
  let mode = starters["mode"].as_str().unwrap_or("hybrid");
  let limit = starters["count"].as_u64().unwrap_or(6).clamp(1, 8) as usize;
  let mut curated = Vec::new();
  let mut knowledge = Vec::new();
  if mode != "knowledge" {
    curated.extend(
      starters["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|question| json!({"question":question,"source":"agent_config"})),
    );
  }
  // @note alone already scopes the draft; do not suggest unrelated library content.
  let scoped = !references.is_empty();
  let implicit_scope = !scoped
    && config["retrieve_kb_only_when_mentioned"] != true
    && config["kb_selection_mode"] != "none";
  let explicit: Vec<_> = references
    .into_iter()
    .filter(|r| r.kind != "note")
    .collect();
  let explicit_scope = !explicit.is_empty();
  if mode != "curated" && agent.source_tenant_id.is_none() && (explicit_scope || implicit_scope) {
    let session = library::Session::authenticate(&client, auth.uuid()?, uid, &auth.token)
      .await
      .map_err(unavailable)?;
    let mut catalog = Catalog {
      items: Vec::new(),
      sources: BTreeMap::new(),
    };
    agent_library::extend_catalog(
      &state.pg_pool,
      &client,
      &session,
      &auth.token,
      workspace,
      &mut catalog,
    )
    .await
    .map_err(unavailable)?;
    if shared || profile["group"] == "shared" {
      agent_library::retain_shared(&mut catalog, workspace);
    } else if workspace_agent_id(&agent).is_some() {
      agent_library::retain_workspace_libraries(&mut catalog, workspace, false);
    }
    let selected = if explicit_scope {
      Some(
        catalog
          .resolve(&explicit, true)
          .map_err(|_| error::ErrorForbidden("引用已删除或无权访问"))?,
      )
    } else {
      None
    };
    let mut native_ids = BTreeMap::new();
    if managed && !explicit_scope && config["kb_selection_mode"] == "selected" {
      let mut db = state.pg_pool.acquire().await.map_err(unavailable)?;
      for (base, native) in library::workspace_agent_bases(&mut db, &session, workspace)
        .await
        .map_err(unavailable)?
      {
        if let Some(id) = base["id"].as_str() {
          native_ids.insert(id.to_owned(), native);
        }
      }
    }
    let (_, mut sources) =
      agent_library::grant_libraries(&catalog, workspace, config, selected, &native_ids);
    if managed && explicit_scope {
      sources.retain(|_, source| {
        source["file_type"].as_str().is_none_or(|kind| {
          kind.is_empty() || attachments::allows_file_type(config, kind.trim_start_matches('.'))
        })
      });
    }
    for item in agent_library::suggested_questions(
      &state.pg_pool,
      &client,
      &sources,
      profile["mode"] == "smart-reasoning",
      limit,
    )
    .await
    .map_err(unavailable)?
    {
      if let Some(question) = with_reference(&item, &sources, &catalog, &explicit) {
        knowledge.push(question);
      }
    }
  }
  let mut items = merge(curated, knowledge, limit);
  if items.is_empty() {
    items.extend(default_questions(&agent, &preset, mode, scoped, limit));
  }
  Ok(response(true, items))
}

fn response(enabled: bool, items: Vec<Value>) -> HttpResponse {
  HttpResponse::Ok()
    .insert_header(("Cache-Control", "no-store"))
    .json(json!({"enabled":enabled,"items":items}))
}

fn default_questions(
  agent: &Selection,
  preset: &Value,
  mode: &str,
  scoped: bool,
  limit: usize,
) -> impl Iterator<Item = Value> {
  let prompts: &[&str] = if scoped
    || mode != "hybrid"
    || agent.source_tenant_id.is_some()
    || preset["is_builtin"] != true
  {
    &[]
  } else {
    match agent.id.as_str() {
      "builtin-smart-reasoning" => &[
        "帮我把一个复杂任务拆成可执行的步骤",
        "帮我梳理思路，整理一份写作提纲",
        "怎么比较两种方案的利弊？",
        "帮我制定一份一周学习计划",
        "帮我准备一份会议议程",
        "怎么把零散的待办整理成优先级清单？",
      ],
      "builtin-quick-answer" => &[
        "怎样从知识库里快速找到答案？",
        "怎样把笔记整理成一份摘要？",
        "怎么判断一份资料是否可靠？",
        "怎样提炼一篇文章的关键观点？",
        "FAQ 和普通文档有什么区别？",
        "怎么把一个长问题问得更清楚？",
      ],
      _ => &[],
    }
  };
  prompts
    .iter()
    .take(limit)
    .map(|question| json!({"question":question,"source":"builtin_default"}))
}

pub(super) fn with_reference(
  question: &Value,
  sources: &BTreeMap<String, Value>,
  catalog: &Catalog,
  explicit: &[Reference],
) -> Option<Value> {
  let id = question["knowledge_id"].as_str()?;
  let base = sources.get(id)?["library_id"].as_str()?;
  // FAQ containers are not file references. If the user already selected a
  // source covering this question, carry that reference without duplicating it.
  let (kind, anchor) = if question["source"] == "faq"
    || explicit
      .iter()
      .any(|item| item.kind == "base" && item.id == base)
  {
    ("base", base)
  } else {
    ("file", id)
  };
  let reference = catalog
    .items
    .iter()
    .find(|item| item["kind"] == kind && item["id"] == anchor)?;
  Some(json!({
    "question": question["question"], "source": question["source"],
    "reference": {"kind":kind,"id":anchor,"name":reference["name"],
      "visibility":reference["visibility"],"knowledge_ids":[id]}
  }))
}

pub(super) fn merge(curated: Vec<Value>, knowledge: Vec<Value>, limit: usize) -> Vec<Value> {
  let mut curated = curated.into_iter();
  let mut knowledge = knowledge.into_iter();
  let mut items = Vec::with_capacity(limit);
  let mut seen = HashSet::new();
  let mut append = |source: &mut std::vec::IntoIter<Value>, count: usize| {
    let cap = (items.len() + count).min(limit);
    while items.len() < cap {
      let Some(item) = source.next() else { break };
      if let Some(question) = item["question"].as_str() {
        let key = question.trim().to_lowercase();
        if !key.is_empty() && seen.insert(key) {
          items.push(item);
        }
      }
    }
  };
  // Match WeKnora hybrid: give knowledge about one third, then fill unused slots.
  let slots = (limit + 1) / 3;
  append(&mut curated, limit - slots);
  append(&mut knowledge, slots);
  append(&mut curated, limit);
  append(&mut knowledge, limit);
  items
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn starter_questions_reserve_knowledge_slots_and_fill_gaps() {
    let curated = [" ", "One", "ONE", "Two", "Three", "Four", "Five", "Six"]
      .map(|question| json!({"question":question,"source":"agent_config"}))
      .to_vec();
    let knowledge = ["one", "FAQ question", "Document question"]
      .map(|question| json!({"question":question,"source":"document"}))
      .to_vec();
    let texts = |items: Vec<Value>| {
      items
        .into_iter()
        .map(|item| item["question"].as_str().unwrap().to_owned())
        .collect::<Vec<_>>()
    };
    assert_eq!(
      texts(merge(curated.clone(), knowledge.clone(), 6)),
      [
        "One",
        "Two",
        "Three",
        "Four",
        "FAQ question",
        "Document question"
      ]
    );
    assert_eq!(
      texts(merge(curated, Vec::new(), 6)),
      ["One", "Two", "Three", "Four", "Five", "Six"]
    );
    assert_eq!(
      texts(merge(Vec::new(), knowledge, 2)),
      ["one", "FAQ question"]
    );
  }

  #[test]
  fn default_starters_do_not_override_source_selection() {
    let mut agent = Selection {
      id: "builtin-smart-reasoning".into(),
      source_tenant_id: None,
    };
    let preset = json!({"is_builtin":true});
    let items: Vec<_> = default_questions(&agent, &preset, "hybrid", false, 2).collect();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["question"], "帮我把一个复杂任务拆成可执行的步骤");
    assert!(items[0].get("reference").is_none());
    assert_eq!(
      default_questions(&agent, &preset, "hybrid", true, 6).count(),
      0
    );
    for mode in ["knowledge", "curated"] {
      assert_eq!(
        default_questions(&agent, &preset, mode, false, 6).count(),
        0
      );
    }
    assert_eq!(
      default_questions(&agent, &Value::Null, "hybrid", false, 6).count(),
      0
    );
    agent.source_tenant_id = Some(42);
    assert_eq!(
      default_questions(&agent, &preset, "hybrid", false, 6).count(),
      0
    );
  }

  #[test]
  fn starter_questions_carry_only_a_catalog_backed_reference() {
    let catalog = Catalog {
      items: vec![
        json!({"kind":"base","id":"base","name":"FAQ","visibility":"private"}),
        json!({"kind":"file","id":"doc","name":"Document","visibility":"private"}),
      ],
      sources: BTreeMap::new(),
    };
    let sources = BTreeMap::from([
      ("faq".into(), json!({"library_id":"base"})),
      ("doc".into(), json!({"library_id":"base"})),
    ]);
    let faq = json!({"source":"faq","knowledge_id":"faq","question":"What changed?"});
    let doc = json!({"source":"document","knowledge_id":"doc","question":"How does it work?"});
    let missing = json!({"source":"document","knowledge_id":"private","question":"Secret"});
    assert!(with_reference(&missing, &sources, &catalog, &[]).is_none());
    assert_eq!(
      with_reference(&faq, &sources, &catalog, &[]).unwrap()["reference"]["kind"],
      "base"
    );
    let document = with_reference(&doc, &sources, &catalog, &[]).unwrap();
    assert_eq!(document["reference"]["id"], "doc");
    assert_eq!(document["reference"]["visibility"], "private");
    let explicit = [Reference {
      kind: "base".into(),
      id: "base".into(),
    }];
    assert_eq!(
      with_reference(&doc, &sources, &catalog, &explicit).unwrap()["reference"]["id"],
      "base"
    );
  }
}
