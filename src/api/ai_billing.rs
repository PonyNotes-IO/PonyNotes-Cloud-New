//! Personal, opt-in, single-completion pilot. Agent callbacks remain telemetry-only.
use crate::{
  biz::{
    ai_billing::{self as wallet, money, Meter, Reservation, Turn},
    ai_safety::{frames, Guard, Output},
    authentication::jwt::UserUuid,
  },
  state::AppState,
};
use actix_web::{error, web, HttpRequest, HttpResponse, Result};
use appflowy_ai_client::{AIModel, ChatRequestParams};
use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::{pin::Pin, time::Duration};
use uuid::Uuid;

pub fn scope() -> actix_web::Scope {
  web::scope("/credits")
    .route("/balance", web::get().to(balance))
    .route("/ledger", web::get().to(ledger))
    .route("/requests/{id}", web::get().to(receipt))
    .route("/requests/{id}/stop", web::post().to(stop))
}
fn unavailable(e: impl std::fmt::Display) -> actix_web::Error {
  tracing::warn!(error=%e,"Billing temporarily unavailable");
  error::ErrorServiceUnavailable("AI 积分服务暂不可用")
}
async fn uid(state: &AppState, user: &UserUuid) -> Result<i64> {
  state
    .user_cache
    .get_user_uid(user)
    .await
    .map_err(unavailable)
}
fn reply(v: Value) -> HttpResponse {
  HttpResponse::Ok()
    .insert_header(("Cache-Control", "no-store"))
    .json(v)
}
#[derive(Deserialize)]
struct Query {
  workspace_id: Option<Uuid>,
  cursor: Option<i64>,
}

async fn balance(
  user: UserUuid,
  state: web::Data<AppState>,
  q: web::Query<Query>,
) -> Result<HttpResponse> {
  let actor = uid(&state, &user).await?;
  let owner = super::ai::resource_owner_uid(
    &state,
    actor,
    q.workspace_id.map(|id| id.to_string()).as_deref(),
  )
  .await?;
  let pool = &state.pg_pool;
  if actor != owner || !wallet::enrolled(pool, actor).await.map_err(unavailable)? {
    return Ok(reply(
      json!({"mode":"LEGACY_CALLS","self_paid":actor==owner}),
    ));
  }
  let (available, frozen, expiry) = balances(pool, actor).await.map_err(unavailable)?;
  let skus = active_prices(pool).await.map_err(unavailable)?;
  let mut offers = Vec::new();
  for model in state.chat_client.get_available_models() {
    let (provider, deployment) = state.chat_client.billing_route(model, false, None);
    if let Some(sku) = skus
      .iter()
      .find(|s| s["provider"] == provider && s["deployment"] == deployment)
    {
      let mut offer = sku.clone();
      offer["model"] = json!(model.to_str());
      offers.push(offer);
    }
  }
  Ok(reply(
    json!({"mode":if wallet::pilot() && !offers.is_empty(){"CREDITS"}else{"LEGACY_CALLS"},"self_paid":true,"available":money(available),"frozen":money(frozen),"expires_at":expiry,"offers":offers}),
  ))
}

type Balances = (Decimal, Decimal, Option<chrono::DateTime<chrono::Utc>>);

async fn balances(pool: &PgPool, actor: i64) -> sqlx::Result<Balances> {
  sqlx::query_as(
    "SELECT COALESCE(sum(remaining-frozen) FILTER (WHERE expires_at>now()),0),
            COALESCE(sum(frozen),0),
            min(expires_at) FILTER (WHERE expires_at>now() AND remaining>frozen)
       FROM af_ai_credit_bucket WHERE uid=$1 AND starts_at<=now()",
  )
  .bind(actor)
  .fetch_one(pool)
  .await
}

async fn active_prices(pool: &PgPool) -> sqlx::Result<Vec<Value>> {
  sqlx::query_scalar(
    "SELECT jsonb_build_object(
       'provider',provider,'deployment',deployment,'version',version,
       'input',price_in::text,'cached',price_cache::text,'output',price_out::text,
       'markup',markup::text,'input_cap',input_cap,'output_cap',output_cap)
     FROM af_ai_price_version WHERE enabled",
  )
  .fetch_all(pool)
  .await
}

async fn ledger(
  user: UserUuid,
  state: web::Data<AppState>,
  q: web::Query<Query>,
) -> Result<HttpResponse> {
  let actor = uid(&state, &user).await?;
  let items = entries(&state.pg_pool, actor, q.cursor.unwrap_or(i64::MAX))
    .await
    .map_err(unavailable)?;
  Ok(reply(json!({"items":items})))
}

// A multi-bucket hold is one user operation. Only expose retail rates.
async fn entries(pool: &PgPool, actor: i64, cursor: i64) -> sqlx::Result<Vec<Value>> {
  sqlx::query_scalar(
    "SELECT jsonb_build_object(
       'id',l.id,'kind',l.kind,'amount',round(COALESCE(t.reserved,l.amount),2)::text,
       'time',l.created_at,'request_id',t.request_id,'source',b.source,'expires_at',b.expires_at,
       'scene',t.scene,'model',t.price->>'deployment','usage',c.usage_detail,
       'status',t.status,'total',round(t.charged,2)::text,'version',t.price->>'version',
       'unit_input',t.price->>'price_in','unit_output',t.price->>'price_out',
       'unit_cached',t.price->>'price_cache','markup',t.price->>'markup',
       'debits',(SELECT jsonb_agg(jsonb_build_object('source',src.source,
                   'expires_at',src.expires_at,'amount',round(d.amount,2)::text) ORDER BY src.expires_at,src.id)
                 FROM af_ai_credit_ledger d JOIN af_ai_credit_bucket src ON src.id=d.bucket_id
                 WHERE d.turn_id=t.id AND d.kind='DEBIT' AND src.uid=$1))
     FROM af_ai_credit_ledger l JOIN af_ai_credit_bucket b ON b.id=l.bucket_id
     LEFT JOIN af_ai_billing_turn t ON t.id=l.turn_id
     LEFT JOIN af_ai_model_call c ON c.turn_id=t.id
     WHERE b.uid=$1 AND l.id<$2 AND (l.kind IN ('GRANT','EXPIRE') OR
       (l.kind='HOLD' AND l.id=(SELECT min(s.id) FROM af_ai_credit_ledger s
                               WHERE s.turn_id=l.turn_id AND s.kind='HOLD')))
     ORDER BY l.id DESC LIMIT 40"
  ).bind(actor).bind(cursor).fetch_all(pool).await
}

async fn receipt(
  user: UserUuid,
  state: web::Data<AppState>,
  id: web::Path<Uuid>,
) -> Result<HttpResponse> {
  let actor = uid(&state, &user).await?;
  let row = lookup(&state.pg_pool, actor, *id)
    .await
    .map_err(unavailable)?
    .ok_or_else(|| error::ErrorNotFound("无此账单"))?;
  Ok(reply(row))
}

async fn lookup(pool: &PgPool, actor: i64, id: Uuid) -> sqlx::Result<Option<Value>> {
  sqlx::query_scalar(
    "SELECT jsonb_build_object('request_id',request_id,'status',status,
       'credits',round(charged,2)::text,'reserved',round(reserved,2)::text,
       'model',price->>'deployment','usage',c.usage_detail,'reason',reason)
     FROM af_ai_billing_turn t LEFT JOIN af_ai_model_call c ON c.turn_id=t.id
     WHERE actor_uid=$1 AND request_id=$2",
  )
  .bind(actor)
  .bind(id)
  .fetch_optional(pool)
  .await
}

/// Never block access to a saved conversation on a temporary billing outage.
pub(super) async fn refresh_pending(pool: &PgPool, actor: i64, record: &mut Value) {
  let Some(messages) = record
    .get_mut("plain_messages")
    .and_then(Value::as_array_mut)
  else {
    return;
  };
  let ids: Vec<Uuid> = messages
    .iter()
    .filter(|m| m["billing"]["status"] == "PENDING_USAGE")
    .filter_map(|m| m["billing"]["request_id"].as_str()?.parse().ok())
    .collect();
  if ids.is_empty() {
    return;
  }
  let Ok(rows) = sqlx::query_as::<_, (Uuid,String,Decimal)>(
    "SELECT request_id,status,charged FROM af_ai_billing_turn WHERE actor_uid=$1 AND request_id=ANY($2)"
  ).bind(actor).bind(ids).fetch_all(pool).await else {return};
  for row in messages {
    if let Some((_, status, charged)) = rows
      .iter()
      .find(|(id, _, _)| row["billing"]["request_id"] == id.to_string())
    {
      row["billing"]["status"] = json!(status);
      row["billing"]["credits"] = json!(money(*charged));
    }
  }
}

async fn stop(
  user: UserUuid,
  state: web::Data<AppState>,
  id: web::Path<Uuid>,
) -> Result<HttpResponse> {
  let actor = uid(&state, &user).await?;
  sqlx::query("UPDATE af_ai_billing_turn SET stop_requested=true WHERE actor_uid=$1 AND request_id=$2 AND status='RESERVED'")
 .bind(actor).bind(*id).execute(&state.pg_pool).await.map_err(unavailable)?;
  Ok(HttpResponse::NoContent().finish())
}

pub enum Decision {
  Legacy,
  Reject(HttpResponse),
  Run(Turn),
}
pub async fn decide(
  state: &AppState,
  actor: i64,
  owner: i64,
  workspace: Option<Uuid>,
  request: Uuid,
  scene: &str,
  model: AIModel,
  messages: &Value,
  identity: &Value,
) -> Result<Decision> {
  let pool = &state.pg_pool;
  if !wallet::pilot()
    || actor != owner
    || !wallet::enrolled(pool, actor).await.map_err(unavailable)?
  {
    return Ok(Decision::Legacy);
  }
  let (provider, deployment) = state.chat_client.billing_route(model, false, None);
  let Some(price) = wallet::price(pool, &provider, &deployment)
    .await
    .map_err(unavailable)?
  else {
    let paused = sqlx::query_scalar::<_, bool>(
      "SELECT EXISTS(SELECT 1 FROM af_ai_price_version WHERE provider=$1 AND deployment=$2)",
    )
    .bind(&provider)
    .bind(&deployment)
    .fetch_one(pool)
    .await
    .map_err(unavailable)?;
    if paused {
      return Ok(Decision::Reject(HttpResponse::ServiceUnavailable().json(
        json!({
          "code":"AI_PRICE_PAUSED","message":"该模型已暂停积分试用，请选择其他模型"
        }),
      )));
    }
    return Ok(Decision::Legacy);
  };
  let result = wallet::reserve(
    pool, actor, workspace, request, scene, price, messages, identity,
  )
  .await
  .map_err(unavailable)?;
  let reject = match result {
    Reservation::New(turn) => return Ok(Decision::Run(turn)),
    Reservation::Insufficient(avail, min) => HttpResponse::PaymentRequired().json(json!({
      "code":"AI_CREDITS_INSUFFICIENT", "available":money(avail), "required":money(min),
      "message":format!("测试积分不足，可用 {}，本次最多需要 {} 积分",money(avail),money(min))
    })),
    Reservation::TooLarge => HttpResponse::BadRequest().json(json!({
      "code":"AI_INPUT_LIMIT", "message":"超出测试模型的计费范围，请缩短输入"
    })),
    Reservation::Conflict => HttpResponse::Conflict().json(json!({
      "code":"AI_REQUEST_CONFLICT", "message":"请求编号重复，请重新发起"
    })),
    Reservation::Existing(value) if value["status"] == "RELEASED" => released(),
    Reservation::Existing(value) => HttpResponse::Conflict().json(json!({
      "code":"AI_REQUEST_EXISTS", "message":"本次请求已处理，请查看积分明细", "billing":value
    })),
  };
  Ok(Decision::Reject(reject))
}

pub fn released() -> HttpResponse {
  HttpResponse::Conflict().json(json!({
    "code":"AI_REQUEST_RELEASED","message":"请求失败，已释放预留积分，请重新发送"
  }))
}

pub async fn pilot_chat(
  req: &HttpRequest,
  state: &AppState,
  user: &UserUuid,
  owner: i64,
  workspace: Option<Uuid>,
  p: &ChatRequestParams,
  default_model: AIModel,
) -> Result<Option<HttpResponse>> {
  if !wallet::pilot()
    || p.has_images
    || p.has_files
    || p.enable_thinking
    || p.enable_web_search
    || p.images.is_some()
    || p.files.is_some()
  {
    return Ok(None);
  }
  let Some(header) = req.headers().get("X-Pony-AI-Request") else {
    return Ok(None);
  };
  let id = header
    .to_str()
    .ok()
    .and_then(|s| s.parse().ok())
    .ok_or_else(|| error::ErrorBadRequest("Invalid AI request ID"))?;
  let model = match p.preferred_model.as_deref() {
    None | Some("Auto" | "auto") => default_model,
    Some("DeepSeek") => AIModel::DeepSeek,
    Some("通义千问") => AIModel::Qwen3VlPlus,
    Some("豆包") => AIModel::Doubao,
    Some(s) => match AIModel::from_str(s) {
      Some(m) => m,
      None => return Ok(None),
    },
  };
  if !state.chat_client.is_model_available(model) {
    return Ok(None);
  }
  let actor = uid(state, user).await?;
  let guard = match super::ai_guard::check_chat(
    state,
    actor,
    model,
    workspace.as_ref().map(Uuid::to_string).as_deref(),
    p,
  )
  .await
  {
    Ok(guard) => guard,
    Err(response) => return Ok(Some(response)),
  };
  let messages = state.chat_client.billing_messages(p);
  let scene = if req.path().ends_with("/chat/session") {
    "chat_session"
  } else {
    "chat_stream"
  };
  let turn = match decide(
    state, actor, owner, workspace, id, scene, model, &messages, &messages,
  )
  .await?
  {
    Decision::Legacy => return Ok(None),
    Decision::Reject(response) => return Ok(Some(response)),
    Decision::Run(turn) => turn,
  };
  let response = invoke(state, &turn, model, messages, true).await?;
  let pool = state.pg_pool.clone();
  let (tx, rx) = tokio::sync::mpsc::channel::<Bytes>(16);
  let reserved = money(turn.reserved);
  tokio::spawn(async move {
    let mut meter = Meter::default();
    let reason = tokio::time::timeout(
      Duration::from_secs(600),
      pump(
        &pool,
        &turn,
        &tx,
        &mut meter,
        &guard,
        response.bytes_stream(),
      ),
    )
    .await
    .unwrap_or("timeout");
    // A client may close its stream just before the explicit stop reaches Cloud.
    // Drop the upstream immediately and only use a snapshot received before disconnect.
    let reason = if reason == "disconnected" {
      tokio::time::sleep(Duration::from_millis(350)).await;
      let stopped =
        sqlx::query_scalar::<_, bool>("SELECT stop_requested FROM af_ai_billing_turn WHERE id=$1")
          .bind(turn.id)
          .fetch_one(&pool)
          .await
          .unwrap_or(false);
      if stopped {
        "stopped"
      } else {
        reason
      }
    } else {
      reason
    };
    let result = settle(&pool, &turn, &meter, reason).await;
    if matches!(reason, "success" | "stopped") {
      count_usage(&pool, turn.uid, &meter);
    }
    let frame = if reason == "success" {
      json!({"billing":result})
    } else {
      json!({"error":{"message":"生成已中断，请查看积分明细"},"billing":result})
    };
    let _ = tx
      .send(Bytes::from(format!("data: {frame}\n\ndata: [DONE]\n\n")))
      .await;
  });
  Ok(Some(
    HttpResponse::Ok()
      .content_type("text/event-stream")
      .insert_header(("Cache-Control", "no-store"))
      .insert_header(("X-Accel-Buffering", "no"))
      .insert_header(("X-Pony-AI-Request", id.to_string()))
      .insert_header(("X-Pony-AI-Hold", reserved))
      .streaming(tokio_stream::wrappers::ReceiverStream::new(rx).map(Ok::<_, actix_web::Error>)),
  ))
}

pub async fn invoke(
  state: &AppState,
  turn: &Turn,
  model: AIModel,
  messages: Value,
  stream: bool,
) -> Result<reqwest::Response> {
  let body = json!({"messages":messages,"stream":stream,"max_tokens":turn.price.output_cap,"user":turn.uid.to_string()});
  match state.chat_client.agent_completion(model, body).await {
    Ok(r) if r.status().is_success() => Ok(r),
    response => {
      let code = response.ok().map(|r| r.status().as_u16()).unwrap_or(0);
      settle(
        &state.pg_pool,
        turn,
        &Meter::default(),
        &format!("upstream_{code}"),
      )
      .await;
      Err(error::ErrorBadGateway("内置模型连接失败，本次未扣积分"))
    },
  }
}

async fn pump<S, E>(
  pool: &PgPool,
  turn: &Turn,
  tx: &tokio::sync::mpsc::Sender<Bytes>,
  meter: &mut Meter,
  guard: &Guard,
  mut stream: S,
) -> &'static str
where
  S: Stream<Item = std::result::Result<Bytes, E>> + Unpin,
{
  let mut output = Output::default();
  let mut tick = tokio::time::interval(Duration::from_secs(1));
  loop {
    tokio::select! {
      _ = tx.closed() => return "disconnected",
      _ = tick.tick() => {
        let running = sqlx::query_scalar::<_,bool>(
          "SELECT NOT stop_requested AND status='RESERVED' AND deadline>now()
             FROM af_ai_billing_turn WHERE id=$1"
        ).bind(turn.id).fetch_one(pool).await;
        match running {
          Ok(true) => {},
          Ok(false) => return "stopped",
          Err(_) => return "storage_error",
        }
      }
      chunk = stream.next() => {
        let Some(Ok(bytes)) = chunk else { return "interrupted" };
        meter.feed(&bytes);
        if meter.failed { return "provider_error" }
        if let Err(reason) = output.push(&bytes) {
          guard.event("output", Some(reason), 0);
          return "review_failed";
        }
        if meter.done {
          if !meter.answer || !meter.finished { return "empty_or_incomplete"; }
          // A pilot turn settles as a unit. Never send unreviewed provider events.
          let body = match output.release(guard, true, true).await {
            Ok(body) => body,
            Err(reason) => {
              guard.event("output", Some(reason), 0);
              return "review_failed";
            }
          };
          if tx.send(frames(body)).await.is_err() { return "disconnected"; }
          guard.event("output", None, meter.usage.map_or(0, |u| u.input + u.output));
          return "success";
        }
      }
    }
  }
}

pub async fn settle(pool: &PgPool, turn: &Turn, m: &Meter, reason: &str) -> Value {
  for delay in [0, 100, 500] {
    if delay > 0 {
      tokio::time::sleep(Duration::from_millis(delay)).await;
    }
    match turn.finish(pool, m, reason).await {
      Ok(value) => return value,
      Err(e) => tracing::warn!(turn=%turn.id,error=%e,"Settlement failed"),
    }
  }
  json!({"status":"PENDING_USAGE","request_id":turn.request})
}

pub fn count_usage(pool: &PgPool, uid: i64, m: &Meter) {
  let Some(u) = m.usage else { return };
  let pool = pool.clone();
  tokio::spawn(async move {
    use shared_entity::dto::subscription_dto::{UsageRecordRequest, UsageType};
    let payload = UsageRecordRequest {
      usage_type: UsageType::AiTokens,
      usage_count: u.input + u.output,
      usage_date: None,
    };
    if let Err(e) = crate::biz::subscription::ops::record_usage(&pool, uid, payload).await {
      tracing::warn!(error=%e,"AI daily statistics unavailable");
    }
  });
}

type Upstream = Pin<Box<dyn Stream<Item = anyhow::Result<Bytes>> + Send>>;
struct ShadowSample {
  pool: PgPool,
  owner: i64,
  scene: &'static str,
  route: (String, String),
  meter: Meter,
  outcome: &'static str,
}

impl Drop for ShadowSample {
  fn drop(&mut self) {
    if tokio::runtime::Handle::try_current().is_ok() {
      record_sample(
        self.pool.clone(),
        self.owner,
        self.scene,
        std::mem::take(&mut self.route),
        std::mem::take(&mut self.meter),
        self.outcome,
      );
    }
  }
}

pub fn shadow(
  mut stream: Upstream,
  pool: PgPool,
  owner: i64,
  scene: &'static str,
  route: (String, String),
) -> Upstream {
  if !wallet::collecting() {
    return stream;
  }
  let mut sample = ShadowSample {
    pool,
    owner,
    scene,
    route,
    meter: Meter::default(),
    outcome: "disconnected",
  };
  Box::pin(async_stream::stream! {
    while let Some(item) = stream.next().await {
      let m = &mut sample.meter;
      match &item {Ok(bytes) => {m.feed(bytes);}, Err(_) => m.failed = true}
      if m.failed || m.done {
        sample.outcome = if m.failed {"error"} else if m.usage.is_none() {"missing_usage"} else {"success"};
        drop(sample);
        yield item;
        while let Some(item)=stream.next().await {yield item;}
        return;
      }
      yield item;
    }
    sample.outcome = "interrupted";
  })
}
pub fn record_sample(
  pool: PgPool,
  owner: i64,
  scene: &'static str,
  route: (String, String),
  meter: Meter,
  outcome: &'static str,
) {
  if !wallet::collecting() {
    return;
  }
  tokio::spawn(async move {
    let save = async {
      let price = wallet::price(&pool, &route.0, &route.1).await?;
      let mut db = pool.acquire().await?;
      wallet::sample(
        &mut db,
        None,
        owner,
        scene,
        (&route.0, &route.1),
        price.as_ref(),
        &meter,
        outcome,
      )
      .await
    };
    if let Err(e) = save.await {
      tracing::warn!(error=%e,"Unable to save AI shadow sample")
    }
  });
}

#[cfg(test)]
mod tests {
  use super::*;

  #[sqlx::test(migrations = false)]
  async fn sse_to_receipt_and_early_cancel(pool: PgPool) {
    sqlx::raw_sql(include_str!(
      "../../migrations/20261225000000_ai_credit_pilot.sql"
    ))
    .execute(&pool)
    .await
    .unwrap();
    sqlx::raw_sql("INSERT INTO af_ai_pilot(uid) VALUES(10); INSERT INTO af_ai_price_version(provider,deployment,version,input_cap,output_cap,price_in,price_cache,price_out,cost_in,cost_cache,cost_out,enabled)
  VALUES('mock','test','v1',8192,2048,2,0.4,6,1,0.2,3,true)").execute(&pool).await.unwrap();
    let p = wallet::price(&pool, "mock", "test").await.unwrap().unwrap();
    let content = json!([{"role":"user","content":"test"}]);
    for reason in ["success", "stopped", "interrupted", "provider_error"] {
      let Reservation::New(t) = wallet::reserve(
        &pool,
        10,
        None,
        Uuid::new_v4(),
        "chat",
        p.clone(),
        &content,
        &content,
      )
      .await
      .unwrap() else {
        panic!()
      };
      let guard = Guard::new(10, AIModel::DeepSeek, None, false);
      let (sender, mut receiver) = tokio::sync::mpsc::channel(16);
      let mut m = Meter::default();
      let mut s =
        "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n"
          .to_string();
      if reason == "success" {
        s.push_str(
          "data: {\"usage\":{\"prompt_tokens\":33,\"completion_tokens\":10}}\n\ndata: [DONE]\n\n",
        )
      }
      if reason == "provider_error" {
        s.push_str("data: {\"error\":{\"message\":\"upstream\"}}\n\n")
      }
      if reason == "stopped" {
        sqlx::query("UPDATE af_ai_billing_turn SET stop_requested=true WHERE id=$1")
          .bind(t.id)
          .execute(&pool)
          .await
          .unwrap();
        let wait = futures_util::stream::pending::<std::result::Result<Bytes, ()>>();
        assert_eq!(
          pump(&pool, &t, &sender, &mut m, &guard, wait).await,
          "stopped"
        );
      } else {
        let chunks = futures_util::stream::iter(
          s.as_bytes()
            .chunks(3)
            .map(|b| Ok::<_, ()>(Bytes::copy_from_slice(b))),
        );
        assert_eq!(
          pump(&pool, &t, &sender, &mut m, &guard, chunks).await,
          reason
        );
        if reason == "success" {
          assert!(String::from_utf8_lossy(&receiver.try_recv().unwrap()).contains("ok"));
        } else {
          assert!(receiver.try_recv().is_err());
        }
      }
      let result = t.finish(&pool, &m, reason).await.unwrap();
      let bill = lookup(&pool, 10, t.request).await.unwrap().unwrap();
      assert_eq!(bill["status"], result["status"]);
      assert!(lookup(&pool, 11, t.request).await.unwrap().is_none());
      assert_eq!(
        result["status"],
        match reason {
          "success" => "SETTLED",
          "stopped" => "PENDING_USAGE",
          _ => "RELEASED",
        }
      );
    }
    let used: Decimal =
      sqlx::query_scalar("SELECT sum(amount) FROM af_ai_credit_ledger WHERE kind='DEBIT'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(used, Decimal::new(1, 2));
    let ledger = entries(&pool, 10, i64::MAX).await.unwrap();
    assert_eq!(ledger.len(), 5);
    assert_eq!(ledger[3]["debits"][0]["amount"], "0.01");
    assert_eq!(ledger[3]["version"], "v1");
    assert_eq!(ledger[4]["kind"], "GRANT");
    assert!(entries(&pool, 11, i64::MAX).await.unwrap().is_empty());
    assert_eq!(
      entries(&pool, 10, ledger[3]["id"].as_i64().unwrap())
        .await
        .unwrap()
        .len(),
      1
    );
    let offers = active_prices(&pool).await.unwrap();
    assert_eq!(offers.len(), 1);
    assert!(!json!([&ledger, offers]).to_string().contains("cost_"));
    let mut history = json!({"plain_messages":[{"billing":{
      "status":"PENDING_USAGE","request_id":ledger[2]["request_id"]
    }}]});
    assert!(balances(&pool, 10).await.unwrap().1 > Decimal::ZERO);
    sqlx::query("UPDATE af_ai_billing_turn SET deadline=now()-interval '1 minute'")
      .execute(&pool)
      .await
      .unwrap();
    wallet::sweep(&pool).await.unwrap();
    refresh_pending(&pool, 10, &mut history).await;
    assert_eq!(
      history["plain_messages"][0]["billing"]["status"],
      "RELEASED"
    );
    let (available, frozen, _) = balances(&pool, 10).await.unwrap();
    assert_eq!((available, frozen), (Decimal::new(2999, 2), Decimal::ZERO));
  }
}
