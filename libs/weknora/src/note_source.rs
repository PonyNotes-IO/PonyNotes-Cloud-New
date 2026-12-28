use crate::{
  array, data_source,
  library::{load, require, uuid, Session},
  not_found, text, Client,
};
use anyhow::{anyhow, ensure, Result};
use reqwest::Method;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::{
  collections::{HashMap, HashSet},
  time::Duration,
};
use uuid::Uuid;

// Keep the stored key for pages already imported by the Feishu MVP.
pub const WORKSPACE_SYNC_SNAPSHOT: &str = "ponynotes_feishu_snapshot";

const STAGING_NAME: &str = "PonyNotes workspace sync (internal)";

fn disabled_staging_indexing() -> Value {
  json!({
    "vector_enabled": false, "keyword_enabled": false,
    "wiki_enabled": false, "graph_enabled": false,
  })
}

pub(crate) fn supported(kind: &Value) -> bool {
  matches!(
    kind.as_str(),
    Some("feishu" | "notion" | "yuque" | "gitlab")
  )
}

pub(crate) fn gitlab_base_url(payload: &Value) -> Result<&str> {
  let base = payload["credentials"]["base_url"]
    .as_str()
    .ok_or_else(|| anyhow!(crate::library::Rejected(400)))?
    .trim()
    .trim_end_matches('/');
  let url = reqwest::Url::parse(base).map_err(|_| anyhow!(crate::library::Rejected(400)))?;
  require(
    matches!(url.scheme(), "http" | "https")
      && url.host_str().is_some()
      && url.username().is_empty()
      && url.password().is_none()
      && url.query().is_none()
      && url.fragment().is_none(),
    400,
  )?;
  Ok(base)
}

pub(crate) fn gitlab_scope(payload: &mut Value) -> Result<()> {
  let projects = array(&payload["settings"]["projects"])?;
  // ponytail: one immutable project/ref/directory scope per workspace connection.
  // A new scope needs a new connector so its incremental cursor starts cleanly.
  require(projects.len() == 1, 400)?;
  let project = text(&projects[0], "project_id")?.trim().to_owned();
  require(
    project.len() <= 512
      && (project.parse::<u64>().is_ok_and(|id| id > 0) || project.contains('/'))
      && project.split('/').all(|part| {
        !part.is_empty()
          && part != "."
          && part != ".."
          && !part
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || "\\:?#%".contains(c))
      }),
    400,
  )?;
  let branch = text(&projects[0], "ref")?.trim().to_owned();
  require(
    branch.len() <= 255 && !branch.chars().any(char::is_control),
    400,
  )?;
  let paths = array(&projects[0]["paths"])?;
  require(paths.len() <= 50, 400)?;
  let mut roots = Vec::new();
  for path in paths {
    let path = path
      .as_str()
      .ok_or_else(|| anyhow!(crate::library::Rejected(400)))?;
    let path = path.trim().trim_matches('/');
    require(
      path.len() <= 2048
        && !path.chars().any(|c| c.is_control() || c == '\\')
        && (path.is_empty() || path.split('/').all(|part| !matches!(part, "" | "." | ".."))),
      400,
    )?;
    roots.push(json!(path));
  }
  let base = gitlab_base_url(payload)?.to_owned();
  payload["credentials"]["base_url"] = json!(base);
  payload["settings"] = json!({"base_url":base, "projects":[{
    "project_id":project, "ref":branch, "paths":roots
  }]});
  payload["resource_ids"] = json!([project]);
  Ok(())
}

fn staging_id(workspace: Uuid, user: Uuid) -> Uuid {
  Uuid::new_v5(&workspace, format!("workspace-note-sync:{user}").as_bytes())
}

pub struct WorkspaceNoteSources {
  client: Client,
  key: String,
  staging: String,
  workspace_id: Uuid,
}

impl WorkspaceNoteSources {
  pub async fn open(
    pool: &PgPool,
    client: &Client,
    session: &Session,
    payload: &Value,
  ) -> Result<Self> {
    let workspace = uuid(payload, "workspace_id")?;
    session.can_write(&workspace.to_string())?;
    require(payload.get("base_id").is_none(), 400)?;
    Self::for_owner(pool, client, workspace, session.uid).await
  }

  // The caller must check the owner's current workspace write permission.
  pub async fn for_owner(
    pool: &PgPool,
    client: &Client,
    workspace: Uuid,
    user: Uuid,
  ) -> Result<Self> {
    let mut connection = pool.acquire().await?;
    let (state, _) = load(&mut connection, false).await?;
    Ok(Self {
      client: client.clone(),
      key: text(&state["service"], "api_key")?.to_owned(),
      staging: staging_id(workspace, user).to_string(),
      workspace_id: workspace,
    })
  }

  async fn staging_exists(&self) -> Result<bool> {
    let path = format!("knowledge-bases/{}", self.staging);
    let base = match self
      .client
      .weknora(&self.key, &path, Method::GET, None)
      .await
    {
      Ok(base) => base,
      Err(err) if not_found(&err) => return Ok(false),
      Err(err) => return Err(err),
    };
    let data = &base["data"];
    let is_staging = |base: &Value| base["id"] == self.staging && base["name"] == STAGING_NAME;
    ensure!(is_staging(data), "invalid sync staging identity");
    let matches_indexing = |base: &Value, vector_and_keyword: bool| {
      let indexing = &base["indexing_strategy"];
      indexing["vector_enabled"] == vector_and_keyword
        && indexing["keyword_enabled"] == vector_and_keyword
        && indexing["wiki_enabled"] == false
        && indexing["graph_enabled"] == false
    };
    if matches_indexing(data, false) {
      // Older responses can omit the type. Only accept those for read-only checks.
      ensure!(
        data.get("type").is_none_or(|kind| kind == "document"),
        "invalid sync staging type"
      );
      return Ok(true);
    }
    // Older engines replaced all-disabled indexing with the default on create.
    // Repair that configuration in place so existing sources keep their IDs and contents.
    ensure!(
      data["type"] == "document" && matches_indexing(data, true),
      "invalid sync staging configuration"
    );
    let repaired = self
      .client
      .weknora(
        &self.key,
        &path,
        Method::PATCH,
        Some(&json!({"indexing_strategy":disabled_staging_indexing()})),
      )
      .await?;
    let data = &repaired["data"];
    ensure!(
      is_staging(data) && data["type"] == "document" && matches_indexing(data, false),
      "invalid sync staging configuration"
    );
    Ok(true)
  }

  pub async fn execute(&self, payload: &Value) -> Result<Value> {
    let mut payload = payload.clone();
    let gitlab_setup = matches!(payload["operation"].as_str(), Some("create" | "test"))
      && payload["type"] == "gitlab";
    match payload["operation"].as_str() {
      Some("types") => {
        let result = data_source::execute(&self.client, &self.key, &self.staging, &payload).await?;
        return data_source::import_types(result);
      },
      Some("create" | "test") => {
        data_source::prepare_import_setup(&mut payload)?;
      },
      Some("save") => {
        payload["sync_schedule"] = json!("");
      },
      Some("list" | "resources" | "credentials" | "validate" | "delete") => (),
      _ => require(false, 400)?,
    }
    if !gitlab_setup {
      require(payload["settings"].get("base_url").is_none(), 400)?;
      if let Some(base_url) = payload["credentials"].get("base_url") {
        require(payload["operation"] == "credentials", 400)?;
        let source = self.source(&payload).await?;
        require(source.kind == "gitlab" && base_url == &source.base_url, 400)?;
      }
    }
    match payload["operation"].as_str() {
      Some("list") if !self.staging_exists().await? => return Ok(json!({"sources": []})),
      Some("create") if !self.staging_exists().await? => {
        // ponytail: the existing connector requires a KB internally. Keep its
        // files/cursor in an unlisted per-user staging KB with indexing off.
        let created = self
          .client
          .weknora(
            &self.key,
            "knowledge-bases",
            Method::POST,
            Some(&json!({
              "id": self.staging, "name": STAGING_NAME, "type": "document",
              "indexing_strategy": disabled_staging_indexing(),
            })),
          )
          .await;
        if !self.staging_exists().await? {
          created?;
          anyhow::bail!("missing sync staging area");
        }
      },
      _ => (),
    }
    let mut result = data_source::execute(&self.client, &self.key, &self.staging, &payload).await?;
    if payload["operation"] == "list" {
      if let Some(sources) = result["sources"].as_array_mut() {
        sources.retain(|source| supported(&source["type"]));
      }
    }
    Ok(result)
  }

  pub async fn source(&self, payload: &Value) -> Result<WorkspaceNoteSource> {
    require(self.staging_exists().await?, 404)?;
    WorkspaceNoteSource::open(
      self.client.clone(),
      self.key.clone(),
      self.staging.clone(),
      uuid(payload, "source_id")?,
      self.workspace_id,
    )
    .await
  }
}

pub struct WorkspaceNoteSource {
  client: Client,
  key: String,
  kb: String,
  source_id: Uuid,
  workspace_id: Uuid,
  kind: String,
  name: String,
  resources: Vec<Value>,
  projects: Value,
  base_url: Value,
  policy: (Value, Value, Value),
}

pub struct WorkspaceNote {
  pub external_id: String,
  pub title: String,
  pub source_link: Option<String>,
  knowledge_id: Uuid,
  plain_text: bool,
}

// The same parent_id relation exposed to the synchronization scope picker.
pub struct NotionHierarchy {
  parents: HashMap<Uuid, Option<Uuid>>,
  selected: HashSet<Uuid>,
}

impl NotionHierarchy {
  fn knows_path(&self, id: &Uuid) -> bool {
    let mut current = id;
    let mut visited = HashSet::new();
    while visited.insert(*current) {
      match self.parents.get(current) {
        Some(Some(parent)) => current = parent,
        Some(None) => return true,
        None => return false,
      }
    }
    false
  }

  pub fn position(&self, external_id: &str) -> Option<(usize, Option<Uuid>)> {
    let mut current = Uuid::parse_str(external_id).ok()?;
    let mut visited = HashSet::from([current]);
    let mut nearest = None;
    let mut depth = 0;
    while let Some(parent) = self.parents.get(&current)? {
      if !visited.insert(*parent) {
        return None;
      }
      if self.selected.contains(parent) {
        nearest.get_or_insert(*parent);
      }
      if !self.parents.contains_key(parent) {
        // The picker treats an inaccessible ancestor as the top of the visible tree.
        return (!self.selected.contains(parent)).then_some((depth, nearest));
      }
      current = *parent;
      depth += 1;
    }
    Some((depth, nearest))
  }
}

impl WorkspaceNoteSource {
  pub(crate) async fn open(
    client: Client,
    key: String,
    kb: String,
    source_id: Uuid,
    workspace_id: Uuid,
  ) -> Result<Self> {
    let source = client
      .weknora(&key, &format!("datasource/{source_id}"), Method::GET, None)
      .await?;
    require(source["knowledge_base_id"] == kb, 403)?;
    require(supported(&source["type"]), 400)?;
    let kind = text(&source, "type")?.to_owned();
    let name = source["name"]
      .as_str()
      .filter(|name| !name.trim().is_empty())
      .unwrap_or(match kind.as_str() {
        "feishu" => "飞书",
        "yuque" => "语雀",
        "gitlab" => "GitLab",
        _ => "Notion",
      })
      .chars()
      .take(100)
      .collect();
    let resources = array(&source["config"]["resource_ids"])?.clone();
    require(!resources.is_empty(), 400)?;
    let projects = source["config"]["settings"]["projects"].clone();
    let base_url = source["config"]["settings"]["base_url"].clone();
    if kind == "gitlab" {
      let mut scope =
        json!({"credentials":{"base_url":base_url}, "settings":{"projects":projects}});
      gitlab_scope(&mut scope)?;
      require(
        scope["resource_ids"] == json!(resources) && scope["settings"]["projects"] == projects,
        400,
      )?;
    }
    let policy = Self::policy(&source);
    Ok(Self {
      client,
      key,
      kb,
      source_id,
      workspace_id,
      kind,
      name,
      resources,
      projects,
      base_url,
      policy,
    })
  }

  fn policy(source: &Value) -> (Value, Value, Value) {
    (
      source["sync_mode"].clone(),
      source["conflict_strategy"].clone(),
      source["sync_deletions"].clone(),
    )
  }

  pub fn sync_deletions(&self) -> bool {
    self.policy.2 == true
  }
  pub fn skip_existing(&self) -> bool {
    self.policy.1 == "skip"
  }

  pub fn is_notion(&self) -> bool {
    self.kind == "notion"
  }

  pub fn name(&self) -> &str {
    &self.name
  }

  pub async fn notion_hierarchy(&self) -> Result<NotionHierarchy> {
    let selected = self
      .resources
      .iter()
      .map(|id| Uuid::parse_str(id.as_str().unwrap_or_default()))
      .collect::<std::result::Result<HashSet<_>, _>>()?;
    let mut tree = NotionHierarchy {
      parents: HashMap::new(),
      selected,
    };
    let mut branches = vec![String::new()];
    let mut tried = HashSet::new();
    while let Some(parent) = branches.pop() {
      if !tried.insert(parent.clone()) {
        continue;
      }
      // Bound discovery when a saved page is no longer shared with the integration.
      if tried.len() > 100 {
        break;
      }
      let result = data_source::execute(
        &self.client,
        &self.key,
        &self.kb,
        &json!({"operation": "resources", "source_id": self.source_id, "parent_id": parent}),
      )
      .await?;
      let resources = array(&result["resources"])?;
      for resource in resources {
        let external_id = text(resource, "external_id")?;
        let id = Uuid::parse_str(external_id)?;
        let parent = resource["parent_id"]
          .as_str()
          .filter(|id| !id.is_empty())
          .map(Uuid::parse_str)
          .transpose()?;
        tree.parents.insert(id, parent);
        if resource["has_children"] == true {
          branches.push(external_id.to_owned());
        }
      }
      if tree.selected.iter().all(|id| tree.knows_path(id)) {
        break;
      }
    }
    Ok(tree)
  }

  pub fn workspace_id(&self) -> Uuid {
    self.workspace_id
  }

  pub fn source_id(&self) -> Uuid {
    self.source_id
  }

  pub fn document_namespace(&self, uid: i64) -> Uuid {
    let kind = if self.kind == "feishu" {
      "feishu-wiki"
    } else {
      &self.kind
    };
    let source_id = self.source_id;
    Uuid::new_v5(
      &self.workspace_id,
      format!("{kind}:{uid}:{source_id}").as_bytes(),
    )
  }

  pub fn destination_space_id(&self, uid: i64) -> Uuid {
    // External IDs are nonempty, so this reserved key cannot identify a document.
    Uuid::new_v5(&self.document_namespace(uid), b"")
  }

  pub fn document_id(&self, uid: i64, external_id: &str) -> Uuid {
    Uuid::new_v5(&self.document_namespace(uid), external_id.as_bytes())
  }

  async fn call(&self, operation: &str) -> Result<Value> {
    data_source::execute(
      &self.client,
      &self.key,
      &self.kb,
      &json!({"operation": operation, "source_id": self.source_id}),
    )
    .await
  }

  pub async fn refresh(&self) -> Result<u64> {
    let existing = self.call("logs").await?;
    let mut log = match existing["logs"].get(0) {
      Some(log) if log["status"] == "running" => log.clone(),
      _ => self.call("sync").await?["log"].clone(),
    };
    let id = Uuid::parse_str(text(&log, "id")?)?;
    while log["status"] == "running" {
      tokio::time::sleep(Duration::from_secs(3)).await;
      log = self
        .client
        .weknora(
          &self.key,
          &format!("datasource/logs/{id}"),
          Method::GET,
          None,
        )
        .await?;
    }
    ensure!(
      log["status"] == "success",
      "connector refresh did not finish successfully"
    );
    self.check_scope().await?;
    Ok(log["items_deleted"].as_u64().unwrap_or(0))
  }

  pub async fn check_scope(&self) -> Result<()> {
    let current = self
      .client
      .weknora(
        &self.key,
        &format!("datasource/{}", self.source_id),
        Method::GET,
        None,
      )
      .await?;
    require(
      current["knowledge_base_id"] == self.kb && current["type"] == self.kind,
      403,
    )?;
    let resources = array(&current["config"]["resource_ids"])?;
    require(
      resources == &self.resources && Self::policy(&current) == self.policy,
      409,
    )?;
    require(
      self.kind != "gitlab"
        || (current["config"]["settings"]["projects"] == self.projects
          && current["config"]["settings"]["base_url"] == self.base_url),
      409,
    )
  }

  pub async fn notes(&self) -> Result<Vec<WorkspaceNote>> {
    self
      .client
      .entries(&self.key, &self.kb)
      .await?
      .iter()
      .filter(|entry| self.matches(entry))
      .map(|entry| {
        let external_id = text(&entry["metadata"], "external_id")?;
        let title = entry["title"]
          .as_str()
          .filter(|title| !title.is_empty())
          .or_else(|| {
            entry["file_name"]
              .as_str()
              .and_then(|name| name.strip_suffix(".md"))
          })
          .ok_or_else(|| anyhow!("missing note title"))?;
        Ok(WorkspaceNote {
          external_id: external_id.to_owned(),
          title: title.to_owned(),
          source_link: match self.kind.as_str() {
            "feishu" => Some(format!(
              "[在飞书打开](https://feishu.cn/wiki/{external_id})"
            )),
            "notion" => Some(format!(
              "[在 Notion 打开](https://www.notion.so/{external_id})"
            )),
            _ => None,
          },
          knowledge_id: Uuid::parse_str(text(entry, "id")?)?,
          plain_text: self.kind == "gitlab"
            && entry["file_name"]
              .as_str()
              .is_some_and(|name| name.to_ascii_lowercase().ends_with(".txt")),
        })
      })
      .collect()
  }

  fn matches(&self, entry: &Value) -> bool {
    let meta = &entry["metadata"];
    if entry["knowledge_base_id"] != self.kb
      || meta["datasource_id"] != self.source_id.to_string()
      || !entry["file_name"].as_str().is_some_and(|name| {
        if self.kind == "gitlab" {
          [".md", ".markdown", ".txt"]
            .iter()
            .any(|ext| name.to_ascii_lowercase().ends_with(ext))
        } else {
          name.ends_with(".md")
        }
      })
    {
      return false;
    }
    let Some(id) = meta["external_id"].as_str() else {
      return false;
    };
    match self.kind.as_str() {
      "feishu" => {
        meta["obj_type"] == "docx"
          && self.resources.contains(&meta["source_resource_id"])
          && meta["node_token"] == id
          && !id.is_empty()
          && id.len() <= 128
          && id.bytes().all(|b| b.is_ascii_alphanumeric())
      },
      // ponytail: Notion Markdown rows have no source_resource_id. Copy only
      // explicitly selected pages, never inferred descendants or database exports.
      "notion" => {
        meta["object_type"] == "page"
          && Uuid::parse_str(id).is_ok()
          && self.resources.contains(&meta["external_id"])
      },
      "yuque" => {
        meta["doc_id"] == id
          && id.parse::<u64>().is_ok_and(|id| id > 0)
          && meta["book_id"] == meta["source_resource_id"]
          && self.resources.contains(&meta["source_resource_id"])
      },
      "gitlab" => {
        let selection = &self.projects[0];
        let Some(project) = selection["project_id"].as_str() else {
          return false;
        };
        let Some(path) = meta["gitlab_path"].as_str() else {
          return false;
        };
        let Some(branch) = meta["gitlab_ref"].as_str() else {
          return false;
        };
        let Some(project_id) = meta["gitlab_project_id"].as_str() else {
          return false;
        };
        let base = self.base_url.as_str().unwrap_or("").trim_end_matches('/');
        let canonical = if base.ends_with("/api/v4") {
          base.to_owned()
        } else {
          format!("{base}/api/v4")
        };
        let web_base = base.strip_suffix("/api/v4").unwrap_or(base);
        let roots = selection["paths"].as_array();
        meta["source_type"] == "gitlab"
          && meta["source_resource_id"] == project_id
          && project_id.parse::<u64>().is_ok_and(|id| id > 0)
          // The ingestion pipeline may replace the title with the filename or
          // a heading. The native source URL retains the project's namespace.
          && (project == project_id || meta["gitlab_url"] == format!("{web_base}/{project}/-/blob/{branch}/{path}"))
          && !path.is_empty()
          && !path.starts_with('/')
          && !path.chars().any(|c| c.is_control() || c == '\\')
          && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
          && !branch.is_empty()
          && (selection["ref"] == "" || selection["ref"] == branch)
          && id == format!("gitlab:{canonical}:{project_id}:{branch}:{path}")
          && roots.is_some_and(|roots| {
            roots.is_empty()
              || roots.iter().any(|root| {
                root
                  .as_str()
                  .is_some_and(|root| root.is_empty() || path.starts_with(&format!("{root}/")))
              })
          })
      },
      _ => false,
    }
  }

  pub async fn markdown(&self, note: &WorkspaceNote) -> Result<String> {
    // Read the original Markdown file from WeKnora, not its search chunks.
    let mut response = self
      .client
      .http
      .get(format!(
        "{}knowledge/{}/download",
        self.client.base, note.knowledge_id
      ))
      .headers(self.client.api_headers(&self.key)?)
      .send()
      .await
      .map_err(|_| anyhow!("note download unavailable"))?;
    ensure!(response.status().is_success(), "note download rejected");
    const MAX_BYTES: usize = 24 * 1024 * 1024;
    let mut bytes = Vec::new();
    while let Some(chunk) = response
      .chunk()
      .await
      .map_err(|_| anyhow!("incomplete note download"))?
    {
      ensure!(
        bytes.len() + chunk.len() <= MAX_BYTES,
        "note exceeds download limit"
      );
      bytes.extend_from_slice(&chunk);
    }
    let content = String::from_utf8(bytes)?;
    if note.plain_text {
      // Keep TXT contents literal when passing them through the Markdown importer.
      return Ok(
        content
          .lines()
          .map(|line| format!("    {line}\n"))
          .collect(),
      );
    }
    Ok(content)
  }
}

// A missing item alone is not proof of deletion (e.g. changed scope or a partial listing).
pub fn confirmed_removals(
  before: Vec<WorkspaceNote>,
  after: &[WorkspaceNote],
  native_deleted: u64,
) -> Vec<WorkspaceNote> {
  if native_deleted == 0 {
    return Vec::new();
  }
  let present: HashSet<_> = after.iter().map(|note| note.external_id.as_str()).collect();
  let missing: Vec<_> = before
    .into_iter()
    .filter(|note| !present.contains(note.external_id.as_str()))
    .collect();
  if missing.len() as u64 != native_deleted || missing.len() > 100 {
    return Vec::new();
  }
  missing
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn confirms_deletion_only_when_successful_connector_count_matches_scope() {
    let note = |id: &str| WorkspaceNote {
      external_id: id.to_owned(),
      title: id.to_owned(),
      source_link: None,
      knowledge_id: Uuid::nil(),
      plain_text: false,
    };
    let before = || vec![note("kept"), note("removed")];
    let after = [note("kept")];
    assert!(confirmed_removals(before(), &after, 0).is_empty());
    assert!(confirmed_removals(before(), &after, 2).is_empty());
    let confirmed = confirmed_removals(before(), &after, 1);
    assert_eq!(confirmed[0].external_id, "removed");
  }

  #[test]
  fn workspace_sync_staging_is_scoped_by_workspace_and_user() {
    let workspace = Uuid::new_v4();
    let user = Uuid::new_v4();
    let id = staging_id(workspace, user);
    assert_eq!(id, staging_id(workspace, user));
    assert_ne!(id, staging_id(workspace, Uuid::new_v4()));
    assert_ne!(id, staging_id(Uuid::new_v4(), user));
  }

  #[test]
  fn notion_hierarchy_keeps_the_nearest_selected_parent() {
    let [root, container, middle, leaf, unlisted, orphan] = std::array::from_fn(|_| Uuid::new_v4());
    let mut tree = NotionHierarchy {
      parents: HashMap::from([
        (root, None),
        (container, Some(root)),
        (middle, Some(container)),
        (leaf, Some(middle)),
        (orphan, Some(unlisted)),
      ]),
      selected: HashSet::from([root, middle, leaf, orphan]),
    };
    assert_eq!(tree.position(&root.to_string()), Some((0, None)));
    assert_eq!(tree.position(&middle.to_string()), Some((2, Some(root))));
    assert_eq!(tree.position(&leaf.to_string()), Some((3, Some(middle))));
    assert_eq!(tree.position(&orphan.to_string()), Some((0, None)));
    assert_eq!(tree.position(&unlisted.to_string()), None);
    assert!(!tree.knows_path(&orphan));
    tree.parents.insert(root, Some(leaf));
    assert_eq!(tree.position(&leaf.to_string()), None);
  }

  #[tokio::test]
  async fn notion_hierarchy_loads_nested_pages_from_the_saved_connection() {
    let [source_id, workspace, root, container, leaf] = std::array::from_fn(|_| Uuid::new_v4());
    let source = json!({
      "id": source_id, "type":"notion", "name":"Team Notes",
      "knowledge_base_id":"base",
      "config":{"resource_ids":[root, leaf]}
    });
    let path = format!("/api/v1/datasource/{source_id}");
    let (client, task, _) = crate::tests::mock_recorded(vec![
      (format!("GET {path} "), 200, source.clone()),
      (format!("GET {path} "), 200, source.clone()),
      (
        format!("GET {path}/resources?parent_id= "),
        200,
        json!([
          {"external_id":root,"type":"page","has_children":true}
        ]),
      ),
      (format!("GET {path} "), 200, source.clone()),
      (
        format!("GET {path}/resources?parent_id={root} "),
        200,
        json!([
          {"external_id":container,"parent_id":root,"type":"page","has_children":true}
        ]),
      ),
      (format!("GET {path} "), 200, source),
      (
        format!("GET {path}/resources?parent_id={container} "),
        200,
        json!([
          {"external_id":leaf,"parent_id":container,"type":"page","has_children":false}
        ]),
      ),
    ]);
    let source =
      WorkspaceNoteSource::open(client, "key".into(), "base".into(), source_id, workspace)
        .await
        .unwrap();
    assert_eq!(source.name(), "Team Notes");
    let hierarchy = source.notion_hierarchy().await.unwrap();
    assert_eq!(hierarchy.position(&leaf.to_string()), Some((2, Some(root))));
    assert_eq!(hierarchy.position(&root.to_string()), Some((0, None)));
    task.join().unwrap();
  }

  #[test]
  fn only_selected_connector_documents_are_eligible() {
    let source_id = Uuid::new_v4();
    let workspace = Uuid::new_v4();
    let mut source = WorkspaceNoteSource {
      client: Client::new("http://localhost".into(), "http://localhost".into()).unwrap(),
      key: String::new(),
      kb: "base".into(),
      source_id,
      workspace_id: workspace,
      kind: "feishu".into(),
      name: "Feishu".into(),
      resources: vec![json!("selected")],
      projects: Value::Null,
      base_url: Value::Null,
      policy: (Value::Null, Value::Null, Value::Null),
    };
    let doc = json!({"knowledge_base_id":"base", "file_name":"A.md", "metadata": {
      "datasource_id":source_id, "obj_type":"docx", "node_token":"node123", "external_id":"node123", "source_resource_id":"selected"}});
    assert!(source.matches(&doc));
    for (field, value) in [
      ("datasource_id", json!(Uuid::new_v4())),
      ("source_resource_id", json!("old")),
      ("external_id", json!("node123#image#1")),
      ("obj_type", json!("sheet")),
    ] {
      let mut other = doc.clone();
      other["metadata"][field] = value;
      assert!(!source.matches(&other));
    }
    assert_eq!(
      source.document_namespace(42),
      Uuid::new_v5(&workspace, format!("feishu-wiki:42:{source_id}").as_bytes())
    );

    let page = Uuid::new_v4();
    source.kind = "notion".into();
    source.resources = vec![json!(page)];
    let mut notion = json!({"knowledge_base_id":"base", "file_name":"Page.md", "metadata": {
      "datasource_id":source_id, "object_type":"page", "external_id":page, "source_resource_id":""}});
    assert!(source.matches(&notion));
    notion["metadata"]["object_type"] = json!("database");
    assert!(!source.matches(&notion));
    notion["metadata"]["object_type"] = json!("page");
    notion["metadata"]["external_id"] = json!(Uuid::new_v4());
    assert!(!source.matches(&notion));

    source.kind = "yuque".into();
    source.resources = vec![json!("31")];
    let mut yuque = json!({"knowledge_base_id":"base", "file_name":"Book/Doc.md", "metadata": {
      "datasource_id":source_id, "external_id":"42", "doc_id":"42", "book_id":"31", "source_resource_id":"31"}});
    assert!(source.matches(&yuque));
    yuque["metadata"]["source_resource_id"] = json!("32");
    yuque["metadata"]["book_id"] = json!("32");
    assert!(!source.matches(&yuque));
  }

  #[test]
  fn gitlab_selection_rejects_out_of_scope_and_non_text_files() {
    let source_id = Uuid::new_v4();
    let mut payload = json!({"credentials":{"base_url":"https://gitlab.com/"},
      "settings":{"projects":[{"project_id":"group/project", "ref":"main", "paths":["/docs/"]}]}});
    gitlab_scope(&mut payload).unwrap();
    assert_eq!(payload["settings"]["projects"][0]["paths"], json!(["docs"]));
    assert_eq!(payload["resource_ids"], json!(["group/project"]));
    for path in [
      "../secret",
      "docs/../secret",
      "docs//nested",
      "docs\\secret",
    ] {
      let mut invalid = payload.clone();
      invalid["settings"]["projects"][0]["paths"] = json!([path]);
      assert!(gitlab_scope(&mut invalid).is_err());
    }
    for url in [
      "file:///etc/passwd",
      "https://token@gitlab.com",
      "https://gitlab.com?token=secret",
    ] {
      let mut invalid = payload.clone();
      invalid["credentials"]["base_url"] = json!(url);
      assert!(gitlab_scope(&mut invalid).is_err());
    }
    let mut source = WorkspaceNoteSource {
      client: Client::new("http://localhost".into(), "http://localhost".into()).unwrap(),
      key: String::new(),
      kb: "base".into(),
      source_id,
      workspace_id: Uuid::new_v4(),
      kind: "gitlab".into(),
      name: "GitLab".into(),
      resources: vec![json!("group/project")],
      projects: payload["settings"]["projects"].clone(),
      base_url: json!("https://gitlab.com"),
      policy: (Value::Null, Value::Null, Value::Null),
    };
    let doc = json!({"knowledge_base_id":"base", "id":Uuid::new_v4(),
      "file_name":"project-main/docs/Guide.md", "title":"Parsed heading", "metadata": {
        "datasource_id":source_id, "source_type":"gitlab", "source_resource_id":"42",
        "gitlab_project_id":"42", "gitlab_ref":"main", "gitlab_path":"docs/Guide.md",
        "gitlab_url":"https://gitlab.com/group/project/-/blob/main/docs/Guide.md",
        "external_id":"gitlab:https://gitlab.com/api/v4:42:main:docs/Guide.md"}});
    assert!(source.matches(&doc));
    for (key, value) in [
      ("datasource_id", json!(Uuid::new_v4())),
      ("gitlab_project_id", json!("43")),
      ("source_resource_id", json!("43")),
      ("gitlab_ref", json!("dev")),
      ("gitlab_path", json!("docs-old/Guide.md")),
      (
        "gitlab_url",
        json!("https://gitlab.com/other/project/-/blob/main/docs/Guide.md"),
      ),
      (
        "external_id",
        json!("gitlab:https://other.example/api/v4:42:main:docs/Guide.md"),
      ),
    ] {
      let mut other = doc.clone();
      other["metadata"][key] = value;
      assert!(!source.matches(&other), "{key}");
    }
    for (path, accepted) in [
      ("docs/nested/README.MD", true),
      ("docs/a.markdown", true),
      ("docs/a.txt", true),
      ("docs/a.pdf", false),
      ("docs-old/a.md", false),
      ("docs/../a.md", false),
    ] {
      let mut other = doc.clone();
      other["file_name"] = json!(format!("project-main/{path}"));
      other["title"] = json!(format!("group/project/{path}"));
      other["metadata"]["gitlab_path"] = json!(path);
      other["metadata"]["gitlab_url"] = json!(format!(
        "https://gitlab.com/group/project/-/blob/main/{path}"
      ));
      other["metadata"]["external_id"] =
        json!(format!("gitlab:https://gitlab.com/api/v4:42:main:{path}"));
      assert_eq!(source.matches(&other), accepted, "{path}");
    }
    source.projects[0]["project_id"] = json!("42");
    assert!(source.matches(&doc));
    let namespace = source.document_namespace(1);
    let space = source.destination_space_id(1);
    let doc_id = source.document_id(1, "same-external-id");
    assert_ne!(space, doc_id);
    assert_ne!(namespace, source.document_namespace(2));
    source.name = "renamed".into();
    assert_eq!(space, source.destination_space_id(1));
    assert_eq!(doc_id, source.document_id(1, "same-external-id"));
    source.source_id = Uuid::new_v4();
    assert_ne!(space, source.destination_space_id(1));
    source.source_id = source_id;
    source.workspace_id = Uuid::new_v4();
    assert_ne!(doc_id, source.document_id(1, "same-external-id"));
  }

  #[tokio::test]
  async fn gitlab_tests_credentials_before_project_selection() {
    let (client, task, requests) = crate::tests::mock_recorded(vec![(
      "POST /api/v1/datasource/validate-credentials ".into(),
      200,
      json!({}),
    )]);
    let sources = WorkspaceNoteSources {
      client,
      key: "server-key".into(),
      staging: Uuid::new_v4().to_string(),
      workspace_id: Uuid::new_v4(),
    };
    let mut payload = json!({"operation":"test","type":"gitlab",
      "credentials":{"base_url":"file:///etc/passwd","access_token":"secret"}});
    let error = sources.execute(&payload).await.unwrap_err();
    assert_eq!(crate::library::status(&error), 400);
    payload["credentials"]["base_url"] = json!(" https://gitlab.com/ ");
    assert_eq!(
      sources.execute(&payload).await.unwrap(),
      json!({"connected":true})
    );
    payload["operation"] = json!("create");
    let error = sources.execute(&payload).await.unwrap_err();
    assert_eq!(crate::library::status(&error), 400);
    task.join().unwrap();
    assert_eq!(
      requests.lock().unwrap()[0].1,
      json!({"type":"gitlab","credentials":{"base_url":"https://gitlab.com","access_token":"secret"}})
    );
  }

  #[tokio::test]
  async fn gitlab_connection_persists_scope_and_checks_it_before_import() {
    let staging = Uuid::new_v4().to_string();
    let request = Uuid::new_v4();
    let sid = Uuid::new_v5(
      &Uuid::NAMESPACE_URL,
      format!("ponynotes:datasource:{staging}:{request}").as_bytes(),
    );
    let path = format!("/api/v1/datasource/{sid}");
    let scope = json!({"base_url":"https://gitlab.com", "projects":[{"project_id":"42", "ref":"main", "paths":["docs"]}]});
    let source = json!({"id":sid,"knowledge_base_id":staging,"name":"GitLab docs","type":"gitlab",
      "status":"paused", "config":{"resource_ids":["42"],"settings":scope,"credentials":{"access_token":"secret"}}});
    let mut configured = source.clone();
    configured["sync_mode"] = json!("full");
    configured["conflict_strategy"] = json!("skip");
    configured["sync_deletions"] = json!(true);
    let base = json!({"data":{"id":staging,"name":STAGING_NAME,"indexing_strategy":{
      "vector_enabled":false,"keyword_enabled":false,"wiki_enabled":false,"graph_enabled":false}}});
    let mut changed = source.clone();
    changed["config"]["settings"]["projects"][0]["ref"] = json!("dev");
    let (client, task, requests) = crate::tests::mock_recorded(vec![
      (
        "GET /api/v1/datasource/types ".into(),
        200,
        json!([{"type":"gitlab"},{"type":"feishu"},{"type":"rss"}]),
      ),
      (
        format!("GET /api/v1/knowledge-bases/{staging} "),
        200,
        base.clone(),
      ),
      (format!("GET {path} "), 404, json!({})),
      ("POST /api/v1/datasource ".into(), 201, source.clone()),
      (
        format!("GET /api/v1/knowledge-bases/{staging} "),
        200,
        base.clone(),
      ),
      (
        format!("GET /api/v1/datasource?kb_id={staging} "),
        200,
        json!([source]),
      ),
      (
        format!("GET /api/v1/knowledge-bases/{staging} "),
        200,
        base.clone(),
      ),
      (format!("GET {path} "), 200, source.clone()),
      (format!("GET {path} "), 200, source.clone()),
      (format!("GET {path} "), 200, changed),
      (
        format!("GET /api/v1/knowledge-bases/{staging} "),
        200,
        base.clone(),
      ),
      (format!("GET {path} "), 200, source.clone()),
      (format!("GET /api/v1/knowledge-bases/{staging} "), 200, base),
      (format!("GET {path} "), 200, source.clone()),
      (format!("GET {path} "), 200, source),
      (format!("PUT {path}/credentials "), 200, json!({})),
      (format!("GET {path} "), 200, configured.clone()),
      (format!("PATCH {path}/sync-settings "), 200, configured),
    ]);
    let sources = WorkspaceNoteSources {
      client,
      key: "server-key".into(),
      staging,
      workspace_id: Uuid::new_v4(),
    };
    let types = sources
      .execute(&json!({"operation":"types"}))
      .await
      .unwrap();
    assert_eq!(types["types"].as_array().unwrap().len(), 2);
    assert!(types["types"][0]["fields"]
      .as_array()
      .unwrap()
      .iter()
      .any(|f| f["key"] == "base_url"));
    assert!(!types["types"][1]["fields"]
      .as_array()
      .unwrap()
      .iter()
      .any(|f| f["key"] == "base_url"));
    let created = sources
      .execute(
        &json!({"operation":"create","type":"gitlab","name":"GitLab docs",
      "request_id":request,"credentials":{"base_url":"https://gitlab.com/","access_token":"secret"},
      "settings":{"projects":scope["projects"]}, "resource_ids":["ignored-broader-scope"]}),
      )
      .await
      .unwrap();
    assert_eq!(created["source"]["config"]["settings"], scope);
    assert!(!created.to_string().contains("secret"));
    let reopened = sources.execute(&json!({"operation":"list"})).await.unwrap();
    assert_eq!(reopened["sources"][0], created["source"]);
    let opened = sources.source(&json!({"source_id":sid})).await.unwrap();
    opened.check_scope().await.unwrap();
    assert_eq!(
      crate::library::status(&opened.check_scope().await.unwrap_err()),
      409
    );
    let mut credentials = json!({"operation":"credentials", "source_id":sid,
      "credentials":{"base_url":"https://other.example", "access_token":"replacement"}});
    let error = sources.execute(&credentials).await.unwrap_err();
    assert_eq!(crate::library::status(&error), 400);
    credentials["credentials"]["base_url"] = scope["base_url"].clone();
    assert_eq!(
      sources.execute(&credentials).await.unwrap(),
      json!({"updated":true})
    );
    let saved = sources
      .execute(&json!({
        "operation":"save", "source_id":sid, "resource_ids":["42"],
        "sync_interval_minutes":30, "sync_schedule":"must not be forwarded",
        "sync_mode":"full", "conflict_strategy":"skip", "sync_deletions":true,
      }))
      .await
      .unwrap();
    assert_eq!(saved["source"]["sync_mode"], "full");
    assert_eq!(saved["source"]["conflict_strategy"], "skip");
    assert_eq!(saved["source"]["sync_deletions"], true);
    task.join().unwrap();
    let requests = requests.lock().unwrap();
    let config = &requests
      .iter()
      .find(|r| r.0.starts_with("POST /api/v1/datasource "))
      .unwrap()
      .1["config"];
    assert_eq!(config["settings"], scope);
    assert_eq!(config["resource_ids"], json!(["42"]));
    let policy = &requests
      .iter()
      .find(|r| r.0.starts_with("PATCH "))
      .unwrap()
      .1;
    assert_eq!(
      policy,
      &json!({"resource_ids":["42"],"sync_schedule":"",
      "sync_mode":"full","conflict_strategy":"skip","sync_deletions":true})
    );
  }
}
