use super::{Guard, Reject};
use bytes::Bytes;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};

const LIMIT: usize = 4 * 1024 * 1024;
#[derive(Default)]
struct Call {
  id: String,
  name: String,
  args: String,
}

#[derive(Default)]
pub(crate) struct Output {
  line: Vec<u8>,
  data: Vec<u8>,
  size: usize,
  done: bool,
  finish: Option<String>,
  answer: String,
  thinking: String,
  overlap: String,
  calls: BTreeMap<u64, Call>,
  usage: Value,
  references: Vec<Value>,
  model: Option<String>,
  id: Option<String>,
  sent: bool,
}

fn field<'a>(value: &'a Value, name: &str) -> Result<&'a str, Reject> {
  match &value[name] {
    Value::Null => Ok(""),
    Value::String(s) => Ok(s),
    _ => Err(Reject::Protocol),
  }
}

impl Output {
  pub(crate) fn push(&mut self, bytes: &[u8]) -> Result<(), Reject> {
    self.size += bytes.len();
    if self.size > LIMIT {
      return Err(Reject::Unsupported);
    }
    for &b in bytes {
      if b != b'\n' {
        self.line.push(b);
        continue;
      }
      if self.line.last() == Some(&b'\r') {
        self.line.pop();
      }
      if self.line.is_empty() {
        if !self.data.is_empty() {
          let s = std::str::from_utf8(&self.data)
            .map_err(|_| Reject::Protocol)?
            .trim();
          if self.done {
            return Err(Reject::Protocol);
          }
          if s == "[DONE]" {
            self.done = true;
          } else {
            let v = serde_json::from_str(s).map_err(|_| Reject::Protocol)?;
            self.accept(&v, true)?;
          }
          self.data.clear();
        }
      } else if let Some(data) = self.line.strip_prefix(b"data:") {
        self.data.extend_from_slice(data);
        self.data.push(b'\n');
      } else if !self.line.starts_with(b":") && !self.line.starts_with(b"event:") {
        return Err(Reject::Protocol);
      }
      self.line.clear();
    }
    Ok(())
  }

  pub(crate) fn accept(&mut self, v: &Value, stream: bool) -> Result<(), Reject> {
    if !v["error"].is_null() {
      return Err(Reject::Protocol);
    }
    if self.model.is_none() {
      self.model = v["model"].as_str().map(str::to_owned);
    }
    if self.id.is_none() {
      self.id = v["id"].as_str().map(str::to_owned);
    }
    if v["usage"].is_object() {
      let mut usage = json!({});
      for k in [
        "prompt_tokens",
        "completion_tokens",
        "total_tokens",
        "input_tokens",
        "output_tokens",
        "prompt_cache_hit_tokens",
        "prompt_cache_miss_tokens",
      ] {
        if v["usage"][k].is_u64() {
          usage[k] = v["usage"][k].clone();
        }
      }
      for (key, fields) in [
        (
          "prompt_tokens_details",
          &["cached_tokens", "audio_tokens"][..],
        ),
        (
          "completion_tokens_details",
          &["reasoning_tokens", "audio_tokens"][..],
        ),
      ] {
        for &k in fields {
          if v["usage"][key][k].is_u64() {
            usage[key][k] = v["usage"][key][k].clone();
          }
        }
      }
      self.usage = usage;
      if stream && v.get("choices").is_none() && v.get("references").is_none() {
        return Ok(());
      }
    }
    let references = v
      .get("references")
      .or_else(|| v.pointer("/search_info/search_results"))
      .and_then(Value::as_array);
    if let Some(items) = references {
      for source in items
        .iter()
        .take(50usize.saturating_sub(self.references.len()))
      {
        let Some(url) = source["url"].as_str().filter(|s| s.len() <= 4096) else {
          continue;
        };
        if !reqwest::Url::parse(url).is_ok_and(|url| {
          matches!(url.scheme(), "http" | "https")
            && url.username().is_empty()
            && url.password().is_none()
        }) {
          continue;
        }
        let title = source["title"]
          .as_str()
          .or(source["site_name"].as_str())
          .unwrap_or("来源");
        self.references.push(json!({"url":url,"title":title}));
      }
      if stream && v.get("choices").is_none() {
        return Ok(());
      }
    }
    let choices = v["choices"].as_array().ok_or(Reject::Protocol)?;
    if choices.is_empty() && stream {
      return Ok(());
    }
    if choices.len() != 1 || self.finish.is_some() {
      return Err(Reject::Protocol);
    }
    let choice = &choices[0];
    match choice.get("finish_reason").filter(|f| !f.is_null()) {
      Some(reason) => match reason.as_str() {
        Some("content_filter") => return Err(Reject::Risk("upstream")),
        Some(s @ ("stop" | "length" | "tool_calls")) => self.finish = Some(s.to_string()),
        _ => return Err(Reject::Protocol),
      },
      None if !stream => return Err(Reject::Protocol),
      _ => {},
    }
    let msg = &choice[if stream { "delta" } else { "message" }];
    if !msg["function_call"].is_null() || !msg["refusal"].is_null() {
      return Err(Reject::Risk("upstream"));
    }
    self.answer.push_str(field(msg, "content")?);
    self.thinking.push_str(field(msg, "reasoning_content")?);
    if !msg["tool_calls"].is_null() {
      for (pos, call) in msg["tool_calls"]
        .as_array()
        .ok_or(Reject::Protocol)?
        .iter()
        .enumerate()
      {
        let index = if stream {
          call["index"].as_u64().ok_or(Reject::Protocol)?
        } else {
          pos as u64
        };
        if index >= 64 || (!call["type"].is_null() && call["type"] != "function") {
          return Err(Reject::Protocol);
        }
        let c = self.calls.entry(index).or_default();
        c.id.push_str(field(call, "id")?);
        c.name.push_str(field(&call["function"], "name")?);
        c.args.push_str(field(&call["function"], "arguments")?);
      }
    }
    Ok(())
  }

  pub(crate) fn ready(&self) -> bool {
    self.calls.is_empty()
      && self.finish.is_none()
      && !self.done
      && self.answer.chars().take(180).count() >= 180
  }

  // Release only normalized fields, never raw provider chunks, unreviewed arguments or debug metadata.
  pub(crate) async fn release(
    &mut self,
    guard: &Guard,
    stream: bool,
    last: bool,
  ) -> Result<Value, Reject> {
    if last {
      if !self.line.is_empty()
        || !self.data.is_empty()
        || (!self.done && self.finish.is_none())
        || (!self.sent && self.answer.trim().is_empty() && self.calls.is_empty())
      {
        return Err(Reject::Protocol);
      }
      if (self.finish.as_deref() == Some("tool_calls")) != !self.calls.is_empty() {
        return Err(Reject::Protocol);
      }
    }
    if !guard.agent && !self.calls.is_empty() {
      return Err(Reject::Risk("unexpected_tool"));
    }
    // Check fields independently so educational context in one cannot exempt another.
    super::policy::review(&self.thinking, true)?;
    super::policy::review(&self.answer, true)?;
    if let Ok(value) = serde_json::from_str::<Value>(&self.answer) {
      // Review decoded structured answers as well as their wire representation.
      if !value.is_number() && !value.is_boolean() && !value.is_null() {
        super::policy::review(&value.to_string(), true)?;
      }
    }
    let mut content = format!("{}{}\n{}", self.overlap, self.answer, self.thinking);
    let mut tools = Vec::new();
    let mut ids = HashSet::new();
    for (&idx, c) in &self.calls {
      if idx != tools.len() as u64
        || !guard.allowed.contains(&c.name)
        || c.id.is_empty()
        || c.id.len() > 256
        || !ids.insert(&c.id)
      {
        return Err(Reject::Risk("tool_scope"));
      }
      let args: Value = serde_json::from_str(&c.args).map_err(|_| Reject::Protocol)?;
      if !super::in_workspace(&args, guard.workspace.as_deref()) {
        return Err(Reject::Risk("workspace"));
      }
      super::policy::review(&args.to_string(), true)?;
      let mut call = json!({"id":c.id,"type":"function","function":{"name":c.name,"arguments":args.to_string()}});
      if stream {
        call["index"] = json!(idx);
      }
      tools.push(call);
      content.push_str(&args.to_string());
    }
    if !self.references.is_empty() {
      content.push_str(&json!(self.references).to_string());
    }
    guard.text(&content, true).await?;
    let start = self
      .answer
      .char_indices()
      .rev()
      .nth(127)
      .map_or(0, |(i, _)| i);
    self.overlap = self.answer[start..].to_owned();
    let mut msg = json!({"content":std::mem::take(&mut self.answer)});
    if !self.sent {
      msg["role"] = json!("assistant");
    }
    if !self.thinking.is_empty() {
      msg["reasoning_content"] = json!(std::mem::take(&mut self.thinking));
    }
    if !tools.is_empty() {
      msg["tool_calls"] = json!(tools);
    }
    let finish = if last {
      Some(self.finish.as_deref().unwrap_or("stop"))
    } else {
      None
    };
    let mut choice = json!({"index":0,"finish_reason":finish});
    choice[if stream { "delta" } else { "message" }] = msg;
    let mut body = json!({"id":self.id.as_deref().unwrap_or("chatcmpl-ponynotes"),
      "object":if stream{"chat.completion.chunk"}else{"chat.completion"},
      "created":chrono::Utc::now().timestamp(),"model":self.model.as_deref().unwrap_or(guard.model.to_str()),"choices":[choice]});
    if !self.references.is_empty() {
      body["references"] = json!(std::mem::take(&mut self.references));
    }
    if last && self.usage.is_object() {
      body["usage"] = self.usage.take();
    }
    self.sent = true;
    Ok(body)
  }
}

// Older clients decode each HTTP chunk separately. JSON escapes keep SSE valid
// even when a proxy splits a buffered answer in the middle of a UTF-8 scalar.
fn wire_bytes(frame: String) -> Bytes {
  use std::fmt::Write;
  if frame.is_ascii() {
    return Bytes::from(frame);
  }
  let mut ascii = String::with_capacity(frame.len());
  for unit in frame.encode_utf16() {
    if unit < 128 {
      ascii.push(unit as u8 as char);
    } else {
      write!(&mut ascii, "\\u{unit:04x}").expect("writing to String cannot fail");
    }
  }
  Bytes::from(ascii)
}

pub(crate) fn sse(value: &Value) -> Bytes {
  wire_bytes(format!("data: {value}\n\n"))
}
// Some existing desktop clients skip any event with finish_reason=stop, including its content.
pub(crate) fn frames(mut v: Value) -> Bytes {
  if v["choices"][0]["finish_reason"].is_null() {
    return sse(&v);
  }
  let mut end = json!({"id":v["id"],"model":v["model"],"created":v["created"],"object":"chat.completion.chunk",
    "choices":[{"index":0,"delta":{},"finish_reason":v["choices"][0]["finish_reason"].take()}]});
  if let Some(usage) = v.as_object_mut().and_then(|o| o.remove("usage")) {
    end["usage"] = usage;
  }
  wire_bytes(format!("data: {v}\n\ndata: {end}\n\n"))
}

pub(crate) fn terminal(reason: Reject, agent: bool) -> Bytes {
  let error = reason.error();
  let v = if agent {
    json!({"object":"chat.completion.chunk","choices":[{"index":0,"finish_reason":"content_filter","delta":{"role":"assistant","content":error["error"]["message"]}}]})
  } else {
    error
  };
  wire_bytes(format!("data: {v}\n\ndata: [DONE]\n\n"))
}
