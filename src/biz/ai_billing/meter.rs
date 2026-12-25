use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct Price {
  pub provider: String,
  pub deployment: String,
  pub version: String,
  pub input_cap: i32,
  pub output_cap: i32,
  pub price_in: Decimal,
  pub price_cache: Decimal,
  pub price_out: Decimal,
  pub cost_in: Decimal,
  pub cost_cache: Decimal,
  pub cost_out: Decimal,
  pub markup: Decimal,
}

#[derive(Debug, Copy, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Usage {
  pub input: i64,
  pub cached: i64,
  pub output: i64,
  pub reasoning: i64,
}

fn count(v: &Value, paths: &[&str], default: Option<i64>) -> Option<i64> {
  let mut n = None;
  for path in paths {
    if let Some(raw) = v.pointer(path) {
      let x = raw.as_i64().filter(|x| (0..=100_000_000).contains(x))?;
      if n.is_some_and(|y| y != x) {
        return None;
      }
      n = Some(x);
    }
  }
  n.or(default)
}

impl Usage {
  // P0 only admits OpenAI-compatible deployments where output includes reasoning.
  pub fn parse(v: &Value) -> Option<Self> {
    let input = count(v, &["/prompt_tokens", "/input_tokens"], None)?;
    let output = count(v, &["/completion_tokens", "/output_tokens"], None)?;
    let cached = count(
      v,
      &[
        "/prompt_tokens_details/cached_tokens",
        "/input_tokens_details/cached_tokens",
        "/prompt_cache_hit_tokens",
        "/cached_tokens",
      ],
      Some(0),
    )?;
    let reasoning = count(
      v,
      &[
        "/completion_tokens_details/reasoning_tokens",
        "/output_tokens_details/reasoning_tokens",
        "/reasoning_tokens",
      ],
      Some(0),
    )?;
    let total = count(v, &["/total_tokens"], Some(input + output))?;
    let missed = count(v, &["/prompt_cache_miss_tokens"], Some(input - cached))?;
    (input > 0
      && output > 0
      && cached <= input
      && missed + cached == input
      && reasoning <= output
      && total == input + output)
      .then_some(Self {
        input,
        cached,
        output,
        reasoning,
      })
  }
}

impl Price {
  pub fn quote(&self, u: Usage) -> (Decimal, Decimal, Decimal) {
    let cost = |i, c, o| {
      (Decimal::from(u.input - u.cached) * i
        + Decimal::from(u.cached) * c
        + Decimal::from(u.output) * o)
        / Decimal::from(1_000_000)
    };
    let list: Decimal = cost(self.price_in, self.price_cache, self.price_out);
    let actual = cost(self.cost_in, self.cost_cache, self.cost_out);
    let credits = (list * self.markup * Decimal::from(2000)).ceil() / Decimal::from(100);
    (list, actual, credits)
  }
  pub fn upper(&self) -> Decimal {
    self
      .quote(Usage {
        input: self.input_cap.into(),
        cached: 0,
        output: self.output_cap.into(),
        reasoning: 0,
      })
      .2
  }
  pub fn covers(&self, u: Usage) -> bool {
    u.input <= i64::from(self.input_cap) && u.output <= i64::from(self.output_cap)
  }
}

#[derive(Default)]
pub struct Meter {
  pub usage: Option<Usage>,
  pub upstream_id: Option<String>,
  pub answer: bool,
  pub done: bool,
  pub failed: bool,
  pub finished: bool,
  buffer: Vec<u8>,
  data: Vec<u8>,
}

impl Meter {
  pub fn observe(&mut self, v: &Value) {
    if !v["error"].is_null() {
      self.failed = true;
    }
    if let Some(id) = v["id"].as_str().filter(|s| s.len() <= 160) {
      self.upstream_id.get_or_insert_with(|| id.to_owned());
    }
    let choice = &v["choices"][0];
    if let Some(reason) = choice["finish_reason"].as_str() {
      self.finished = true;
      if !matches!(reason, "stop" | "length" | "tool_calls" | "function_call") {
        self.failed = true;
      }
    }
    // A snapshot preceding more output is not the final usage.
    if !choice["delta"]["content"]
      .as_str()
      .unwrap_or_default()
      .is_empty()
      || !choice["delta"]["reasoning_content"]
        .as_str()
        .unwrap_or_default()
        .is_empty()
    {
      self.usage = None;
    }
    self.answer |= ["delta", "message"].iter().any(|k| {
      choice[*k]["content"]
        .as_str()
        .is_some_and(|s| !s.trim().is_empty())
    });
    if !v["usage"].is_null() {
      self.usage = Usage::parse(&v["usage"]); // Never fall back to a prior valid frame.
    }
  }
  // A cumulative snapshot replaces the previous snapshot, never add SSE deltas.
  // Only forward complete events, holding [DONE] until the wallet commits.
  pub fn feed(&mut self, bytes: &[u8]) -> Vec<Vec<u8>> {
    let mut events = Vec::new();
    for &byte in bytes {
      if self.done || self.failed {
        break;
      }
      if self.buffer.len() + self.data.len() >= 1024 * 1024 {
        self.failed = true;
        break;
      }
      if byte != b'\n' {
        self.buffer.push(byte);
        continue;
      }
      if self.buffer.last() == Some(&b'\r') {
        self.buffer.pop();
      }
      if self.buffer.is_empty() && !self.data.is_empty() {
        let mut data = std::mem::take(&mut self.data);
        data.pop();
        if data == b"[DONE]" {
          self.done = true;
          break;
        }
        match serde_json::from_slice::<Value>(&data) {
          Ok(value) => {
            self.observe(&value);
            if !self.failed {
              events.push(format!("data: {value}\n\n").into_bytes())
            }
          },
          Err(_) => self.failed = true,
        }
      } else if let Some(line) = self.buffer.strip_prefix(b"data:") {
        self
          .data
          .extend_from_slice(line.strip_prefix(b" ").unwrap_or(line));
        self.data.push(b'\n');
      }
      self.buffer.clear();
    }
    events
  }
}
