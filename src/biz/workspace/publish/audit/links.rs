use super::{
  check_content, decide, named, unavailable, AppError, AppState, Client, LazyLock, Policy, Uuid,
  MAX_TEXT_BYTES,
};
use actix_web::HttpResponse;
use base64::{engine::general_purpose::STANDARD, Engine};
use fancy_regex::Regex;
use redis::AsyncCommands;
use reqwest::Url;
use serde::Deserialize;
use serde_json::json;
use std::{collections::BTreeSet, time::Duration};

#[derive(Default)]
pub(super) struct Links(pub(super) BTreeSet<String>);

fn unreadable() -> AppError {
  AppError::InvalidRequest("网页无法完整审核，请检查链接或移除后再发布".into())
}

#[derive(Deserialize)]
pub(super) struct DomainPolicy {
  trusted: BTreeSet<String>,
  blocked: BTreeSet<String>,
}

impl DomainPolicy {
  fn skip(&self, url: &Url) -> Result<bool, AppError> {
    let host = url.domain().ok_or_else(unreadable)?.trim_end_matches('.');
    // A block covers its descendants. Trust never extends to sibling or user subdomains.
    let mut suffix = host;
    loop {
      if self.blocked.contains(suffix) {
        return Err(AppError::InvalidRequest(format!(
          "发布审核未通过：禁止发布指向 {host} 的链接"
        )));
      }
      match suffix.split_once('.') {
        Some((_, parent)) => suffix = parent,
        None => break,
      }
    }
    Ok(self.trusted.contains(host))
  }
}

impl Links {
  pub(super) fn add(&mut self, raw: &str) -> Result<(), AppError> {
    let raw = raw.trim();
    if raw.starts_with('#') || raw.starts_with("mailto:") || raw.starts_with("ponynotes://") {
      return Ok(());
    }
    if raw.len() > 2048 || raw.contains(['\\', '\r', '\n', '\t']) {
      return Err(unreadable());
    }
    if raw.starts_with('/') && !raw.starts_with("//") {
      return Ok(());
    }
    let url = Url::parse(raw).map_err(|_| unreadable())?;
    let host = url.domain().ok_or_else(unreadable)?.trim_end_matches('.');
    if !matches!(url.scheme(), "http" | "https")
      || url.port().is_some()
      || !url.username().is_empty()
      || url.password().is_some()
      || !host.contains('.')
      || host.ends_with(".local")
      || host.ends_with(".localhost")
      || host.ends_with(".internal")
    {
      return Err(unreadable());
    }
    self.0.insert(url.into());
    if self.0.len() > 100 {
      return Err(AppError::InvalidRequest(
        "每次发布最多包含 100 个不同的网页链接".into(),
      ));
    }
    Ok(())
  }

  // The public viewer parses unformatted Markdown per operation, not per paragraph.
  pub(super) fn markdown(&mut self, text: &str) -> Result<(), AppError> {
    static LINK: LazyLock<Regex> =
      LazyLock::new(|| Regex::new(r"\[[^\]]*\]\(([^)\s]+)\)").unwrap());
    for found in LINK.captures_iter(text) {
      self.add(&found.map_err(|_| unreadable())?[1])?;
    }
    Ok(())
  }

  pub(super) fn scan(&mut self, text: &str) -> Result<(), AppError> {
    static URL: LazyLock<Regex> =
      LazyLock::new(|| Regex::new(r#"(?i)https?://[^\s<>"'`)）。，；！？]+"#).unwrap());
    for found in URL.find_iter(text) {
      let raw = found.map_err(|_| unreadable())?.as_str();
      self.add(raw.trim_end_matches(['.', ',', ';', '!', ')', ']']))?;
    }
    Ok(())
  }

  pub(super) fn skipped_hosts(&self, skipped: &BTreeSet<String>) -> BTreeSet<String> {
    self
      .0
      .iter()
      .filter(|url| skipped.contains(*url))
      .filter_map(|url| {
        Some(
          Url::parse(url)
            .ok()?
            .domain()?
            .trim_end_matches('.')
            .to_owned(),
        )
      })
      .collect()
  }

  pub(super) async fn review(
    self,
    state: &AppState,
  ) -> Result<(BTreeSet<String>, BTreeSet<String>), AppError> {
    let mut skipped = BTreeSet::new();
    let mut restricted = BTreeSet::new();
    if self.0.is_empty() {
      return Ok((skipped, restricted));
    }
    let result = check_content(&json!({"kind":"domain_policy"})).await?;
    let policy = result
      .domains
      .filter(|_| result.decision == "policy")
      .ok_or_else(unavailable)?;
    let mut pending = Vec::new();
    for raw in self.0 {
      let url = Url::parse(&raw).map_err(|_| unreadable())?;
      if policy.skip(&url)? {
        skipped.insert(raw);
      } else {
        pending.push(url);
      }
    }
    if pending.len() > 10 {
      return Err(AppError::InvalidRequest(
        "每次发布最多审核 10 个不同的非可信网页链接".into(),
      ));
    }
    for url in pending {
      let name = format!("网页链接 {}", url.host_str().ok_or_else(unreadable)?);
      match render(&url).await.map_err(|err| named(&name, err))? {
        Some(page) => review_page(state, page)
          .await
          .map_err(|err| named(&name, err))?,
        None => {
          restricted.insert(String::from(url));
        },
      }
    }
    Ok((skipped, restricted))
  }
}

#[derive(Deserialize)]
struct Page {
  text: String,
  frames: Vec<String>,
  visible_image: bool,
}

async fn render(url: &Url) -> Result<Option<Page>, AppError> {
  static CLIENT: LazyLock<Result<Client, reqwest::Error>> = LazyLock::new(|| {
    Client::builder()
      .redirect(Policy::none())
      .no_proxy()
      .timeout(Duration::from_secs(55))
      .build()
  });
  let token = std::env::var("PONYNOTES_PUBLISH_BROWSER_TOKEN")
    .ok()
    .filter(|s| !s.trim().is_empty())
    .ok_or_else(unavailable)?;
  let mut response = CLIENT
    .as_ref()
    .map_err(|_| unavailable())?
    .post("http://publish-browser:8080/render")
    .bearer_auth(token.trim())
    .json(&json!({"url":url.as_str()}))
    .send()
    .await
    .map_err(|_| unavailable())?;
  // Only the renderer can distinguish a target access barrier from an infrastructure error.
  if response.status() == reqwest::StatusCode::FAILED_DEPENDENCY {
    return Ok(None);
  }
  if response.status().is_server_error() || response.status() == reqwest::StatusCode::FORBIDDEN {
    return Err(unavailable());
  }
  if response.status() != reqwest::StatusCode::OK {
    return Err(unreadable());
  }
  let mut bytes = Vec::new();
  while let Some(chunk) = response.chunk().await.map_err(|_| unreadable())? {
    if bytes.len() + chunk.len() > 10 * 1024 * 1024 {
      return Err(unreadable());
    }
    bytes.extend_from_slice(&chunk);
  }
  serde_json::from_slice(&bytes)
    .map(Some)
    .map_err(|_| unreadable())
}

async fn review_page(state: &AppState, page: Page) -> Result<(), AppError> {
  if (page.text.trim().is_empty() && !page.visible_image)
    || page.text.len() > 3 * MAX_TEXT_BYTES
    || !(1..=8).contains(&page.frames.len())
  {
    return Err(unreadable());
  }
  let mut text = page.text.as_str();
  while !text.is_empty() {
    let mut end = text.len().min(MAX_TEXT_BYTES);
    while !text.is_char_boundary(end) {
      end -= 1;
    }
    let (part, rest) = text.split_at(end);
    if !part.trim().is_empty() {
      decide(&check_content(&json!({"kind":"webpage_text","text":part})).await?)?;
    }
    text = rest;
  }
  let base = std::env::var("APPFLOWY_BASE_URL").map_err(|_| unavailable())?;
  let mut redis = state.redis_connection_manager.clone();
  for frame in page.frames {
    let jpg = STANDARD.decode(frame).map_err(|_| unreadable())?;
    if !jpg.starts_with(&[0xff, 0xd8, 0xff]) || !jpg.ends_with(&[0xff, 0xd9]) {
      return Err(unreadable());
    }
    let token = Uuid::new_v4();
    let key = format!("publish:frame:{token}");
    let src = format!(
      "{}/api/publish-assets/audit/{token}.jpg",
      base.trim_end_matches('/')
    );
    // Short TTL also covers a cancelled job or a crashed Cloud worker.
    redis
      .set_ex::<_, _, ()>(&key, jpg, 120)
      .await
      .map_err(|_| unavailable())?;
    let result = check_content(&json!({"kind":"webpage_image","format":"jpg","url":src})).await;
    let _ = redis.del::<_, usize>(&key).await;
    decide(&result?)?;
  }
  Ok(())
}

pub(super) async fn screenshot(state: &AppState, token: Uuid) -> actix_web::Result<HttpResponse> {
  let data: Option<Vec<u8>> = state
    .redis_connection_manager
    .clone()
    .get(format!("publish:frame:{token}"))
    .await
    .map_err(|_| unavailable())?;
  Ok(match data {
    Some(bytes) => HttpResponse::Ok()
      .content_type("image/jpeg")
      .insert_header(("Cache-Control", "private, no-store"))
      .body(bytes),
    None => HttpResponse::NotFound().finish(),
  })
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn trust_is_exact_and_blocked_parents_win() {
    let mut policy = DomainPolicy {
      trusted: BTreeSet::from(["blog.csdn.net".into()]),
      blocked: BTreeSet::new(),
    };
    let target = Url::parse("https://BLOG.CSDN.NET./a").unwrap();
    assert!(policy.skip(&target).unwrap());
    for host in [
      "blog.csdn.net.example.org",
      "other.csdn.net",
      "sub.blog.csdn.net",
      "notblog.csdn.net",
    ] {
      assert!(!policy
        .skip(&Url::parse(&format!("https://{host}")).unwrap())
        .unwrap());
    }
    policy.blocked.insert("csdn.net".into());
    assert!(policy.skip(&target).is_err());
    assert!(!policy
      .skip(&Url::parse("https://notcsdn.net").unwrap())
      .unwrap());
  }

  #[test]
  fn links_keep_spa_routes_and_block_invalid_targets() {
    let mut links = Links::default();
    let text = "[新闻](https://Example.org/#/news) https://example.org/#/gallery。";
    links.markdown(text).unwrap();
    links.scan(text).unwrap();
    assert_eq!(links.0.len(), 2);
    assert!(links.0.contains("https://example.org/#/news"));
    for bad in [
      "https://127.0.0.1",
      "http://[::1]",
      "javascript:void(0)",
      "https://user@example.org",
      "//example.org",
    ] {
      assert!(links.add(bad).is_err());
    }
  }
}
