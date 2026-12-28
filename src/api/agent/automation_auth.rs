use actix_web::error;
use hmac::{Hmac, Mac};
use secrecy::{ExposeSecret, Secret};
use sha2::Sha256;

use crate::state::AppState;

pub(super) const AUTOMATION_TOKEN_PREFIX: &str = "pn-agent-auto-";

#[derive(Clone)]
pub(crate) struct AutomationSigner {
  secret: Secret<String>,
}

pub(super) fn signer(state: &AppState) -> actix_web::Result<&AutomationSigner> {
  state
    .automation_signer
    .as_ref()
    .ok_or_else(|| error::ErrorServiceUnavailable("未配置自动化任务签名密钥"))
}

impl AutomationSigner {
  pub(crate) fn from_env() -> anyhow::Result<Option<Self>> {
    let secret = std::env::var("PONYNOTES_AUTOMATION_SECRET").unwrap_or_default();
    if secret.is_empty() {
      return Ok(None);
    }
    anyhow::ensure!(
      secret.len() >= 32,
      "Automation secret must have at least 32 bytes"
    );
    Ok(Some(Self {
      secret: secret.into(),
    }))
  }

  pub(super) fn automation_token(&self, uid: i64) -> String {
    let digest = self.automation_digest(uid);
    format!("{AUTOMATION_TOKEN_PREFIX}{uid}-{digest}")
  }

  pub(super) fn automation_uid(&self, token: &str) -> Option<i64> {
    let rest = token.strip_prefix(AUTOMATION_TOKEN_PREFIX)?;
    let (uid, digest) = rest.split_once('-')?;
    let uid: i64 = uid.parse().ok()?;
    (self.automation_digest(uid) == digest).then_some(uid)
  }

  fn automation_digest(&self, uid: i64) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(self.secret.expose_secret().as_bytes())
      .expect("HMAC accepts arbitrary-length keys");
    mac.update(b"ponynotes-automation-v1\0");
    mac.update(uid.to_string().as_bytes());
    mac
      .finalize()
      .into_bytes()
      .iter()
      .take(16)
      .map(|byte| format!("{byte:02x}"))
      .collect()
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn automation_tokens_bind_the_user_and_signer() {
    let signer = AutomationSigner {
      secret: "a".repeat(32).into(),
    };
    let other = AutomationSigner {
      secret: "b".repeat(32).into(),
    };
    let token = signer.automation_token(42);
    assert_eq!(signer.automation_uid(&token), Some(42));
    assert_eq!(signer.automation_uid(&token.replace("-42-", "-43-")), None);
    assert_eq!(other.automation_uid(&token), None);
  }
}
