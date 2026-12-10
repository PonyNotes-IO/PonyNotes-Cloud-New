//! Rust access to the existing PostgreSQL Wiki records during the engine cutover.
//! Scope always comes from the authenticated Cloud mapping.
use crate::library::{require, Rejected};
use crate::{text, Client};
use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use sqlx::{PgConnection, PgPool};
use std::collections::HashSet;
use std::sync::LazyLock;
use uuid::Uuid;

pub(crate) struct WikiStore<'a> {
  pool: &'a PgPool,
  tenant: i64,
  kb: &'a str,
}

async fn read_sources(
  pool: &PgPool,
  tenant: i64,
  bases: &[&str],
  ids: Option<&[&str]>,
) -> Result<Vec<Value>> {
  Ok(sqlx::query_scalar("SELECT jsonb_build_object('id',id,'knowledge_base_id',knowledge_base_id,
    'type',type,'title',title,'channel',channel,'metadata',metadata,'parse_status',parse_status) FROM knowledges
    WHERE tenant_id=$1 AND knowledge_base_id=ANY($2) AND deleted_at IS NULL AND COALESCE(parse_status,'') <> 'deleting'
    AND ($3::text[] IS NULL OR id=ANY($3))")
    .bind(tenant).bind(bases).bind(ids).fetch_all(pool).await?)
}

pub(crate) async fn history_sources(
  client: &Client,
  state: &Value,
  authorized_bases: &[&str],
  ids: &[&str],
) -> Result<Option<Vec<Value>>> {
  let Some(pool) = &client.wiki_db else {
    return Ok(None);
  };
  Ok(Some(
    read_sources(pool, tenant_id(state)?, authorized_bases, Some(ids)).await?,
  ))
}

pub(crate) fn scope<'a>(
  client: &'a Client,
  state: &Value,
  kb: &'a str,
) -> Result<Option<WikiStore<'a>>> {
  let Some(pool) = &client.wiki_db else {
    return Ok(None);
  };
  Ok(Some(WikiStore {
    pool,
    tenant: tenant_id(state)?,
    kb,
  }))
}

fn tenant_id(state: &Value) -> Result<i64> {
  let id = &state["service"]["tenant_id"];
  id.as_i64()
    .or_else(|| id.as_str()?.parse().ok())
    .filter(|id| *id > 0)
    .ok_or_else(|| anyhow!("missing knowledge base tenant"))
}

pub(crate) fn clean(value: &str) -> std::borrow::Cow<'_, str> {
  static HANDLES: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"[ \t]*\[c[0-9]{3,}(?:[\t\n\x0C\r ]*[,;][\t\n\x0C\r ]*c[0-9]{3,})*\]")
      .unwrap()
  });
  HANDLES.replace_all(value, "")
}

fn clean_page(mut p: Value) -> Value {
  for key in ["content", "summary"] {
    if let Some(v) = p[key].as_str() {
      if let std::borrow::Cow::Owned(cleaned) = clean(v) {
        p[key] = json!(cleaned);
      }
    }
  }
  p
}

fn out_links(content: &str) -> Vec<String> {
  static LINKS: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"\[\[([^\]]+)\]\]").unwrap());
  let mut seen = HashSet::new();
  LINKS
    .captures_iter(content)
    .filter_map(|m| {
      let slug = m[1]
        .split('|')
        .next()?
        .trim()
        .to_lowercase()
        .replace(' ', "-");
      (!slug.is_empty() && seen.insert(slug.clone())).then_some(slug)
    })
    .collect()
}

impl WikiStore<'_> {
  async fn lock_enabled_base(&self, tx: &mut PgConnection) -> Result<()> {
    let enabled: Option<bool> = sqlx::query_scalar(
      "SELECT COALESCE(indexing_strategy->'wiki_enabled'='true',false)
      FROM knowledge_bases WHERE tenant_id=$1 AND id=$2 AND deleted_at IS NULL FOR SHARE",
    )
    .bind(self.tenant)
    .bind(self.kb)
    .fetch_optional(tx)
    .await?;
    require(enabled == Some(true), 404)
  }

  pub(crate) async fn create_folder(&self, title: &str) -> Result<Value> {
    let mut tx = self.pool.begin().await?;
    self.lock_enabled_base(&mut tx).await?;
    let id = Uuid::new_v4().to_string();
    let inserted = sqlx::query(
      "INSERT INTO wiki_folders (id,tenant_id,knowledge_base_id,name,path,depth)
      VALUES ($1,$2,$3,$4,$4,1) ON CONFLICT DO NOTHING",
    )
    .bind(&id)
    .bind(self.tenant)
    .bind(self.kb)
    .bind(title)
    .execute(&mut *tx)
    .await?;
    require(inserted.rows_affected() == 1, 409)?;
    tx.commit().await?;
    Ok(json!({"id":id,"knowledge_base_id":self.kb}))
  }

  pub(crate) async fn empty_folders(&self) -> Result<Vec<String>> {
    Ok(sqlx::query_scalar("SELECT f.name FROM wiki_folders f WHERE f.tenant_id=$1 AND f.knowledge_base_id=$2
      AND f.parent_id='' AND f.deleted_at IS NULL AND NOT EXISTS (
        SELECT 1 FROM wiki_folders child JOIN wiki_pages p
        ON (p.tenant_id,p.knowledge_base_id,p.folder_id)=(child.tenant_id,child.knowledge_base_id,child.id)
        WHERE child.tenant_id=f.tenant_id AND child.knowledge_base_id=f.knowledge_base_id AND
        (child.id=f.id OR starts_with(child.path,f.path || '/')) AND child.deleted_at IS NULL AND p.deleted_at IS NULL)
      ORDER BY f.sort_order,f.name,f.id").bind(self.tenant).bind(self.kb).fetch_all(self.pool).await?)
  }

  pub(crate) async fn create_page(&self, body: &Value, uid: &str) -> Result<Value> {
    let mut tx = self.pool.begin().await?;
    self.lock_enabled_base(&mut tx).await?;
    let slug = text(body, "slug")?;
    let title = text(body, "title")?;
    let kind = text(body, "page_type")?;
    let content = text_or_empty(body, "content");
    let links = out_links(content);
    let row: Option<Value> = sqlx::query_scalar("INSERT INTO wiki_pages AS p
      (id,tenant_id,knowledge_base_id,slug,title,page_type,content,out_links,page_metadata,wiki_path,last_edit_source,last_editor_id)
      VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,'user',$11)
      ON CONFLICT (knowledge_base_id,slug) WHERE deleted_at IS NULL DO NOTHING RETURNING to_jsonb(p)")
      .bind(Uuid::new_v4().to_string()).bind(self.tenant).bind(self.kb).bind(slug).bind(title).bind(kind)
      .bind(content).bind(json!(links)).bind(&body["page_metadata"]).bind(format!("{kind}/{title}")).bind(uid)
      .fetch_optional(&mut *tx).await?;
    if let Some(page) = row {
      self.backlinks(&mut tx, slug, &Value::Null, &links).await?;
      self.activity(&mut tx, uid, "manual_create").await?;
      tx.commit().await?;
      return Ok(page);
    }
    tx.rollback().await?;
    self.page(slug).await
  }

  pub(crate) async fn delete(&self, authorized: &Value, uid: &str) -> Result<()> {
    let mut tx = self.pool.begin().await?;
    self.lock_enabled_base(&mut tx).await?;
    let id = text(authorized, "id")?;
    let row: Option<Value> = sqlx::query_scalar("UPDATE wiki_pages AS p SET deleted_at=now()
      WHERE tenant_id=$1 AND knowledge_base_id=$2 AND id=$3 AND deleted_at IS NULL RETURNING to_jsonb(p)-'deleted_at'")
      .bind(self.tenant).bind(self.kb).bind(id).fetch_optional(&mut *tx).await?;
    let mut expected = authorized.clone();
    expected.as_object_mut().unwrap().remove("deleted_at");
    require(row.map(clean_page) == Some(expected), 409)?;
    self
      .backlinks(
        &mut tx,
        text(authorized, "slug")?,
        &authorized["out_links"],
        &[],
      )
      .await?;
    sqlx::query(
      "DELETE FROM wiki_page_revisions WHERE tenant_id=$1 AND knowledge_base_id=$2 AND page_id=$3",
    )
    .bind(self.tenant)
    .bind(self.kb)
    .bind(id)
    .execute(&mut *tx)
    .await?;
    sqlx::query("UPDATE chunks SET deleted_at=now() WHERE tenant_id=$1 AND knowledge_base_id=$2 AND id=$3 AND deleted_at IS NULL")
      .bind(self.tenant).bind(self.kb).bind(format!("wp-{id}")).execute(&mut *tx).await?;
    self.activity(&mut tx, uid, "manual_delete").await?;
    tx.commit().await?;
    Ok(())
  }
  pub(crate) async fn base(&self) -> Result<Value> {
    sqlx::query_scalar(
      "SELECT jsonb_build_object('id',id,'indexing_strategy',indexing_strategy,
      'wiki_config',wiki_config,'summary_model_id',summary_model_id) FROM knowledge_bases
      WHERE tenant_id=$1 AND id=$2 AND deleted_at IS NULL",
    )
    .bind(self.tenant)
    .bind(self.kb)
    .fetch_optional(self.pool)
    .await?
    .ok_or_else(|| anyhow!(Rejected(404)))
  }

  pub(crate) async fn source_entries(&self, ids: Option<&[&str]>) -> Result<Vec<Value>> {
    read_sources(self.pool, self.tenant, &[self.kb], ids).await
  }

  pub(crate) async fn page(&self, slug: &str) -> Result<Value> {
    let row = sqlx::query_scalar(
      "SELECT to_jsonb(p) FROM wiki_pages p WHERE tenant_id=$1
      AND knowledge_base_id=$2 AND slug=$3 AND deleted_at IS NULL",
    )
    .bind(self.tenant)
    .bind(self.kb)
    .bind(slug)
    .fetch_optional(self.pool)
    .await?;
    row.map(clean_page).ok_or_else(|| anyhow!(Rejected(404)))
  }

  pub(crate) async fn pages(&self) -> Result<Vec<Value>> {
    let rows = sqlx::query_scalar("SELECT jsonb_build_object('id',id,'slug',slug,'knowledge_base_id',knowledge_base_id,
      'page_type',page_type,'status',status,'title',title,'summary',summary,'source_refs',source_refs,
      'in_links',in_links,'out_links',out_links,'category_path',category_path,'updated_at',updated_at,
      'content',CASE WHEN slug LIKE 'manual/%' THEN content END,'page_metadata',page_metadata)
      FROM wiki_pages WHERE tenant_id=$1 AND knowledge_base_id=$2 AND deleted_at IS NULL
      AND status='published' ORDER BY updated_at DESC,id")
      .bind(self.tenant).bind(self.kb).fetch_all(self.pool).await?;
    Ok(rows.into_iter().map(clean_page).collect())
  }

  pub(crate) async fn revision(&self, page: &Value, version: u64) -> Result<Value> {
    let v = i32::try_from(version).map_err(|_| anyhow!(Rejected(400)))?;
    sqlx::query_scalar("SELECT to_jsonb(r) FROM wiki_page_revisions r JOIN wiki_pages p ON
      (r.tenant_id,r.knowledge_base_id,r.page_id,r.slug)=(p.tenant_id,p.knowledge_base_id,p.id,p.slug)
      WHERE p.tenant_id=$1 AND p.knowledge_base_id=$2 AND p.id=$3 AND p.deleted_at IS NULL AND r.version=$4")
      .bind(self.tenant).bind(self.kb).bind(text(page,"id")?).bind(v)
      .fetch_optional(self.pool).await?.ok_or_else(|| anyhow!(Rejected(404)))
  }

  pub(crate) async fn history(&self, page: &Value) -> Result<Value> {
    sqlx::query_scalar("SELECT jsonb_build_object('current_version',p.version,'revisions',(
      SELECT COALESCE(jsonb_agg(to_jsonb(rev) ORDER BY version DESC),'[]') FROM
      (SELECT r.knowledge_base_id,r.page_id,r.slug,r.version,r.page_type,r.status,r.source_refs,
       r.edit_source,r.edited_at FROM wiki_page_revisions r WHERE
       (r.tenant_id,r.knowledge_base_id,r.page_id,r.slug)=(p.tenant_id,p.knowledge_base_id,p.id,p.slug)
       ORDER BY version DESC LIMIT 200) rev)) FROM wiki_pages p
       WHERE p.tenant_id=$1 AND p.knowledge_base_id=$2 AND p.id=$3 AND p.deleted_at IS NULL")
      .bind(self.tenant).bind(self.kb).bind(text(page,"id")?).fetch_optional(self.pool).await?
      .ok_or_else(|| anyhow!(Rejected(404)))
  }

  pub(crate) async fn change(
    &self,
    authorized: &Value,
    fields: &Value,
    restore: bool,
    uid: &str,
  ) -> Result<Value> {
    let mut tx = self.pool.begin().await?;
    self.lock_enabled_base(&mut tx).await?;
    let id = text(authorized, "id")?;
    let current: Value = sqlx::query_scalar(
      "SELECT to_jsonb(p) FROM wiki_pages p WHERE tenant_id=$1
      AND knowledge_base_id=$2 AND id=$3 AND deleted_at IS NULL FOR UPDATE",
    )
    .bind(self.tenant)
    .bind(self.kb)
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| anyhow!(Rejected(409)))?;
    // Metadata-only upstream writes can change source visibility without advancing the version.
    require(clean_page(current.clone()) == *authorized, 409)?;
    let mut next = current.clone();
    for field in ["title", "content", "summary"] {
      if let Some(v) = fields.get(field) {
        next[field] = v.clone();
      }
    }
    if restore {
      for field in [
        "aliases",
        "page_type",
        "status",
        "source_refs",
        "chunk_refs",
      ] {
        next[field] = fields[field].clone();
      }
    }
    next = clean_page(next);
    if !restore
      && ["title", "content", "summary"]
        .iter()
        .all(|f| next[*f] == current[*f])
    {
      return Ok(current);
    }
    sqlx::query("INSERT INTO wiki_page_revisions
      (id,tenant_id,knowledge_base_id,page_id,slug,version,title,page_type,status,content,summary,
       aliases,source_refs,chunk_refs,edit_source,editor_id,edited_at,created_at)
      SELECT $4,tenant_id,knowledge_base_id,id,slug,version,title,page_type,status,content,summary,
       aliases,source_refs,chunk_refs,COALESCE(NULLIF(last_edit_source,''),'pipeline'),last_editor_id,updated_at,now()
       FROM wiki_pages WHERE tenant_id=$1 AND knowledge_base_id=$2 AND id=$3")
      .bind(self.tenant).bind(self.kb).bind(id).bind(Uuid::new_v4().to_string()).execute(&mut *tx).await?;
    let links = out_links(text_or_empty(&next, "content"));
    let kind = if restore { "revert" } else { "user" };
    let row = sqlx::query_scalar::<_,Value>("UPDATE wiki_pages p SET title=$4->>'title',content=$4->>'content',
      summary=$4->>'summary',page_type=$4->>'page_type',status=$4->>'status',aliases=$4->'aliases',
      source_refs=$4->'source_refs',chunk_refs=$4->'chunk_refs',out_links=$5,
      wiki_path=concat_ws('/', $4->>'page_type',NULLIF((SELECT string_agg(value,'/' ORDER BY ord)
        FROM jsonb_array_elements_text(COALESCE(category_path,'[]')) WITH ORDINALITY AS dirs(value,ord)),''),
        COALESCE(NULLIF($4->>'title',''),slug)),version=version+1,last_edit_source=$6,last_editor_id=$7,updated_at=now()
      WHERE tenant_id=$1 AND knowledge_base_id=$2 AND id=$3 RETURNING to_jsonb(p)")
      .bind(self.tenant).bind(self.kb).bind(id).bind(&next).bind(json!(links)).bind(kind).bind(uid)
      .fetch_one(&mut *tx).await?;
    self
      .backlinks(
        &mut tx,
        text(&current, "slug")?,
        &current["out_links"],
        &links,
      )
      .await?;
    let version = i32::try_from(
      row["version"]
        .as_i64()
        .ok_or_else(|| anyhow!("invalid Wiki version"))?,
    )?;
    sqlx::query(
      "DELETE FROM wiki_page_revisions WHERE tenant_id=$1 AND knowledge_base_id=$2 AND page_id=$3
      AND (version < $4-200 OR (version < $4-50 AND edit_source IN ('pipeline','')))",
    )
    .bind(self.tenant)
    .bind(self.kb)
    .bind(id)
    .bind(version)
    .execute(&mut *tx)
    .await?;
    let action = if restore { "revert" } else { "manual_edit" };
    self.activity(&mut tx, uid, action).await?;
    tx.commit().await?;
    Ok(row)
  }

  async fn backlinks(
    &self,
    tx: &mut PgConnection,
    slug: &str,
    old: &Value,
    new: &[String],
  ) -> Result<()> {
    let old: Vec<&str> = old
      .as_array()
      .into_iter()
      .flatten()
      .filter_map(Value::as_str)
      .collect();
    sqlx::query(
      "UPDATE wiki_pages SET in_links=CASE WHEN slug=ANY($4) THEN
      (COALESCE(NULLIF(in_links,'null'::jsonb),'[]') - $3::text) || jsonb_build_array($3::text)
      ELSE COALESCE(NULLIF(in_links,'null'::jsonb),'[]') - $3::text END
      WHERE tenant_id=$1 AND knowledge_base_id=$2 AND deleted_at IS NULL
      AND (slug=ANY($4) OR slug=ANY($5))",
    )
    .bind(self.tenant)
    .bind(self.kb)
    .bind(slug)
    .bind(new)
    .bind(old)
    .execute(tx)
    .await?;
    Ok(())
  }

  async fn activity(&self, tx: &mut PgConnection, uid: &str, action: &str) -> Result<()> {
    sqlx::query("INSERT INTO audit_logs (tenant_id,actor_user_id,action,scope_type,scope_id,target_type,target_id,details)
      VALUES ($1,$2,'wiki.content_changed','knowledge_base',$3,'wiki',$3,$4)")
      .bind(self.tenant).bind(uid).bind(self.kb)
      .bind(json!({"knowledge_base_id":self.kb,"count":1,"actions":{(action):1}})).execute(tx).await?;
    Ok(())
  }
}

fn text_or_empty<'a>(object: &'a Value, key: &str) -> &'a str {
  object[key].as_str().unwrap_or("")
}
