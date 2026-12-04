use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize, Deserialize)]
pub struct UserImportTask {
  pub tasks: Vec<ImportTaskDetail>,
  pub has_more: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ImportTaskDetail {
  pub task_id: String,
  pub file_size: u64,
  pub created_at: i64,
  pub status: i16,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub summary: Option<ImportSummary>,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub progress: Option<NotionImportProgress>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct NotionImportProgress {
  pub prepared: u32,
  pub total: u32,
  pub last_page: String,
  #[serde(default)]
  pub current_page: String,
  pub saving: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ImportSummary {
  pub imported: u32,
  /// Source pages that were already imported into the workspace.
  #[serde(default)]
  pub skipped: u32,
  pub failed: u32,
  pub attachments: u32,
}

#[cfg(test)]
mod tests {
  use super::NotionImportProgress;
  use serde_json::json;

  #[test]
  fn notion_progress_carries_the_active_document_separately() {
    let mut progress: NotionImportProgress = serde_json::from_value(json!({
      "prepared": 1,
      "total": 3,
      "last_page": "First",
      "saving": false
    }))
    .unwrap();
    assert!(progress.current_page.is_empty());

    progress.current_page = "Second".into();
    let snapshot = serde_json::to_value(progress).unwrap();
    assert_eq!(snapshot["prepared"], 1);
    assert_eq!(snapshot["last_page"], "First");
    assert_eq!(snapshot["current_page"], "Second");
  }
}
