use super::{formats, invalid_asset, unavailable};
use crate::api::file_storage::{BlobPathV0, BlobPathV1};
use actix_web::{http::header, web, HttpRequest, HttpResponse, Scope};
use app_error::AppError;
use bytes::Bytes;
use database::file::{s3_client_impl::S3BucketStorage, BlobKey};
use futures_util::{Stream, TryStreamExt};
use reqwest::{redirect::Policy, Url};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use std::{pin::Pin, sync::Arc, time::Duration};
use tokio_util::io::ReaderStream;
use uuid::Uuid;

#[derive(Clone)]
pub(crate) struct MediaStorage {
  pub primary: Option<Arc<S3BucketStorage>>,
  pub legacy: Arc<S3BucketStorage>,
}

#[derive(Serialize, Deserialize)]
struct Source {
  backend: String,
  key: String,
  etag: String,
  size: u64,
}

pub(super) struct Asset {
  pub id: Uuid,
  pub name: String,
  pub kind: &'static str,
  pub format: String,
  pub url: String,
  pub has_audio: Option<bool>,
  source: Source,
  token: Uuid,
}

struct Object {
  body: Pin<Box<dyn Stream<Item = Result<Bytes, std::io::Error>> + Send>>,
  etag: String,
  size: u64,
  range: Option<String>,
  mime: String,
}

fn total(range: Option<&str>, size: Option<u64>) -> Result<u64, AppError> {
  match range {
    Some(r) => r.rsplit_once('/').and_then(|(_, s)| s.parse().ok()),
    None => size,
  }
  .filter(|n| *n > 0)
  .ok_or_else(invalid_asset)
}

async fn stored(
  storage: &S3BucketStorage,
  key: &str,
  range: Option<String>,
  etag: Option<String>,
) -> Result<Object, AppError> {
  let out = storage.read_object(key, range, etag).await?;
  Ok(Object {
    size: total(
      out.content_range(),
      out.content_length().and_then(|n| n.try_into().ok()),
    )?,
    range: out.content_range,
    etag: out.e_tag.ok_or_else(invalid_asset)?,
    mime: out.content_type.unwrap_or_default(),
    body: Box::pin(ReaderStream::new(out.body.into_async_read())),
  })
}

// Internet images embedded by URL aren't workspace objects. Pin DNS on each GET and
// require a strong validator so a mutable origin can't change an approved snapshot.
async fn external(url: Url, range: Option<String>, etag: Option<&str>) -> Result<Object, AppError> {
  if url.scheme() != "https"
    || url.port().is_some()
    || !url.username().is_empty()
    || url.password().is_some()
  {
    return Err(invalid_asset());
  }
  let host = url.host_str().ok_or_else(invalid_asset)?;
  let addresses: Vec<_> = tokio::net::lookup_host((host, 443))
    .await
    .map_err(|_| invalid_asset())?
    .collect();
  if addresses.is_empty()
    || !addresses
      .iter()
      .all(|a| crate::api::util::public_ip(a.ip()))
  {
    return Err(invalid_asset());
  }
  let client = reqwest::Client::builder()
    .no_proxy()
    .redirect(Policy::none())
    .resolve_to_addrs(host, &addresses)
    .timeout(Duration::from_secs(120))
    .build()
    .map_err(|_| unavailable())?;
  let mut req = client.get(url).header("Accept-Encoding", "identity");
  if let Some(tag) = etag {
    req = req.header("If-Match", tag);
  }
  if let Some(r) = range {
    req = req.header("Range", r);
  }
  let response = req.send().await.map_err(|_| invalid_asset())?;
  if !matches!(response.status().as_u16(), 200 | 206) {
    return Err(invalid_asset());
  }
  let value = |name: &str| {
    response
      .headers()
      .get(name)
      .and_then(|v| v.to_str().ok())
      .map(str::to_owned)
  };
  let range = value("content-range");
  Ok(Object {
    size: total(range.as_deref(), response.content_length())?,
    range,
    etag: value("etag").ok_or_else(invalid_asset)?,
    mime: value("content-type").unwrap_or_default(),
    body: Box::pin(response.bytes_stream().map_err(std::io::Error::other)),
  })
}

fn segment(s: &str) -> Result<String, AppError> {
  let decoded = urlencoding::decode(s).map_err(|_| invalid_asset())?;
  if matches!(decoded.as_ref(), "" | "." | "..")
    || decoded.contains(['/', '\\'])
    || decoded.chars().any(char::is_control)
  {
    return Err(invalid_asset());
  }
  Ok(decoded.into_owned())
}

fn object_key(workspace: Uuid, path: &str) -> Result<(String, String), AppError> {
  let relative = path
    .strip_prefix(&format!("/api/file_storage/{workspace}/"))
    .ok_or_else(invalid_asset)?;
  let parts = relative.split('/').collect::<Vec<_>>();
  let key: Box<dyn BlobKey + Send> = match parts.as_slice() {
    ["blob", id] => Box::new(BlobPathV0 {
      workspace_id: workspace,
      file_id: segment(id)?,
    }),
    ["v1", "blob", parent, id] => Box::new(BlobPathV1 {
      workspace_id: workspace,
      parent_dir: segment(parent)?,
      file_id: segment(id)?,
    }),
    _ => return Err(invalid_asset()),
  };
  if key.e_tag().starts_with("pn-agent-v1-") {
    return Err(invalid_asset());
  }
  Ok((key.object_key(), key.blob_metadata_key()))
}

impl MediaStorage {
  pub(super) async fn inspect(
    &self,
    workspace: Uuid,
    src: &str,
    name: &str,
    image: bool,
    budget: &mut formats::Budget,
  ) -> Result<Asset, AppError> {
    let base = std::env::var("APPFLOWY_BASE_URL")
      .ok()
      .and_then(|s| Url::parse(&s).ok())
      .ok_or_else(unavailable)?;
    let url = base.join(src).map_err(|_| invalid_asset())?;
    let prefix = Some("bytes=0-8191".to_owned());
    let (key, backend, mut obj) = if url.origin() == base.origin() {
      let (key, meta) = object_key(workspace, url.path())?;
      let metadata = self
        .legacy
        .get_blob_metadata(&workspace, &meta)
        .await
        .map_err(|_| invalid_asset())?;
      let (backend, mut obj) = if let Some(primary) = &self.primary {
        match stored(primary, &key, prefix.clone(), None).await {
          Ok(obj) => ("qiniu", obj),
          Err(err) if err.is_record_not_found() => {
            ("legacy", stored(&self.legacy, &key, prefix, None).await?)
          },
          Err(_) => return Err(invalid_asset()),
        }
      } else {
        ("legacy", stored(&self.legacy, &key, prefix, None).await?)
      };
      if obj.mime.is_empty() || obj.mime == "application/octet-stream" {
        obj.mime = metadata.file_type;
      }
      (key, backend, obj)
    } else {
      if url.path().starts_with("/api/file_storage/") {
        return Err(invalid_asset());
      }
      (
        url.to_string(),
        "external",
        external(url, prefix, None).await?,
      )
    };
    if obj.etag.is_empty() || obj.etag.starts_with("W/") {
      return Err(invalid_asset());
    }
    let mut head = Vec::with_capacity(8192);
    while head.len() < 8192 {
      let Some(chunk) = obj.body.try_next().await.map_err(|_| invalid_asset())? else {
        break;
      };
      head.extend_from_slice(&chunk[..chunk.len().min(8192 - head.len())]);
    }
    if head.is_empty() {
      return Err(invalid_asset());
    }
    let format = formats::classify(
      name,
      key.split('?').next().unwrap_or_default(),
      &obj.mime,
      &head,
    );
    let kind = formats::kind(&format);
    if image && kind != "image" {
      return Err(invalid_asset());
    }
    budget
      .add(kind, obj.size)
      .map_err(|msg| AppError::InvalidRequest(msg.into()))?;
    let token = Uuid::new_v4();
    let suffix = if kind == "text_file" { "txt" } else { &format };
    let url = base
      .join(&format!("/api/publish-assets/audit/{token}.{suffix}"))
      .map_err(|_| unavailable())?;
    Ok(Asset {
      id: Uuid::new_v4(),
      name: name.to_string(),
      kind,
      format,
      token,
      url: url.to_string(),
      has_audio: None,
      source: Source {
        backend: backend.into(),
        key,
        size: obj.size,
        etag: obj.etag,
      },
    })
  }
}

impl Asset {
  pub(super) async fn register(
    &mut self,
    pool: &PgPool,
    workspace: Uuid,
    view: Uuid,
  ) -> Result<(), AppError> {
    sqlx::query("INSERT INTO af_publish_asset(id,workspace_id,view_id,source,name,kind,format,audit_token,expires_at)
        VALUES ($1,$2,$3,$4,$5,$6,$7,$8,now()+interval '2 hours')")
      .bind(self.id).bind(workspace).bind(view).bind(sqlx::types::Json(&self.source)).bind(&self.name)
      .bind(self.kind).bind(&self.format).bind((self.kind != "other").then_some(self.token)).execute(pool).await?;
    if self.kind == "video" {
      self.has_audio = probe_audio(self.token, &self.format).await;
    }
    Ok(())
  }
}

// Probe only our version-bound reader, never arbitrary client URLs or playlist demuxers.
async fn probe_audio(token: Uuid, format: &str) -> Option<bool> {
  let demuxer = match format {
    "mp4" | "m4v" | "mov" | "3gp" => "mov",
    "mkv" | "webm" => "matroska",
    "wmv" | "asf" => "asf",
    "mpg" | "mpeg" => "mpeg",
    "avi" => "avi",
    "flv" => "flv",
    "rm" | "rmvb" => "rm",
    "ts" => "mpegts",
    _ => return None,
  };
  let port = std::env::var("APPFLOWY_APPLICATION_PORT")
    .ok()
    .and_then(|s| s.parse::<u16>().ok())
    .unwrap_or(8000);
  let url = format!("http://127.0.0.1:{port}/api/publish-assets/audit/{token}.{format}");
  let mut command = tokio::process::Command::new("ffprobe");
  command.kill_on_drop(true).args([
    "-v",
    "error",
    "-protocol_whitelist",
    "http,tcp",
    "-f",
    demuxer,
    "-show_entries",
    "stream=codec_type",
    "-of",
    "csv=p=0",
    &url,
  ]);
  let result = tokio::time::timeout(Duration::from_secs(15), command.output())
    .await
    .ok()?
    .ok()?;
  if !result.status.success() || !result.stderr.is_empty() {
    return None;
  }
  let streams = std::str::from_utf8(&result.stdout).ok()?;
  if !streams.lines().any(|s| s == "video")
    || streams
      .lines()
      .any(|s| !matches!(s, "audio" | "video" | "subtitle" | "data" | "attachment"))
  {
    return None;
  }
  Some(streams.lines().any(|s| s == "audio"))
}

pub(crate) fn asset_scope(pool: PgPool, storage: MediaStorage) -> Scope {
  web::scope("/api/publish-assets")
    .app_data(web::Data::new((pool, storage)))
    .service(
      web::resource("/audit/{file}")
        .route(web::get().to(audit))
        .route(web::head().to(audit)),
    )
    .service(
      web::resource("/public/{workspace}/{view}/{asset}")
        .route(web::get().to(public))
        .route(web::head().to(public)),
    )
}

type Row = (sqlx::types::Json<Source>, String, String);
async fn audit(
  state: web::Data<(PgPool, MediaStorage)>,
  req: HttpRequest,
  path: web::Path<String>,
) -> actix_web::Result<HttpResponse> {
  let Some((token, ext)) = path.split_once('.') else {
    return Ok(HttpResponse::NotFound().finish());
  };
  let Ok(token) = Uuid::parse_str(token) else {
    return Ok(HttpResponse::NotFound().finish());
  };
  let row = sqlx::query_as::<_, Row>(
    "SELECT source,name,format FROM af_publish_asset WHERE audit_token=$1 AND expires_at>now()
    AND CASE WHEN kind='text_file' THEN 'txt' ELSE format END=$2",
  )
  .bind(token)
  .bind(ext)
  .fetch_optional(&state.0)
  .await
  .map_err(AppError::from)?;
  if row.is_none() && ext == "jpg" {
    if let Some(app) = req.app_data::<web::Data<crate::state::AppState>>() {
      return super::links::screenshot(app, token).await;
    }
  }
  serve(&state.1, req, row).await
}

async fn public(
  state: web::Data<(PgPool, MediaStorage)>,
  req: HttpRequest,
  path: web::Path<(Uuid, Uuid, Uuid)>,
) -> actix_web::Result<HttpResponse> {
  let (workspace, view, id) = path.into_inner();
  let row = sqlx::query_as::<_,Row>("SELECT a.source,a.name,a.format FROM af_publish_asset a JOIN af_published_collab p USING (workspace_id,view_id)
    WHERE a.workspace_id=$1 AND a.view_id=$2 AND a.id=$3 AND p.unpublished_at IS NULL
    AND (p.metadata #> '{audited_assets,files}') ? a.id::text")
    .bind(workspace).bind(view).bind(id).fetch_optional(&state.0).await.map_err(AppError::from)?;
  serve(&state.1, req, row).await
}

async fn serve(
  state: &MediaStorage,
  req: HttpRequest,
  row: Option<Row>,
) -> actix_web::Result<HttpResponse> {
  let Some((sqlx::types::Json(source), name, format)) = row else {
    return Ok(HttpResponse::NotFound().finish());
  };
  let mut length = source.size;
  let range = if let Some(value) = req.headers().get(header::RANGE) {
    let Some(r) = value
      .to_str()
      .ok()
      .and_then(|s| formats::byte_range(s, source.size))
    else {
      return Ok(
        HttpResponse::RangeNotSatisfiable()
          .insert_header((header::CONTENT_RANGE, format!("bytes */{}", source.size)))
          .finish(),
      );
    };
    length = r.end() - r.start() + 1;
    Some(format!("{}-{}", r.start(), r.end()))
  } else {
    None
  };
  let get_range = range.as_ref().map(|r| format!("bytes={r}"));
  let object = match source.backend.as_str() {
    "external" => {
      external(
        Url::parse(&source.key).map_err(|_| invalid_asset())?,
        get_range,
        Some(&source.etag),
      )
      .await
    },
    "qiniu" => {
      let Some(storage) = &state.primary else {
        return Ok(HttpResponse::ServiceUnavailable().finish());
      };
      stored(storage, &source.key, get_range, Some(source.etag.clone())).await
    },
    "legacy" => {
      stored(
        &state.legacy,
        &source.key,
        get_range,
        Some(source.etag.clone()),
      )
      .await
    },
    _ => return Ok(HttpResponse::NotFound().finish()),
  };
  let Ok(obj) = object else {
    return Ok(HttpResponse::Gone().finish());
  };
  if obj.etag != source.etag
    || obj.size != source.size
    || obj.range != range.map(|r| format!("bytes {r}/{}", source.size))
  {
    return Ok(HttpResponse::Gone().finish());
  }
  let mut response = if let Some(r) = obj.range {
    let mut res = HttpResponse::PartialContent();
    res.insert_header((header::CONTENT_RANGE, r));
    res
  } else {
    HttpResponse::Ok()
  };
  let mime = formats::mime(&format);
  response
    .insert_header((header::CONTENT_TYPE, mime))
    .insert_header((header::ACCEPT_RANGES, "bytes"))
    .insert_header((header::CACHE_CONTROL, "private, no-store"))
    .insert_header(("X-Content-Type-Options", "nosniff"))
    .insert_header(("Content-Security-Policy", "sandbox; default-src 'none'"));
  if mime == "application/octet-stream" {
    response.insert_header((
      header::CONTENT_DISPOSITION,
      format!(
        "attachment; filename*=UTF-8''{}",
        urlencoding::encode(&name)
      ),
    ));
  }
  Ok(response.no_chunking(length).streaming(obj.body))
}

#[cfg(test)]
mod tests {
  use super::*;
  #[sqlx::test(migrations = false)]
  async fn public_download_is_bound_to_the_live_snapshot_and_object_version(pool: PgPool) {
    use actix_web::{App, HttpServer};
    use aws_sdk_s3::config::{Credentials, Region};
    use database::file::s3_client_impl::AwsS3BucketClientImpl;
    use std::sync::atomic::{AtomicBool, Ordering};
    sqlx::raw_sql(concat!(
      include_str!("../../../../../migrations/20261222001000_publish_assets.sql"),
      "CREATE TABLE af_published_collab(workspace_id uuid,view_id uuid,metadata jsonb,unpublished_at timestamptz);"
    )).execute(&pool).await.unwrap();
    let changed = Arc::new(AtomicBool::new(false));
    let flag = changed.clone();
    let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", socket.local_addr().unwrap());
    let server = HttpServer::new(move || {
      App::new().app_data(web::Data::from(flag.clone())).route(
        "/bucket/movie",
        web::get().to(
          |req: HttpRequest, changed: web::Data<AtomicBool>| async move {
            if req.headers().get("If-Match").and_then(|s| s.to_str().ok()) != Some("\"one\"")
              || req.headers().get("Range").and_then(|s| s.to_str().ok()) != Some("bytes=1-2")
            {
              return HttpResponse::PreconditionFailed().finish();
            }
            HttpResponse::PartialContent()
              .insert_header(("Content-Range", "bytes 1-2/4"))
              .insert_header((
                "ETag",
                if changed.load(Ordering::Relaxed) {
                  "\"two\""
                } else {
                  "\"one\""
                },
              ))
              .body("bc")
          },
        ),
      )
    })
    .workers(1)
    .listen(socket)
    .unwrap()
    .run();
    let handle = server.handle();
    tokio::spawn(server);
    let client = aws_sdk_s3::Client::from_conf(
      aws_sdk_s3::Config::builder()
        .region(Region::new("test"))
        .credentials_provider(Credentials::new("local", "local", None, None, "test"))
        .force_path_style(true)
        .endpoint_url(&url)
        .build(),
    );
    let bucket = Arc::new(S3BucketStorage::from_bucket_impl(
      AwsS3BucketClientImpl::new(client, "bucket".into(), url, None),
      pool.clone(),
    ));
    let storage = MediaStorage {
      primary: Some(bucket.clone()),
      legacy: bucket,
    };
    let (ws, view, id, token) = (
      Uuid::new_v4(),
      Uuid::new_v4(),
      Uuid::new_v4(),
      Uuid::new_v4(),
    );
    let source = Source {
      backend: "qiniu".into(),
      key: "movie".into(),
      size: 4,
      etag: "\"one\"".into(),
    };
    sqlx::query("INSERT INTO af_publish_asset(id,workspace_id,view_id,source,name,kind,format,audit_token,expires_at) VALUES($1,$2,$3,$4,'demo.mp4','video','mp4',$5,now()+interval '1 hour')")
      .bind(id).bind(ws).bind(view).bind(sqlx::types::Json(source)).bind(token).execute(&pool).await.unwrap();
    let app =
      actix_web::test::init_service(App::new().service(asset_scope(pool.clone(), storage))).await;
    let public_url = format!("/api/publish-assets/public/{ws}/{view}/{id}");
    let audit_url = format!("/api/publish-assets/audit/{token}.mp4");
    let get = |path: &str| {
      actix_web::test::TestRequest::get()
        .uri(path)
        .insert_header(("Range", "bytes=1-2"))
        .to_request()
    };
    assert_eq!(
      actix_web::test::call_service(&app, get(&public_url))
        .await
        .status(),
      404
    );
    assert_eq!(
      actix_web::test::call_service(&app, get(&audit_url))
        .await
        .status(),
      206
    );
    sqlx::query("INSERT INTO af_published_collab VALUES ($1,$2,$3,NULL)")
      .bind(ws)
      .bind(view)
      .bind(serde_json::json!({"audited_assets":{"files":{(id.to_string()):true}}}))
      .execute(&pool)
      .await
      .unwrap();
    let res = actix_web::test::call_service(&app, get(&public_url)).await;
    assert_eq!(res.status(), 206);
    assert_eq!(res.headers().get("Content-Type").unwrap(), "video/mp4");
    assert_eq!(actix_web::test::read_body(res).await.as_ref(), b"bc");
    changed.store(true, Ordering::Relaxed);
    assert_eq!(
      actix_web::test::call_service(&app, get(&public_url))
        .await
        .status(),
      410
    );
    sqlx::query("UPDATE af_published_collab SET unpublished_at=now()")
      .execute(&pool)
      .await
      .unwrap();
    sqlx::query("UPDATE af_publish_asset SET expires_at=now()")
      .execute(&pool)
      .await
      .unwrap();
    assert_eq!(
      actix_web::test::call_service(&app, get(&public_url))
        .await
        .status(),
      404
    );
    assert_eq!(
      actix_web::test::call_service(&app, get(&audit_url))
        .await
        .status(),
      404
    );
    handle.stop(false).await;
  }

  #[test]
  fn paths_are_scoped_and_decoded_once() {
    let ws = Uuid::new_v4();
    let root = format!("/api/file_storage/{ws}");
    let path = format!("{root}/v1/blob/foo%2Dbar/abc%3D.mp4");
    assert_eq!(
      object_key(ws, &path).unwrap(),
      (format!("{ws}/foo-bar/abc=.mp4"), "foo-bar_abc=.mp4".into())
    );
    assert!(object_key(Uuid::new_v4(), &path).is_err());
    for bad in [
      "blob/pn-agent-v1-x",
      "blob/%2Fsecret",
      "v1/blob/%2e%2e/x",
      "blob/abc/def",
    ] {
      assert!(object_key(ws, &format!("{root}/{bad}")).is_err());
    }
  }
}
