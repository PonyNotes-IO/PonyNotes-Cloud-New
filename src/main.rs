use appflowy_cloud::application::{init_state, Application};
use appflowy_cloud::config::config::get_configuration;
use appflowy_cloud::telemetry::init_subscriber;

#[actix_web::main]
async fn main() -> anyhow::Result<()> {
  let level = std::env::var("RUST_LOG").unwrap_or("info".to_string());
  println!("AppFlowy Cloud with RUST_LOG={}", level);

  // Load environment variables from .env file
  dotenvy::dotenv().ok();
  if std::env::args().nth(1).as_deref() == Some("--configure-weknora-media-models") {
    anyhow::ensure!(
      ponynotes_weknora::enabled(),
      "WeKnora integration is disabled"
    );
    return ponynotes_weknora::configure_builtin_media(&ponynotes_weknora::Client::from_env()?)
      .await;
  }

  let conf =
    get_configuration().map_err(|e| anyhow::anyhow!("Failed to read configuration: {}", e))?;

  init_subscriber(&conf.app_env);

  let state = init_state(&conf)
    .await
    .map_err(|e| anyhow::anyhow!("Failed to initialize application state: {}", e))?;
  let application = Application::build(conf, state).await?;
  application.run_until_stopped().await?;

  Ok(())
}
