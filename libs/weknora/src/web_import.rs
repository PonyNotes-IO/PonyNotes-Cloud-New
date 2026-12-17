//! Per-import parsing choices. Only server metadata selects models and engines.
use crate::library::{require, status, Rejected};
use crate::{array, text, Client};
use anyhow::{anyhow, Result};
use reqwest::Method;
use serde_json::{json, Value};
use std::collections::HashSet;

pub(crate) async fn tags(client: &Client, key: &str, kb: &str) -> Result<Vec<Value>> {
  let mut tags = Vec::new();
  for page in 1..=100 {
    let response = client
      .weknora(
        key,
        &format!("knowledge-bases/{kb}/tags?page={page}&page_size=100"),
        Method::GET,
        None,
      )
      .await?;
    let batch = array(&response["data"]["data"])?;
    tags.extend(
      batch
        .iter()
        .map(|tag| json!({"id":tag["id"],"name":tag["name"]})),
    );
    if tags.len() >= response["data"]["total"].as_u64().unwrap_or(0) as usize {
      return Ok(tags);
    }
    require(!batch.is_empty(), 503)?;
  }
  Err(anyhow!(Rejected(503)))
}

fn choice(service: &Value, id: &Value, kind: &str) -> bool {
  service["parse_models"]
    .as_array()
    .is_some_and(|models| models.iter().any(|m| m["id"] == *id && m["type"] == kind))
}

fn metadata(service: &Value, name: &str, fields: &[&str]) -> Vec<Value> {
  service[name]
    .as_array()
    .into_iter()
    .flatten()
    .map(|item| {
      Value::Object(
        fields
          .iter()
          .map(|field| ((*field).into(), item[*field].clone()))
          .collect(),
      )
    })
    .collect()
}

pub(crate) fn defaults(base: &Value, service: &Value) -> Value {
  let chunk = &base["chunking_config"];
  let model = |field: &str, kind: &str| {
    let value = &base[field];
    let mut id = if choice(service, &value["model_id"], kind) {
      value["model_id"].as_str().unwrap_or("")
    } else {
      ""
    };
    let enabled = value["enabled"] == true && !id.is_empty();
    // Suggest the built-in without turning on paid processing for ordinary documents.
    if value["model_id"].as_str().unwrap_or_default().is_empty() {
      if let Some(default) = service["parse_models"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|model| model["type"] == kind && model["ponynotes_builtin"] == true)
      {
        id = default["id"].as_str().unwrap_or_default();
      }
    }
    json!({"enabled":enabled,"model_id":id})
  };
  let mut vlm = model("vlm_config", "VLLM");
  for field in ["description_language", "custom_instructions"] {
    vlm[field] = json!(base["vlm_config"][field].as_str().unwrap_or(""));
  }
  let mut asr = model("asr_config", "ASR");
  asr["language"] = json!(base["asr_config"]["language"].as_str().unwrap_or(""));
  let engine = chunk["parser_engine_rules"]
    .as_array()
    .and_then(|rules| {
      rules.iter().find(|rule| {
        rule["file_types"]
          .as_array()
          .is_some_and(|types| types.iter().any(|t| t == "html"))
      })
    })
    .and_then(|rule| rule["engine"].as_str())
    .unwrap_or("");
  let engine = if service["parse_engines"]
    .as_array()
    .is_some_and(|items| items.iter().any(|e| e["id"] == engine))
  {
    engine
  } else {
    ""
  };
  let summary = base["summary_model_id"]
    .as_str()
    .is_some_and(|s| !s.is_empty());
  json!({"summary_enabled":summary,"parser_engine_rules":[{"file_types":["html"],"engine":engine}],
    "chunking_config":{"chunk_size":chunk["chunk_size"].as_u64().filter(|n|*n>0).unwrap_or(512),
      "chunk_overlap":chunk["chunk_overlap"].as_u64().unwrap_or(80),"strategy":chunk["strategy"].as_str().filter(|s|!s.is_empty()).unwrap_or("auto"),
      "enable_parent_child":chunk["enable_parent_child"] == true,
      "parent_chunk_size":chunk["parent_chunk_size"].as_u64().filter(|n|*n>0).unwrap_or(4096),
      "child_chunk_size":chunk["child_chunk_size"].as_u64().filter(|n|*n>0).unwrap_or(384),
      "separators":chunk["separators"].as_array().cloned().unwrap_or_default(),
      "token_limit":chunk["token_limit"].as_u64().unwrap_or(0),
      "languages":chunk["languages"].as_array().cloned().unwrap_or_default()},
    "enable_multimodel":vlm["enabled"],"vlm_config":vlm,"asr_config":asr,
    "question_generation_config":{"enabled":base["question_generation_config"]["enabled"] == true && summary,
      "question_count":base["question_generation_config"]["question_count"].as_u64().filter(|n|(1..=10).contains(n)).unwrap_or(3),
      "custom_instructions":base["question_generation_config"]["custom_instructions"].as_str().unwrap_or("")}})
}

pub(crate) async fn image_pipelines(client: &Client, login: &Value) -> Result<Value> {
  match crate::sync::admin(client, login, "image-pipelines", Method::GET, None).await {
    Ok(response) => Ok(json!(array(&response["data"])?)),
    Err(error) if matches!(status(&error), 403 | 404) => Ok(json!([])),
    Err(error) => Err(error),
  }
}

fn add_image_options(options: &mut Value, base: &Value, pipelines: Value, model: &Value) {
  let image = &base["image_processing_config"];
  let default = if image["image_attrs_enabled"] == true {
    "smartocr"
  } else {
    "default"
  };
  let id = match image["image_pipeline"].as_str().map(str::trim) {
    Some("caption_ocr") => "default",
    Some("ob_cap_ocr") => "smartocr",
    Some(id) if !id.is_empty() => id,
    _ => default,
  };
  let registered = pipelines
    .as_array()
    .is_some_and(|items| items.iter().any(|p| p["id"] == id));
  options["image_options"] = json!({
    "pipelines":pipelines,
    "pipeline":if registered { id } else { "default" },
    "params":image["image_pipeline_params"].as_object().cloned().unwrap_or_default(),
    "vector_enabled":image["image_vector_enabled"] == true,
    "vector_available":image_vector_available(base) && model["capabilities"]["input"]
      .as_array().is_none_or(|input| input.iter().any(|v| v == "image")),
    "embedding_model":model["display_name"].as_str().filter(|s| !s.is_empty())
      .or_else(|| model["name"].as_str().filter(|s| !s.is_empty()))
      .or_else(|| base["embedding_model_id"].as_str()),
    "table_metadata_instructions":base["chunking_config"]["table_metadata_instructions"]
      .as_str().unwrap_or(""),
  });
}

async fn image_options(
  client: &Client,
  state: &Value,
  base: &Value,
  options: &mut Value,
) -> Result<()> {
  if state["service"]["tenant_id"].is_null() {
    return Ok(());
  }
  let login = crate::base_settings::tenant_login(client, state).await?;
  let pipelines = image_pipelines(client, &login).await?;
  if pipelines.as_array().is_some_and(Vec::is_empty) {
    return Ok(());
  }
  let mut model = Value::Null;
  if let Some(id) = base["embedding_model_id"]
    .as_str()
    .filter(|id| uuid::Uuid::parse_str(id).is_ok())
  {
    match crate::sync::admin(client, &login, &format!("models/{id}"), Method::GET, None).await {
      Ok(response) => model = response["data"].clone(),
      Err(error) if matches!(status(&error), 403 | 404) => {},
      Err(error) => return Err(error),
    }
  }
  add_image_options(options, base, pipelines, &model);
  Ok(())
}

fn image_vector_available(base: &Value) -> bool {
  base["indexing_strategy"]["vector_enabled"] == true
    && base["embedding_model_id"]
      .as_str()
      .is_some_and(|id| !id.is_empty())
}

fn validate_image(config: &Value, base: &Value, service: &Value) -> Result<()> {
  let enabled = config["enable_multimodel"] == true;
  if let Some(value) = config.get("image_vector_enabled") {
    require(
      !boolean(value)? || (enabled && image_vector_available(base)),
      400,
    )?;
  }
  let Some(id) = config.get("image_pipeline") else {
    return require(config.get("image_pipeline_params").is_none(), 400);
  };
  require(enabled, 400)?;
  let id = id.as_str().ok_or_else(|| anyhow!(Rejected(400)))?;
  let spec = service["image_pipelines"]
    .as_array()
    .into_iter()
    .flatten()
    .find(|p| p["id"] == id)
    .ok_or_else(|| anyhow!(Rejected(400)))?;
  if let Some(params) = config.get("image_pipeline_params") {
    let fields = array(&spec["fields"])?;
    let prefix = format!("{id}.");
    for (slot, value) in params.as_object().ok_or_else(|| anyhow!(Rejected(400)))? {
      let field = fields
        .iter()
        .find(|f| {
          f["key"].as_str().is_some_and(|key| {
            if key.starts_with(&prefix) {
              slot == key
            } else {
              slot.strip_prefix(&prefix) == Some(key)
            }
          })
        })
        .ok_or_else(|| anyhow!(Rejected(400)))?;
      match field["type"].as_str() {
        Some("bool") => {
          boolean(value)?;
        },
        Some("enum") => require(
          field["options"]
            .as_array()
            .is_some_and(|o| o.contains(value)),
          400,
        )?,
        Some("string") => short_text(value, 4000)?,
        _ => return Err(anyhow!(Rejected(400))),
      }
    }
  }
  Ok(())
}

fn only(value: &Value, fields: &[&str]) -> Result<()> {
  require(
    value
      .as_object()
      .is_some_and(|o| o.keys().all(|k| fields.contains(&k.as_str()))),
    400,
  )
}
fn boolean(value: &Value) -> Result<bool> {
  value.as_bool().ok_or_else(|| anyhow!(Rejected(400)))
}
fn number(value: &Value, min: u64, max: u64) -> Result<u64> {
  value
    .as_u64()
    .filter(|n| (min..=max).contains(n))
    .ok_or_else(|| anyhow!(Rejected(400)))
}
fn short_text(value: &Value, max: usize) -> Result<()> {
  require(
    value
      .as_str()
      .is_some_and(|s| s.len() <= max && !s.contains('\0')),
    400,
  )
}

pub(crate) fn validate(config: &Value, base: &Value, service: &Value) -> Result<Value> {
  validate_for(config, base, service, None)
}

pub(crate) fn validate_for(
  config: &Value,
  base: &Value,
  service: &Value,
  format: Option<&Value>,
) -> Result<Value> {
  only(
    config,
    &[
      "summary_enabled",
      "parser_engine_rules",
      "chunking_config",
      "enable_multimodel",
      "image_pipeline",
      "image_pipeline_params",
      "image_vector_enabled",
      "vlm_config",
      "asr_config",
      "question_generation_config",
    ],
  )?;
  let summary = boolean(&config["summary_enabled"])?;
  let questions = &config["question_generation_config"];
  only(
    questions,
    &["enabled", "question_count", "custom_instructions"],
  )?;
  let enabled = boolean(&questions["enabled"])?;
  number(&questions["question_count"], 1, 10)?;
  require(
    questions["custom_instructions"]
      .as_str()
      .is_some_and(|s| s.chars().count() <= 4000 && !s.contains('\0')),
    400,
  )?;
  if summary || enabled {
    require(
      base["summary_model_id"]
        .as_str()
        .is_some_and(|s| !s.is_empty()),
      400,
    )?;
  }
  let rules = array(&config["parser_engine_rules"]).map_err(|_| anyhow!(Rejected(400)))?;
  if let Some(format) = format {
    let ext = text(format, "extension")?;
    require(rules.len() <= 1, 400)?;
    let engine = if let Some(rule) = rules.first() {
      only(rule, &["file_types", "engine"])?;
      require(rule["file_types"] == json!([ext]), 400)?;
      let engine = rule["engine"]
        .as_str()
        .filter(|id| !id.is_empty())
        .ok_or_else(|| anyhow!(Rejected(400)))?;
      engine
    } else {
      file_default_engine(base, format)
    };
    require(
      service["parse_engines"].as_array().is_some_and(|items| {
        items.iter().any(|e| {
          e["id"] == engine
            && e["file_types"]
              .as_array()
              .is_some_and(|types| types.iter().any(|t| t == ext))
        })
      }),
      424,
    )?;
    match format["kind"].as_str() {
      Some("image") => require(config["vlm_config"]["enabled"] == true, 422)?,
      Some("audio") => require(config["asr_config"]["enabled"] == true, 422)?,
      _ => {},
    }
  } else {
    require(rules.len() == 1, 400)?;
    only(&rules[0], &["file_types", "engine"])?;
    require(rules[0]["file_types"] == json!(["html"]), 400)?;
    let engine = rules[0]["engine"]
      .as_str()
      .ok_or_else(|| anyhow!(Rejected(400)))?;
    require(
      engine.is_empty()
        || service["parse_engines"]
          .as_array()
          .is_some_and(|items| items.iter().any(|e| e["id"] == engine)),
      400,
    )?;
  }
  let chunk = &config["chunking_config"];
  only(
    chunk,
    &[
      "chunk_size",
      "chunk_overlap",
      "strategy",
      "enable_parent_child",
      "parent_chunk_size",
      "child_chunk_size",
      "separators",
      "token_limit",
      "languages",
      "table_metadata_instructions",
    ],
  )?;
  let size = number(&chunk["chunk_size"], 100, 4000)?;
  require(number(&chunk["chunk_overlap"], 0, 500)? < size, 400)?;
  require(
    matches!(
      chunk["strategy"].as_str(),
      Some("auto" | "heading" | "heuristic" | "recursive" | "legacy")
    ),
    400,
  )?;
  boolean(&chunk["enable_parent_child"])?;
  let parent = number(&chunk["parent_chunk_size"], 100, 20000)?;
  require(
    number(&chunk["child_chunk_size"], 100, 4000)? <= parent,
    400,
  )?;
  if let Some(value) = chunk.get("table_metadata_instructions") {
    short_text(value, 4000)?;
  }
  if let Some(limit) = chunk.get("token_limit") {
    number(limit, 0, 100_000)?;
  }
  for (field, max_bytes) in [("separators", 256), ("languages", 32)] {
    if let Some(values) = chunk.get(field) {
      let values = values.as_array().ok_or_else(|| anyhow!(Rejected(400)))?;
      require(values.len() <= 20, 400)?;
      for value in values {
        short_text(value, max_bytes)?;
        require(value.as_str().is_some_and(|s| !s.is_empty()), 400)?;
      }
    }
  }
  for (field, kind, fields) in [
    (
      "vlm_config",
      "VLLM",
      vec![
        "enabled",
        "model_id",
        "description_language",
        "custom_instructions",
      ],
    ),
    ("asr_config", "ASR", vec!["enabled", "model_id", "language"]),
  ] {
    let value = &config[field];
    only(value, &fields)?;
    let enabled = boolean(&value["enabled"])?;
    let id = value["model_id"]
      .as_str()
      .ok_or_else(|| anyhow!(Rejected(400)))?;
    require(
      (id.is_empty() && !enabled) || choice(service, &value["model_id"], kind),
      400,
    )?;
  }
  short_text(&config["vlm_config"]["description_language"], 32)?;
  short_text(&config["vlm_config"]["custom_instructions"], 4000)?;
  short_text(&config["asr_config"]["language"], 32)?;
  require(
    boolean(&config["enable_multimodel"])? == boolean(&config["vlm_config"]["enabled"])?,
    400,
  )?;
  validate_image(config, base, service)?;
  let mut output = config.clone();
  // Preserve KB settings omitted by older clients or unedited in the import form.
  let mut chunking = base["chunking_config"]
    .as_object()
    .cloned()
    .unwrap_or_default();
  for (key, value) in chunk.as_object().unwrap() {
    chunking.insert(key.clone(), value.clone());
  }
  output["chunking_config"] = json!(chunking);
  // The parser must preserve explicit zero values and cleared instructions in this snapshot.
  output["replace_defaults"] = json!(true);
  Ok(output)
}

fn file_default_engine<'a>(base: &'a Value, format: &'a Value) -> &'a str {
  let ext = format["extension"].as_str().unwrap_or_default();
  base["chunking_config"]["parser_engine_rules"]
    .as_array()
    .into_iter()
    .flatten()
    .find(|rule| {
      rule["file_types"].as_array().is_some_and(|types| {
        types.iter().any(|t| {
          t.as_str()
            .is_some_and(|t| t.trim().trim_start_matches('.').eq_ignore_ascii_case(ext))
        })
      })
    })
    .and_then(|rule| rule["engine"].as_str())
    .map(|id| {
      if id.is_empty() {
        if format["engine"] == "simple" {
          "simple"
        } else {
          "builtin"
        }
      } else {
        id
      }
    })
    .or_else(|| format["engine"].as_str())
    .unwrap_or_default()
}

pub(crate) async fn file_catalog(client: &Client, state: &Value, workspace: &str) -> Result<Value> {
  use crate::{base_settings::tenant_login, models, sync::admin};

  let login = tenant_login(client, state).await?;
  let (readers, models) = tokio::try_join!(
    admin(client, &login, "system/parser-engines", Method::GET, None),
    admin(client, &login, "models", Method::GET, None),
  )?;
  // Do not advertise guessed extensions when the running knowledge service is older.
  let formats = readers["upload_formats"]
    .as_array()
    .ok_or_else(|| anyhow!(Rejected(426)))?;
  Ok(json!({
    "formats": formats,
    "max_file_bytes": readers["max_file_bytes"].as_u64().unwrap_or(50 * 1024 * 1024).min(50 * 1024 * 1024),
    "parse_engines": array(&readers["data"])?.iter().filter(|e| e["Available"] == true)
      .map(|e| json!({"id":e["Name"],"name":e["Name"],"file_types":e["FileTypes"]})).collect::<Vec<_>>(),
    "parse_models": array(&models["data"])?.iter().filter(|m| models::visible(m,workspace,state)
      && m["status"].as_str().unwrap_or("active") == "active"
      && matches!(m["type"].as_str(),Some("VLLM" | "ASR"))
      && m["audio_upload"]["available"] != false)
      .map(|m| json!({"id":m["id"],"name":m["display_name"].as_str().filter(|v| !v.is_empty())
        .or_else(|| m["name"].as_str()).unwrap_or(""),"type":m["type"],
        "ponynotes_builtin":models::builtin_media(m),
        "audio_formats":m["audio_upload"]["formats"],"max_audio_bytes":m["audio_upload"]["max_bytes"]})).collect::<Vec<_>>()
  }))
}

pub(crate) fn validate_audio_file(
  catalog: &Value,
  model: &Value,
  ext: &str,
  size: u64,
) -> Result<()> {
  let entry = array(&catalog["parse_models"])?
    .iter()
    .find(|entry| entry["id"] == *model && entry["type"] == "ASR")
    .ok_or_else(|| anyhow!(Rejected(422)))?;
  require(
    entry["audio_formats"]
      .as_array()
      .is_none_or(|formats| formats.is_empty() || formats.iter().any(|format| format == ext)),
    406,
  )?;
  require(
    entry["max_audio_bytes"]
      .as_u64()
      .is_none_or(|limit| limit == 0 || size <= limit),
    413,
  )
}

pub(crate) async fn load_base(client: &Client, key: &str, kb: &str) -> Result<Value> {
  Ok(
    client
      .weknora(key, &format!("knowledge-bases/{kb}"), Method::GET, None)
      .await?["data"]
      .clone(),
  )
}

pub(crate) async fn file_options(
  client: &Client,
  key: &str,
  kb: &str,
  state: &Value,
  workspace: &str,
) -> Result<Value> {
  let (base, catalog, tags) = tokio::try_join!(
    load_base(client, key, kb),
    file_catalog(client, state, workspace),
    tags(client, key, kb),
  )?;
  let mut config = defaults(&base, &catalog);
  config["parser_engine_rules"] = json!([]);
  let formats = array(&catalog["formats"])?
    .iter()
    .map(|f| {
      json!({
        "extension": f["extension"], "kind": f["kind"], "engine": file_default_engine(&base, f)
      })
    })
    .collect::<Vec<_>>();
  let mut options = json!({
    "process_config":config, "formats":formats, "tags":tags, "engines":catalog["parse_engines"],
    "max_file_bytes":catalog["max_file_bytes"],
    "models":catalog["parse_models"], "summary_available":config["summary_enabled"]
  });
  image_options(client, state, &base, &mut options).await?;
  Ok(options)
}

pub(crate) async fn validate_tags(
  client: &Client,
  key: &str,
  kb: &str,
  ids: &Value,
) -> Result<Vec<String>> {
  let ids = ids.as_array().ok_or_else(|| anyhow!(Rejected(400)))?;
  require(ids.len() <= 100 && ids.iter().all(Value::is_string), 400)?;
  let distinct: HashSet<_> = ids.iter().filter_map(Value::as_str).collect();
  require(distinct.len() == ids.len(), 400)?;
  if !ids.is_empty() {
    let allowed = tags(client, key, kb).await?;
    require(
      ids.iter().all(|id| allowed.iter().any(|t| t["id"] == *id)),
      403,
    )?;
  }
  Ok(
    ids
      .iter()
      .filter_map(Value::as_str)
      .map(str::to_owned)
      .collect(),
  )
}

pub(crate) async fn execute(
  client: &Client,
  key: &str,
  kb: &str,
  state: &Value,
  action: &str,
  payload: &Value,
) -> Result<Value> {
  let response = client
    .weknora(key, &format!("knowledge-bases/{kb}"), Method::GET, None)
    .await?;
  let base = &response["data"];
  // Bindings are server-validated. Keep the selected custom parser models in subsequent import forms.
  let mut scoped_service = state.get("service").unwrap_or(state).clone();
  let mut parse_models = scoped_service["parse_models"]
    .as_array()
    .cloned()
    .unwrap_or_default();
  for (field, kind) in [("vlm_config", "VLLM"), ("asr_config", "ASR")] {
    if let Some(id) = base[field]["model_id"].as_str().filter(|id| !id.is_empty()) {
      if !parse_models.iter().any(|m| m["id"] == id) {
        parse_models.push(json!({"id":id,"name":id,"type":kind}));
      }
    }
  }
  scoped_service["parse_models"] = json!(parse_models);
  let defaults = defaults(base, &scoped_service);
  if action == "web_import_options" {
    let mut options = json!({"version":2,"chunk_size":defaults["chunking_config"]["chunk_size"],"chunk_overlap":defaults["chunking_config"]["chunk_overlap"],"strategy":defaults["chunking_config"]["strategy"],
      "process_config":defaults,"tags":tags(client,key,kb).await?,
      "models":metadata(&scoped_service,"parse_models",&["id","name","type"]),"engines":metadata(&scoped_service,"parse_engines",&["id","name"]),
      "summary_available":base["summary_model_id"].as_str().is_some_and(|s|!s.is_empty())});
    image_options(client, state, base, &mut options).await?;
    return Ok(options);
  }
  let url = payload["url"]
    .as_str()
    .ok_or_else(|| anyhow!(Rejected(400)))?
    .trim();
  require(
    (1..=2048).contains(&url.chars().count())
      && !url.chars().any(|c| c.is_whitespace() || c.is_control()),
    400,
  )?;
  let parsed = reqwest::Url::parse(url).map_err(|_| anyhow!(Rejected(400)))?;
  require(
    matches!(parsed.scheme(), "http" | "https")
      && parsed.host_str().is_some()
      && parsed.username().is_empty()
      && parsed.password().is_none(),
    400,
  )?;
  let mut request = json!({"url":url});
  if let Some(config) = payload.get("process_config") {
    if config.get("image_pipeline").is_some() {
      let login = crate::base_settings::tenant_login(client, state).await?;
      scoped_service["image_pipelines"] = image_pipelines(client, &login).await?;
    }
    request["process_config"] = validate(config, base, &scoped_service)?;
    request["tag_ids"] = json!(validate_tags(client, key, kb, &payload["tag_ids"]).await?);
  } else {
    // Older clients still explicitly confirm their three splitting choices.
    let mut config = defaults;
    for field in ["chunk_size", "chunk_overlap", "strategy"] {
      config["chunking_config"][field] = payload[field].clone();
    }
    let chunk = &config["chunking_config"];
    let size = number(&chunk["chunk_size"], 100, 4000)?;
    require(
      number(&chunk["chunk_overlap"], 0, 500)? < size
        && matches!(
          chunk["strategy"].as_str(),
          Some("auto" | "heading" | "heuristic" | "recursive" | "legacy")
        ),
      400,
    )?;
    let mut chunking = base["chunking_config"]
      .as_object()
      .cloned()
      .unwrap_or_default();
    for field in ["chunk_size", "chunk_overlap", "strategy"] {
      chunking.insert(field.into(), payload[field].clone());
    }
    request["process_config"] = json!({"chunking_config":chunking});
  }
  let entry = client
    .weknora(
      key,
      &format!("knowledge-bases/{kb}/knowledge/url"),
      Method::POST,
      Some(&request),
    )
    .await?;
  Ok(json!({"document_id":text(&entry["data"],"id")?}))
}

#[cfg(test)]
mod file_tests {
  use super::*;
  use crate::library::status;

  #[test]
  fn media_defaults_suggest_builtins_without_enabling_or_replacing_a_binding() {
    let catalog = json!({"parse_models":[
      {"id":"vision","type":"VLLM","ponynotes_builtin":true},
      {"id":"speech","type":"ASR","ponynotes_builtin":true},
      {"id":"custom","type":"ASR"}
    ]});
    let config = defaults(
      &json!({"asr_config":{"enabled":true,"model_id":"custom"}}),
      &catalog,
    );
    assert_eq!(config["vlm_config"]["model_id"], "vision");
    assert_eq!(config["enable_multimodel"], false);
    assert_eq!(config["asr_config"]["model_id"], "custom");
    assert_eq!(config["asr_config"]["enabled"], true);
  }

  #[test]
  fn file_import_uses_only_eligible_engines_and_media_models() {
    let base = json!({"chunking_config":{"chunk_overlap":80,"separators":["\n"],"parser_engine_rules":[
      {"file_types":["pdf"],"engine":"offline"}]}});
    let service = json!({
      "parse_engines":[{"id":"builtin","file_types":["pdf"]},{"id":"simple","file_types":["ogg"]}],
      "parse_models":[{"id":"speech","type":"ASR","audio_formats":["ogg"],"max_audio_bytes":100}]
    });
    let pdf = json!({"extension":"pdf","kind":"document","engine":"builtin"});
    let audio = json!({"extension":"ogg","kind":"audio","engine":"simple"});
    let mut config = defaults(&base, &service);
    config["parser_engine_rules"] = json!([]);
    assert_eq!(
      status(&validate_for(&config, &base, &service, Some(&pdf)).unwrap_err()),
      424
    );
    assert_eq!(
      status(&validate_for(&config, &base, &service, Some(&audio)).unwrap_err()),
      422
    );
    config["parser_engine_rules"] = json!([{"file_types":["pdf"],"engine":"builtin"}]);
    config["chunking_config"]["chunk_overlap"] = json!(0);
    let forwarded = validate_for(&config, &base, &service, Some(&pdf)).unwrap();
    assert_eq!(forwarded["chunking_config"]["chunk_overlap"], 0);
    assert_eq!(forwarded["chunking_config"]["separators"], json!(["\n"]));
    assert_eq!(forwarded["replace_defaults"], true);
    assert_eq!(
      status(&validate_for(&config, &base, &service, Some(&audio)).unwrap_err()),
      400
    );
    config["parser_engine_rules"] = json!([]);
    config["asr_config"]["enabled"] = json!(true);
    config["asr_config"]["model_id"] = json!("speech");
    assert!(validate_for(&config, &base, &service, Some(&audio)).is_ok());
    assert!(validate_audio_file(&service, &json!("speech"), "ogg", 100).is_ok());
    assert_eq!(
      status(&validate_audio_file(&service, &json!("speech"), "wav", 100).unwrap_err()),
      406
    );
    assert_eq!(
      status(&validate_audio_file(&service, &json!("speech"), "ogg", 101).unwrap_err()),
      413
    );
  }
}
