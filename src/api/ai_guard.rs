//! Review built-in chat responses before delivery and charge the original quota only once.
use crate::{
  biz::ai_safety::{frames, terminal, Guard, Output, Reject},
  state::AppState,
};
use actix_web::{web::Data, HttpResponse};
use appflowy_ai_client::{usage::ChatUsage, AIModel, ChatRequestParams};
use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use serde_json::Value;
use sqlx::PgPool;
use std::{pin::Pin, time::Duration};

type Upstream = Pin<Box<dyn Stream<Item = anyhow::Result<Bytes>> + Send>>;

pub(super) fn blocked(guard: &Guard, reason: Reject, stage: &'static str) -> HttpResponse {
  guard.event(stage, Some(reason), 0);
  HttpResponse::Ok()
    .content_type("text/event-stream")
    .insert_header(("Cache-Control", "no-store"))
    .body(terminal(reason, guard.agent))
}

pub(super) async fn check_chat(
  state: &AppState,
  uid: i64,
  model: AIModel,
  workspace: Option<&str>,
  params: &ChatRequestParams,
) -> Result<Guard, HttpResponse> {
  let mut guard = Guard::new(uid, model, workspace, false);
  if let Err(reason) = async {
    guard.configure(state).await?;
    guard.chat(params).await
  }
  .await
  {
    return Err(blocked(&guard, reason, "input"));
  }
  Ok(guard)
}

pub(super) async fn check_agent(
  state: &AppState,
  uid: i64,
  model: AIModel,
  workspace: Option<&str>,
  body: &mut Value,
) -> Result<Guard, HttpResponse> {
  let mut guard = Guard::new(uid, model, workspace, true);
  if let Err(reason) = async {
    guard.configure(state).await?;
    guard.prepare(body).await
  }
  .await
  {
    if body["stream"] == true {
      return Err(blocked(&guard, reason, "input"));
    }
    guard.event("input", Some(reason), 0);
    return Err(HttpResponse::BadRequest().json(reason.error()));
  }
  Ok(guard)
}

pub(super) async fn review_json(guard: &Guard, body: &Value) -> Result<Value, Reject> {
  let mut out = Output::default();
  let result = async {
    out.accept(body, false)?;
    out.release(guard, false, true).await
  }
  .await;
  guard.event(
    "output",
    result.as_ref().err().copied(),
    body["usage"]["total_tokens"].as_i64().unwrap_or(0),
  );
  result
}

pub(super) async fn chat(
  state: Data<AppState>,
  owner: i64,
  model: AIModel,
  params: &ChatRequestParams,
  guard: Guard,
  scene: &'static str,
) -> actix_web::Result<HttpResponse> {
  let route = state
    .chat_client
    .billing_route(model, params.enable_thinking, Some(params));
  match state.chat_client.stream_chat(params, model).await {
    Ok(stream) => {
      let stream = super::ai_billing::shadow(stream, state.pg_pool.clone(), owner, scene, route);
      Ok(review_stream(guard, stream, state.pg_pool.clone(), owner))
    },
    Err(_) => {
      super::ai_billing::record_sample(
        state.pg_pool.clone(),
        owner,
        scene,
        route,
        Default::default(),
        "request_failed",
      );
      Ok(blocked(&guard, Reject::Protocol, "upstream"))
    },
  }
}

pub(super) fn review_stream(
  guard: Guard,
  mut source: Upstream,
  pool: PgPool,
  owner: i64,
) -> HttpResponse {
  let stream = async_stream::stream! {
    let mut out = Output::default();
    let mut usage = ChatUsage::default();
    let mut tokens = 0;
    let mut delivered = false;
    let mut heartbeat = tokio::time::interval(Duration::from_secs(12));
    heartbeat.tick().await;
    let error = loop {
      let next = tokio::select! {
        next = source.next() => next,
        _ = heartbeat.tick() => {
          yield Ok::<_, actix_web::Error>(Bytes::from_static(b": checking\n\n"));
          continue;
        }
      };
      let last = next.is_none();
      if let Some(part) = next {
        let Ok(bytes) = part else { break Reject::Protocol; };
        tokens += usage.push(&bytes);
        if let Err(reason) = out.push(&bytes) { break reason; }
        if !guard.segmented || !out.ready() { continue; }
      }
      let body = match out.release(&guard, true, last).await {
        Ok(v) => v,
        Err(reason) => break reason,
      };
      if !delivered && super::ai::record_ai_chat_usage_by_uid(&pool, owner).await.is_err() {
        break Reject::Unavailable;
      }
      if last && super::ai::record_chat_tokens(&pool, owner, tokens).await.is_err() {
        break Reject::Unavailable;
      }
      delivered = true;
      yield Ok(frames(body));
      if last {
        guard.event("output", None, tokens);
        yield Ok(Bytes::from_static(b"data: [DONE]\n\n"));
        return;
      }
    };
    guard.event(if delivered { "partial" } else { "output" }, Some(error), tokens);
    yield Ok(terminal(error, guard.agent));
  };
  HttpResponse::Ok()
    .content_type("text/event-stream")
    .insert_header(("Cache-Control", "no-store"))
    .insert_header(("X-Accel-Buffering", "no"))
    .streaming(stream)
}
