use crate::{biz::authentication::jwt::Authorization, state::AppState};
use actix_web::{error, web, HttpResponse, Scope};
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

pub fn scope() -> Scope {
  web::scope("/api/feature-roles")
    .route("", web::get().to(mine))
    .route("/{workspace_id}", web::get().to(members))
    .route("/{workspace_id}/{uid}", web::put().to(update))
}

fn unavailable(e: sqlx::Error) -> actix_web::Error {
  tracing::error!(error = %e, "workspace feature role query failed");
  error::ErrorServiceUnavailable("暂时无法获取工作区权限")
}

fn response(data: impl serde::Serialize) -> HttpResponse {
  HttpResponse::Ok()
    .insert_header(("Cache-Control", "private, no-store"))
    .json(json!({"data":data}))
}

// Also used by WeKnora's authenticated session, including cross-workspace listings.
async fn mine(auth: Authorization, state: web::Data<AppState>) -> actix_web::Result<HttpResponse> {
  let uid = state.user_cache.get_user_uid(&auth.uuid()?).await?;
  let rows: Vec<Value> = sqlx::query_scalar(
    "SELECT (to_jsonb(r) - 'uid') || jsonb_build_object('note_guest',m.role_id=3,'owner',r.uid=r.owner_uid)
        FROM af_workspace_feature_roles r JOIN af_workspace_member m USING (workspace_id,uid)
        WHERE r.uid=$1",
  )
  .bind(uid)
  .fetch_all(&state.pg_pool)
  .await
  .map_err(unavailable)?;
  Ok(response(rows))
}

async fn members(
  auth: Authorization,
  workspace: web::Path<Uuid>,
  state: web::Data<AppState>,
) -> actix_web::Result<HttpResponse> {
  let uid = state.user_cache.get_user_uid(&auth.uuid()?).await?;
  let rows: Vec<Value> = sqlx::query_scalar(
    "SELECT jsonb_build_object('uid',r.uid::text,'owner',r.uid=r.owner_uid,
      'knowledge_role',r.knowledge_role,'agent_role',r.agent_role)
     FROM af_workspace_feature_roles r
     JOIN af_workspace_member m USING(workspace_id,uid)
     JOIN af_workspace_member caller ON caller.workspace_id=r.workspace_id AND caller.uid=$2
     WHERE r.workspace_id=$1 AND (caller.role_id=1 OR (caller.role_id=2 AND m.role_id<>3)
       OR r.uid IN (r.owner_uid,caller.uid))",
  )
  .bind(*workspace)
  .bind(uid)
  .fetch_all(&state.pg_pool)
  .await
  .map_err(unavailable)?;
  if rows.is_empty() {
    return Err(error::ErrorForbidden("无权查看成员权限"));
  }
  Ok(response(rows))
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Feature {
  Knowledge,
  Agent,
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(super) enum Role {
  None,
  Member,
  Admin,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Change {
  feature: Feature,
  role: Role,
}

async fn update(
  auth: Authorization,
  path: web::Path<(Uuid, i64)>,
  body: web::Json<Change>,
  state: web::Data<AppState>,
) -> actix_web::Result<HttpResponse> {
  let uid = state.user_cache.get_user_uid(&auth.uuid()?).await?;
  let (workspace, target) = *path;
  let role = match body.role {
    Role::None => "none",
    Role::Member => "member",
    Role::Admin => "admin",
  };
  // Check the caller, immutable owner and target membership in the same statement.
  let changed = sqlx::query(
    "UPDATE af_workspace_member m SET
       knowledge_role=CASE WHEN $4 THEN $5 ELSE m.knowledge_role END,
       agent_role=CASE WHEN $4 THEN m.agent_role ELSE $5 END, updated_at=now()
     FROM af_workspace w, af_workspace_member caller
     WHERE w.workspace_id=$1 AND w.deleted_at IS NULL AND m.workspace_id=w.workspace_id
       AND caller.workspace_id=w.workspace_id AND caller.uid=$2 AND caller.role_id=1
       AND m.uid=$3 AND m.uid<>caller.uid AND m.uid<>w.owner_uid",
  )
  .bind(workspace)
  .bind(uid)
  .bind(target)
  .bind(matches!(body.feature, Feature::Knowledge))
  .bind(role)
  .execute(&state.pg_pool)
  .await
  .map_err(unavailable)?;
  if changed.rows_affected() != 1 {
    return Err(error::ErrorForbidden("无权修改该成员的角色"));
  }
  Ok(response(role))
}

pub(super) async fn agent_access(
  state: &AppState,
  uid: i64,
  workspace: Uuid,
) -> actix_web::Result<Role> {
  let role: Option<String> = sqlx::query_scalar(
    "SELECT agent_role FROM af_workspace_feature_roles WHERE uid=$1 AND workspace_id=$2",
  )
  .bind(uid)
  .bind(workspace)
  .fetch_optional(&state.pg_pool)
  .await
  .map_err(unavailable)?;
  match role.as_deref() {
    Some("admin") => Ok(Role::Admin),
    Some("member") => Ok(Role::Member),
    Some("none") => Ok(Role::None),
    _ => Err(error::ErrorForbidden("无权访问此工作区的智能体")),
  }
}
