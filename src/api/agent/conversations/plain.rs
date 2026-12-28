//! Text-only turns in an existing Ask AI conversation. No engine run, tools,
//! agent settings or reference material are accepted on this route.
use super::*;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Question {
  query: String,
  request_id: Uuid,
  #[serde(default)]
  dismiss_agent: bool,
  #[serde(default)]
  dismiss_knowledge: bool,
  model: Option<String>,
}

pub(super) fn agent_selected(record: &Value) -> bool {
  if let Some(explicit) = record["agent_selected"].as_bool() {
    return explicit;
  }
  let selected = &record["selected_agent"];
  selected["id"].as_str().is_some_and(|id| {
    id != "builtin-smart-reasoning"
      || selected["source_tenant_id"].is_number()
      || selected["builtin_configured"] == true
  })
}

pub(super) fn knowledge_selected(record: &Value, messages: &[Value]) -> bool {
  if record["plain_active"] == true {
    return false;
  }
  // Legacy reference_items is cumulative. New turns record their actual selection.
  let selected = record["knowledge_selected"].as_bool().unwrap_or_else(|| {
    record["reference_items"].as_array().is_some_and(|items| {
      items
        .iter()
        .any(|item| matches!(item["kind"].as_str(), Some("base" | "file")))
    })
  });
  if selected {
    return true;
  }
  let Some(last) = messages.iter().rev().find(|m| m["role"] == "assistant") else {
    return false;
  };
  cited_knowledge_ids(std::slice::from_ref(last))
    .any(|id| !id.is_empty() && !id.starts_with("note:"))
    || last["agent_steps"]
      .as_array()
      .into_iter()
      .flatten()
      .flat_map(|s| s["tool_calls"].as_array().into_iter().flatten())
      .any(knowledge_tool)
}

pub(super) fn knowledge_tool(call: &Value) -> bool {
  matches!(
    call["target"]["tool_name"]
      .as_str()
      .or_else(|| call["tool_name"].as_str())
      .or_else(|| call["name"].as_str()),
    Some(
      "search_library"
        | agent_library::LIST_BASES
        | "query_knowledge_graph"
        | "list_documents"
        | "read_document"
        | "search_knowledge"
        | "list_library_documents"
        | "read_library_document"
    )
  )
}

// Ordinary messages are persisted under the same conversation owner. Keep the
// engine's message order intact, including equal-timestamp question/answer pairs.
pub(super) fn merge(messages: &mut Vec<Value>, record: &Value) {
  let Some(plain) = record["plain_messages"]
    .as_array()
    .filter(|rows| !rows.is_empty())
  else {
    return;
  };
  let mut turns = plain.iter().peekable();
  let mut rows = Vec::with_capacity(messages.len() + plain.len());
  for message in messages.drain(..) {
    let time = timestamp(&message);
    while turns.peek().is_some_and(|row| timestamp(row) < time) {
      rows.push(turns.next().unwrap().clone());
    }
    rows.push(message);
  }
  rows.extend(turns.cloned());
  *messages = rows;
}

fn timestamp(message: &Value) -> i64 {
  message["created_at"]
    .as_str()
    .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
    .map_or(0, |ts| ts.timestamp_micros())
}

fn check_selection(data: &Value, question: &Question) -> actix_web::Result<()> {
  if data["agent_selected"] == true && !question.dismiss_agent {
    return Err(error::ErrorForbidden(
      "没有智能体权限，请取消选中智能体后再发送",
    ));
  }
  if data["knowledge_selected"] == true
    && data["knowledge_blocked"] != false
    && !question.dismiss_knowledge
  {
    return Err(error::ErrorForbidden(
      "没有知识库权限，请取消选中知识库后再发送",
    ));
  }
  if data["busy"] == true {
    return Err(error::ErrorConflict("当前回答尚未结束，请稍后再试"));
  }
  Ok(())
}

pub(super) async fn send(
  req: actix_web::HttpRequest,
  auth: Authorization,
  path: Document,
  state: web::Data<AppState>,
  client: web::Data<Client>,
  question: web::Json<Question>,
) -> actix_web::Result<HttpResponse> {
  let (workspace, document) = *path;
  let text = question.query.trim();
  if text.is_empty() || text.chars().count() > 100_000 {
    return Err(error::ErrorBadRequest("问题为空或过长"));
  }
  let uid = workspace_member(&auth, workspace, &state).await?;
  let access = independent_access(&state, workspace, document, uid)
    .await?
    .ok_or_else(|| error::ErrorNotFound("对话不存在"))?;
  let owner = access.owner_uid;
  let mut tx = state.pg_pool.begin().await.map_err(unavailable)?;
  // Serialize with normal agent submissions and deletion.
  let locked: bool =
    sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(hashtextextended($1, 0))")
      .bind(format!("weknora-agent:{owner}:{workspace}:{document}"))
      .fetch_one(&mut *tx)
      .await
      .map_err(unavailable)?;
  if !locked {
    return Err(error::ErrorConflict("此对话正在提交问题，请稍后重试"));
  }

  let record = stored_session(&state, owner, workspace, document).await?;
  let key = question.request_id.to_string();
  if let Some(previous) = record["plain_messages"]
    .as_array()
    .into_iter()
    .flatten()
    .find(|row| row["id"] == key && row["role"] == "user")
  {
    if previous["content"] != text || previous["uid"] != uid {
      return Err(error::ErrorConflict("对话已更新，请刷新后再试"));
    }
    return Ok(HttpResponse::NoContent().finish());
  }

  let data = read_history(&auth, &path, &state, &client, HistoryView::Transcript).await?;
  check_selection(&data, &question)?;
  let models = state.chat_client.agent_models();
  let model = question
    .model
    .as_deref()
    .or_else(|| models.first()?.get("id")?.as_str())
    .ok_or_else(|| error::ErrorServiceUnavailable("暂无可用模型"))?;
  let mut context = Vec::new();
  let mut remaining = 32000usize;
  for message in data["messages"]
    .as_array()
    .into_iter()
    .flatten()
    .rev()
    .take(24)
  {
    let length = message["content"].as_str().map_or(0, str::len);
    if length > remaining {
      break;
    }
    remaining -= length;
    context.push(json!({"role":message["role"],"content":message["content"]}));
  }
  context.reverse();
  context.push(json!({"role":"user","content":text}));
  if req.headers().get("X-Pony-AI-Pilot").is_some_and(|value| value == "1")
    && !access.shared
    && crate::biz::ai_billing::pilot()
  {
    use crate::api::ai_billing::{decide, invoke, settle, Decision};
    use crate::biz::ai_billing::Meter;
    let payer = crate::api::ai::resource_owner_uid(&state, uid, Some(&workspace.to_string())).await?;
    let chosen = super::super::builtin_model(&state, model)?;
    let mut payload = json!({"messages":context});
    let guard = match crate::api::ai_guard::check_agent(&state, uid, chosen, Some(&workspace.to_string()), &mut payload).await {
      Ok(guard) => guard,
      Err(response) => return Ok(response),
    };
    let messages = payload["messages"].take();
    match decide(&state, uid, payer, Some(workspace), question.request_id, "plain", chosen,
      &messages, &json!([document,text])).await? {
      Decision::Legacy => {}
      Decision::Reject(response) => return Ok(response),
      Decision::Run(turn) => {
        let mut meter = Meter::default();
        let response = match invoke(&state, &turn, chosen, messages, false).await {
          Ok(response) => response,
          Err(e) => {
            let result = settle(&state.pg_pool, &turn, &meter, "request_failed").await;
            if result["status"] == "RELEASED" {
              return Ok(crate::api::ai_billing::released());
            }
            return Err(e);
          },
        };
        let body = response.json::<Value>().await.unwrap_or(Value::Null);
        meter.observe(&body);
        let body = match crate::api::ai_guard::review_json(&guard, &body).await {
          Ok(body) => body,
          Err(reason) => {
            let receipt = settle(&state.pg_pool, &turn, &meter, "review_failed").await;
            let mut failure = reason.error();
            failure["billing"] = receipt;
            return Ok(HttpResponse::BadGateway().json(failure));
          }
        };
        let answer = body["choices"][0]["message"]["content"].as_str().unwrap_or_default();
        if meter.failed || answer.trim().is_empty() || !meter.finished {
          let result = settle(&state.pg_pool, &turn, &meter, "invalid_answer").await;
          if result["status"] == "RELEASED" {
            return Ok(crate::api::ai_billing::released());
          }
          return Err(error::ErrorBadGateway("模型未返回有效回答，本次未扣积分"));
        }
        let time = chrono::Utc::now();
        let receipt = turn.finish_in(&mut tx, &meter, "success").await.map_err(unavailable)?;
        let pair = json!([
          {"id":key,"role":"user","content":text,"created_at":time,"is_completed":true,"uid":uid},
          {"id":Uuid::new_v4(),"role":"assistant","content":answer,
           "created_at":time,"is_completed":true,"billing":receipt}
        ]);
        if let Err(e) = append(&mut tx, owner, workspace, document, uid, pair).await {
          tx.rollback().await.map_err(unavailable)?;
          let result = settle(&state.pg_pool, &turn, &meter, "save_failed").await;
          if result["status"] == "RELEASED" {
            return Ok(crate::api::ai_billing::released());
          }
          return Err(e);
        }
        tx.commit().await.map_err(unavailable)?;
        crate::api::ai_billing::count_usage(&state.pg_pool, uid, &meter);
        return Ok(HttpResponse::NoContent().finish());
      }
    }
  }
  let response = super::super::builtin_completion(
    &state,
    uid,
    Some(&workspace.to_string()),
    json!({"messages":context, "model":model, "stream":false}),
    "plain",
  )
  .await?;
  if !response.status().is_success() {
    return Ok(response);
  }
  let bytes = actix_web::body::to_bytes(response.into_body())
    .await
    .map_err(unavailable)?;
  let body: Value = serde_json::from_slice(&bytes).map_err(unavailable)?;
  let answer = body["choices"][0]["message"]["content"]
    .as_str()
    .filter(|s| !s.trim().is_empty())
    .ok_or_else(|| error::ErrorBadGateway("模型未返回文字，请重试"))?;
  let time = chrono::Utc::now();
  let pair = json!([
    {"id":key, "role":"user", "content":text, "created_at":time, "is_completed":true, "uid":uid},
    {"id":Uuid::new_v4(), "role":"assistant", "content":answer, "created_at":time, "is_completed":true}
  ]);
  append(&mut tx, owner, workspace, document, uid, pair).await?;
  tx.commit().await.map_err(unavailable)?;
  Ok(HttpResponse::NoContent().finish())
}

async fn append(
  connection: &mut sqlx::PgConnection,
  owner: i64,
  workspace: Uuid,
  document: Uuid,
  uid: i64,
  pair: Value,
) -> actix_web::Result<()> {
  // Recheck membership before saving. With no engine history the session row
  // may not yet exist. Preserve all unrelated state on conflict.
  let updated = sqlx::query("UPDATE af_agent_conversations c SET updated_at=now()
    WHERE c.uid=$1 AND c.workspace_id=$2 AND c.conversation_id=$3 AND (c.uid=$4 OR c.visibility='shared')
    AND EXISTS (SELECT 1 FROM af_workspace_member m JOIN af_workspace w USING(workspace_id)
                WHERE m.workspace_id=$2 AND m.uid=$4 AND w.deleted_at IS NULL)")
    .bind(owner).bind(workspace).bind(document).bind(uid)
    .execute(&mut *connection).await.map_err(unavailable)?;
  if updated.rows_affected() != 1 {
    return Err(error::ErrorForbidden("对话已删除或权限已变化"));
  }
  sqlx::query("INSERT INTO af_weknora_agent_sessions AS s(uid,workspace_id,document_id,state)
    VALUES($1,$2,$3,jsonb_build_object('plain_messages',$4::jsonb,'plain_active',true))
    ON CONFLICT(uid,workspace_id,document_id) DO UPDATE SET state =
      (s.state - 'selected_agent' - 'agent_selected' - 'knowledge_shared_selected' - 'private_library_grant') || jsonb_build_object('plain_active',true,'knowledge_selected',false,
      'plain_messages', COALESCE(s.state->'plain_messages','[]'::jsonb) || $4::jsonb)")
    .bind(owner).bind(workspace).bind(document).bind(pair)
    .execute(&mut *connection).await.map_err(unavailable)?;
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;

  #[sqlx::test(migrations = false)]
  async fn ordinary_followups_stay_in_scope_and_preserve_previous_history(pool: sqlx::PgPool) {
    sqlx::raw_sql("CREATE TABLE af_workspace(workspace_id UUID PRIMARY KEY, deleted_at TIMESTAMPTZ);
      CREATE TABLE af_workspace_member(uid bigint,workspace_id uuid);
      CREATE TABLE af_agent_conversations(uid bigint,workspace_id uuid,conversation_id uuid,visibility TEXT,updated_at TIMESTAMPTZ);
      CREATE TABLE af_weknora_agent_sessions(uid bigint,workspace_id uuid,document_id uuid,state JSONB,PRIMARY KEY(uid,workspace_id,document_id));")
      .execute(&pool).await.unwrap();
    let mut db = pool.acquire().await.unwrap();
    let workspace = Uuid::new_v4();
    let doc = Uuid::new_v4();
    sqlx::query("INSERT INTO af_workspace VALUES($1,NULL)")
      .bind(workspace)
      .execute(&mut *db)
      .await
      .unwrap();
    sqlx::query("INSERT INTO af_workspace_member VALUES (1,$1),(2,$1)")
      .bind(workspace)
      .execute(&mut *db)
      .await
      .unwrap();
    sqlx::query("INSERT INTO af_agent_conversations VALUES (1,$1,$2,'private',now())")
      .bind(workspace)
      .bind(doc)
      .execute(&mut *db)
      .await
      .unwrap();
    sqlx::query("INSERT INTO af_weknora_agent_sessions VALUES(1,$1,$2,$3)")
      .bind(workspace)
      .bind(doc)
      .bind(
        json!({"session_id":"existing","selected_agent":{"id":"custom"},"knowledge_selected":true}),
      )
      .execute(&mut *db)
      .await
      .unwrap();
    let pair =
      json!([{"role":"user","content":"question"},{"role":"assistant","content":"answer"}]);
    assert!(append(&mut db, 1, workspace, doc, 2, pair.clone())
      .await
      .is_err());
    append(&mut db, 1, workspace, doc, 1, pair.clone())
      .await
      .unwrap();
    sqlx::query("UPDATE af_agent_conversations SET visibility='shared'")
      .execute(&mut *db)
      .await
      .unwrap();
    append(&mut db, 1, workspace, doc, 2, pair.clone())
      .await
      .unwrap();
    assert!(append(&mut db, 1, workspace, doc, 3, pair).await.is_err());
    let record: Value = sqlx::query_scalar("SELECT state FROM af_weknora_agent_sessions")
      .fetch_one(&mut *db)
      .await
      .unwrap();
    assert_eq!(record["session_id"], "existing");
    assert!(!agent_selected(&record));
    assert!(!knowledge_selected(&record, &[]));
    assert_eq!(
      transcript_body(vec![], &record, true)["messages"]
        .as_array()
        .unwrap()
        .len(),
      4
    );
  }

  #[test]
  fn selections_require_independent_explicit_dismissal() {
    let mut q: Question =
      serde_json::from_value(json!({"request_id":Uuid::new_v4(),"query":"hi"})).unwrap();
    let data = json!({"agent_selected":true,"knowledge_selected":true});
    assert!(check_selection(&data, &q).is_err());
    q.dismiss_agent = true;
    assert!(check_selection(&data, &q).is_err());
    assert!(check_selection(
      &json!({"knowledge_selected":true,"knowledge_blocked":false}),
      &q
    )
    .is_ok());
    q.dismiss_knowledge = true;
    assert!(check_selection(&data, &q).is_ok());
    assert!(serde_json::from_value::<Question>(
      json!({"request_id":Uuid::new_v4(),"query":"hi","tools":[]})
    )
    .is_err());
  }

  #[test]
  fn default_chat_and_notes_do_not_count_as_restricted_selections() {
    let mut record = json!({"selected_agent":{"id":"builtin-smart-reasoning"},"reference_items":[{"kind":"note"}]});
    assert!(!agent_selected(&record));
    assert!(!knowledge_selected(&record, &[]));
    let notes = [json!({"role":"assistant","knowledge_references":[{"knowledge_id":"note:abc"}]})];
    assert!(!knowledge_selected(&record, &notes));
    let listing = [
      json!({"role":"assistant","agent_steps":[{"tool_calls":[{"tool_name":"list_library_bases"}]}]}),
    ];
    assert!(knowledge_selected(&record, &listing));
    record["selected_agent"]["id"] = json!("workspace-custom");
    assert!(agent_selected(&record));
    let messages = [json!({"role":"assistant","knowledge_references":[{"knowledge_id":"id"}]})];
    assert!(knowledge_selected(&record, &messages));
    record["plain_active"] = json!(true);
    assert!(!knowledge_selected(&record, &messages));
  }

  #[test]
  fn revoked_sources_are_excluded_but_clean_turns_survive() {
    let record = json!({"plain_messages":[{"role":"user","content":"new","created_at":"2026-01-02T00:00:00Z"}]});
    let messages = vec![
      json!({"role":"assistant","content":"restricted","created_at":"2026-01-01T00:00:00Z"}),
      json!({"role":"assistant","content":"after","created_at":"2026-01-03T00:00:00Z"}),
    ];
    assert_eq!(
      transcript_body(messages.clone(), &record, false)["messages"][1]["content"],
      "new"
    );
    assert_eq!(
      transcript_body(messages, &record, true)["messages"],
      json!([{"role":"user","content":"new"}])
    );
  }
}
