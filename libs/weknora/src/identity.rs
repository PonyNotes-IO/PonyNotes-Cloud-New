//! Engine sessions and management operations have separate credentials. Only
//! Cloud decides the subject, after checking the requested PonyNotes workspace.
use crate::Client;
use anyhow::{anyhow, ensure, Context, Result};
use jsonwebtoken::{encode, EncodingKey, Header};
use reqwest::{
  header::{HeaderMap, HeaderValue},
  Method, RequestBuilder,
};
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

#[derive(Deserialize)]
pub(crate) struct ExternalConfig {
  tenant_id: u64,
  chat_api_key: String,
  hmac_secret: String,
}

impl ExternalConfig {
  pub(crate) fn load() -> Result<Option<Self>> {
    let Some(path) = std::env::var_os("PONYNOTES_WEKNORA_EXTERNAL_FILE") else {
      return Ok(None);
    };
    let mut config: Self = serde_json::from_slice(&std::fs::read(path)?)
      .map_err(|_| anyhow!("invalid WeKnora external identity configuration"))?;
    config.chat_api_key = config.chat_api_key.trim().to_owned();
    ensure!(
      config.tenant_id > 0
        && config.hmac_secret.trim().len() >= 32
        && !config.chat_api_key.is_empty()
        && HeaderValue::from_str(&config.chat_api_key).is_ok(),
      "incomplete WeKnora external identity configuration"
    );
    Ok(Some(config))
  }

  fn token(&self, subject: &str) -> Result<HeaderValue> {
    let now = chrono::Utc::now().timestamp();
    let signed = encode(
      &Header::default(),
      &json!({
        "sub":subject, "tenant_id":self.tenant_id, "iat":now, "exp":now+600, "aud":"weknora"
      }),
      &EncodingKey::from_secret(self.hmac_secret.trim().as_bytes()),
    )?;
    let mut value = HeaderValue::from_str(&signed)?;
    value.set_sensitive(true);
    Ok(value)
  }
}

#[derive(Clone, Copy)]
pub enum SessionAuth<'a> {
  Legacy(&'a str),
  Private { workspace: Uuid, uid: i64 },
  Shared { workspace: Uuid, conversation: Uuid },
}

impl<'a> From<&'a str> for SessionAuth<'a> {
  fn from(token: &'a str) -> Self {
    Self::Legacy(token)
  }
}

impl SessionAuth<'_> {
  fn subject(self) -> Option<String> {
    match self {
      Self::Legacy(_) => None,
      Self::Private { workspace, uid } => Some(format!("pn:{workspace}:user:{uid}")),
      Self::Shared {
        workspace,
        conversation,
      } => Some(format!("pn:{workspace}:chat:{conversation}")),
    }
  }
}

impl Client {
  pub fn check_external_tenant(&self, tenant: &Value) -> Result<()> {
    let config = self
      .external
      .as_ref()
      .context("missing WeKnora external identity")?;
    ensure!(
      tenant == config.tenant_id || tenant.as_str() == Some(&config.tenant_id.to_string()),
      "external identity tenant mismatch"
    );
    Ok(())
  }

  pub(crate) async fn verify_external_config(&self, login: &Value) -> Result<()> {
    let Some(config) = &self.external else {
      return Ok(());
    };
    self.check_external_tenant(&login["active_tenant"]["id"])?;
    let path = format!("tenants/{}/api-principal-config", config.tenant_id);
    let policy = crate::sync::admin(self, login, &path, Method::GET, None).await?;
    ensure!(
      policy["data"]["mode"] == "signed_token" && policy["data"]["has_hmac_secret"] == true,
      "WeKnora service space requires signed_token"
    );
    // Check the chat key and signing secret without creating a session.
    let request = self
      .http
      .get(format!("{}agents/builtin-quick-answer", self.base))
      .headers(self.signed_headers(&config.chat_api_key, "pn:check")?);
    let result = Self::send_json(request, None).await?;
    ensure!(
      result["data"]["tenant_id"] == config.tenant_id,
      "WeKnora chat key tenant mismatch"
    );
    Ok(())
  }

  pub(crate) fn api_headers(&self, key: &str) -> Result<HeaderMap> {
    self.signed_headers(key, "pn:library")
  }

  fn signed_headers(&self, key: &str, subject: &str) -> Result<HeaderMap> {
    let mut headers = HeaderMap::new();
    let mut key = HeaderValue::from_str(key)?;
    key.set_sensitive(true);
    headers.insert("X-API-Key", key);
    // signed_token is tenant-wide. Background library operations use a
    // distinct service subject which never owns a user's chat.
    if let Some(config) = &self.external {
      headers.insert("X-External-User-Token", config.token(subject)?);
    }
    Ok(headers)
  }

  pub(crate) fn session_http(
    &self,
    auth: SessionAuth<'_>,
    method: Method,
    url: &str,
  ) -> Result<RequestBuilder> {
    let request = self.http.request(method, url);
    if let SessionAuth::Legacy(token) = auth {
      return Ok(request.bearer_auth(token));
    }
    let config = self
      .external
      .as_ref()
      .context("missing WeKnora external identity")?;
    let subject = auth.subject().context("missing external subject")?;
    Ok(request.headers(self.signed_headers(&config.chat_api_key, &subject)?))
  }

  pub async fn session_request(
    &self,
    auth: SessionAuth<'_>,
    path: &str,
    method: Method,
    payload: Option<&Value>,
  ) -> Result<Value> {
    let creating = path == "sessions" && method == Method::POST;
    let request = self.session_http(auth, method, &(self.base.clone() + path))?;
    let result = Self::send_json(request, payload).await?;
    if creating {
      if let Some(subject) = auth.subject() {
        let tenant = self
          .external
          .as_ref()
          .context("missing service tenant")?
          .tenant_id;
        ensure!(
          result["data"]["user_id"] == format!("api_external_user:{tenant}:{subject}")
            && result["data"]["tenant_id"] == tenant,
          "unexpected WeKnora session owner"
        );
      }
    }
    Ok(result)
  }
}
