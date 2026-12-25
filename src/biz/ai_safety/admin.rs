use super::Reject;
use appflowy_ai_client::AIModel;
use prometheus_client::{
  encoding::EncodeLabelSet,
  metrics::{counter::Counter, family::Family},
  registry::Registry,
};
use std::sync::LazyLock;

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct Outcome {
  model: String,
  stage: String,
  reason: String,
}
static EVENTS: LazyLock<Family<Outcome, Counter>> = LazyLock::new(Family::default);

pub(crate) fn register(registry: &mut Registry) {
  registry.register(
    "ai_safety_decisions",
    "Built-in model moderation results",
    EVENTS.clone(),
  );
}

pub(super) fn record(model: AIModel, stage: &'static str, reason: Option<Reject>) {
  let reason = match reason {
    Some(Reject::Risk(s)) => s,
    Some(Reject::Unavailable) => "unavailable",
    Some(Reject::Limited) => "limited",
    Some(Reject::Protocol) => "protocol",
    Some(Reject::Unsupported) => "unsupported",
    None => "pass",
  };
  EVENTS
    .get_or_create(&Outcome {
      model: model.to_str().into(),
      stage: stage.into(),
      reason: reason.into(),
    })
    .inc();
}

// Only an operator can opt in to incremental delivery. Default to full review on a missing or invalid flag.
pub(super) fn segmented() -> bool {
  std::env::var("PONYNOTES_AI_SAFETY_STREAM").as_deref() == Ok("segmented")
}

// Bound memory and isolate the actor from the workspace payer.
use std::{
  collections::HashMap,
  sync::Mutex,
  time::{Duration, Instant},
};
const WINDOW: Duration = Duration::from_secs(60);
const CAP: usize = 16384;
static RISKS: LazyLock<Mutex<HashMap<i64, (Instant, u8)>>> = LazyLock::new(Default::default);
pub(super) fn mark(uid: i64) {
  let mut counts = RISKS.lock().unwrap_or_else(|e| e.into_inner());
  if counts.len() >= CAP && !counts.contains_key(&uid) {
    counts.retain(|_, (start, _)| start.elapsed() < WINDOW);
    if counts.len() >= CAP {
      return;
    }
  }
  let item = counts.entry(uid).or_insert((Instant::now(), 0));
  if item.0.elapsed() >= WINDOW {
    *item = (Instant::now(), 0);
  }
  item.1 = item.1.saturating_add(1);
}
pub(super) fn limited(uid: i64) -> bool {
  RISKS
    .lock()
    .unwrap_or_else(|e| e.into_inner())
    .get(&uid)
    .is_some_and(|(start, count)| start.elapsed() < WINDOW && *count >= 8)
}

use crate::{biz::authentication::jwt::UserUuid, state::AppState};
use actix_web::{error, web, HttpResponse};
use redis::AsyncCommands;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

const KEY: &str = "ponynotes:ai_safety:policy:v1";

/// Live settings can only add restrictions. Secrets and external data routing
/// are deployment options and cannot be changed by this endpoint.
#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Policy {
  pub(super) full_review: bool,
  pub(super) text_only: bool,
  pub(super) blocked_phrases: Vec<String>,
}

impl Policy {
  fn valid(&self) -> bool {
    self.blocked_phrases.len() <= 32
      && self
        .blocked_phrases
        .iter()
        .all(|p| p.len() <= 256 && super::policy::compact(p).chars().count() >= 4)
  }
}

fn admins() -> Option<String> {
  std::env::var("PONYNOTES_AI_SAFETY_ADMINS")
    .ok()
    .filter(|s| !s.trim().is_empty())
}
fn authorize(user: &UserUuid) -> actix_web::Result<()> {
  if admins().is_some_and(|list| {
    list
      .split(',')
      .any(|s| Uuid::parse_str(s.trim()).ok() == Some(**user))
  }) {
    Ok(())
  } else {
    Err(error::ErrorForbidden("无权管理模型安全策略"))
  }
}

pub(super) async fn load(state: &AppState) -> Result<Policy, Reject> {
  if admins().is_none() {
    return Ok(Policy::default());
  }
  let mut redis = state.redis_connection_manager.clone();
  let raw: Option<String> = tokio::time::timeout(Duration::from_secs(2), redis.get(KEY))
    .await
    .map_err(|_| Reject::Unavailable)?
    .map_err(|_| Reject::Unavailable)?;
  match raw {
    None => Ok(Policy::default()),
    Some(raw) => serde_json::from_str::<Policy>(&raw)
      .ok()
      .filter(Policy::valid)
      .ok_or(Reject::Unavailable),
  }
}

pub(crate) async fn read_policy(
  user: UserUuid,
  state: web::Data<AppState>,
) -> actix_web::Result<HttpResponse> {
  authorize(&user)?;
  let policy = load(&state)
    .await
    .map_err(|_| error::ErrorServiceUnavailable("读取策略失败"))?;
  Ok(
    HttpResponse::Ok()
      .insert_header(("Cache-Control", "no-store"))
      .json(policy),
  )
}
pub(crate) async fn update_policy(
  user: UserUuid,
  state: web::Data<AppState>,
  policy: web::Json<Policy>,
) -> actix_web::Result<HttpResponse> {
  authorize(&user)?;
  if !policy.valid() {
    return Err(error::ErrorBadRequest(
      "最多 32 个短语，每项至少 4 个有效字符且最多 256 字节",
    ));
  }
  let mut redis = state.redis_connection_manager.clone();
  let raw = serde_json::to_string(&policy.into_inner()).map_err(error::ErrorBadRequest)?;
  let _: () = redis
    .set(KEY, raw)
    .await
    .map_err(|_| error::ErrorServiceUnavailable("保存策略失败"))?;
  tracing::info!(target:"ai_safety",actor=%*user,"operator updated built-in safety policy");
  Ok(HttpResponse::NoContent().finish())
}
