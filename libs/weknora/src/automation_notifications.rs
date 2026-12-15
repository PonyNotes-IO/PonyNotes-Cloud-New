//! Deliver the scheduler's notifications through the Cloud notification inbox.
use crate::{Client, UpstreamStatus};
use anyhow::{ensure, Result};
use chrono::{DateTime, Utc};
use futures_util::{stream, StreamExt};
use reqwest::{Method, StatusCode};
use serde_json::Value;
use sqlx::PgPool;
use std::collections::HashMap;
use std::time::{Duration, Instant};
use uuid::Uuid;

const APPROVAL: &str = "automation.awaiting_approval";
const POLL_INTERVAL: Duration = Duration::from_secs(30);
const TOKEN_LIFETIME: Duration = Duration::from_secs(12 * 60 * 60);
const NOTIFICATION_NAMESPACE: Uuid = Uuid::from_u128(0xc35f339c0fc94865a20526b56c447439);

type Claim = (i64, Value, DateTime<Utc>, DateTime<Utc>, DateTime<Utc>);
type Tokens = HashMap<i64, (Instant, String)>;

/// Work is claimed per owner, since the upstream inbox covers all their workspaces.
pub async fn run(pool: PgPool, client: Client) {
  let mut tokens = Tokens::new();
  let mut ticks = tokio::time::interval(POLL_INTERVAL);
  ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
  loop {
    ticks.tick().await;
    tokens.retain(|_, (issued, _)| issued.elapsed() < TOKEN_LIFETIME);
    if let Err(error) = poll(&pool, &client, &mut tokens).await {
      tracing::warn!(%error, "Could not poll automation notifications");
    }
  }
}

async fn poll(pool: &PgPool, client: &Client, tokens: &mut Tokens) -> Result<()> {
  let claims: Vec<Claim> = sqlx::query_as(
    "WITH due AS (
       SELECT s.uid, CASE WHEN k.state->'users'->u.uuid::text->>'user_id' IS NOT NULL
         THEN k.state->'users'->u.uuid::text
         ELSE jsonb_build_object('service',true,'tenant_id',k.state->'service'->'tenant_id')
       END AS account
       FROM af_automation_notification_sync s
       JOIN af_user u ON u.uid=s.uid AND u.deleted_at IS NULL
       CROSS JOIN af_weknora_sync_state k
       WHERE s.due_at <= now() AND k.singleton
         AND (k.state->'users'->u.uuid::text->>'user_id' IS NOT NULL
              OR k.state->'service'->>'tenant_id' IS NOT NULL)
         AND EXISTS (SELECT 1 FROM af_agent_automations a WHERE a.uid=s.uid)
       ORDER BY s.due_at LIMIT 32 FOR UPDATE OF s SKIP LOCKED
     ) UPDATE af_automation_notification_sync s SET due_at=now()+interval '5 minutes'
       FROM due WHERE s.uid=due.uid
       RETURNING s.uid,due.account,s.started_at,s.history_through,now()",
  )
  .fetch_all(pool)
  .await?;
  let work = claims
    .into_iter()
    .map(|claim| {
      let token = tokens.remove(&claim.0);
      async move { sync_owner(pool, client, claim, token).await }
    })
    .collect::<Vec<_>>();
  let results = stream::iter(work)
    .buffer_unordered(8)
    .collect::<Vec<_>>()
    .await;
  for (uid, token, result) in results {
    if let Some(token) = token {
      tokens.insert(uid, token);
    }
    if let Err(error) = result {
      tracing::warn!(uid, %error, "Automation notification delivery will retry");
    }
  }
  Ok(())
}

async fn sync_owner(
  pool: &PgPool,
  client: &Client,
  (uid, account, started_at, history_through, checked_at): Claim,
  mut token: Option<(Instant, String)>,
) -> (i64, Option<(Instant, String)>, Result<()>) {
  let result = tokio::time::timeout(Duration::from_secs(45), async {
    let (_, token) = match token.as_mut() {
      Some(token) => token,
      None => token.insert((Instant::now(), client.agent_login(&account).await?)),
    };
    // Re-read a small overlap for upstream commits racing a page read.
    let cutoff = started_at.max(history_through - chrono::Duration::minutes(2));
    sync_pages(pool, client, token, uid, cutoff).await?;
    sqlx::query(
      "UPDATE af_automation_notification_sync
       SET history_through=$2,due_at=$2+interval '30 seconds'
       WHERE uid=$1",
    )
    .bind(uid)
    .bind(checked_at)
    .execute(pool)
    .await?;
    Ok(())
  })
  .await
  .map_err(anyhow::Error::from)
  .and_then(|result| result);
  if result
    .as_ref()
    .err()
    .and_then(|e| e.downcast_ref::<UpstreamStatus>())
    .is_some_and(|status| matches!(status.0, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN))
  {
    token = None;
  }
  (uid, token, result)
}

async fn sync_pages(
  pool: &PgPool,
  client: &Client,
  token: &str,
  uid: i64,
  cutoff: DateTime<Utc>,
) -> Result<()> {
  let mut path = "notifications?limit=100".to_owned();
  loop {
    let response = client
      .agent_request(token, &path, Method::GET, None)
      .await?;
    let page = &response["data"];
    let items = page["items"]
      .as_array()
      .ok_or_else(|| anyhow::anyhow!("Invalid notification page"))?;
    if path == "notifications?limit=100" {
      if let Some(pending) = page["pending"].as_array() {
        for item in pending {
          import_approval(pool, client, token, uid, item).await?;
        }
      }
    }
    for item in items {
      if let (Some(id), Some(automation), Some(created_at), Some(kind)) = (
        uuid(&item["id"]),
        uuid(&item["source_id"]),
        created_at(item),
        item["kind"].as_str(),
      ) {
        if created_at < cutoff {
          return Ok(());
        }
        if item["source_type"] == "automation" && notice_text(kind).is_some() && kind != APPROVAL {
          deliver(pool, uid, id, automation, kind, created_at).await?;
        }
      }
    }
    let Some(cursor) = page["next_cursor"]
      .as_str()
      .filter(|value| !value.is_empty())
    else {
      return Ok(());
    };
    ensure!(
      cursor.len() <= 1024
        && cursor
          .bytes()
          .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-'),
      "Invalid notification cursor"
    );
    let next = format!("notifications?limit=100&cursor={cursor}");
    ensure!(next != path, "Repeated notification cursor");
    path = next;
  }
}

async fn import_approval(
  pool: &PgPool,
  client: &Client,
  token: &str,
  uid: i64,
  item: &Value,
) -> Result<()> {
  let (Some(id), Some(created_at), Some(link)) =
    (uuid(&item["id"]), created_at(item), item["link"].as_str())
  else {
    return Ok(());
  };
  let Some(session) = link
    .strip_prefix("/platform/chat/")
    .and_then(|value| Uuid::parse_str(value).ok())
  else {
    return Ok(());
  };
  let seen: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM af_notification WHERE id=$1)")
    .bind(notification_id(uid, APPROVAL, id))
    .fetch_one(pool)
    .await?;
  if seen {
    return Ok(());
  }
  // The upstream pending list provides a session, never a Cloud workspace.
  let found = client
    .agent_request(
      token,
      &format!("automations/by-session/{session}"),
      Method::GET,
      None,
    )
    .await;
  let automation = match found {
    Ok(value) => uuid(&value["data"]["id"]),
    Err(error)
      if error
        .downcast_ref::<UpstreamStatus>()
        .is_some_and(|status| status.0 == StatusCode::NOT_FOUND) =>
    {
      None
    },
    Err(error) => return Err(error),
  };
  if let Some(automation) = automation {
    deliver(pool, uid, id, automation, APPROVAL, created_at).await?;
  }
  Ok(())
}

fn uuid(value: &Value) -> Option<Uuid> {
  Uuid::parse_str(value.as_str()?).ok()
}

fn created_at(item: &Value) -> Option<DateTime<Utc>> {
  DateTime::parse_from_rfc3339(item["created_at"].as_str()?)
    .ok()
    .map(|time| time.with_timezone(&Utc))
}

fn notification_id(uid: i64, kind: &str, source: Uuid) -> Uuid {
  Uuid::new_v5(
    &NOTIFICATION_NAMESPACE,
    format!("{uid}:{kind}:{source}").as_bytes(),
  )
}

fn notice_text(kind: &str) -> Option<(&'static str, &'static str)> {
  match kind {
    "automation.succeeded" => Some(("自动化运行成功", "已完成。可在自动化的运行记录中查看结果。")),
    "automation.failed" => Some((
      "自动化运行失败",
      "运行失败。可在自动化的运行记录中查看详情。",
    )),
    APPROVAL => Some(("自动化等待审批", "需要审批。请前往该自动化查看运行状态。")),
    "automation.paused" => Some(("自动化已暂停", "已自动暂停。可在自动化详情中查看原因。")),
    _ => None,
  }
}

async fn deliver(
  pool: &PgPool,
  uid: i64,
  source: Uuid,
  automation: Uuid,
  kind: &str,
  time: DateTime<Utc>,
) -> Result<()> {
  let Some((title, message)) = notice_text(kind) else {
    return Ok(());
  };
  // WeKnora already gates successful events at completion. A later setting
  // change must not retroactively alter an event that was already emitted.
  // Use Cloud's owner/workspace mapping and existing inbox insert trigger.
  sqlx::query(
    "INSERT INTO af_notification (id,workspace_id,notification_type,payload,recipient_uid,created_at)
     SELECT $1,a.workspace_id,$2,jsonb_build_object(
         'title',$3::text,'message','「'||a.name||'」'||$4::text,'automation_id',a.automation_id),
       a.uid,$5
     FROM af_agent_automations a
     JOIN af_user u ON u.uid=a.uid AND u.deleted_at IS NULL
     JOIN af_workspace_member m ON m.uid=a.uid AND m.workspace_id=a.workspace_id
     JOIN af_workspace w ON w.workspace_id=a.workspace_id AND w.deleted_at IS NULL
     WHERE a.uid=$6 AND a.automation_id=$7
     ON CONFLICT (id) DO NOTHING",
  )
  .bind(notification_id(uid, kind, source))
  .bind(kind)
  .bind(title)
  .bind(message)
  .bind(time)
  .bind(uid)
  .bind(automation.to_string())
  .execute(pool)
  .await?;
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::tests::mock_recorded;
  use serde_json::json;

  #[tokio::test]
  #[ignore = "requires a disposable automation_notification_test PostgreSQL database"]
  async fn automation_notifications_reach_the_inbox_once_for_the_correct_owner() {
    let url = std::env::var("TEST_DATABASE_URL").expect("TEST_DATABASE_URL");
    assert!(url.ends_with("/automation_notification_test"));
    let pool = PgPool::connect(&url).await.unwrap();
    sqlx::raw_sql(
      "CREATE TABLE af_user (uid bigint PRIMARY KEY, uuid uuid NOT NULL, deleted_at timestamptz);
       CREATE TABLE af_workspace (workspace_id uuid PRIMARY KEY, deleted_at timestamptz);
       CREATE TABLE af_workspace_member (uid bigint, workspace_id uuid, PRIMARY KEY(uid,workspace_id));",
    )
    .execute(&pool)
    .await
    .unwrap();
    for migration in [
      "CREATE EXTENSION IF NOT EXISTS \"uuid-ossp\"",
      include_str!("../../../migrations/20251225_add_af_notification.sql"),
      include_str!("../../../migrations/20260131_fix_notification_trigger.sql"),
      include_str!("../../../migrations/20261106020000_weknora_sync_state.sql"),
      include_str!("../../../migrations/20261113000000_agent_automations.sql"),
    ] {
      sqlx::raw_sql(migration).execute(&pool).await.unwrap();
    }
    let user = Uuid::new_v4();
    let workspace = Uuid::new_v4();
    let revoked_workspace = Uuid::new_v4();
    let automation = Uuid::new_v4();
    let revoked = Uuid::new_v4();
    let other = Uuid::new_v4();
    let approval = Uuid::new_v4();
    let session = Uuid::new_v4();
    sqlx::query("INSERT INTO af_user (uid,uuid) VALUES (1,$1),(2,$2)")
      .bind(user)
      .bind(Uuid::new_v4())
      .execute(&pool)
      .await
      .unwrap();
    sqlx::query("INSERT INTO af_workspace (workspace_id) VALUES ($1),($2)")
      .bind(workspace)
      .bind(revoked_workspace)
      .execute(&pool)
      .await
      .unwrap();
    sqlx::query("INSERT INTO af_workspace_member VALUES (1,$1),(2,$1)")
      .bind(workspace)
      .execute(&pool)
      .await
      .unwrap();
    sqlx::query("INSERT INTO af_agent_automations (automation_id,uid,workspace_id,name) VALUES ($1,1,$4,'每日汇总'),($2,1,$5,'已退出空间'),($3,2,$4,'别人的自动化')")
      .bind(automation.to_string()).bind(revoked.to_string()).bind(other.to_string())
      .bind(workspace).bind(revoked_workspace).execute(&pool).await.unwrap();
    sqlx::raw_sql(include_str!(
      "../../../migrations/20261210000200_automation_notification_sync.sql"
    ))
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO af_weknora_sync_state(state) VALUES ($1)")
      .bind(json!({"users":{user.to_string():{
        "email":"test@example.invalid","password":"fixture","user_id":"native","tenant_id":42
      }}}))
      .execute(&pool)
      .await
      .unwrap();
    let now: DateTime<Utc> = sqlx::query_scalar("SELECT now()")
      .fetch_one(&pool)
      .await
      .unwrap();
    let item = |kind: &str, automation: Uuid, time: DateTime<Utc>| {
      json!({
        "id":Uuid::new_v4(),"kind":kind,"source_type":"automation","source_id":automation,
        "created_at":time.to_rfc3339(),"body":"private upstream text"
      })
    };
    let success = item("automation.succeeded", automation, now);
    let failure = item("automation.failed", automation, now);
    let paused = item("automation.paused", automation, now);
    let wrong_owner = item("automation.failed", other, now);
    let no_access = item("automation.failed", revoked, now);
    let old = item(
      "automation.succeeded",
      automation,
      now - chrono::Duration::days(1),
    );
    let first = json!({"data":{"items":[success, failure, wrong_owner, no_access],
      "pending":[{"id":approval,"link":format!("/platform/chat/{session}"),
        "created_at":now.to_rfc3339()}],"next_cursor":"page_2"}});
    let second = json!({"data":{"items":[paused, old],"next_cursor":""}});
    let (client, server, requests) = mock_recorded(vec![
      (
        "POST /api/v1/auth/login ".into(),
        200,
        json!({"token":"engine-token","user":{"id":"native"},"active_tenant":{"id":42}}),
      ),
      (
        "GET /api/v1/notifications?limit=100 ".into(),
        200,
        first.clone(),
      ),
      (
        format!("GET /api/v1/automations/by-session/{session} "),
        200,
        json!({"data":{"id":automation}}),
      ),
      (
        "GET /api/v1/notifications?limit=100&cursor=page_2 ".into(),
        200,
        second.clone(),
      ),
      ("GET /api/v1/notifications?limit=100 ".into(), 200, first),
      (
        "GET /api/v1/notifications?limit=100&cursor=page_2 ".into(),
        200,
        second,
      ),
    ]);
    let mut listener = sqlx::postgres::PgListener::connect_with(&pool)
      .await
      .unwrap();
    listener.listen("af_notification_channel").await.unwrap();
    let mut tokens = Tokens::new();
    poll(&pool, &client, &mut tokens).await.unwrap();
    sqlx::query("UPDATE af_automation_notification_sync SET due_at=now() WHERE uid=1")
      .execute(&pool)
      .await
      .unwrap();
    poll(&pool, &client, &mut tokens).await.unwrap();
    let rows: Vec<(String, Uuid, i64, Value)> = sqlx::query_as(
      "SELECT notification_type,workspace_id,recipient_uid,payload FROM af_notification ORDER BY notification_type",
    ).fetch_all(&pool).await.unwrap();
    assert_eq!(
      rows.iter().map(|row| row.0.as_str()).collect::<Vec<_>>(),
      [
        APPROVAL,
        "automation.failed",
        "automation.paused",
        "automation.succeeded"
      ]
    );
    for (_, wid, uid, payload) in rows {
      assert_eq!((wid, uid), (workspace, 1));
      assert!(payload["message"]
        .as_str()
        .unwrap()
        .starts_with("「每日汇总」"));
      assert!(!payload.to_string().contains("private upstream text"));
      let realtime = tokio::time::timeout(Duration::from_secs(2), listener.recv())
        .await
        .unwrap()
        .unwrap();
      assert_eq!(
        serde_json::from_str::<Value>(realtime.payload()).unwrap()["payload"]["recipient_uid"],
        1
      );
    }
    assert_eq!(requests.lock().unwrap().len(), 6);
    server.join().unwrap();
  }
}
