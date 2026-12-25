#[sqlx::test(migrations = false)]
async fn shadow_and_price_rollover(pool: PgPool) {
  let p = setup(&pool).await;
  let mut db = pool.acquire().await.unwrap();
  sample(
    &mut db,
    None,
    1,
    "chat_stream",
    ("mock", "test"),
    Some(&p),
    &meter(),
    "success",
  )
  .await
  .unwrap();
  drop(db);
  let quoted: Decimal =
    sqlx::query_scalar("SELECT quoted FROM af_ai_model_call WHERE turn_id IS NULL")
      .fetch_one(&pool)
      .await
      .unwrap();
  assert_eq!(quoted, d("0.38"));
  assert_eq!(balance(&pool).await, (d("30"), Decimal::ZERO));
  let Reservation::New(t) = attempt(&pool, &p, Uuid::new_v4(), "v1").await else {
    panic!()
  };
  sqlx::raw_sql("UPDATE af_ai_price_version SET enabled=false;
    INSERT INTO af_ai_price_version(provider,deployment,version,input_cap,output_cap,price_in,price_cache,price_out,cost_in,cost_cache,cost_out,enabled)
    VALUES('mock','test','v2',8192,2048,4,0.8,12,1,0.2,3,true)").execute(&pool).await.unwrap();
  assert_eq!(
    t.finish(&pool, &meter(), "success").await.unwrap()["credits"],
    "0.38"
  );
  let new = price(&pool, "mock", "test").await.unwrap().unwrap();
  let mut m = meter();
  assert_eq!(new.quote(m.usage.unwrap()).2, d("0.75"));
  m.usage.as_mut().unwrap().input = 8192;
  assert!(new.covers(m.usage.unwrap()));
  m.usage.as_mut().unwrap().input += 1;
  assert!(!new.covers(m.usage.unwrap()));
  let Reservation::New(t) = attempt(&pool, &new, Uuid::new_v4(), "v2").await else {
    panic!()
  };
  assert_eq!(
    t.finish(&pool, &m, "success").await.unwrap()["status"],
    "RELEASED"
  );
  assert!(price(&pool, "mock", "test").await.unwrap().is_none());
  assert_eq!(balance(&pool).await, (d("29.62"), Decimal::ZERO));
}
use super::*;
use std::str::FromStr;
fn d(x: &str) -> Decimal {
  Decimal::from_str(x).unwrap()
}
fn meter() -> Meter {
  let mut m = Meter::default();
  m.observe(&json!({"choices":[{"finish_reason":"stop","message":{"content":"ok"}}],"usage":{"prompt_tokens":4000,"prompt_tokens_details":{"cached_tokens":1000},"completion_tokens":1000,"completion_tokens_details":{"reasoning_tokens":300},"total_tokens":5000}}));
  m
}
#[test]
fn split_sse_cumulative_and_invalid() {
  let text="data: {\"choices\":[{\"delta\":{\"content\":\"你好\"}}]}\r\n\r\ndata: {\"choices\":[{\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":33}}\n\ndata: {\"usage\":{\"input_tokens\":100,\"output_tokens\":40,\"input_tokens_details\":{\"cached_tokens\":30}}}\n\ndata: [DONE]\n\n";
  for size in [1, 2, 7, 2048] {
    let mut m = Meter::default();
    for c in text.as_bytes().chunks(size) {
      m.feed(c);
    }
    assert!(m.done && m.finished && m.answer && !m.failed);
    assert_eq!(
      m.usage,
      Some(Usage {
        input: 100,
        cached: 30,
        output: 40,
        reasoning: 0
      })
    );
  }
  for bad in [
    json!({"total_tokens":100}),
    json!({"prompt_tokens":2,"completion_tokens":1,"cached_tokens":3}),
    json!({"prompt_tokens":4,"completion_tokens":1,"total_tokens":6}),
    json!({"prompt_tokens":1,"completion_tokens":1,"reasoning_tokens":2}),
  ] {
    assert!(Usage::parse(&bad).is_none());
  }
  let mut m = Meter::default();
  m.feed(b"data: {\"error\":{}}\n\ndata: [DONE]\n\n");
  assert!(m.failed && !m.done);
  let mut partial = meter();
  partial.observe(&json!({"choices":[{"delta":{"content":"new output"}}]}));
  assert!(partial.usage.is_none());
}
async fn setup(pool: &PgPool) -> Price {
  sqlx::raw_sql(include_str!(
    "../../../migrations/20261225000000_ai_credit_pilot.sql"
  ))
  .execute(pool)
  .await
  .unwrap();
  sqlx::raw_sql("INSERT INTO af_ai_pilot(uid) VALUES(1); INSERT INTO af_ai_pilot(uid) VALUES(1) ON CONFLICT DO NOTHING;
 INSERT INTO af_ai_price_version(provider,deployment,version,input_cap,output_cap,price_in,price_cache,price_out,cost_in,cost_cache,cost_out,enabled)
 VALUES('mock','test','v1',8192,2048,2,0.4,6,1,0.2,3,true);").execute(pool).await.unwrap();
  price(pool, "mock", "test").await.unwrap().unwrap()
}
async fn attempt(pool: &PgPool, p: &Price, id: Uuid, content: &str) -> Reservation {
  let messages = json!(["a".repeat(3900)]);
  reserve(
    pool,
    1,
    None,
    id,
    "chat",
    p.clone(),
    &messages,
    &json!(content),
  )
  .await
  .unwrap()
}
async fn balance(pool: &PgPool) -> (Decimal, Decimal) {
  sqlx::query_as("SELECT sum(remaining),sum(frozen) FROM af_ai_credit_bucket")
    .fetch_one(pool)
    .await
    .unwrap()
}
#[sqlx::test(migrations = false)]
async fn price_fifo_and_replay(pool: PgPool) {
  let p = setup(&pool).await;
  assert_eq!(balance(&pool).await, (d("30"), Decimal::ZERO));
  let mut u = meter().usage.unwrap();
  assert_eq!(p.quote(u), (d("0.0124"), d("0.0062"), d("0.38")));
  u.cached = 0;
  assert_eq!(p.quote(u).2, d("0.42"));
  assert_eq!(
    p.quote(Usage {
      input: 1,
      output: 1,
      cached: 0,
      reasoning: 0
    })
    .2,
    d("0.01")
  );
  sqlx::raw_sql("UPDATE af_ai_credit_bucket SET remaining=0.5;INSERT INTO af_ai_credit_bucket(uid,source,source_id,total,remaining,expires_at) VALUES(1,'TEST','extra',0.2,0.2,now()+interval '1 day');").execute(&pool).await.unwrap();
  let id = Uuid::new_v4();
  let Reservation::New(t) = attempt(&pool, &p, id, "a").await else {
    panic!()
  };
  assert_eq!(t.reserved, d("0.61"));
  assert!(matches!(
    attempt(&pool, &p, id, "a").await,
    Reservation::Existing(_)
  ));
  assert!(matches!(
    attempt(&pool, &p, id, "b").await,
    Reservation::Conflict
  ));
  let m = meter();
  let (a, b) = tokio::join!(
    t.finish(&pool, &m, "success"),
    t.finish(&pool, &m, "success")
  );
  assert_eq!(a.unwrap()["credits"], "0.38");
  assert_eq!(b.unwrap()["credits"], "0.38");
  assert_eq!(balance(&pool).await, (d("0.32"), Decimal::ZERO));
  let buckets: Vec<Decimal> =
    sqlx::query_scalar("SELECT remaining FROM af_ai_credit_bucket ORDER BY expires_at")
      .fetch_all(&pool)
      .await
      .unwrap();
  assert_eq!(buckets, vec![Decimal::ZERO, d("0.32")]);
}
#[sqlx::test(migrations = false)]
async fn concurrent_spend_rollback_and_expiry(pool: PgPool) {
  let p = setup(&pool).await;
  sqlx::query("UPDATE af_ai_credit_bucket SET remaining=0.70")
    .execute(&pool)
    .await
    .unwrap();
  let (a, b) = tokio::join!(
    attempt(&pool, &p, Uuid::new_v4(), "a"),
    attempt(&pool, &p, Uuid::new_v4(), "b")
  );
  let t = match (a, b) {
    (Reservation::Insufficient(..), Reservation::New(t))
    | (Reservation::New(t), Reservation::Insufficient(..)) => t,
    _ => panic!("expected exactly one hold"),
  };
  let mut tx = pool.begin().await.unwrap();
  t.finish_in(&mut tx, &meter(), "success").await.unwrap();
  tx.rollback().await.unwrap();
  assert_eq!(balance(&pool).await, (d("0.70"), d("0.61")));
  t.finish(&pool, &meter(), "save_failed").await.unwrap();
  assert_eq!(balance(&pool).await, (d("0.70"), Decimal::ZERO));
  let Reservation::New(t) = attempt(&pool, &p, Uuid::new_v4(), "c").await else {
    panic!()
  };
  assert_eq!(
    t.finish(&pool, &Meter::default(), "success").await.unwrap()["status"],
    "PENDING_USAGE"
  );
  sqlx::raw_sql("UPDATE af_ai_billing_turn SET deadline=now()-interval '1 minute'; UPDATE af_ai_credit_bucket SET starts_at=now()-interval '1 day',expires_at=now()-interval '1 second';").execute(&pool).await.unwrap();
  sweep(&pool).await.unwrap();
  sweep(&pool).await.unwrap();
  assert_eq!(balance(&pool).await, (Decimal::ZERO, Decimal::ZERO));
  assert_eq!(
    t.finish(&pool, &meter(), "success").await.unwrap()["status"],
    "RELEASED"
  );
}
#[sqlx::test(migrations = false)]
async fn error_and_stop(pool: PgPool) {
  let p = setup(&pool).await;
  for reason in [
    "timeout",
    "provider_error",
    "upstream_429",
    "interrupted",
    "disconnected",
  ] {
    let Reservation::New(t) = attempt(&pool, &p, Uuid::new_v4(), "a").await else {
      panic!()
    };
    t.finish(&pool, &meter(), reason).await.unwrap();
  }
  assert_eq!(balance(&pool).await, (d("30"), Decimal::ZERO));
  let Reservation::New(t) = attempt(&pool, &p, Uuid::new_v4(), "b").await else {
    panic!()
  };
  t.finish(&pool, &meter(), "stopped").await.unwrap();
  assert_eq!(balance(&pool).await, (d("29.62"), Decimal::ZERO));
}
