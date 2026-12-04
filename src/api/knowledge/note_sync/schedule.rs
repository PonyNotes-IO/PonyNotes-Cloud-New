use super::{allowed, start};
use crate::state::AppState;
use access_control::act::Action;
use anyhow::Result;
use collab_rt_entity::user::RealtimeUser;
use ponynotes_weknora::{library::Rejected, note_source::WorkspaceNoteSources, Client};
use serde_json::{json, Value};
use sqlx::PgPool;
use std::time::Duration;
use uuid::Uuid;

pub(in crate::api::knowledge) fn interval(payload: &Value) -> Result<Option<i32>> {
  match payload.get("sync_interval_minutes") {
    None => Ok(None),
    Some(value) => match value.as_i64() {
      Some(minutes @ (30 | 60 | 360 | 720 | 1440)) => Ok(Some(minutes as i32)),
      _ => Err(Rejected(400).into()),
    },
  }
}

pub(in crate::api::knowledge) async fn save_schedule(
  pool: &PgPool,
  workspace: Uuid,
  uid: i64,
  source: Uuid,
  minutes: i32,
) -> Result<()> {
  sqlx::query("INSERT INTO af_weknora_note_sync_schedule (workspace_id, uid, source_id, interval_minutes, due_at)
    VALUES ($1,$2,$3,$4,now()+ make_interval(mins => $4))
    ON CONFLICT (workspace_id,uid,source_id) DO UPDATE SET
    interval_minutes=EXCLUDED.interval_minutes, due_at=EXCLUDED.due_at")
    .bind(workspace).bind(uid).bind(source).bind(minutes).execute(pool).await?;
  Ok(())
}

pub(in crate::api::knowledge) async fn remove_schedule(
  pool: &PgPool,
  workspace: Uuid,
  uid: i64,
  source: Uuid,
) -> Result<()> {
  sqlx::query(
    "DELETE FROM af_weknora_note_sync_schedule WHERE workspace_id=$1 AND uid=$2 AND source_id=$3",
  )
  .bind(workspace)
  .bind(uid)
  .bind(source)
  .execute(pool)
  .await?;
  Ok(())
}

pub(in crate::api::knowledge) async fn schedule_minutes(
  pool: &PgPool,
  workspace: Uuid,
  uid: i64,
  source: Uuid,
) -> Result<Option<i32>> {
  Ok(sqlx::query_scalar("SELECT interval_minutes FROM af_weknora_note_sync_schedule WHERE workspace_id=$1 AND uid=$2 AND source_id=$3")
    .bind(workspace).bind(uid).bind(source).fetch_optional(pool).await?)
}

pub(crate) async fn run(state: AppState, client: Client) {
  if !allowed(&state) {
    return;
  }
  let mut ticks = tokio::time::interval(Duration::from_secs(30));
  ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
  loop {
    ticks.tick().await;
    if process_due(&state, &client).await.is_err() {
      tracing::warn!("could not poll scheduled workspace note sync");
    }
  }
}

async fn process_due(state: &AppState, client: &Client) -> Result<()> {
  // Atomically claim a small batch so multiple Cloud replicas cannot queue it twice.
  let due = sqlx::query_as::<_, (Uuid, i64, Uuid, Option<Uuid>)>(
    "WITH due AS (
      SELECT workspace_id, uid, source_id FROM af_weknora_note_sync_schedule
      WHERE due_at <= now() ORDER BY due_at LIMIT 8 FOR UPDATE SKIP LOCKED
    ) UPDATE af_weknora_note_sync_schedule s SET due_at=now()+make_interval(mins => s.interval_minutes)
      FROM due JOIN af_user u ON u.uid=due.uid
      WHERE (s.workspace_id,s.uid,s.source_id)=(due.workspace_id,due.uid,due.source_id)
      RETURNING s.workspace_id, s.uid, s.source_id, CASE WHEN u.deleted_at IS NULL THEN u.uuid END",
  ).fetch_all(&state.pg_pool).await?;
  for (workspace, uid, id, user_uuid) in due {
    let Some(user_uuid) = user_uuid else { continue };
    if state
      .workspace_access_control
      .enforce_action(&uid, &workspace, Action::Write)
      .await
      .is_err()
    {
      continue;
    }
    let attempt = async {
      let sources =
        WorkspaceNoteSources::for_owner(&state.pg_pool, client, workspace, user_uuid).await?;
      let source = sources.source(&json!({"source_id":id})).await?;
      let user = crate::api::util::realtime_user_for_web_request(&Default::default(), uid)?;
      start(state, user, workspace, id, source).await
    };
    if !matches!(
      tokio::time::timeout(Duration::from_secs(15), attempt).await,
      Ok(Ok(_))
    ) {
      tracing::warn!(source_id=%id, "scheduled workspace note sync could not start");
    }
  }
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn validates_only_supported_intervals_and_leaves_legacy_saves_manual() {
    assert_eq!(interval(&json!({})).unwrap(), None);
    for minutes in [30, 60, 360, 720, 1440] {
      assert_eq!(
        interval(&json!({"sync_interval_minutes":minutes})).unwrap(),
        Some(minutes)
      );
    }
    for value in [json!(null), json!("30"), json!(0), json!(90)] {
      assert!(interval(&json!({"sync_interval_minutes":value})).is_err());
    }
  }
}
