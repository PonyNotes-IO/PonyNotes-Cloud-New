//! Optional Green MultiModalGuard. Never use chat provider credentials or a client supplied endpoint.
use super::{Decision, Reject};
use chrono::Utc;
use hmac::{Hmac, Mac};
use reqwest::{redirect::Policy, Client};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{env, sync::LazyLock, time::Duration};
use uuid::Uuid;

static HTTP: LazyLock<Result<Client, reqwest::Error>> = LazyLock::new(|| {
  Client::builder()
    .redirect(Policy::none())
    .timeout(Duration::from_secs(6))
    .build()
});

fn verdict(body: &Value) -> Decision {
  if body["Code"] != 200 && body["Code"] != "200" {
    return Err(Reject::Unavailable);
  }
  match body.pointer("/Data/Suggestion").and_then(Value::as_str) {
    Some("pass") => Ok(()),
    Some("block" | "review" | "rewrite" | "mask" | "watch") => Err(Reject::Risk("aliyun")),
    _ => Err(Reject::Unavailable),
  }
}

pub(super) async fn check(content: &str, output: bool, image: bool) -> Decision {
  let config = |name| {
    env::var(name)
      .ok()
      .filter(|s| !s.trim().is_empty())
      .ok_or(Reject::Unavailable)
  };
  let id = config("PONYNOTES_GUARD_ACCESS_KEY_ID")?;
  let secret = config("PONYNOTES_GUARD_ACCESS_KEY_SECRET")?;
  let service = config(if image {
    "PONYNOTES_GUARD_IMAGE_SERVICE"
  } else if output {
    "PONYNOTES_GUARD_OUTPUT_SERVICE"
  } else {
    "PONYNOTES_GUARD_INPUT_SERVICE"
  })?;
  let host = match env::var("PONYNOTES_GUARD_REGION").as_deref() {
    Ok("cn-shanghai") => "green-cip.cn-shanghai.aliyuncs.com",
    Ok("cn-shenzhen") => "green-cip.cn-shenzhen.aliyuncs.com",
    Ok("cn-beijing") => "green-cip.cn-beijing.aliyuncs.com",
    Ok("cn-hangzhou") => "green-cip.cn-hangzhou.aliyuncs.com",
    _ => return Err(Reject::Unavailable),
  };
  let params = if image {
    if !content.starts_with("https://") {
      return Err(Reject::Unsupported);
    }
    json!({"imageUrls":[content]})
  } else {
    json!({"content":content})
  }
  .to_string();
  let http = HTTP.as_ref().map_err(|_| Reject::Unavailable)?;
  let mut request = http
    .post(format!("https://{host}/"))
    .form(&[
      ("Service", service.as_str()),
      ("ServiceParameters", params.as_str()),
    ])
    .build()
    .map_err(|_| Reject::Unavailable)?;
  let payload = request
    .body()
    .and_then(|b| b.as_bytes())
    .ok_or(Reject::Unavailable)?;
  let digest = format!("{:x}", Sha256::digest(payload));
  let date = Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
  let nonce = Uuid::new_v4().to_string();
  // ACS3 canonical headers must be sorted and describe exactly the bytes sent.
  let fields = [
    ("content-type", "application/x-www-form-urlencoded"),
    ("host", host),
    ("x-acs-action", "MultiModalGuard"),
    ("x-acs-content-sha256", &digest),
    ("x-acs-date", &date),
    ("x-acs-signature-nonce", &nonce),
    ("x-acs-version", "2022-03-02"),
  ];
  let names = fields.iter().map(|(k, _)| *k).collect::<Vec<_>>().join(";");
  let mut canonical = String::from("POST\n/\n\n");
  for (name, value) in fields {
    canonical.push_str(&format!("{name}:{value}\n"));
    request
      .headers_mut()
      .insert(name, value.parse().map_err(|_| Reject::Unavailable)?);
  }
  canonical.push_str(&format!("\n{names}\n{digest}"));
  let sign = format!(
    "ACS3-HMAC-SHA256\n{:x}",
    Sha256::digest(canonical.as_bytes())
  );
  let mut mac =
    Hmac::<Sha256>::new_from_slice(secret.as_bytes()).map_err(|_| Reject::Unavailable)?;
  mac.update(sign.as_bytes());
  let signature = format!("{:x}", mac.finalize().into_bytes());
  let auth =
    format!("ACS3-HMAC-SHA256 Credential={id},SignedHeaders={names},Signature={signature}");
  let mut header =
    reqwest::header::HeaderValue::from_str(&auth).map_err(|_| Reject::Unavailable)?;
  header.set_sensitive(true);
  request.headers_mut().insert("authorization", header);
  let mut response = http
    .execute(request)
    .await
    .map_err(|_| Reject::Unavailable)?;
  if !response.status().is_success() {
    return Err(Reject::Unavailable);
  }
  let mut data = Vec::new();
  while let Some(bytes) = response.chunk().await.map_err(|_| Reject::Unavailable)? {
    if data.len() + bytes.len() > 256 * 1024 {
      return Err(Reject::Unavailable);
    }
    data.extend_from_slice(&bytes);
  }
  verdict(&serde_json::from_slice(&data).map_err(|_| Reject::Unavailable)?)
}
