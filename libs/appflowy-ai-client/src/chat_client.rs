use anyhow::{anyhow, Result};
use bytes::Bytes;
use futures::{Stream, StreamExt};
use reqwest::Client;
use serde_json::{json, Value};
use std::pin::Pin;
use std::time::Duration;
use tokio::time::sleep;
use tracing::{debug, error, info, warn};

use crate::dto::{AIModel, ChatRequestParams};

/// 统一的第三方 AI 聊天客户端
/// 支持 DeepSeek、通义千问、豆包等多个 AI 提供商
pub struct ChatClient {
  http_client: Client,
  // DeepSeek 配置
  deepseek_api_key: String,
  deepseek_api_base: String,
  deepseek_model: String,
  /// 深度思考专用模型（DeepSeek-R1），为空则 fallback 到 deepseek_model
  deepseek_reasoner_model: String,
  /// 联网搜索 Bot ID（ARK Bot 应用 ID，格式 bot-xxx），需在火山方舟控制台创建
  deepseek_web_search_bot_model: String,
  // 通义千问配置
  qwen_api_key: String,
  qwen_api_base: String,
  qwen3_vl_plus_model: String,
  /// 联网搜索专用文本模型（支持 enable_search 的模型，如 qwen-plus/qwen-turbo）
  qwen_search_model: String,
  // 豆包配置
  doubao_api_key: String,
  doubao_api_base: String,
  doubao_model: String,
  /// 上游模型目录里的窗口与输出上限，启动后按需拉取一次。
  limits: tokio::sync::RwLock<std::collections::HashMap<AIModel, ModelLimits>>,
}

/// A model's context window and per-response output cap as its provider
/// declares them. Zero means the provider did not say.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ModelLimits {
  pub context_window: u32,
  pub max_output_tokens: u32,
}

fn dashscope_limits(base: &reqwest::Url, name: &str, body: &Value) -> Option<ModelLimits> {
  let positive = |value: &Value| {
    value
      .as_u64()
      .and_then(|n| u32::try_from(n).ok())
      .or_else(|| value.as_str()?.parse::<u32>().ok())
      .filter(|&n| n > 0)
  };
  let env = &body["extra_info"]["default_envs"];
  let context = positive(&env["context_window"]).or_else(|| positive(&body["context_window"]));
  let output = positive(&env["max_output_tokens"]).or_else(|| positive(&body["max_output_tokens"]));
  // The input limit excludes reserved tokens: https://help.aliyun.com/zh/model-studio/qwen3-vl-plus
  let aliyun = base.host_str().is_some_and(|host| {
    matches!(
      host,
      "dashscope.aliyuncs.com" | "dashscope-intl.aliyuncs.com"
    ) || host.ends_with(".maas.aliyuncs.com")
  });
  if name == "qwen3-vl-plus" && aliyun {
    if context.is_none() || output.is_none() {
      info!("Using published qwen3-vl-plus limits for missing DashScope catalog fields");
    }
    return Some(ModelLimits {
      context_window: context.unwrap_or(262_144),
      max_output_tokens: output.unwrap_or(32_768),
    });
  }
  Some(ModelLimits {
    context_window: context.or_else(|| positive(&env["max_input_tokens"]))?,
    max_output_tokens: output.unwrap_or_default(),
  })
}

impl ChatClient {
  pub fn from_env() -> Result<Self> {
    // 读取环境变量
    let deepseek_api_key =
      std::env::var("AI_CHAT_DEEPSEEK_API_KEY").unwrap_or_else(|_| String::new());
    let qwen_api_key = std::env::var("AI_CHAT_QWEN_API_KEY").unwrap_or_else(|_| String::new());
    let doubao_api_key = std::env::var("AI_CHAT_DOUBAO_API_KEY").unwrap_or_else(|_| String::new());

    let deepseek_web_search_bot =
      std::env::var("AI_CHAT_DEEPSEEK_WEB_SEARCH_MODEL").unwrap_or_else(|_| String::new());
    let qwen_search_model =
      std::env::var("AI_CHAT_QWEN_SEARCH_MODEL").unwrap_or_else(|_| "qwen-plus".to_string());

    // 详细日志：环境变量加载情况
    info!("ChatClient initialization:");
    info!(
      "  - DeepSeek API Key: {} bytes",
      if deepseek_api_key.is_empty() {
        0
      } else {
        deepseek_api_key.len()
      }
    );
    info!(
      "  - DeepSeek Web Search Bot: {}",
      if deepseek_web_search_bot.is_empty() {
        "未配置"
      } else {
        &deepseek_web_search_bot
      }
    );
    info!(
      "  - Qwen API Key: {} bytes",
      if qwen_api_key.is_empty() {
        0
      } else {
        qwen_api_key.len()
      }
    );
    info!("  - Qwen Search Model: {}", qwen_search_model);
    info!(
      "  - Doubao API Key: {} bytes",
      if doubao_api_key.is_empty() {
        0
      } else {
        doubao_api_key.len()
      }
    );

    if deepseek_api_key.is_empty() && qwen_api_key.is_empty() && doubao_api_key.is_empty() {
      error!("WARNING: All AI provider API keys are empty! Chat functionality will not work.");
    }

    Ok(Self {
      // 【修复长回答被腰斩 2026-07-30】原为 .timeout(120s)。
      // reqwest 的 timeout 是**整个请求的总时限**（含 body 读取），对 SSE 流式响应
      // 意味着"回答超过 2 分钟就被硬切断"。实测日志中请求与报错的间隔精确等于 120s：
      //   12:06:17 请求 → 12:08:17 报错 ；12:08:43 请求 → 12:10:43 报错
      // 客户端表现为回答到一半戛然而止，并抛出
      //   "stream error received: unexpected internal error encountered"（HTTP/2 流被重置）。
      // 豆包这类思考型模型长回答很容易超过 2 分钟，因此几乎必现。
      //
      // 改为只限制"建连"与"两次数据之间的空档"，不对流的总时长设限——
      // 与客户端 Rust 侧 ai_session_client.rs 的做法一致（那里注释已写明
      // "不设置 timeout()，避免对 SSE 流式传输施加总时限"）。
      // read_timeout 仍能在上游真正卡死时及时释放连接。
      http_client: Client::builder()
        .connect_timeout(std::time::Duration::from_secs(30))
        .read_timeout(std::time::Duration::from_secs(120))
        .build()?,
      deepseek_api_key,
      deepseek_api_base: std::env::var("AI_CHAT_DEEPSEEK_API_BASE")
        .unwrap_or_else(|_| "https://ark.cn-beijing.volces.com/api/v3".to_string()),
      deepseek_model: std::env::var("AI_CHAT_DEEPSEEK_MODEL")
        .unwrap_or_else(|_| "deepseek-v3-250324".to_string()),
      deepseek_reasoner_model: std::env::var("AI_CHAT_DEEPSEEK_REASONER_MODEL")
        .unwrap_or_else(|_| String::new()),
      deepseek_web_search_bot_model: deepseek_web_search_bot,
      qwen_api_key,
      qwen_api_base: std::env::var("AI_CHAT_QWEN_API_BASE")
        .unwrap_or_else(|_| "https://dashscope.aliyuncs.com/compatible-mode/v1".to_string()),
      qwen3_vl_plus_model: std::env::var("AI_CHAT_QWEN3_VL_PLUS_MODEL")
        .unwrap_or_else(|_| "qwen3-vl-plus".to_string()),
      qwen_search_model,
      doubao_api_key,
      doubao_api_base: std::env::var("AI_CHAT_DOUBAO_API_BASE")
        .unwrap_or_else(|_| "https://ark.cn-beijing.volces.com/api/v3".to_string()),
      doubao_model: std::env::var("AI_CHAT_DOUBAO_MODEL")
        .unwrap_or_else(|_| "ep-m-20250814175607-b77g6".to_string()),
      limits: tokio::sync::RwLock::new(std::collections::HashMap::new()),
    })
  }

  /// Forward the Agent's OpenAI messages and tool calls using the existing provider configuration.
  pub async fn agent_completion(
    &self,
    model: AIModel,
    mut body: Value,
  ) -> Result<reqwest::Response> {
    if !self.is_model_available(model) {
      return Err(anyhow!("Model unavailable"));
    }
    let thinking = body["reasoning_effort"].as_str().unwrap_or("off") != "off";
    let (base, key, name) = self.agent_provider(model, thinking);
    let object = body
      .as_object_mut()
      .ok_or_else(|| anyhow!("Expected a completion object"))?;
    object.insert("model".into(), json!(name));
    let effort = object.remove("reasoning_effort").unwrap_or(json!("off"));
    if model == AIModel::Qwen3VlPlus {
      Self::apply_qwen_thinking(&mut body, effort.as_str().unwrap_or_default())?;
    } else {
      body["thinking"] = json!({"type": if thinking { "enabled" } else { "disabled" }});
    }
    if body["stream"] == true {
      body["stream_options"] = json!({"include_usage": true});
    }
    Ok(
      self
        .http_client
        .post(format!("{}/chat/completions", base.trim_end_matches('/')))
        .bearer_auth(key)
        .json(&body)
        .send()
        .await?,
    )
  }

  // Qwen3-VL uses a token budget, not OpenAI's reasoning_effort enum.
  fn apply_qwen_thinking(body: &mut Value, effort: &str) -> Result<()> {
    let budget = match effort {
      "off" | "max" => None,
      "minimal" => Some(512),
      "low" => Some(2048),
      "medium" => Some(8192),
      "high" => Some(16384),
      "xhigh" => Some(32768),
      _ => return Err(anyhow!("Invalid Qwen reasoning effort")),
    };
    body["enable_thinking"] = json!(effort != "off");
    body.as_object_mut().unwrap().remove("thinking");
    body.as_object_mut().unwrap().remove("thinking_budget");
    if let Some(budget) = budget {
      body["thinking_budget"] = json!(budget);
    }
    Ok(())
  }

  /// Route identity only. Never expose credentials or URLs in billing samples.
  pub fn billing_route(&self, model: AIModel, thinking: bool, chat: Option<&ChatRequestParams>) -> (String, String) {
    let (mut base, _, mut name) = self.agent_provider(model, thinking);
    if let Some(p) = chat.filter(|p| p.enable_web_search) {
      let images = p.has_images && p.images.as_ref().is_some_and(|v| !v.is_empty());
      if model == AIModel::DeepSeek && !self.deepseek_web_search_bot_model.is_empty() {
        name = &self.deepseek_web_search_bot_model;
      } else if model == AIModel::Qwen3VlPlus || (model == AIModel::DeepSeek && !self.qwen_api_key.is_empty()) {
        base = &self.qwen_api_base;
        name = if images { &self.qwen3_vl_plus_model } else { &self.qwen_search_model };
      }
    }
    let host = reqwest::Url::parse(base).ok()
      .and_then(|url| url.host_str().map(str::to_owned)).unwrap_or_default();
    (host, name.to_owned())
  }

  pub fn billing_messages(&self, params: &ChatRequestParams) -> Value {
    Value::Array(self.build_messages_for_openai_compatible(params))
  }

  fn agent_provider(&self, model: AIModel, thinking: bool) -> (&str, &str, &str) {
    match model {
      AIModel::DeepSeek => (
        &self.deepseek_api_base,
        &self.deepseek_api_key,
        if thinking && !self.deepseek_reasoner_model.is_empty() {
          &self.deepseek_reasoner_model
        } else {
          &self.deepseek_model
        },
      ),
      AIModel::Qwen3VlPlus => (
        &self.qwen_api_base,
        &self.qwen_api_key,
        &self.qwen3_vl_plus_model,
      ),
      AIModel::Doubao => (
        &self.doubao_api_base,
        &self.doubao_api_key,
        &self.doubao_model,
      ),
    }
  }

  /// Fetches each available model's window and output cap from its provider
  /// catalog once and remembers them. A provider that cannot be reached keeps
  /// the last known values, and the caller falls back to its own default.
  pub async fn warm_model_limits(&self) {
    for model in self.get_available_models() {
      let Some(limits) = self.fetch_model_limits(model).await else {
        warn!("No upstream limits for {model:?}; keeping the default");
        continue;
      };
      debug!("Upstream limits for {model:?}: {limits:?}");
      self.limits.write().await.insert(model, limits);
    }
  }

  /// What the provider declares for this model, or None when it never answered.
  pub fn model_limits(&self, model: AIModel) -> Option<ModelLimits> {
    self.limits.try_read().ok()?.get(&model).copied()
  }

  async fn fetch_model_limits(&self, model: AIModel) -> Option<ModelLimits> {
    let (base, key, upstream) = self.agent_provider(model, false);
    // Volcengine Ark lists context_window per model; DashScope's compatible
    // endpoint omits it and only the native model endpoint carries it.
    let limits = if model == AIModel::Qwen3VlPlus {
      let base = reqwest::Url::parse(base).ok()?;
      let mut endpoint = base.join("/api/v1/models/").ok()?;
      endpoint
        .path_segments_mut()
        .ok()?
        .pop_if_empty()
        .push(upstream);
      let body = self.upstream_json(endpoint.as_str(), key).await;
      dashscope_limits(&base, upstream, body.as_ref().unwrap_or(&Value::Null))?
    } else {
      let body = self
        .upstream_json(&format!("{}/models", base.trim_end_matches('/')), key)
        .await?;
      body["data"]
        .as_array()?
        .iter()
        .find(|row| row["id"].as_str() == Some(upstream))
        .map(|row| ModelLimits {
          context_window: row["context_window"].as_u64().unwrap_or_default() as u32,
          max_output_tokens: row["max_output_tokens"].as_u64().unwrap_or_default() as u32,
        })?
    };
    (limits.context_window > 0).then_some(limits)
  }

  async fn upstream_json(&self, url: &str, key: &str) -> Option<Value> {
    let response = self
      .http_client
      .get(url)
      .bearer_auth(key)
      .timeout(Duration::from_secs(20))
      .send()
      .await
      .ok()?
      .error_for_status()
      .ok()?;
    response.json::<Value>().await.ok()
  }

  /// Metadata and execution resolve the same provider configuration; credentials stay server-side.
  pub fn agent_models(&self) -> Vec<Value> {
    self
      .get_available_models()
      .into_iter()
      .map(|model| {
        let (base, _, upstream) = self.agent_provider(model, false);
        let (_, _, reasoning) = self.agent_provider(model, true);
        let host = reqwest::Url::parse(base)
          .ok()
          .and_then(|url| url.host_str().map(str::to_owned))
          .unwrap_or_default();
        let provider = if host.ends_with(".volces.com") {
          "火山引擎"
        } else if host.ends_with(".aliyuncs.com") {
          "阿里云 DashScope"
        } else if host == "api.deepseek.com" {
          "DeepSeek"
        } else {
          "模型服务"
        };
        let name = match model {
          AIModel::DeepSeek => "DeepSeek",
          AIModel::Qwen3VlPlus => "通义千问",
          AIModel::Doubao => "豆包",
        };
        let limits = self.model_limits(model).unwrap_or_default();
        json!({"id":model.to_str(),"name":name,"provider_name":provider,
        "upstream_model":upstream,"reasoning_model":reasoning,
        "supports_reasoning":true,
        "supports_vision":model != AIModel::DeepSeek,
        "context_window":limits.context_window,
        "max_output_tokens":limits.max_output_tokens})
      })
      .collect()
  }

  /// 统一的流式聊天接口
  pub async fn stream_chat(
    &self,
    params: &ChatRequestParams,
    model: AIModel,
  ) -> Result<Pin<Box<dyn Stream<Item = Result<Bytes>> + Send>>> {
    info!(
      "Starting chat stream with model: {:?}, message length: {}",
      model,
      params.message.len()
    );

    match model {
      AIModel::DeepSeek => self.stream_deepseek(params).await,
      AIModel::Qwen3VlPlus => self.stream_qwen(params, &self.qwen3_vl_plus_model).await,
      AIModel::Doubao => self.stream_doubao(params).await,
    }
  }

  /// 调用 DeepSeek API
  async fn stream_deepseek(
    &self,
    params: &ChatRequestParams,
  ) -> Result<Pin<Box<dyn Stream<Item = Result<Bytes>> + Send>>> {
    if self.deepseek_api_key.is_empty() {
      return Err(anyhow!("DeepSeek API key not configured"));
    }

    // 联网搜索模式：使用 ARK Bot 专用接口（/bots/chat/completions）
    // Bot 在控制台创建时需要开通「联网搜索」插件，普通 /chat/completions 接口不支持真实联网
    if params.enable_web_search && !self.deepseek_web_search_bot_model.is_empty() {
      info!(
        "[DeepSeek] 联网搜索模式：使用 Bot 接口，Bot ID: {}",
        self.deepseek_web_search_bot_model
      );
      return self.stream_deepseek_bot(params).await;
    }
    // 【联网搜索兜底 2026-07-30】Bot 未配置时改由通义千问处理联网查询。
    //
    // 背景：DeepSeek 系模型在火山方舟上**没有原生联网能力**
    // （实测 tools:[{"type":"web_search"}] 返回 400 missing `tools.function`），
    // 真实联网必须经由开通了「联网内容插件」的 Bot 应用。
    // 而 Bot 依赖的预置推理接入点属于共享免费额度，实测持续返回
    // 429 RateLimitExceeded.EndpointRPMExceeded（0.1s 秒拒），该路径长期不可用。
    //
    // 通义千问走的是原生 enable_search 参数、无需 Bot，实测可返回当日新闻与来源链接，
    // 故此处委托给它，而不是像原先那样只打一行警告、然后静默降级成"不联网"——
    // 后者对用户是欺骗：界面上联网搜索开着，实际并没有联网。
    //
    // 切换方式（无需改代码）：
    //   - 配置 AI_CHAT_DEEPSEEK_WEB_SEARCH_MODEL → 走 Bot（修好 Bot 后设回即可）
    //   - 留空 → 走本兜底（通义千问）
    if params.enable_web_search && self.deepseek_web_search_bot_model.is_empty() {
      if !self.qwen_api_key.is_empty() {
        info!(
          "[DeepSeek] 联网搜索兜底：DeepSeek 无原生联网能力且未配置 Bot，\
          改用通义千问 {} 处理本次联网查询",
          self.qwen_search_model
        );
        return self.stream_qwen(params, &self.qwen3_vl_plus_model).await;
      }
      warn!(
        "[DeepSeek] 联网搜索被请求，但 AI_CHAT_DEEPSEEK_WEB_SEARCH_MODEL 与 \
        AI_CHAT_QWEN_API_KEY 均未配置，无法联网，将降级为普通模式。"
      );
    }

    let url = format!("{}/chat/completions", self.deepseek_api_base);

    // 深度思考模式：切换到推理模型（如 DeepSeek-R1），否则使用默认模型
    let model_to_use = if params.enable_thinking && !self.deepseek_reasoner_model.is_empty() {
      info!(
        "[DeepSeek] 深度思考模式：切换到推理模型 {}",
        self.deepseek_reasoner_model
      );
      self.deepseek_reasoner_model.as_str()
    } else {
      self.deepseek_model.as_str()
    };

    let messages = self.build_messages_for_openai_compatible(params);

    let mut body = json!({
      "model": model_to_use,
      "messages": messages,
      "stream": true,
      "stream_options": {"include_usage": true},
    });

    // 深度思考：使用 "thinking": {"type": "enabled"} 格式（DeepSeek-V3.2 火山引擎格式）
    if params.enable_thinking {
      body["thinking"] = json!({"type": "enabled"});
    }

    info!("[DeepSeek] 请求URL: {}", url);
    info!(
      "[DeepSeek] 模型: {}, enable_thinking: {}, enable_web_search: {}",
      model_to_use, params.enable_thinking, params.enable_web_search
    );
    debug!(
      "[DeepSeek] 请求体: {}",
      serde_json::to_string_pretty(&body)?
    );

    // 最多重试3次（应对 429 Too Many Requests / ServerOverloaded）
    let max_retries = 3;
    let mut last_error = String::new();
    for attempt in 0..max_retries {
      if attempt > 0 {
        let wait_secs = 1u64 << attempt; // 指数退避：2s, 4s
        warn!(
          "[DeepSeek] 第 {} 次重试（共 {} 次），等待 {}s 后重试...",
          attempt, max_retries, wait_secs
        );
        sleep(Duration::from_secs(wait_secs)).await;
      }

      let response = self
        .http_client
        .post(&url)
        .header("Authorization", format!("Bearer {}", self.deepseek_api_key))
        .header("Content-Type", "application/json")
        .json(&body)
        .send()
        .await?;

      let status = response.status();
      if status.as_u16() == 429 {
        let error_text = response.text().await.unwrap_or_default();
        warn!(
          "[DeepSeek] 429 Too Many Requests（服务过载），attempt={}/{}: {}",
          attempt + 1,
          max_retries,
          error_text
        );
        last_error = format!("DeepSeek 服务繁忙（429），请稍后重试。{}", error_text);
        continue; // 重试
      }

      if !status.is_success() {
        let error_text = response.text().await?;
        error!("DeepSeek API error: {} - {}", status, error_text);
        return Err(anyhow!("DeepSeek API error: {} - {}", status, error_text));
      }

      info!("DeepSeek API response status: {}", status);
      return Ok(Box::pin(
        response
          .bytes_stream()
          .map(|result| result.map_err(|e| anyhow!("Stream error: {}", e))),
      ));
    }

    // 所有重试均失败
    error!("[DeepSeek] 重试 {} 次后仍失败：{}", max_retries, last_error);
    Err(anyhow!("{}", last_error))
  }

  /// 调用 DeepSeek ARK Bot 接口进行联网搜索
  /// Bot 需要在火山方舟控制台创建，并开通「联网搜索」插件
  /// 环境变量：AI_CHAT_DEEPSEEK_WEB_SEARCH_MODEL=bot-xxxxxxxxxxxx
  async fn stream_deepseek_bot(
    &self,
    params: &ChatRequestParams,
  ) -> Result<Pin<Box<dyn Stream<Item = Result<Bytes>> + Send>>> {
    let url = format!("{}/bots/chat/completions", self.deepseek_api_base);
    let messages = self.build_messages_for_openai_compatible(params);

    let body = json!({
      "model": self.deepseek_web_search_bot_model,
      "messages": messages,
      "stream": true,
      "stream_options": {"include_usage": true},
    });

    info!("[DeepSeek Bot] 联网搜索请求URL: {}", url);
    info!(
      "[DeepSeek Bot] Bot ID: {}",
      self.deepseek_web_search_bot_model
    );
    debug!(
      "[DeepSeek Bot] 请求体: {}",
      serde_json::to_string_pretty(&body)?
    );

    // Bot 接口也做 429 重试
    let max_retries = 3;
    let mut last_error = String::new();
    for attempt in 0..max_retries {
      if attempt > 0 {
        let wait_secs = 1u64 << attempt;
        warn!(
          "[DeepSeek Bot] 第 {} 次重试，等待 {}s...",
          attempt, wait_secs
        );
        sleep(Duration::from_secs(wait_secs)).await;
      }

      let response = self
        .http_client
        .post(&url)
        .header("Authorization", format!("Bearer {}", self.deepseek_api_key))
        .header("Content-Type", "application/json")
        .json(&body)
        .send()
        .await?;

      let status = response.status();
      if status.as_u16() == 429 {
        let error_text = response.text().await.unwrap_or_default();
        warn!(
          "[DeepSeek Bot] 429 服务过载 attempt={}/{}: {}",
          attempt + 1,
          max_retries,
          error_text
        );
        last_error = format!("DeepSeek 联网搜索服务繁忙，请稍后重试。{}", error_text);
        continue;
      }
      if !status.is_success() {
        let error_text = response.text().await?;
        error!("[DeepSeek Bot] API error: {} - {}", status, error_text);
        return Err(anyhow!(
          "DeepSeek Bot API error: {} - {}",
          status,
          error_text
        ));
      }

      info!("[DeepSeek Bot] 联网搜索响应状态: {}", status);
      // Bot API 第一个 SSE chunk 包含巨大的 references 数组（搜索引用），
      // 会导致 Flutter SSE 客户端因 chunk 过大而无法解析，从而卡死。
      // 通过转换函数剥离 references/metadata，只保留标准 OpenAI 格式内容。
      return Ok(Self::convert_stream(
        response.bytes_stream(),
        Self::convert_deepseek_bot_to_openai,
      ));
    }

    error!(
      "[DeepSeek Bot] 重试 {} 次后仍失败：{}",
      max_retries, last_error
    );
    Err(anyhow!("{}", last_error))
  }

  /// 将 DeepSeek ARK Bot API 的 SSE 流格式转换为标准 OpenAI 格式
  ///
  /// Bot API 第一个 chunk 包含巨大的 references（搜索引用）字段，例如：
  /// ```
  /// data: {"choices":[{"delta":{"content":"今天是"}}],"references":[{...10个引用...}]}
  /// ```
  /// Flutter SSE 客户端无法处理如此巨大的单行 JSON，导致卡死。
  /// 此函数剥离 references/metadata 字段，输出标准 OpenAI chunk 格式：
  /// ```
  /// data: {"choices":[{"delta":{"content":"今天是"}}]}
  /// ```
  fn convert_deepseek_bot_to_openai(bytes: &Bytes) -> Bytes {
    let text = String::from_utf8_lossy(bytes);
    let mut output = String::new();

    for line in text.lines() {
      let line = line.trim();

      if line.is_empty() {
        continue;
      }

      // 透传 [DONE] 信号
      if line == "data: [DONE]" || line == "data:[DONE]" {
        output.push_str("data: [DONE]\n\n");
        continue;
      }

      if let Some(data_str) = line.strip_prefix("data:") {
        let data_str = data_str.trim();

        if let Ok(mut json_value) = serde_json::from_str::<serde_json::Value>(data_str) {
          if let Some(obj) = json_value.as_object_mut() {
            // 剥离 references（搜索引用，可能有数千字节）和 metadata
            obj.remove("references");
            obj.remove("metadata");
          }
          output.push_str(&format!("data: {}\n\n", json_value));
        } else {
          // 无法解析的行直接透传
          output.push_str(&format!("{}\n", line));
        }
      }
    }

    if output.is_empty() {
      Bytes::new()
    } else {
      Bytes::from(output)
    }
  }

  /// 调用通义千问 API（支持多模态，qwen3-vl-plus 支持图片和文件分析）
  async fn stream_qwen(
    &self,
    params: &ChatRequestParams,
    model_name: &str,
  ) -> Result<Pin<Box<dyn Stream<Item = Result<Bytes>> + Send>>> {
    if self.qwen_api_key.is_empty() {
      return Err(anyhow!("Qwen API key not configured"));
    }

    // 检查是否有图片（多模态支持）
    let has_images =
      params.has_images && params.images.is_some() && !params.images.as_ref().unwrap().is_empty();

    // 联网搜索 + 无图片：切换到文本搜索模型（qwen3-vl-plus 不支持联网搜索）
    // 原因：qwen3-vl-plus 是多模态视觉模型，enable_search 对其无效
    // 使用 AI_CHAT_QWEN_SEARCH_MODEL（默认 qwen-plus）处理纯文本联网查询
    let actual_model = if params.enable_web_search && !has_images {
      info!(
        "🔍 [通义千问] 联网搜索模式：切换到文本搜索模型 {} (原模型: {})",
        self.qwen_search_model, model_name
      );
      self.qwen_search_model.as_str()
    } else {
      model_name
    };

    info!(
      "🤖 [通义千问] 模型: {}, has_images: {}, images_count: {}, web_search: {}",
      actual_model,
      params.has_images,
      params.images.as_ref().map(|v| v.len()).unwrap_or(0),
      params.enable_web_search
    );

    if has_images {
      info!("🎨 [通义千问] 检测到图片，使用多模态格式");
    }

    let url = format!("{}/chat/completions", self.qwen_api_base);
    let messages = self.build_messages_for_openai_compatible(params);

    let mut body = json!({
      "model": actual_model,
      "messages": messages,
      "stream": true,
      "stream_options": {"include_usage": true},
    });

    // 通义千问：enable_search + search_options（dashscope API 格式）
    // 注意：qwen3-vl-plus 不支持 enable_search，需使用文本模型（已在上面切换）
    if params.enable_web_search && !has_images {
      body["enable_search"] = json!(true);
      body["search_options"] = json!({
        "forced_search": true,
        "enable_source": true,
      });
    }

    Self::apply_qwen_thinking(
      &mut body,
      if params.enable_thinking {
        "medium"
      } else {
        "off"
      },
    )?;

    info!("🎨 [通义千问] 请求URL: {}", url);
    info!("🎨 [通义千问] 模型: {}", actual_model);
    if has_images {
      info!(
        "🎨 [通义千问] 请求体（多模态）: {}",
        serde_json::to_string_pretty(&body)?
      );
    } else {
      debug!(
        "💬 [通义千问] 请求体: {}",
        serde_json::to_string_pretty(&body)?
      );
    }

    let response = self
      .http_client
      .post(&url)
      .header("Authorization", format!("Bearer {}", self.qwen_api_key))
      .header("Content-Type", "application/json")
      .json(&body)
      .send()
      .await?;

    let status = response.status();
    if !status.is_success() {
      let error_text = response.text().await?;
      error!("❌ [通义千问] API错误: {} - {}", status, error_text);
      return Err(anyhow!("Qwen API error: {} - {}", status, error_text));
    }

    if has_images {
      info!("✅ [通义千问] 多模态API响应成功: {}", status);
    } else {
      info!("✅ [通义千问] API响应成功: {}", status);
    }

    Ok(Box::pin(response.bytes_stream().map(|result| {
      result.map_err(|e| anyhow!("Stream error: {}", e))
    })))
  }

  /// 调用豆包 API（支持多模态）
  async fn stream_doubao(
    &self,
    params: &ChatRequestParams,
  ) -> Result<Pin<Box<dyn Stream<Item = Result<Bytes>> + Send>>> {
    if self.doubao_api_key.is_empty() {
      return Err(anyhow!("Doubao API key not configured"));
    }

    let has_images =
      params.has_images && params.images.is_some() && !params.images.as_ref().unwrap().is_empty();

    info!(
      "🤖 [豆包] has_images: {}, images_count: {}, web_search: {}",
      params.has_images,
      params.images.as_ref().map(|v| v.len()).unwrap_or(0),
      params.enable_web_search
    );

    if has_images {
      info!("🎨 [豆包] 检测到图片，使用多模态接口 /responses");
      self.stream_doubao_multimodal(params).await
    } else if params.enable_web_search {
      // 豆包 Seed 系列联网搜索：必须使用 /responses 接口 + tools
      // /chat/completions + web_search 参数对 Seed 系列无效（模型不会真正联网）
      info!("🔍 [豆包] 联网搜索模式：使用 /responses 接口 + tools");
      self.stream_doubao_text_with_search(params).await
    } else {
      info!("💬 [豆包] 纯文本消息，使用普通接口 /chat/completions");
      self.stream_doubao_chat(params).await
    }
  }

  /// 调用豆包普通聊天 API（无联网搜索）
  async fn stream_doubao_chat(
    &self,
    params: &ChatRequestParams,
  ) -> Result<Pin<Box<dyn Stream<Item = Result<Bytes>> + Send>>> {
    let url = format!("{}/chat/completions", self.doubao_api_base);
    let messages = self.build_messages_for_openai_compatible(params);

    let mut body = json!({
      "model": self.doubao_model,
      "messages": messages,
      "stream": true,
      "stream_options": {"include_usage": true},
    });

    // 【修复豆包严重延迟 2026-07-30】豆包 Seed 系列是思考型模型，**默认先输出一大段
    // reasoning_content**。此前这里不传 thinking 参数，于是：
    //   - 客户端把 reasoning_content 收下来后，在 enable_thinking=false 时**全部丢弃**
    //     （见 flowy-ai/src/ai_session_client.rs 的 reasoning_content 分支）
    //   - 用户白等模型生成这些内容，且照常计费
    //   - 更糟的是首字延迟：实测「用三句话介绍杭州」在 25.0s 后才出现第一个正文字符，
    //     此前屏幕全空，用户以为卡死
    //
    // 实测对比（同一问题、同一模型）：
    //   不传 thinking：总耗时 26.1s，首字 25.0s，思考 220 字（占输出 49%，全被丢弃）
    //   thinking=disabled：总耗时 6.0s，首字 0.6s，思考 0 字
    // 即快 4.3 倍、首字响应快 40 倍，而正文质量与长度基本不变（233 → 224 字）。
    //
    // 故按用户的「深度思考」开关显式传参：开则 enabled，关则 disabled，
    // 不再依赖模型默认行为。
    body["thinking"] = json!({
      "type": if params.enable_thinking { "enabled" } else { "disabled" }
    });

    debug!("Doubao chat request URL: {}", url);
    debug!(
      "Doubao chat request body: {}",
      serde_json::to_string_pretty(&body)?
    );

    let response = self
      .http_client
      .post(&url)
      .header("Authorization", format!("Bearer {}", self.doubao_api_key))
      .header("Content-Type", "application/json")
      .json(&body)
      .send()
      .await?;

    let status = response.status();
    if !status.is_success() {
      let error_text = response.text().await?;
      error!("Doubao API error: {} - {}", status, error_text);
      return Err(anyhow!("Doubao API error: {} - {}", status, error_text));
    }

    info!("Doubao API response status: {}", status);

    Ok(Box::pin(response.bytes_stream().map(|result| {
      result.map_err(|e| anyhow!("Stream error: {}", e))
    })))
  }

  /// 调用豆包 Responses API 进行文本联网搜索
  /// 豆包 Seed 系列必须通过 /responses 接口 + tools: [{type: "web_search"}] 才能真正联网
  async fn stream_doubao_text_with_search(
    &self,
    params: &ChatRequestParams,
  ) -> Result<Pin<Box<dyn Stream<Item = Result<Bytes>> + Send>>> {
    let url = format!("{}/responses", self.doubao_api_base);

    // 构建 input：支持对话历史
    let mut input_messages: Vec<serde_json::Value> = Vec::new();
    for msg in &params.history {
      input_messages.push(json!({"role": msg.role, "content": msg.content}));
    }
    input_messages.push(json!({"role": "user", "content": params.message}));

    let mut body = json!({
      "model": self.doubao_model,
      "input": input_messages,
      "tools": [{"type": "web_search"}],
      "stream": true,
    });

    // 同 stream_doubao_chat：不显式关闭思考时，Seed 系列会先产出大量 reasoning_content，
    // 而用户未开「深度思考」时这些内容会被客户端丢弃，纯属白等。
    // 实测本接口（/responses + web_search）同一问题：
    //   不传 thinking：17.1s / 803 行 ；thinking=disabled：5.9s / 341 行
    body["thinking"] = json!({
      "type": if params.enable_thinking { "enabled" } else { "disabled" }
    });

    info!("🔍 [豆包联网] 请求URL: {}", url);
    info!(
      "🔍 [豆包联网] 模型: {}, 消息数: {}",
      self.doubao_model,
      input_messages.len()
    );
    debug!(
      "🔍 [豆包联网] 请求体: {}",
      serde_json::to_string_pretty(&body)?
    );

    let response = self
      .http_client
      .post(&url)
      .header("Authorization", format!("Bearer {}", self.doubao_api_key))
      .header("Content-Type", "application/json")
      .json(&body)
      .send()
      .await?;

    let status = response.status();
    if !status.is_success() {
      let error_text = response.text().await?;
      error!("❌ [豆包联网] API错误: {} - {}", status, error_text);
      return Err(anyhow!(
        "Doubao web search API error: {} - {}",
        status,
        error_text
      ));
    }

    info!("✅ [豆包联网] 响应状态: {}", status);

    // Responses API 返回 SSE 格式需要转换为 OpenAI 标准格式
    Ok(Self::convert_stream(
      response.bytes_stream(),
      Self::convert_doubao_responses_to_openai,
    ))
  }

  /// 调用豆包多模态 API（使用 /responses 接口）
  ///
  /// 豆包 /responses 接口返回的SSE格式与OpenAI不同，需要转换：
  /// - 豆包格式：`event: response.output_text.delta\ndata: {"delta":"内容",...}`
  /// - OpenAI格式：`data: {"choices":[{"delta":{"content":"内容"}}]}`
  async fn stream_doubao_multimodal(
    &self,
    params: &ChatRequestParams,
  ) -> Result<Pin<Box<dyn Stream<Item = Result<Bytes>> + Send>>> {
    let url = format!("{}/responses", self.doubao_api_base);
    let input = self.build_input_for_doubao_multimodal(params);

    let mut body = json!({
      "model": self.doubao_model,
      "input": input,
      "stream": true,  // 【关键修复】必须添加stream参数启用流式响应
    });

    // 多模态接口同样支持联网搜索
    if params.enable_web_search {
      body["web_search"] = json!({"enable": true});
    }

    info!("🎨 [豆包多模态] 请求URL: {}", url);
    info!("🎨 [豆包多模态] 模型: {}", self.doubao_model);
    info!(
      "🎨 [豆包多模态] 请求体: {}",
      serde_json::to_string_pretty(&body)?
    );

    let response = self
      .http_client
      .post(&url)
      .header("Authorization", format!("Bearer {}", self.doubao_api_key))
      .header("Content-Type", "application/json")
      .json(&body)
      .send()
      .await?;

    let status = response.status();
    if !status.is_success() {
      let error_text = response.text().await?;
      error!("❌ [豆包多模态] API错误: {} - {}", status, error_text);
      return Err(anyhow!(
        "Doubao multimodal API error: {} - {}",
        status,
        error_text
      ));
    }

    info!("✅ [豆包多模态] API响应成功: {}", status);

    // 将豆包 /responses 接口的响应格式转换为 OpenAI 标准格式
    Ok(Self::convert_stream(
      response.bytes_stream(),
      Self::convert_doubao_responses_to_openai,
    ))
  }

  fn convert_stream(
    source: impl Stream<Item = std::result::Result<Bytes, reqwest::Error>> + Send + 'static,
    convert: fn(&Bytes) -> Bytes,
  ) -> Pin<Box<dyn Stream<Item = Result<Bytes>> + Send>> {
    Box::pin(futures::stream::unfold(
      (Box::pin(source), Vec::<u8>::new()),
      move |(mut source, mut pending)| async move {
        while let Some(result) = source.next().await {
          match result {
            Err(error) => return Some((Err(anyhow!(error)), (source, pending))),
            Ok(bytes) => pending.extend_from_slice(&bytes),
          }
          if pending.len() > 1024 * 1024 {
            return Some((
              Err(anyhow!("Provider SSE event too large")),
              (source, Vec::new()),
            ));
          }
          // Normalize only complete lines: HTTP chunks can split a UTF-8 character or usage JSON.
          if let Some(end) = pending.iter().rposition(|byte| *byte == b'\n') {
            let bytes = Bytes::from(pending.drain(..=end).collect::<Vec<_>>());
            let converted = convert(&bytes);
            if !converted.is_empty() {
              return Some((Ok(converted), (source, pending)));
            }
          }
        }
        None
      },
    ))
  }

  /// 将豆包 /responses 接口的SSE格式转换为 OpenAI 标准格式
  ///
  /// 输入格式（豆包）：
  /// ```
  /// event: response.output_text.delta
  /// data: {"type":"response.output_text.delta","delta":"内容","..."}
  /// ```
  ///
  /// 输出格式（OpenAI）：
  /// ```
  /// data: {"choices":[{"delta":{"content":"内容"}}]}
  /// ```
  fn convert_doubao_responses_to_openai(bytes: &Bytes) -> Bytes {
    let text = String::from_utf8_lossy(bytes);
    let mut output = String::new();

    // 按行处理SSE数据
    for line in text.lines() {
      let line = line.trim();

      // 跳过空行和event行
      if line.is_empty() || line.starts_with("event:") {
        continue;
      }

      // 处理data行
      if let Some(data_str) = line.strip_prefix("data:") {
        let data_str = data_str.trim();

        // 尝试解析JSON
        if let Ok(json_value) = serde_json::from_str::<serde_json::Value>(data_str) {
          // 获取type字段
          if let Some(event_type) = json_value.get("type").and_then(|v| v.as_str()) {
            match event_type {
              // 处理实际内容增量
              "response.output_text.delta" => {
                if let Some(delta) = json_value.get("delta").and_then(|v| v.as_str()) {
                  // 转换为OpenAI格式
                  let openai_json = json!({
                    "choices": [{
                      "delta": {
                        "content": delta
                      }
                    }]
                  });
                  output.push_str(&format!("data: {}\n\n", openai_json));
                  debug!("🔄 [豆包多模态] 转换内容增量: {}", delta);
                }
              },
              // 处理响应完成
              "response.done" | "response.completed" => {
                if let Some(usage) = json_value
                  .pointer("/response/usage")
                  .or_else(|| json_value.get("usage"))
                {
                  output.push_str(&format!(
                    "data: {}\n\n",
                    json!({"choices": [], "usage": usage})
                  ));
                }
                output.push_str("data: [DONE]\n\n");
                info!("✅ [豆包多模态] 响应完成");
              },
              // 忽略其他事件类型（reasoning、created等）
              _ => {
                debug!("⏭️ [豆包多模态] 跳过事件类型: {}", event_type);
              },
            }
          }
        }
      }
    }

    if output.is_empty() {
      // 如果没有转换出任何内容，返回空bytes
      Bytes::new()
    } else {
      Bytes::from(output)
    }
  }

  /// 构建消息列表 (OpenAI兼容格式，支持历史对话、多模态和文件)
  fn build_messages_for_openai_compatible(
    &self,
    params: &ChatRequestParams,
  ) -> Vec<serde_json::Value> {
    let mut messages = Vec::new();

    // 添加历史消息
    for msg in &params.history {
      messages.push(json!({
        "role": msg.role,
        "content": msg.content,
      }));
    }

    // 判断是否需要使用多模态格式 (图片或文件)
    let has_multimodal = (params.has_images && params.images.is_some())
      || (params.has_files && params.files.is_some());

    if has_multimodal {
      // 多模态消息
      let mut content = vec![json!({
        "type": "text",
        "text": self.build_message_text_with_files(params),
      })];

      // 添加图片（OpenAI格式：使用data URL或http URL）
      if let Some(images) = &params.images {
        for image_data in images {
          // 判断是URL还是base64
          if image_data.starts_with("http://") || image_data.starts_with("https://") {
            // 如果已经是URL，直接使用
            content.push(json!({
              "type": "image_url",
              "image_url": {
                "url": image_data
              }
            }));
          } else {
            // 如果是base64，添加data URL前缀
            content.push(json!({
              "type": "image_url",
              "image_url": {
                "url": format!("data:image/jpeg;base64,{}", image_data)
              }
            }));
          }
        }
      }

      messages.push(json!({
        "role": "user",
        "content": content,
      }));
    } else {
      // 纯文本消息
      messages.push(json!({
        "role": "user",
        "content": params.message,
      }));
    }

    messages
  }

  /// 构建豆包多模态 API 的 input 字段
  fn build_input_for_doubao_multimodal(
    &self,
    params: &ChatRequestParams,
  ) -> Vec<serde_json::Value> {
    let mut input = Vec::new();

    // 添加历史消息（如果有）
    for msg in &params.history {
      // 豆包的历史消息格式与OpenAI类似
      input.push(json!({
        "role": msg.role,
        "content": [
          {
            "type": "input_text",
            "text": msg.content,
          }
        ],
      }));
    }

    // 构建当前用户消息
    let mut content = Vec::new();

    // 添加图片（豆包格式：type: "input_image", image_url: "URL"）
    if let Some(images) = &params.images {
      info!("🎨 [豆包多模态] 处理 {} 张图片", images.len());
      for (idx, image_url) in images.iter().enumerate() {
        // 豆包只接受URL，不接受base64
        if image_url.starts_with("http://") || image_url.starts_with("https://") {
          info!("✅ [豆包多模态] 添加图片 {}: {}", idx, image_url);
          content.push(json!({
            "type": "input_image",
            "image_url": image_url,
          }));
        } else {
          error!(
            "❌ [豆包多模态] 图片 {} 不是URL格式（长度: {}），跳过",
            idx,
            image_url.len()
          );
          // 跳过非URL格式的图片
        }
      }
    }

    // 添加文本（豆包格式：type: "input_text", text: "内容"）
    let text_content = self.build_message_text_with_files(params);
    info!(
      "💬 [豆包多模态] 添加文本内容（长度: {}）",
      text_content.len()
    );
    content.push(json!({
      "type": "input_text",
      "text": text_content,
    }));

    // 添加用户消息
    input.push(json!({
      "role": "user",
      "content": content,
    }));

    info!(
      "📦 [豆包多模态] 构建完成，content包含 {} 个元素",
      content.len()
    );

    input
  }

  /// 构建包含文件内容的消息文本
  fn build_message_text_with_files(&self, params: &ChatRequestParams) -> String {
    let mut text = params.message.clone();

    // 添加文件内容到消息中
    if let Some(files) = &params.files {
      if !files.is_empty() {
        text.push_str("\n\n--- 附件文件 ---\n");
        for file in files {
          text.push_str(&format!("\n📄 文件名: {}\n", file.file_name));
          text.push_str(&format!("文件类型: {}\n", file.file_type));
          text.push_str(&format!("文件大小: {} 字节\n", file.file_size));

          match &file.file_data {
            crate::dto::FileData::Text(content) => {
              text.push_str("文件内容:\n```\n");
              text.push_str(content);
              text.push_str("\n```\n");
            },
            crate::dto::FileData::Url(url) => {
              text.push_str(&format!("文件URL: {}\n", url));
            },
            crate::dto::FileData::Base64(base64_content) => {
              // 对于base64，尝试判断是否是文本文件
              if Self::is_text_file_type(&file.file_type) {
                if let Ok(decoded) = base64::decode(base64_content) {
                  if let Ok(content) = String::from_utf8(decoded) {
                    text.push_str("文件内容:\n```\n");
                    // 限制文件内容长度，避免超出token限制
                    if content.len() > 50000 {
                      text.push_str(&content[..50000]);
                      text.push_str("\n... (内容过长，已截断) ...\n");
                    } else {
                      text.push_str(&content);
                    }
                    text.push_str("\n```\n");
                  }
                }
              } else {
                text.push_str("[二进制文件内容]\n");
              }
            },
          }
        }
      }
    }

    text
  }

  /// 判断是否是文本文件类型
  fn is_text_file_type(file_type: &str) -> bool {
    matches!(
      file_type.to_lowercase().as_str(),
      "txt"
        | "md"
        | "markdown"
        | "json"
        | "xml"
        | "html"
        | "css"
        | "js"
        | "ts"
        | "jsx"
        | "tsx"
        | "py"
        | "rs"
        | "go"
        | "java"
        | "c"
        | "cpp"
        | "h"
        | "hpp"
        | "sh"
        | "bash"
        | "yaml"
        | "yml"
        | "toml"
        | "ini"
        | "log"
        | "csv"
        | "sql"
    )
  }

  /// 检查指定模型是否可用
  pub fn is_model_available(&self, model: AIModel) -> bool {
    let (_, key, name) = self.agent_provider(model, false);
    !key.trim().is_empty() && !name.trim().is_empty()
  }

  /// 获取可用的模型列表
  pub fn get_available_models(&self) -> Vec<AIModel> {
    [AIModel::DeepSeek, AIModel::Qwen3VlPlus, AIModel::Doubao]
      .into_iter()
      .filter(|model| self.is_model_available(*model))
      .collect()
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::usage::ChatUsage;

  #[test]
  fn model_limits_use_published_window_only_for_the_matching_dashscope_model() {
    let url = reqwest::Url::parse("https://dashscope.aliyuncs.com/compatible-mode/v1").unwrap();
    let other = reqwest::Url::parse("https://example.org/v1").unwrap();
    let name = "qwen3-vl-plus";
    let published = ModelLimits {
      context_window: 262_144,
      max_output_tokens: 32_768,
    };
    assert_eq!(dashscope_limits(&url, name, &Value::Null), Some(published));
    let partial = json!({"extra_info":{"default_envs":{"max_input_tokens":260096}}});
    assert_eq!(dashscope_limits(&url, name, &partial), Some(published));
    let live =
      json!({"extra_info":{"default_envs":{"context_window":"524288","max_output_tokens":65536}}});
    assert_eq!(
      dashscope_limits(&url, name, &live),
      Some(ModelLimits {
        context_window: 524_288,
        max_output_tokens: 65_536
      })
    );
    let dedicated =
      reqwest::Url::parse("https://llm-example.cn-beijing.maas.aliyuncs.com/v1").unwrap();
    assert_eq!(
      dashscope_limits(&dedicated, name, &Value::Null),
      Some(published)
    );
    let unrelated = reqwest::Url::parse("https://maas.aliyuncs.com.example.org/v1").unwrap();
    assert_eq!(dashscope_limits(&unrelated, name, &Value::Null), None);
    assert_eq!(dashscope_limits(&other, name, &Value::Null), None);
    assert_eq!(dashscope_limits(&url, "another-model", &Value::Null), None);
  }

  #[tokio::test]
  async fn model_limits_come_from_the_provider_and_show_in_the_catalog() {
    use std::{io::BufRead, io::BufReader, io::Write, net::TcpListener};

    fn test_client() -> ChatClient {
      ChatClient::from_env().unwrap()
    }

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
      let (mut socket, _) = listener.accept().unwrap();
      let path = BufReader::new(socket.try_clone().unwrap())
        .lines()
        .next()
        .unwrap()
        .unwrap();
      assert_eq!(path, "GET /models HTTP/1.1");
      let body = r#"{"data":[{"id":"configured-deepseek","context_window":1048576,"max_output_tokens":393216}]}"#;
      socket
        .write_all(
          format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
          )
          .as_bytes(),
        )
        .unwrap();
      path
    });

    let mut client = test_client();
    client.deepseek_api_base = base;
    client.deepseek_api_key = "test-provider-key".into();
    client.qwen_api_key.clear();
    client.doubao_api_key.clear();
    client.deepseek_model = "configured-deepseek".into();

    assert_eq!(client.model_limits(AIModel::DeepSeek), None);
    client.warm_model_limits().await;
    assert_eq!(
      client.model_limits(AIModel::DeepSeek),
      Some(ModelLimits {
        context_window: 1_048_576,
        max_output_tokens: 393_216,
      })
    );
    let catalog = client.agent_models();
    assert_eq!(catalog[0]["context_window"], 1_048_576);
    assert_eq!(catalog[0]["max_output_tokens"], 393_216);
    server.join().unwrap();
  }

  #[tokio::test]
  async fn agent_requests_reuse_provider_config_and_preserve_tools() {
    use std::{
      io::{Read, Write},
      net::TcpListener,
    };
    for model in [AIModel::DeepSeek, AIModel::Qwen3VlPlus, AIModel::Doubao] {
      let listener = TcpListener::bind("127.0.0.1:0").unwrap();
      let base = format!("http://{}", listener.local_addr().unwrap());
      let server = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
          .set_read_timeout(Some(Duration::from_secs(5)))
          .unwrap();
        let mut request = Vec::new();
        let mut buffer = [0; 4096];
        loop {
          let size = socket.read(&mut buffer).unwrap();
          assert!(size > 0);
          request.extend_from_slice(&buffer[..size]);
          let text = String::from_utf8_lossy(&request);
          if let Some((headers, body)) = text.split_once("\r\n\r\n") {
            let length: usize = headers
              .lines()
              .find_map(|line| {
                line
                  .to_lowercase()
                  .strip_prefix("content-length: ")
                  .map(str::to_owned)
              })
              .unwrap()
              .parse()
              .unwrap();
            if body.len() >= length {
              break;
            }
          }
        }
        socket
          .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
          .unwrap();
        let request = String::from_utf8(request).unwrap();
        let (headers, body) = request.split_once("\r\n\r\n").unwrap();
        assert!(headers.starts_with("POST /chat/completions "));
        assert!(headers
          .to_lowercase()
          .contains("authorization: bearer test-provider-key"));
        serde_json::from_str::<Value>(body).unwrap()
      });
      let mut client = ChatClient::from_env().unwrap();
      client.deepseek_api_base = base.clone();
      client.qwen_api_base = base.clone();
      client.doubao_api_base = base;
      client.deepseek_api_key = "test-provider-key".into();
      client.qwen_api_key = "test-provider-key".into();
      client.doubao_api_key = "test-provider-key".into();
      client.deepseek_reasoner_model.clear();
      client.deepseek_model = "configured-deepseek".into();
      client.qwen3_vl_plus_model = "configured-qwen".into();
      client.doubao_model = "configured-doubao".into();
      let catalog = client.agent_models();
      let advertised = catalog
        .iter()
        .find(|entry| entry["id"] == model.to_str())
        .unwrap();
      assert_eq!(
        advertised["upstream_model"],
        client.agent_provider(model, false).2
      );
      assert!(!catalog
        .iter()
        .any(|entry| entry.to_string().contains("test-provider-key")));
      let input = json!({"model":model.to_str(),"messages":[{"role":"tool","tool_call_id":"call-1","content":"note"}],"tools":[{"type":"function","function":{"name":"read_note","parameters":{"type":"object"}}}],"reasoning_effort":"high","stream":true});
      let route = client.billing_route(model, true, None);
      let mut input = input;
      input["max_tokens"] = json!(2048);
      assert!(client
        .agent_completion(model, input.clone())
        .await
        .unwrap()
        .status()
        .is_success());
      let body = server.join().unwrap();
      assert_eq!(route.0, "127.0.0.1");
      assert_eq!(route.1, body["model"]);
      assert_eq!(body["max_tokens"], 2048);
      assert_eq!(body["messages"], input["messages"]);
      assert_eq!(body["tools"], input["tools"]);
      assert_eq!(
        body["model"],
        match model {
          AIModel::DeepSeek => "configured-deepseek",
          AIModel::Qwen3VlPlus => "configured-qwen",
          AIModel::Doubao => "configured-doubao",
        }
      );
      assert_eq!(body["model"], advertised["reasoning_model"]);
      assert_eq!(body["stream_options"]["include_usage"], true);
      assert!(body.get("reasoning_effort").is_none());
      if model == AIModel::Qwen3VlPlus {
        assert_eq!(body["enable_thinking"], true);
        assert_eq!(body["thinking_budget"], 16384);
      }
      assert_eq!(
        body["thinking"],
        if model == AIModel::Qwen3VlPlus {
          Value::Null
        } else {
          json!({"type":"enabled"})
        }
      );
    }
  }

  #[test]
  fn qwen_thinking_levels_set_distinct_budgets_and_can_be_disabled() {
    let mut body = json!({
      "messages": [{"role":"user","content":[{"type":"image_url","image_url":{"url":"data:image/png;base64,test"}}]}],
      "tools": [{"type":"function","function":{"name":"read_note"}}],
      "max_tokens": 8192,
      "thinking": {"type":"enabled"},
      "thinking_budget": 1,
    });
    let original = body.clone();
    for (level, budget) in [
      ("minimal", 512),
      ("low", 2048),
      ("medium", 8192),
      ("high", 16384),
      ("xhigh", 32768),
    ] {
      ChatClient::apply_qwen_thinking(&mut body, level).unwrap();
      assert_eq!(body["enable_thinking"], true);
      assert_eq!(body["thinking_budget"], budget);
      assert!(body.get("thinking").is_none());
      assert_eq!(body["messages"], original["messages"]);
      assert_eq!(body["tools"], original["tools"]);
      assert_eq!(body["max_tokens"], original["max_tokens"]);
    }
    ChatClient::apply_qwen_thinking(&mut body, "max").unwrap();
    assert_eq!(body["enable_thinking"], true);
    assert!(body.get("thinking_budget").is_none());
    ChatClient::apply_qwen_thinking(&mut body, "off").unwrap();
    assert_eq!(body["enable_thinking"], false);
    assert!(body.get("thinking_budget").is_none());
    assert!(ChatClient::apply_qwen_thinking(&mut body, "unlimited").is_err());
  }

  #[test]
  fn agent_catalog_tracks_provider_changes_reasoning_and_disabled_models() {
    let mut client = ChatClient::from_env().unwrap();
    client.deepseek_api_key = "private-deepseek-key".into();
    client.qwen_api_key = "private-qwen-key".into();
    client.doubao_api_key = "private-doubao-key".into();
    client.deepseek_api_base = "https://ark.cn-beijing.volces.com/api/v3".into();
    client.qwen_api_base = "https://dashscope.aliyuncs.com/compatible-mode/v1".into();
    client.doubao_api_base = client.deepseek_api_base.clone();
    client.deepseek_model = "configured-deepseek".into();
    client.deepseek_reasoner_model = "configured-reasoner".into();
    client.qwen3_vl_plus_model = "configured-qwen".into();
    client.doubao_model = "configured-doubao".into();
    let models = client.agent_models();
    assert_eq!(models.len(), 3);
    assert_eq!(models[0]["provider_name"], "火山引擎");
    assert_eq!(models[1]["provider_name"], "阿里云 DashScope");
    assert_eq!(models[2]["provider_name"], "火山引擎");
    assert_eq!(models[0]["reasoning_model"], "configured-reasoner");
    assert_eq!(models[0]["supports_vision"], false);
    assert_eq!(models[1]["supports_reasoning"], true);
    assert_eq!(models[2]["supports_reasoning"], true);
    assert!(!serde_json::to_string(&models).unwrap().contains("private-"));
    client.qwen3_vl_plus_model.clear();
    client.doubao_api_key.clear();
    assert_eq!(client.agent_models().len(), 1);
  }

  #[test]
  fn converted_streams_preserve_split_utf8_and_actual_usage() {
    let cases: [(&str, fn(&Bytes) -> Bytes); 2] = [
      (concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"你好\"}}],\"references\":[\"private-reference\"]}\r\n\r\n",
        "data: {\"choices\":[],\"usage\":{\"total_tokens\":17}}\n\ndata: [DONE]\n\n"
      ), ChatClient::convert_deepseek_bot_to_openai),
      (concat!(
        "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"你好\"}\n\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":12,\"output_tokens\":5}}}\n\n"
      ), ChatClient::convert_doubao_responses_to_openai),
    ];
    for (input, convert) in cases {
      // A byte per HTTP chunk forces splits inside JSON fields and Chinese characters.
      let chunks: Vec<_> = input
        .as_bytes()
        .chunks(1)
        .map(|chunk| Ok(Bytes::copy_from_slice(chunk)))
        .collect();
      let result = futures::executor::block_on(
        ChatClient::convert_stream(futures::stream::iter(chunks), convert).collect::<Vec<_>>(),
      );
      let bytes: Vec<u8> = result
        .into_iter()
        .flat_map(|chunk| chunk.unwrap().to_vec())
        .collect();
      let text = std::str::from_utf8(&bytes).unwrap();
      assert!(text.contains("你好") && text.ends_with("data: [DONE]\n\n"));
      assert!(!text.contains("private-reference"));
      assert_eq!(ChatUsage::default().push(&bytes), 17);
    }
  }
}
