use super::{
  Authorization, Client, Context, check_active_model, context, require_active_speaker,
  resource_access, scope_matches, session_id, starters, stored, unavailable,
};
use crate::{api::agent::workspace_agents::models, state::AppState};
use actix_web::{HttpRequest, HttpResponse, error, web};
use ponynotes_weknora::{agent_library, library, references::Catalog};
use reqwest::Method;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use uuid::Uuid;

pub(super) fn enabled(record: &Value) -> bool {
  record["plain_active"] != true && record["follow_up"].is_object()
}

pub(super) async fn list(
  auth: Authorization,
  path: web::Path<(Uuid, Uuid, Uuid)>,
  request: HttpRequest,
  state: web::Data<AppState>,
  client: web::Data<Client>,
) -> actix_web::Result<HttpResponse> {
  let (workspace, document, message) = path.into_inner();
  let ctx = context(
    &auth,
    &web::Path::from((workspace, document)),
    &state,
    &client,
  )
  .await?;
  let record = stored(&ctx, &state).await?;
  if !enabled(&record) {
    return Ok(response("suppressed", Vec::new(), false));
  }
  if !scope_matches(&ctx, &record) {
    return Err(error::ErrorForbidden("对话引用范围已变化，请刷新后重试"));
  }
  let session = session_id(&record)?;
  let regenerate = request.method() == actix_web::http::Method::POST;
  let endpoint = format!("sessions/{session}/messages/{message}/suggestions");
  let cached = if regenerate {
    None
  } else {
    let result = client
      .session_request(ctx.session_auth(), &endpoint, Method::GET, None)
      .await;
    match result {
      Ok(data) if data["data"].is_null() || data["data"]["status"] == "generating" => {
        return Ok(response("generating", Vec::new(), false));
      },
      Ok(data) => Some(data),
      // WeKnora starts the persisted generation job after completing the answer.
      Err(err) if library::status(&err) == 404 => {
        return Ok(response("generating", Vec::new(), false));
      },
      Err(err) => return Err(unavailable(err)),
    }
  };
  let messages = client
    .agent_history(ctx.session_auth(), session)
    .await
    .map_err(unavailable)?;
  let Some(answer) = latest_answer(&messages, &record, &message.to_string()) else {
    return Ok(response("suppressed", Vec::new(), false));
  };
  resource_access(&state.pg_pool, ctx.uid, workspace)
    .await?
    .check_saved(&record, &messages, &ctx.scope.documents, false, false)?;

  let policy = &record["follow_up"];
  let can_regenerate = policy["allow_regenerate"] == true
    && (!ctx.shared || record["active_uid"].as_i64() == Some(ctx.uid));
  let data = if let Some(data) = cached {
    data
  } else {
    require_active_speaker(&ctx, &record)?;
    if !can_regenerate {
      return Err(error::ErrorForbidden("此回答不允许重新生成推荐"));
    }
    if policy["mode"] != "knowledge" {
      check_active_model(&ctx, &state, &record).await?;
    }
    client
      .session_request(
        ctx.session_auth(),
        &endpoint,
        Method::POST,
        Some(&json!({"regenerate":true})),
      )
      .await
      .map_err(unavailable)?
  };
  let set = &data["data"];
  let status = set["status"].as_str().unwrap_or("generating");
  let limit = policy["count"].as_u64().unwrap_or(3).clamp(1, 5) as usize;
  let query = messages.iter().rev().find_map(|m| {
    if m["role"] != "user" || m["request_id"] != answer["request_id"] {
      return None;
    }
    m["content"]
      .as_str()
      .and_then(|s| s.split("\n\n<reference_context ").next())
  });
  let normalize = |s: &str| {
    s.trim()
      .trim_end_matches(['?', '？'])
      .trim_end()
      .to_lowercase()
  };
  let query = query.map(normalize);
  let new_question = |text: &str| {
    !text.trim().is_empty() && query.as_ref().is_none_or(|query| normalize(text) != *query)
  };
  let model = model_questions(set, new_question);
  let mut knowledge = Vec::new();
  if include_knowledge(policy, set) {
    if let Some(catalog) = &ctx.catalog {
      let sources = knowledge_sources(policy, answer, catalog);
      match agent_library::suggested_questions(
        &state.pg_pool,
        &client,
        &sources,
        record["mode"] == "smart-reasoning",
        limit + 1,
      )
      .await
      {
        Ok(items) => knowledge.extend(items.iter().filter_map(|item| {
          let text = item["question"].as_str()?;
          if !new_question(text) {
            return None;
          }
          starters::with_reference(item, &sources, catalog, &[])
        })),
        Err(_) => {
          tracing::warn!(%document, %message, "could not load knowledge follow-up suggestions")
        },
      }
    }
  }
  let items = starters::merge(model, knowledge, limit);
  Ok(response(
    if items.is_empty() { status } else { "ready" },
    items,
    can_regenerate && set["allow_regenerate"] == true,
  ))
}

fn response(status: &str, items: Vec<Value>, can_regenerate: bool) -> HttpResponse {
  HttpResponse::Ok()
    .insert_header(("Cache-Control", "no-store"))
    .json(json!({"status":status,"items":items,"allow_regenerate":can_regenerate}))
}

fn latest_answer<'a>(messages: &'a [Value], record: &Value, id: &str) -> Option<&'a Value> {
  messages
    .iter()
    .rev()
    .find(|m| m["role"] == "assistant")
    .filter(|m| {
      m["id"] == id
        && m["id"] != record["stopped_message_id"]
        && m["is_completed"] == true
        && m["content"]
          .as_str()
          .is_some_and(|text| !text.trim().is_empty())
    })
}

fn model_questions(set: &Value, accept: impl Fn(&str) -> bool) -> Vec<Value> {
  if set["status"] != "ready" {
    return Vec::new();
  }
  set["questions"]
    .as_array()
    .into_iter()
    .flatten()
    .filter(|item| item["source"] == "model")
    .filter_map(|item| item["text"].as_str())
    .filter(|text| accept(text))
    .map(|text| json!({"question":text.trim(),"source":"model"}))
    .collect()
}

fn include_knowledge(policy: &Value, set: &Value) -> bool {
  let knowledge_mode = policy["mode"] != "generated";
  match set["status"].as_str() {
    Some("ready") => knowledge_mode,
    Some("failed") => knowledge_mode || policy["knowledge_fallback"] == true,
    Some("suppressed") => knowledge_mode && set["suppression_reason"] == "no_candidates",
    _ => false,
  }
}

fn knowledge_sources(policy: &Value, answer: &Value, catalog: &Catalog) -> BTreeMap<String, Value> {
  // Business libraries stay outside the engine's native KB scope. Only use
  // evidence retrieved for this exact turn and still visible to the caller.
  if !policy["request_id"].is_string() || policy["request_id"] != answer["request_id"] {
    return BTreeMap::new();
  }
  policy["knowledge_ids"]
    .as_array()
    .into_iter()
    .flatten()
    .filter_map(Value::as_str)
    .filter_map(|id| Some((id.to_owned(), catalog.sources.get(id)?.clone())))
    .collect()
}

pub(super) async fn bind_model(
  ctx: &Context,
  state: &AppState,
  client: &Client,
  config: &mut Value,
  same_engine: bool,
) {
  let Some(settings) = config
    .get_mut("question_suggestions")
    .and_then(|v| v.get_mut("follow_ups"))
  else {
    return;
  };
  let Some(id) = settings["model_id"].as_str().filter(|id| !id.is_empty()) else {
    return;
  };
  if settings["enabled"] != true || settings["mode"] == "knowledge" {
    return;
  }
  if !id.starts_with("custom:") {
    if !same_engine
      || (ctx.external
        && !client
          .workspace_agent_models(&ctx.scope.token, ctx.workspace)
          .await
          .is_ok_and(|models| {
            models
              .iter()
              .any(|model| model["id"] == id && model["type"] == "KnowledgeQA")
          }))
    {
      settings["model_id"] = json!("");
    }
    return;
  }
  let visibility = if ctx.shared {
    super::ConversationVisibility::Shared
  } else {
    super::ConversationVisibility::Private
  };
  let resolved = async {
    let mut tx = state.pg_pool.begin().await.map_err(unavailable)?;
    let models = models::choices(&mut tx, ctx.workspace, ctx.uid, visibility).await?;
    let model = models
      .iter()
      .find(|model| model["id"] == id)
      .ok_or_else(|| error::ErrorForbidden("追问生成模型已不可用"))?;
    let native = models::bind(
      &mut tx,
      state,
      client,
      &ctx.scope.token,
      ctx.workspace,
      ctx.uid,
      visibility,
      model,
    )
    .await?;
    tx.commit().await.map_err(unavailable)?;
    Ok::<_, actix_web::Error>(native)
  }
  .await;
  match resolved {
    Ok(native) => settings["model_id"] = json!(native),
    // Keep the unavailable alias rather than silently charging a different model.
    Err(_) => tracing::warn!(workspace = %ctx.workspace, "could not bind follow-up model"),
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn only_latest_completed_and_unstopped_answer_is_eligible() {
    let messages = json!([
      {"role":"assistant","id":"old","is_completed":true,"content":"Answer"},
      {"role":"assistant","id":"latest","is_completed":false,"content":"Partial"}
    ]);
    let mut messages = messages.as_array().unwrap().clone();
    assert!(latest_answer(&messages, &Value::Null, "old").is_none());
    assert!(latest_answer(&messages, &Value::Null, "latest").is_none());
    messages[1]["is_completed"] = json!(true);
    assert!(latest_answer(&messages, &json!({"stopped_message_id":"latest"}), "latest").is_none());
    assert!(latest_answer(&messages, &Value::Null, "latest").is_some());
    assert!(!enabled(&json!({"plain_active":true,"follow_up":{}})));
  }

  #[test]
  fn knowledge_follow_ups_require_current_readable_evidence_and_respect_suppression() {
    let policy = json!({"request_id":"turn","knowledge_ids":["hit","revoked"],"mode":"hybrid"});
    let catalog = Catalog {
      items: vec![],
      sources: BTreeMap::from([("hit".into(), json!({})), ("other".into(), json!({}))]),
    };
    let sources = knowledge_sources(&policy, &json!({"request_id":"turn"}), &catalog);
    assert_eq!(
      sources.keys().map(String::as_str).collect::<Vec<_>>(),
      ["hit"]
    );
    assert!(knowledge_sources(&policy, &json!({"request_id":"different"}), &catalog).is_empty());
    for reason in [
      "fallback_answer",
      "answer_asks_question",
      "disabled",
      "empty_answer",
    ] {
      assert!(!include_knowledge(
        &policy,
        &json!({"status":"suppressed","suppression_reason":reason})
      ));
    }
    assert!(include_knowledge(
      &policy,
      &json!({"status":"suppressed","suppression_reason":"no_candidates"})
    ));
    let generated = json!({"mode":"generated","knowledge_fallback":true});
    assert!(include_knowledge(&generated, &json!({"status":"failed"})));
    assert!(!include_knowledge(&generated, &json!({"status":"ready"})));
  }

  #[test]
  fn upstream_suggestions_only_expose_model_question_text() {
    let set = json!({"status":"ready","tenant_id":42,"model_id":"private",
      "questions":[{"text":"Next?","source":"model","id":"internal"},
        {"text":"  ","source":"model"},
        {"text":"Private KB question","source":"faq","knowledge_base_ids":["private"]}]});
    assert_eq!(
      model_questions(&set, |s| !s.trim().is_empty()),
      [json!({"question":"Next?","source":"model"})]
    );
  }
}
