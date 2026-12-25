//! Review built-in chat responses before delivery and charge the original quota only once.
use crate::{
  biz::ai_safety::{frames, terminal, Guard, Output, Reject},
  biz::subscription::ops::record_usage,
  state::AppState,
};
use actix_web::{web::Data, HttpResponse};
use appflowy_ai_client::{usage::ChatUsage, AIModel, ChatRequestParams};
use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use shared_entity::dto::subscription_dto::{UsageRecordRequest, UsageType};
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

// Keep each route's quota check and usage counter paired.
pub(super) enum Charge {
  Workspace(uuid::Uuid),
  User(i64),
}

impl Charge {
  async fn record(&self, pool: &PgPool) -> Result<(), app_error::AppError> {
    match self {
      Self::Workspace(id) => database::ai_usage::increment_ai_usage(pool, id).await,
      Self::User(uid) => {
        record_usage(
          pool,
          *uid,
          UsageRecordRequest {
            usage_type: UsageType::AiChat,
            usage_count: 1,
            usage_date: None,
          },
        )
        .await
      },
    }
  }
}

pub(super) async fn chat(
  state: Data<AppState>,
  owner: Charge,
  model: AIModel,
  params: &ChatRequestParams,
  guard: Guard,
) -> actix_web::Result<HttpResponse> {
  match state.chat_client.stream_chat(params, model).await {
    Ok(stream) => Ok(review_stream(guard, stream, state.pg_pool.clone(), owner)),
    Err(_) => Ok(blocked(&guard, Reject::Protocol, "upstream")),
  }
}

fn review_stream(guard: Guard, mut source: Upstream, pool: PgPool, owner: Charge) -> HttpResponse {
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
      if !delivered && owner.record(&pool).await.is_err() {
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
