use crate::{
  library::{self, require, Rejected, Session},
  text, Client, UpstreamStatus,
};
use anyhow::{anyhow, Result};
use reqwest::{Method, Url};
use serde_json::{json, Value};
use sqlx::PgPool;

async fn target(
  pool: &PgPool,
  session: &Session,
  input: &Value,
  write: bool,
) -> Result<(String, String)> {
  let wid = library::uuid(input, "workspace_id")?.to_string();
  let bid = library::base_id(input, &wid)?;
  let (state, config) = library::load(&mut *pool.acquire().await?, false).await?;
  let info = session.accessible(&wid, &bid, &config, &state)?;
  require(!write || info["can_write"] == true, 403)?;
  require(info["type"] == "faq", 400)?;
  require(info["ready"] == true, 409)?;
  Ok((bid, text(&state["service"], "api_key")?.to_owned()))
}

fn positive_id(value: &Value) -> Result<i64> {
  value
    .as_i64()
    .filter(|id| *id > 0)
    .ok_or_else(|| anyhow!(Rejected(400)))
}

fn entry(input: &Value, importing: bool) -> Result<Value> {
  let question = input["standard_question"].as_str().unwrap_or("").trim();
  require(!question.is_empty(), 400)?;
  let mut body = json!({"standard_question": question});
  for field in ["similar_questions", "negative_questions", "answers"] {
    body[field] = match &input[field] {
      Value::Null => json!([]),
      Value::Array(values) => {
        require(values.iter().all(Value::is_string), 400)?;
        json!(values
          .iter()
          .filter_map(Value::as_str)
          .map(str::trim)
          .filter(|s| !s.is_empty())
          .collect::<Vec<_>>())
      },
      _ => return Err(anyhow!(Rejected(400))),
    };
  }
  require(
    body["answers"]
      .as_array()
      .is_some_and(|answers| !answers.is_empty()),
    400,
  )?;
  if importing {
    if let Some(name) = input["tag_name"].as_str() {
      body["tag_name"] = json!(name);
    }
  } else if !input["tag_id"].is_null() {
    let tag = input["tag_id"]
      .as_i64()
      .filter(|id| *id >= 0)
      .ok_or_else(|| anyhow!(Rejected(400)))?;
    body["tag_id"] = json!(tag);
  }
  for field in ["is_enabled", "is_recommended"] {
    if let Some(value) = input[field].as_bool() {
      body[field] = json!(value);
    }
  }
  if let Some(strategy @ ("all" | "random")) = input["answer_strategy"].as_str() {
    body["answer_strategy"] = json!(strategy);
  }
  Ok(body)
}

fn page_path(path: &str, input: &Value) -> Result<String> {
  let page = input["page"].as_u64().unwrap_or(1);
  require((1..=1_000_000).contains(&page), 400)?;
  let mut url = Url::parse("http://localhost/")?;
  url
    .query_pairs_mut()
    .append_pair("page", &page.to_string())
    .append_pair("page_size", "50");
  if let Some(keyword) = input["keyword"].as_str() {
    url.query_pairs_mut().append_pair("keyword", keyword);
  }
  Ok(format!("{path}?{}", url.query().unwrap_or_default()))
}

fn csv_entries(text: &str) -> Result<Vec<Value>> {
  require(text.len() <= 1024 * 1024, 413)?;
  let mut reader = csv::ReaderBuilder::new()
    .flexible(true)
    .from_reader(text.as_bytes());
  let headers = reader
    .headers()
    .map_err(|_| anyhow!(Rejected(400)))?
    .clone();
  let column = |names: &[&str]| {
    headers.iter().position(|header| {
      let name = header.trim().split('(').next().unwrap_or("").trim();
      names.iter().any(|alias| name.eq_ignore_ascii_case(alias))
    })
  };
  let question = column(&["问题", "标准问", "standard_question", "question"])
    .ok_or_else(|| anyhow!(Rejected(400)))?;
  let answers =
    column(&["机器人回答", "答案", "answers", "answer"]).ok_or_else(|| anyhow!(Rejected(400)))?;
  let similar = column(&["相似问题", "相似问", "similar_questions"]);
  let negative = column(&["反例问题", "反例", "negative_questions"]);
  let tag = column(&["分类", "tag_name", "tag"]);
  let all = column(&["是否全部回复"]);
  let disabled = column(&["是否停用"]);
  let excluded = column(&["是否禁止被推荐"]);
  reader
    .records()
    .take(1001)
    .map(|row| {
      let row = row.map_err(|_| anyhow!(Rejected(400)))?;
      let at = |index: Option<usize>| index.and_then(|i| row.get(i)).unwrap_or("").trim();
      let multiple = |index| at(index).split("##").collect::<Vec<_>>();
      let flag = |index| {
        matches!(
          at(index).to_ascii_lowercase().as_str(),
          "true" | "1" | "yes" | "是"
        )
      };
      Ok(json!({
        "standard_question": at(Some(question)), "answers": multiple(Some(answers)),
        "similar_questions": multiple(similar), "negative_questions": multiple(negative),
        "tag_name": at(tag),
        "answer_strategy": if flag(all) { "all" } else { "random" },
        "is_enabled": !flag(disabled), "is_recommended": !flag(excluded),
      }))
    })
    .collect()
}

async fn validate_tag(client: &Client, key: &str, kb: &str, tag: Option<i64>) -> Result<()> {
  let Some(tag) = tag.filter(|tag| *tag > 0) else {
    return Ok(());
  };
  let mut page = 1;
  loop {
    let data = client
      .weknora(
        key,
        &format!("knowledge-bases/{kb}/tags?page={page}&page_size=1000"),
        Method::GET,
        None,
      )
      .await?["data"]
      .clone();
    if data["data"]
      .as_array()
      .is_some_and(|tags| tags.iter().any(|value| value["seq_id"] == tag))
    {
      return Ok(());
    }
    let page_size = data["page_size"].as_u64().unwrap_or(1000).max(1);
    if page * page_size >= data["total"].as_u64().unwrap_or(0) {
      return Err(anyhow!(Rejected(404)));
    }
    page += 1;
  }
}

pub(crate) async fn enabled_page(
  client: &Client,
  key: &str,
  kb: &str,
  page: u64,
  size: u64,
) -> Result<Value> {
  let path =
    format!("knowledge-bases/{kb}/faq/entries?page={page}&page_size={size}&is_enabled=true");
  let mut response = client.weknora(key, &path, Method::GET, None).await?;
  Ok(response["data"].take())
}

// Agent retrieval uses the built-in RAG threshold, not the FAQ management preview's 0.7.
pub(crate) const SEARCH_THRESHOLD: f64 = 0.5;

pub(crate) fn content(entry: &Value, kb: &str, id: &str) -> Option<String> {
  if entry["is_enabled"] != true || entry["knowledge_base_id"] != kb || entry["knowledge_id"] != id
  {
    return None;
  }
  let question = entry["standard_question"].as_str()?.trim();
  let answers = entry["answers"]
    .as_array()?
    .iter()
    .filter_map(Value::as_str)
    .map(str::trim)
    .filter(|answer| !answer.is_empty())
    .collect::<Vec<_>>();
  if question.is_empty() || answers.is_empty() {
    return None;
  }
  Some(format!("问：{question}\n答：{}", answers.join("\n")))
}

pub(crate) async fn search(client: &Client, key: &str, kb: &str, input: &Value) -> Result<Value> {
  let query = input["query_text"].as_str().unwrap_or("").trim();
  let threshold = input["vector_threshold"].as_f64().unwrap_or(0.7);
  let count = input["match_count"].as_u64().unwrap_or(10);
  require(
    !query.is_empty() && (0.0..=1.0).contains(&threshold) && (1..=50).contains(&count),
    400,
  )?;
  let body = json!({"query_text":query,"vector_threshold":threshold,"match_count":count});
  let mut response = client
    .weknora(
      key,
      &format!("knowledge-bases/{kb}/faq/search"),
      Method::POST,
      Some(&body),
    )
    .await?;
  Ok(response["data"].take())
}

pub(crate) async fn execute(
  pool: &PgPool,
  client: &Client,
  session: &Session,
  action: &str,
  input: &Value,
) -> Result<Value> {
  let (kb, key) = target(pool, session, input, action == "faq_write").await?;
  let faq = format!("knowledge-bases/{kb}/faq");
  let entries = format!("{faq}/entries");
  let operation = input["operation"].as_str().unwrap_or("");
  let tag = match (action, operation) {
    ("faq_write", "create" | "update") => input["entry"]["tag_id"].as_i64(),
    ("faq_write", "tag") => input["tag_id"].as_i64(),
    _ => None,
  };
  validate_tag(client, &key, &kb, tag).await?;
  let (path, method, body) = match (action, operation) {
    ("faq_read", "list") => (page_path(&entries, input)?, Method::GET, None),
    ("faq_read", "tags") => (
      page_path(&format!("knowledge-bases/{kb}/tags"), input)?,
      Method::GET,
      None,
    ),
    ("faq_read", "get") => (
      format!("{entries}/{}", positive_id(&input["id"])?),
      Method::GET,
      None,
    ),
    ("faq_read", "search") => {
      let results = search(client, &key, &kb, input).await?;
      return Ok(json!({"results": results}));
    },
    ("faq_write", "create") => (
      format!("{faq}/entry"),
      Method::POST,
      Some(entry(&input["entry"], false)?),
    ),
    ("faq_write", "update") => (
      format!("{entries}/{}", positive_id(&input["id"])?),
      Method::PUT,
      Some(entry(&input["entry"], false)?),
    ),
    ("faq_write", "delete" | "enable" | "disable" | "tag") => {
      let ids = input["ids"]
        .as_array()
        .ok_or_else(|| anyhow!(Rejected(400)))?;
      require((1..=50).contains(&ids.len()), 400)?;
      let ids = ids.iter().map(positive_id).collect::<Result<Vec<_>>>()?;
      if operation == "delete" {
        (entries, Method::DELETE, Some(json!({"ids": ids})))
      } else if operation == "tag" {
        let tag = input["tag_id"]
          .as_i64()
          .filter(|id| *id >= 0)
          .ok_or_else(|| anyhow!(Rejected(400)))?;
        let tag = (tag != 0).then_some(tag);
        let updates: serde_json::Map<String, Value> =
          ids.iter().map(|id| (id.to_string(), json!(tag))).collect();
        (
          format!("{entries}/tags"),
          Method::PUT,
          Some(json!({"updates": updates})),
        )
      } else {
        let fields = json!({"is_enabled": operation == "enable"});
        let by_id: serde_json::Map<String, Value> = ids
          .iter()
          .map(|id| (id.to_string(), fields.clone()))
          .collect();
        (
          format!("{entries}/fields"),
          Method::PUT,
          Some(json!({"by_id": by_id})),
        )
      }
    },
    ("faq_write", "import") => {
      let csv;
      let rows = if let Some(text) = input["csv"].as_str() {
        csv = csv_entries(text)?;
        &csv
      } else {
        input["entries"]
          .as_array()
          .ok_or_else(|| anyhow!(Rejected(400)))?
      };
      require((1..=1000).contains(&rows.len()), 400)?;
      let rows = rows
        .iter()
        .map(|row| entry(row, true))
        .collect::<Result<Vec<_>>>()?;
      (
        entries,
        Method::POST,
        Some(json!({"entries": rows, "mode": "append"})),
      )
    },
    ("faq_write", "import_progress") => {
      let task = library::uuid(input, "task_id")?;
      (format!("faq/import/progress/{task}"), Method::GET, None)
    },
    _ => return Err(anyhow!(Rejected(400))),
  };
  let data = client.weknora(&key, &path, method, body.as_ref()).await?["data"].clone();
  if operation == "import_progress" {
    require(data["kb_id"] == kb, 404)?;
  }
  Ok(if data.is_null() { json!({}) } else { data })
}

pub async fn export(
  pool: &PgPool,
  client: &Client,
  session: &Session,
  input: &Value,
) -> Result<reqwest::Response> {
  let (kb, key) = target(pool, session, input, true).await?;
  let format = match input["format"].as_str() {
    Some(format @ ("json" | "csv")) => format,
    _ => return Err(anyhow!(Rejected(400))),
  };
  let response = client
    .http
    .get(format!(
      "{}knowledge-bases/{kb}/faq/entries/export?format={format}",
      client.base,
    ))
    .headers(client.api_headers(&key)?)
    .send()
    .await
    .map_err(|_| anyhow!("knowledge upstream unavailable"))?;
  let status = response.status();
  if !status.is_success() {
    return Err(anyhow!(UpstreamStatus(status)));
  }
  Ok(response)
}
