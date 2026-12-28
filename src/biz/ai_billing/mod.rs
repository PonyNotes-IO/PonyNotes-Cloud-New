mod meter;
use anyhow::Result;
pub use meter::{Meter, Price, Usage};
use rust_decimal::Decimal;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

pub fn collecting() -> bool {
  matches!(
    std::env::var("PONYNOTES_AI_BILLING").as_deref(),
    Ok("shadow" | "pilot")
  )
}
pub fn pilot() -> bool {
  std::env::var("PONYNOTES_AI_BILLING").as_deref() == Ok("pilot")
}
pub async fn enrolled(pool: &PgPool, uid: i64) -> sqlx::Result<bool> {
  sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM af_ai_pilot WHERE uid=$1 AND enabled)")
    .bind(uid)
    .fetch_one(pool)
    .await
}

pub async fn price(pool: &PgPool, provider: &str, deployment: &str) -> sqlx::Result<Option<Price>> {
  sqlx::query_as(
    "SELECT * FROM af_ai_price_version WHERE provider=$1 AND deployment=$2 AND enabled",
  )
  .bind(provider)
  .bind(deployment)
  .fetch_optional(pool)
  .await
}

#[derive(Debug)]
pub struct Turn {
  pub id: Uuid,
  pub uid: i64,
  pub request: Uuid,
  pub scene: String,
  pub price: Price,
  pub reserved: Decimal,
}
#[derive(Debug)]
pub enum Reservation {
  New(Turn),
  Existing(Value),
  Conflict,
  Insufficient(Decimal, Decimal),
  TooLarge,
}

pub fn money(n: Decimal) -> String {
  format!("{n:.2}")
}

pub async fn reserve(
  pool: &PgPool,
  uid: i64,
  workspace: Option<Uuid>,
  request: Uuid,
  scene: &str,
  price: Price,
  messages: &Value,
  identity: &Value,
) -> Result<Reservation> {
  let mut tx = pool.begin().await?;
  let id = Uuid::new_v4();
  let fingerprint = format!("{:x}", Sha256::digest(serde_json::to_vec(&json!([
    workspace,
    scene,
    price.provider,
    price.deployment,
    identity
  ]))?));
  let bytes = serde_json::to_vec(messages)?.len();
  // Only bounded text routes. Allow for the provider chat template as well as UTF-8 bytes.
  let upper = bytes + 64 + 32 * messages.as_array().map_or(0, Vec::len);
  let mut bound = price.clone();
  bound.input_cap = upper.min(price.input_cap as usize) as i32;
  let reserved = bound.upper();
  let inserted=sqlx::query("INSERT INTO af_ai_billing_turn(id,actor_uid,payer_uid,workspace_id,request_id,fingerprint,scene,price,status,reserved)
 VALUES($1,$2,$2,$3,$4,$5,$6,$7,'RESERVED',$8) ON CONFLICT(actor_uid,request_id) DO NOTHING")
 .bind(id).bind(uid).bind(workspace).bind(request).bind(&fingerprint).bind(scene).bind(json!(price)).bind(reserved).execute(&mut *tx).await?;
  if inserted.rows_affected() == 0 {
    let (same,status,charged):(bool,String,Decimal)=sqlx::query_as("SELECT fingerprint=$3,status,charged FROM af_ai_billing_turn WHERE actor_uid=$1 AND request_id=$2")
   .bind(uid).bind(request).bind(fingerprint).fetch_one(&mut *tx).await?;
    return Ok(if same {
      Reservation::Existing(json!({"request_id":request,"status":status,"credits":money(charged)}))
    } else {
      Reservation::Conflict
    });
  }
  if upper > price.input_cap as usize {
    return Ok(Reservation::TooLarge);
  }
  let rows:Vec<(i64,Decimal)>=sqlx::query_as("SELECT id,remaining-frozen FROM af_ai_credit_bucket WHERE uid=$1 AND starts_at<=now() AND expires_at>now() AND remaining>frozen ORDER BY expires_at,id FOR UPDATE")
   .bind(uid).fetch_all(&mut *tx).await?;
  let available: Decimal = rows.iter().map(|r| r.1).sum();
  if available < reserved {
    return Ok(Reservation::Insufficient(available, reserved));
  }
  let mut left = reserved;
  for (bucket, free) in rows {
    let n = left.min(free);
    sqlx::query("UPDATE af_ai_credit_bucket SET frozen=frozen+$2 WHERE id=$1")
      .bind(bucket)
      .bind(n)
      .execute(&mut *tx)
      .await?;
    entry(&mut tx, id, bucket, "HOLD", n).await?;
    left -= n;
    if left.is_zero() {
      break;
    }
  }
  tx.commit().await?;
  Ok(Reservation::New(Turn {
    id,
    uid,
    request,
    scene: scene.into(),
    price,
    reserved,
  }))
}
async fn entry(db: &mut PgConnection, id: Uuid, bucket: i64, kind: &str, n: Decimal) -> Result<()> {
  if n > Decimal::ZERO {
    sqlx::query(
      "INSERT INTO af_ai_credit_ledger(turn_id,bucket_id,kind,amount) VALUES($1,$2,$3,$4)",
    )
    .bind(id)
    .bind(bucket)
    .bind(kind)
    .bind(n)
    .execute(db)
    .await?;
  }
  Ok(())
}

pub async fn sample(
  db: &mut PgConnection,
  turn: Option<Uuid>,
  uid: i64,
  scene: &str,
  route: (&str, &str),
  price: Option<&Price>,
  meter: &Meter,
  outcome: &str,
) -> Result<()> {
  let q = price
    .zip(meter.usage)
    .filter(|(p, u)| p.covers(*u))
    .map(|(p, u)| p.quote(u));
  sqlx::query("INSERT INTO af_ai_model_call(turn_id,payer_uid,scene,provider,deployment,upstream_id,usage_detail,price_version,list_cost,estimated_cost,quoted,outcome)
 VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12) ON CONFLICT(turn_id) DO NOTHING")
 .bind(turn).bind(uid).bind(scene).bind(route.0).bind(route.1).bind(&meter.upstream_id)
 .bind(meter.usage.map(|u|json!(u))).bind(price.map(|p|&p.version))
 .bind(q.map(|a|a.0)).bind(q.map(|a|a.1)).bind(q.map(|a|a.2)).bind(outcome).execute(db).await?;
  Ok(())
}

impl Turn {
  pub async fn finish(&self, pool: &PgPool, m: &Meter, reason: &str) -> Result<Value> {
    let mut tx = pool.begin().await?;
    let value = self.finish_in(&mut tx, m, reason).await?;
    tx.commit().await?;
    Ok(value)
  }
  // History messages and the debit can commit in the very same transaction.
  pub async fn finish_in(&self, db: &mut PgConnection, m: &Meter, reason: &str) -> Result<Value> {
    let (status,charged,stopped,expired):(String,Decimal,bool,bool)=sqlx::query_as(
   "SELECT status,charged,stop_requested,deadline<=now() FROM af_ai_billing_turn WHERE id=$1 FOR UPDATE")
   .bind(self.id).fetch_one(&mut *db).await?;
    let receipt = |s: &str, n| json!({"request_id":self.request,"status":s,"credits":money(n)});
    if status != "RESERVED" && !(status == "PENDING_USAGE" && expired) {
      return Ok(receipt(&status, charged));
    }
    let mut charge = Decimal::ZERO;
    let mut next = "RELEASED";
    let mut outcome = reason;
    if expired {
      outcome = "expired"
    } else if stopped && reason == "success" {
      outcome = "stopped"
    } else if matches!(reason, "success" | "stopped") && !m.failed {
      if let Some(u) = m.usage {
        let quoted = self.price.quote(u).2;
        if !self.price.covers(u) || quoted > self.reserved {
          tracing::error!(turn=%self.id,"Billing cap exceeded, pausing this price version");
          sqlx::query("UPDATE af_ai_price_version SET enabled=false WHERE provider=$1 AND deployment=$2 AND version=$3")
       .bind(&self.price.provider).bind(&self.price.deployment).bind(&self.price.version).execute(&mut *db).await?;
          outcome = "cap_exceeded";
        }
        if self.price.covers(u) {
          next = "SETTLED";
          charge = quoted.min(self.reserved);
        }
      } else {
        next = "PENDING_USAGE";
        outcome = if reason == "stopped" {
          "stopped_missing_usage"
        } else {
          "missing_usage"
        };
      }
    }
    sample(
      db,
      Some(self.id),
      self.uid,
      &self.scene,
      (&self.price.provider, &self.price.deployment),
      Some(&self.price),
      m,
      outcome,
    )
    .await?;
    if next != "PENDING_USAGE" {
      let holds:Vec<(i64,Decimal)>=sqlx::query_as("SELECT b.id,l.amount FROM af_ai_credit_ledger l JOIN af_ai_credit_bucket b ON b.id=l.bucket_id WHERE l.turn_id=$1 AND l.kind='HOLD' ORDER BY b.expires_at,b.id FOR UPDATE OF b")
    .bind(self.id).fetch_all(&mut *db).await?;
      let mut left = charge;
      for (bucket, n) in holds {
        let debit = left.min(n);
        sqlx::query(
          "UPDATE af_ai_credit_bucket SET frozen=frozen-$2,remaining=remaining-$3 WHERE id=$1",
        )
        .bind(bucket)
        .bind(n)
        .bind(debit)
        .execute(&mut *db)
        .await?;
        entry(db, self.id, bucket, "DEBIT", debit).await?;
        entry(db, self.id, bucket, "RELEASE", n - debit).await?;
        left -= debit;
      }
      anyhow::ensure!(left.is_zero(), "missing credit hold");
    }
    sqlx::query("UPDATE af_ai_billing_turn SET status=$2,charged=$3,reason=$4 WHERE id=$1")
      .bind(self.id)
      .bind(next)
      .bind(charge)
      .bind(outcome)
      .execute(db)
      .await?;
    Ok(receipt(next, charge))
  }
}

pub async fn sweep(pool: &PgPool) -> Result<()> {
  let rows:Vec<(Uuid,i64,Uuid,String,Value,Decimal)>=sqlx::query_as("SELECT id,payer_uid,request_id,scene,price,reserved FROM af_ai_billing_turn WHERE status IN ('RESERVED','PENDING_USAGE') AND deadline<=now() ORDER BY deadline LIMIT 100").fetch_all(pool).await?;
  for (id, uid, request, scene, price, reserved) in rows {
    Turn {
      id,
      uid,
      request,
      scene,
      price: serde_json::from_value(price)?,
      reserved,
    }
    .finish(pool, &Meter::default(), "expired")
    .await?;
  }
  sqlx::query("WITH due AS (SELECT id,remaining-frozen AS amount FROM af_ai_credit_bucket WHERE expires_at<=now() AND remaining>frozen ORDER BY expires_at,id LIMIT 100 FOR UPDATE SKIP LOCKED),
 cleared AS (UPDATE af_ai_credit_bucket b SET remaining=b.frozen FROM due WHERE b.id=due.id RETURNING b.id,due.amount)
 INSERT INTO af_ai_credit_ledger(bucket_id,kind,amount) SELECT id,'EXPIRE',amount FROM cleared").execute(pool).await?;
  Ok(())
}
#[cfg(test)]
mod tests;
