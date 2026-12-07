use super::publish::PublishedCollabStore;
use crate::api::metrics::AppFlowyWebMetrics;
use crate::biz::chat::ops::create_chat;
use crate::biz::collab::database::{
  resolve_dependencies_when_create_database_linked_view, LinkedViewDependencies,
};
use crate::biz::collab::folder_view::{
  check_if_space_is_private, check_if_view_is_private, check_if_view_is_space, get_prev_view_id,
  get_space_view_for_current_view, parse_extra_field_as_json, to_dto_view_icon, to_dto_view_layout,
  to_folder_view_icon, to_folder_view_layout, to_space_permission,
};
use crate::biz::collab::ops::get_latest_workspace_database;
use crate::biz::collab::utils::{
  batch_get_latest_collab_encoded, collab_to_doc_state, get_latest_collab,
  get_latest_collab_database_body, DUMMY_UID,
};
use crate::state::AppState;
use anyhow::anyhow;
use app_error::AppError;
use appflowy_collaborate::ws2::{CollabUpdatePublisher, WorkspaceCollabInstanceCache};
use chrono::DateTime;
use collab::core::collab::{default_client_id, Collab, CollabOptions};
use collab::core::origin::CollabClient;
use collab::preclude::ReadTxn;
use collab_database::database::{
  gen_database_group_id, gen_database_id, gen_field_id, gen_row_id, Database, DatabaseContext,
};
use collab_database::database_trait::NoPersistenceDatabaseCollabService;
use collab_database::entity::{CreateDatabaseParams, CreateViewParams, EncodedDatabase, FieldType};
use collab_database::fields::select_type_option::{
  SelectOption, SelectOptionColor, SelectOptionIds, SingleSelectTypeOption,
};
use collab_database::fields::{
  default_field_settings_by_layout_map, default_field_settings_for_fields, Field,
};
use collab_database::rows::{new_cell_builder, CreateRowParams};
use collab_database::template::entity::CELL_DATA;
use collab_database::views::{
  BoardLayoutSetting, CalendarLayoutSetting, DatabaseLayout, Group, GroupSetting, GroupSettingMap,
  LayoutSetting, LayoutSettings,
};
use collab_database::workspace_database::WorkspaceDatabase;
use collab_database::{database::DatabaseBody, rows::RowId};
use collab_document::document::{Document, DocumentBody};
use collab_document::document_data::default_document_data;
use collab_entity::{CollabType, EncodedCollab};
use collab_folder::hierarchy_builder::NestedChildViewBuilder;
use collab_folder::{timestamp, CollabOrigin, Folder, FolderBody, SectionItem, SpaceInfo, View};
use collab_rt_entity::user::RealtimeUser;
use database::collab::{
  select_collab_meta_from_af_collab, select_workspace_database_oid, CollabStore, GetCollabOrigin,
};
use database::publish::select_published_view_ids_for_workspace;
use database::user::{select_uuid_from_uid, select_web_user_from_uid};
use database::workspace::{
  select_workspace_member_uuid_exclude_guest, select_workspace_mentionable_members_or_guests,
  upsert_page_mention,
};
use database_entity::dto::{
  AFRole, CollabParams, MentionablePerson, MentionablePersonWithAccess, PageMentionUpdate,
  PublishCollabItem, PublishCollabMetadata, QueryCollab, QueryCollabResult,
};
use fancy_regex::Regex;
use itertools::Itertools;
use rayon::iter::{IntoParallelIterator, ParallelIterator};
use serde_json::json;
use shared_entity::dto::chat_dto::CreateChatParams;
use shared_entity::dto::publish_dto::{PublishDatabaseData, PublishViewInfo, PublishViewMetaData};
use shared_entity::dto::workspace_dto::{
  FolderView, Page, PageCollab, PageCollabData, Space, SpacePermission, ViewIcon, ViewLayout,
};
use sqlx::PgPool;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};
use tokio::time::timeout_at;
use tracing::instrument;
use uuid::Uuid;
use workspace_template::document::parser::{JsonToDocumentParser, SerdeBlock};
use yrs::block::ClientID;

#[allow(clippy::too_many_arguments)]
pub async fn update_space(
  state: &AppState,
  user: RealtimeUser,
  workspace_id: Uuid,
  view_id: &str,
  space_permission: &SpacePermission,
  name: &str,
  space_icon: &str,
  space_icon_color: &str,
) -> Result<(), AppError> {
  let mut folder = state.ws_server.get_folder(workspace_id).await?;
  let folder_update = update_space_properties(
    view_id,
    &mut folder,
    space_permission,
    name,
    space_icon,
    space_icon_color,
    user.uid,
  )
  .await?;
  update_workspace_folder_data(
    &state.metrics.appflowy_web_metrics,
    &state.ws_server,
    user,
    workspace_id,
    folder_update,
  )
  .await?;
  Ok(())
}

#[allow(clippy::too_many_arguments)]
pub async fn create_space(
  state: &AppState,
  user: RealtimeUser,
  workspace_id: Uuid,
  space_permission: &SpacePermission,
  name: &str,
  space_icon: &str,
  space_color: &str,
  view_id_override: Option<Uuid>,
) -> Result<Space, AppError> {
  let view_id = view_id_override.unwrap_or(Uuid::new_v4());
  let client_id = default_client_id();
  let default_document_collab_params =
    prepare_default_document_collab_param(client_id, view_id).await?;
  let mut folder = state.ws_server.get_folder(workspace_id).await?;
  let folder_update = add_new_space_to_folder(
    user.uid,
    &workspace_id,
    &view_id,
    &mut folder,
    space_permission,
    name,
    space_icon,
    space_color,
  )
  .await?;
  let mut transaction = state.pg_pool.begin().await?;
  let start = Instant::now();
  let action = format!("Create new space: {}", view_id);
  state
    .collab_storage
    .upsert_new_collab_with_transaction(
      workspace_id,
      &user.uid,
      default_document_collab_params,
      &mut transaction,
      &action,
    )
    .await?;
  update_workspace_folder_data(
    &state.metrics.appflowy_web_metrics,
    &state.ws_server,
    user,
    workspace_id,
    folder_update,
  )
  .await?;
  transaction.commit().await?;
  state.metrics.collab_metrics.observe_pg_tx(start.elapsed());
  Ok(Space { view_id })
}

// Different from create page as this function does not create an associated collab
#[allow(clippy::too_many_arguments)]
pub async fn create_folder_view(
  state: &AppState,
  user: RealtimeUser,
  workspace_id: Uuid,
  parent_view_id: &Uuid,
  view_layout: ViewLayout,
  name: Option<&str>,
  view_id: Option<Uuid>,
  database_id: Option<Uuid>,
) -> Result<Page, AppError> {
  let view_id = view_id.unwrap_or_else(Uuid::new_v4);
  let collab_origin = GetCollabOrigin::User { uid: user.uid };
  let mut folder = state.ws_server.get_folder(workspace_id).await?;
  let folder_update = add_new_view_to_folder(
    user.uid,
    parent_view_id,
    &view_id,
    &mut folder,
    name,
    to_folder_view_layout(view_layout),
  )
  .await?;
  let (workspace_database_id, workspace_database_update) = if let Some(database_id) = database_id {
    let (workspace_database_id, mut workspace_database) = get_latest_workspace_database(
      &state.collab_storage,
      &state.pg_pool,
      collab_origin,
      workspace_id,
    )
    .await?;
    let workspace_database_update = add_new_database_view_for_workspace_database(
      &mut workspace_database,
      &database_id.to_string(),
      &view_id,
    )
    .await?;
    (Some(workspace_database_id), Some(workspace_database_update))
  } else {
    (None, None)
  };

  update_workspace_folder_data(
    &state.metrics.appflowy_web_metrics,
    &state.ws_server,
    user.clone(),
    workspace_id,
    folder_update,
  )
  .await?;

  if let (Some(workspace_database_id), Some(workspace_database_update)) =
    (workspace_database_id, workspace_database_update)
  {
    update_workspace_database_data(
      &state.metrics.appflowy_web_metrics,
      &state.ws_server,
      user,
      workspace_id,
      workspace_database_id,
      workspace_database_update,
    )
    .await?;
  }
  Ok(Page { view_id })
}

#[allow(clippy::too_many_arguments)]
pub async fn create_page(
  state: &AppState,
  user: RealtimeUser,
  workspace_id: Uuid,
  parent_view_id: &Uuid,
  view_layout: &ViewLayout,
  name: Option<&str>,
  page_data: Option<&serde_json::Value>,
  view_id: Option<Uuid>,
  collab_id: Option<Uuid>,
) -> Result<Page, AppError> {
  match view_layout {
    ViewLayout::Document => {
      create_document_page(
        state,
        user,
        workspace_id,
        parent_view_id,
        name,
        page_data,
        view_id,
        collab_id,
      )
      .await
    },
    //TODO: allow view id and database id to be overriden
    ViewLayout::Grid => create_grid_page(state, user, workspace_id, parent_view_id, name).await,
    ViewLayout::Calendar => {
      create_calendar_page(state, user, workspace_id, parent_view_id, name).await
    },
    ViewLayout::Board => create_board_page(state, user, workspace_id, parent_view_id, name).await,
    ViewLayout::Chat => create_chat_page(state, user, workspace_id, parent_view_id, name).await,
  }
}

async fn prepare_document_collab_param_with_initial_data(
  client_id: ClientID,
  page_data: serde_json::Value,
  collab_id: Uuid,
) -> Result<CollabParams, AppError> {
  let params = tokio::task::spawn_blocking(move || {
    let options = CollabOptions::new(collab_id.to_string(), client_id);
    let collab = Collab::new_with_options(CollabOrigin::Empty, options)
      .map_err(|e| AppError::Internal(e.into()))?;
    let document_data = JsonToDocumentParser::json_to_document(page_data)?;
    let document = Document::create_with_data(collab, document_data)
      .map_err(|err| AppError::InvalidPageData(err.to_string()))?;
    let encoded_collab_v1 = document
      .encode_collab()
      .map_err(|err| {
        AppError::Internal(anyhow!(
          "Failed to encode document with initial data: {}",
          err
        ))
      })?
      .encode_to_bytes()?;
    Ok::<_, AppError>(CollabParams {
      object_id: collab_id,
      encoded_collab_v1: encoded_collab_v1.into(),
      collab_type: CollabType::Document,
      updated_at: None,
    })
  })
  .await??;
  Ok(params)
}

async fn prepare_default_document_collab_param(
  client_id: ClientID,
  collab_id: Uuid,
) -> Result<CollabParams, AppError> {
  let params = tokio::task::spawn_blocking(move || {
    let object_id = collab_id.to_string();
    let document_data = default_document_data(&object_id);
    let document = Document::create(&object_id, document_data, client_id)
      .map_err(|err| AppError::Internal(anyhow!("Failed to create default document: {}", err)))?;
    let encoded_collab_v1 = document
      .encode_collab()
      .map_err(|err| AppError::Internal(anyhow!("Failed to encode default document: {}", err)))?
      .encode_to_bytes()?;
    Ok::<_, AppError>(CollabParams {
      object_id: collab_id,
      encoded_collab_v1: encoded_collab_v1.into(),
      collab_type: CollabType::Document,
      updated_at: None,
    })
  })
  .await??;
  Ok(params)
}

pub async fn create_orphaned_view(
  uid: i64,
  pg_pool: &PgPool,
  collab_storage: &Arc<dyn CollabStore>,
  workspace_id: Uuid,
  document_id: Uuid,
) -> Result<(), AppError> {
  let default_document_collab_params =
    prepare_default_document_collab_param(default_client_id(), document_id).await?;
  let mut transaction = pg_pool.begin().await?;
  let action = format!("Create new orphaned view: {}", document_id);
  collab_storage
    .upsert_new_collab_with_transaction(
      workspace_id,
      &uid,
      default_document_collab_params,
      &mut transaction,
      &action,
    )
    .await?;
  transaction.commit().await?;
  Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn prepare_new_encoded_database(
  view_id: &Uuid,
  database_id: &Uuid,
  name: &str,
  fields: Vec<Field>,
  rows: Vec<CreateRowParams>,
  database_layout: DatabaseLayout,
  layout_setting: Option<LayoutSetting>,
  group_settings: Vec<GroupSettingMap>,
) -> Result<EncodedDatabase, AppError> {
  let timestamp = collab_database::database::timestamp();
  let service = Arc::new(NoPersistenceDatabaseCollabService::new(default_client_id()));
  let context = DatabaseContext::new(service.clone(), service);
  let field_settings = default_field_settings_for_fields(&fields, database_layout);
  let mut layout_settings = LayoutSettings::default();
  if let Some(layout_setting) = layout_setting {
    layout_settings.insert(database_layout, layout_setting);
  }
  let params = CreateDatabaseParams {
    database_id: database_id.to_string(),
    fields,
    rows,
    views: vec![CreateViewParams {
      database_id: database_id.to_string(),
      view_id: view_id.to_string(),
      name: name.to_string(),
      layout: database_layout,
      layout_settings,
      filters: vec![],
      group_settings,
      sorts: vec![],
      field_settings,
      created_at: timestamp,
      modified_at: timestamp,
      ..Default::default()
    }],
  };
  let database = Database::create_with_view(params, context)
    .await
    .map_err(|err| AppError::Internal(anyhow!("Failed to create database with view: {}", err)))?;
  database
    .encode_database_collabs()
    .await
    .map_err(|err| AppError::Internal(anyhow!("Failed to encode database: {}", err)))
}

async fn prepare_default_calendar_encoded_database(
  view_id: &Uuid,
  database_id: &Uuid,
  name: &str,
) -> Result<EncodedDatabase, AppError> {
  let text_field = Field::from_field_type("Title", FieldType::RichText, true);
  let date_field = Field::from_field_type("Date", FieldType::DateTime, false);
  let date_field_id = date_field.id.clone();
  let multi_select_field = Field::from_field_type("Tags", FieldType::MultiSelect, false);
  let fields = vec![text_field, date_field, multi_select_field];
  let layout_setting = CalendarLayoutSetting::new(date_field_id);

  prepare_new_encoded_database(
    view_id,
    database_id,
    name,
    fields,
    vec![],
    DatabaseLayout::Calendar,
    Some(layout_setting.into()),
    vec![],
  )
  .await
}

async fn prepare_default_grid_encoded_database(
  view_id: &Uuid,
  database_id: &Uuid,
  name: &str,
) -> Result<EncodedDatabase, AppError> {
  let text_field = Field::from_field_type("Name", FieldType::RichText, true);
  let single_select_field = Field::from_field_type("Type", FieldType::SingleSelect, false);
  let checkbox_field = Field::from_field_type("Done", FieldType::Checkbox, false);
  let fields = vec![text_field, single_select_field, checkbox_field];
  let rows = (0..3)
    .map(|_| CreateRowParams::new(gen_row_id(), database_id.to_string()))
    .collect();

  prepare_new_encoded_database(
    view_id,
    database_id,
    name,
    fields,
    rows,
    DatabaseLayout::Grid,
    None,
    vec![],
  )
  .await
}

async fn prepare_default_board_encoded_database(
  view_id: &Uuid,
  database_id: &Uuid,
  name: &str,
) -> Result<EncodedDatabase, AppError> {
  let card_title_field = Field::from_field_type("Description", FieldType::RichText, true);
  let text_field_id = card_title_field.id.clone();

  let to_do_option = SelectOption::with_color("To Do", SelectOptionColor::Purple);
  let doing_option = SelectOption::with_color("Doing", SelectOptionColor::Orange);
  let done_option = SelectOption::with_color("Done", SelectOptionColor::Yellow);
  let default_option_id = to_do_option.id.clone();
  let options = vec![to_do_option, doing_option, done_option];
  let card_status_option_ids: Vec<String> =
    options.iter().map(|option| option.id.clone()).collect();
  let mut card_status_options = SingleSelectTypeOption::default();
  card_status_options.options.extend(options);
  let mut card_status_field = Field::new(
    gen_field_id(),
    "Status".to_string(),
    FieldType::SingleSelect.into(),
    false,
  );
  card_status_field.type_options.insert(
    FieldType::SingleSelect.to_string(),
    card_status_options.into(),
  );

  let card_status_field_id = card_status_field.id.clone();
  let card_status_field_type = card_status_field.field_type;
  let mut group_ids = vec![card_status_field_id.clone()];
  group_ids.extend(card_status_option_ids);
  let groups = group_ids.iter().map(|id| Group::new(id.clone())).collect();
  let group_settings: Vec<GroupSettingMap> = vec![GroupSetting {
    id: gen_database_group_id(),
    field_id: card_status_field_id.clone(),
    field_type: card_status_field_type,
    groups,
    content: Default::default(),
  }
  .into()];

  let mut rows = vec![];
  let card_status_select_option_ids = SelectOptionIds::from(vec![default_option_id.clone()]);
  for i in 0..3 {
    let card_status_cell_data = card_status_select_option_ids.to_cell(FieldType::SingleSelect);
    let mut description_cell = new_cell_builder(FieldType::RichText);
    let description_text = format!("Card {}", i + 1);
    description_cell.insert(CELL_DATA.into(), description_text.into());
    let mut row = CreateRowParams::new(gen_row_id(), database_id.to_string());
    row
      .cells
      .insert(card_status_field_id.clone(), card_status_cell_data);
    row.cells.insert(text_field_id.clone(), description_cell);
    rows.push(row);
  }
  let fields = vec![card_title_field, card_status_field];
  let layout_setting = BoardLayoutSetting {
    hide_ungrouped_column: true,
    collapse_hidden_groups: true,
  };

  prepare_new_encoded_database(
    view_id,
    database_id,
    name,
    fields,
    rows,
    DatabaseLayout::Board,
    Some(layout_setting.into()),
    group_settings,
  )
  .await
}

pub async fn append_block_at_the_end_of_page(
  state: &AppState,
  user: RealtimeUser,
  workspace_id: Uuid,
  view_id: &str,
  serde_blocks: &[SerdeBlock],
) -> Result<(), AppError> {
  let oid = Uuid::parse_str(view_id)?;
  let update = append_block_to_document_collab(
    user.uid,
    &state.collab_storage,
    workspace_id,
    oid,
    serde_blocks,
  )
  .await?;
  update_page_collab_data(state, user, workspace_id, oid, CollabType::Document, update).await
}

async fn append_block_to_document_collab(
  uid: i64,
  collab_storage: &Arc<dyn CollabStore>,
  workspace_id: Uuid,
  oid: Uuid,
  serde_blocks: &[SerdeBlock],
) -> Result<Vec<u8>, AppError> {
  let mut collab = get_latest_collab(
    collab_storage,
    GetCollabOrigin::User { uid },
    workspace_id,
    oid,
    CollabType::Document,
    default_client_id(),
  )
  .await?;

  let document_body = DocumentBody::from_collab(&collab)
    .ok_or_else(|| AppError::Internal(anyhow::anyhow!("invalid document collab")))?;
  let document_data = {
    let txn = collab.transact();
    document_body
      .get_document_data(&txn)
      .map_err(|err| AppError::Internal(anyhow::anyhow!(err.to_string())))
  }?;
  let page_id = document_data.page_id.clone();
  let page_id_children_id = document_data
    .blocks
    .get(&page_id)
    .map(|block| block.children.clone());
  let mut prev_id = page_id_children_id
    .and_then(|children_id| document_data.meta.children_map.get(&children_id))
    .and_then(|child_ids| child_ids.last().cloned());

  let update = {
    let mut txn = collab.transact_mut();
    for serde_block in serde_blocks {
      let (block_index_map, text_map) =
        JsonToDocumentParser::generate_blocks(serde_block, None, page_id.clone());

      for (block_id, block) in block_index_map.iter() {
        document_body
          .insert_block(&mut txn, block.clone(), prev_id.clone())
          .map_err(|err| AppError::InvalidBlock(err.to_string()))?;
        prev_id = Some(block_id.clone());
      }

      for (text_id, text) in text_map.iter() {
        let delta = serde_json::from_str(text).unwrap_or_else(|_| vec![]);
        document_body
          .text_operation
          .apply_delta(&mut txn, text_id, delta);
      }
    }
    txn.encode_update_v1()
  };
  Ok(update)
}

#[allow(clippy::too_many_arguments)]
async fn add_new_space_to_folder(
  uid: i64,
  workspace_id: &Uuid,
  view_id: &Uuid,
  folder: &mut Folder,
  space_permission: &SpacePermission,
  name: &str,
  space_icon: &str,
  space_icon_color: &str,
) -> Result<Vec<u8>, AppError> {
  let encoded_update = {
    let view = NestedChildViewBuilder::new(uid, workspace_id.to_string())
      .with_view_id(view_id)
      .with_name(name)
      .with_extra(|builder| {
        builder
          .with_space_info(SpaceInfo {
            space_icon: Some(space_icon.to_string()),
            space_icon_color: Some(space_icon_color.to_string()),
            space_permission: to_space_permission(space_permission),
            ..Default::default()
          })
          .build()
      })
      .build()
      .view;
    let mut txn = folder.collab.transact_mut();
    folder.body.views.insert(&mut txn, view, None, uid);
    if *space_permission == SpacePermission::Private {
      folder.body.views.update_view(
        &mut txn,
        &view_id.to_string(),
        |update| update.set_private(true).done(),
        uid,
      );
    }
    txn.encode_update_v1()
  };
  Ok(encoded_update)
}

async fn update_space_properties(
  view_id: &str,
  folder: &mut Folder,
  space_permission: &SpacePermission,
  name: &str,
  space_icon: &str,
  space_icon_color: &str,
  uid: i64,
) -> Result<Vec<u8>, AppError> {
  let encoded_update = {
    let mut txn = folder.collab.transact_mut();
    folder.body.views.update_view(
      &mut txn,
      view_id,
      |update| {
        let extra = json!({
          "is_space": true,
          "space_permission": to_space_permission(space_permission) as u8,
          "space_created_at": timestamp(),
          "space_icon": space_icon,
          "space_icon_color": space_icon_color,
        })
        .to_string();
        let is_private = *space_permission == SpacePermission::Private;
        update
          .set_name(name)
          .set_extra(&extra)
          .set_private(is_private)
          .done()
      },
      uid,
    );
    txn.encode_update_v1()
  };
  Ok(encoded_update)
}

async fn add_new_database_view_for_workspace_database(
  workspace_database: &mut WorkspaceDatabase,
  database_id: &str,
  view_id: &Uuid,
) -> Result<Vec<u8>, AppError> {
  let encoded_update = {
    let mut txn = workspace_database.collab.transact_mut();
    workspace_database
      .body
      .update_database(&mut txn, database_id, |record| {
        // Check if the view is already linked to the database.
        if !record.linked_views.contains(&view_id.to_string()) {
          record.linked_views.push(view_id.to_string());
        }
      });
    txn.encode_update_v1()
  };
  Ok(encoded_update)
}

async fn add_new_database_to_workspace(
  workspace_database: &mut WorkspaceDatabase,
  database_id: &Uuid,
  view_id: &Uuid,
) -> Result<Vec<u8>, AppError> {
  let encoded_updates = {
    let mut txn = workspace_database.collab.transact_mut();
    workspace_database.body.add_database(
      &mut txn,
      &database_id.to_string(),
      vec![view_id.to_string()],
    );
    txn.encode_update_v1()
  };
  Ok(encoded_updates)
}

pub async fn update_current_view(
  uid: i64,
  view_id: &str,
  folder: &mut Folder,
) -> Result<Vec<u8>, AppError> {
  let encoded_update = {
    let mut txn = folder.collab.transact_mut();
    folder
      .body
      .set_current_view(&mut txn, view_id.to_string(), uid);
    txn.encode_update_v1()
  };
  Ok(encoded_update)
}

async fn add_new_view_to_folder(
  uid: i64,
  parent_view_id: &Uuid,
  view_id: &Uuid,
  folder: &mut Folder,
  name: Option<&str>,
  layout: collab_folder::ViewLayout,
) -> Result<Vec<u8>, AppError> {
  let encoded_update = {
    let view = NestedChildViewBuilder::new(uid, parent_view_id.to_string())
      .with_view_id(view_id)
      .with_name(name.unwrap_or_default())
      .with_layout(layout)
      .build()
      .view;
    let mut txn = folder.collab.transact_mut();
    folder.body.views.insert(&mut txn, view, None, uid);

    txn.encode_update_v1()
  };
  Ok(encoded_update)
}

async fn update_favorite_view(
  view_id: &str,
  folder: &mut Folder,
  is_favorite: bool,
  is_pinned: bool,
  uid: i64,
) -> Result<Vec<u8>, AppError> {
  let existing_extra: Option<serde_json::Value> = folder
    .get_view(view_id, uid)
    .ok_or_else(|| {
      AppError::Internal(anyhow::anyhow!(
        "Failed to find view with id {} in folder",
        view_id
      ))
    })?
    .extra
    .as_ref()
    .map(|extra| serde_json::from_str(extra))
    .transpose()?;
  let extra = if let Some(mut existing_extra) = existing_extra {
    existing_extra["is_pinned"] = serde_json::Value::Bool(is_pinned);
    existing_extra.to_string()
  } else {
    json!({"is_pinned": is_pinned}).to_string().to_string()
  };

  let encoded_update = {
    let mut txn = folder.collab.transact_mut();
    // When adding to favorites: set is_favorite = true AND add to section
    // When removing from favorites: only remove from section, do NOT set is_favorite = false
    // This preserves the favorite status for trash restore
    if let Some(op) = folder
      .body
      .section
      .section_op(&txn, collab_folder::Section::Favorite, uid)
    {
      if is_favorite {
        op.add_sections_item(&mut txn, vec![SectionItem::new(view_id.to_string())]);
      } else {
        op.delete_section_items_with_txn(&mut txn, vec![view_id.to_string()]);
      }
    }
    // Update is_favorite only when adding to favorites (not when removing)
    if is_favorite {
      folder.body.views.update_view(
        &mut txn,
        view_id,
        |update| update.set_favorite(true).set_extra(extra).done(),
        uid,
      );
    } else {
      // When removing from favorites, only update extra (is_pinned), keep is_favorite unchanged
      folder.body.views.update_view(
        &mut txn,
        view_id,
        |update| update.set_extra(extra).done(),
        uid,
      );
    }
    txn.encode_update_v1()
  };
  Ok(encoded_update)
}

async fn reorder_favorite_section(
  view_id: &str,
  prev_view_id: Option<&str>,
  folder: &mut Folder,
  uid: i64,
) -> Result<Vec<u8>, AppError> {
  let encoded_update = {
    let mut txn = folder.collab.transact_mut();
    if let Some(op) = folder
      .body
      .section
      .section_op(&txn, collab_folder::Section::Favorite, uid)
    {
      op.move_section_item_with_txn(&mut txn, view_id, prev_view_id);
    };
    txn.encode_update_v1()
  };

  Ok(encoded_update)
}

async fn update_view_properties(
  view_id: &str,
  folder: &mut Folder,
  name: &str,
  icon: Option<&ViewIcon>,
  is_locked: Option<bool>,
  extra: Option<impl AsRef<str>>,
  uid: i64,
) -> Result<Vec<u8>, AppError> {
  let encoded_update = {
    let mut txn = folder.collab.transact_mut();
    let icon = icon.map(|icon| to_folder_view_icon(icon.clone()));
    folder.body.views.update_view(
      &mut txn,
      view_id,
      |update| {
        update
          .set_name(name)
          .set_icon(icon)
          .set_extra_if_not_none(extra)
          .set_is_locked(is_locked)
          .done()
      },
      uid,
    );
    txn.encode_update_v1()
  };
  Ok(encoded_update)
}

async fn update_view_name(
  view_id: &str,
  folder: &mut Folder,
  name: &str,
  uid: i64,
) -> Result<Vec<u8>, AppError> {
  let encoded_update = {
    let mut txn = folder.collab.transact_mut();
    folder.body.views.update_view(
      &mut txn,
      view_id,
      |update| update.set_name(name).done(),
      uid,
    );
    txn.encode_update_v1()
  };
  Ok(encoded_update)
}

async fn update_view_icon(
  view_id: &str,
  folder: &mut Folder,
  icon: Option<&ViewIcon>,
  uid: i64,
) -> Result<Vec<u8>, AppError> {
  let encoded_update = {
    let mut txn = folder.collab.transact_mut();
    let icon = icon.map(|icon| to_folder_view_icon(icon.clone()));
    folder.body.views.update_view(
      &mut txn,
      view_id,
      |update| update.set_icon(icon).done(),
      uid,
    );
    txn.encode_update_v1()
  };
  Ok(encoded_update)
}

async fn update_view_extra(
  view_id: &str,
  folder: &mut Folder,
  extra: &str,
  uid: i64,
) -> Result<Vec<u8>, AppError> {
  let encoded_update = {
    let mut txn = folder.collab.transact_mut();
    folder.body.views.update_view(
      &mut txn,
      view_id,
      |update| update.set_extra(extra).done(),
      uid,
    );
    txn.encode_update_v1()
  };
  Ok(encoded_update)
}

async fn move_view(
  view_id: &str,
  new_parent_view_id: &str,
  prev_view_id: Option<String>,
  folder: &mut Folder,
  uid: i64,
) -> Result<Vec<u8>, AppError> {
  let encoded_update = {
    let mut txn = folder.collab.transact_mut();
    folder
      .body
      .move_nested_view(&mut txn, view_id, new_parent_view_id, prev_view_id, uid);
    txn.encode_update_v1()
  };
  Ok(encoded_update)
}

async fn move_view_to_trash(
  view_id: &str,
  folder: &mut Folder,
  uid: i64,
) -> Result<Vec<u8>, AppError> {
  let view_ids_to_trash = {
    let mut ids = folder.get_views_belong_to(view_id, uid).iter().map(|v| v.id.clone()).collect_vec();
    ids.push(view_id.to_string());
    ids
  };

  // Read all view data before starting the transaction to avoid borrow conflicts.
  let view_data: Vec<(String, bool, Option<serde_json::Value>)> = view_ids_to_trash
    .iter()
    .map(|vid| {
      let view = folder.get_view(vid, uid);
      let is_favorite = view.as_ref().map(|v| v.is_favorite).unwrap_or(false);
      let extra = view.and_then(|v| {
        v.extra
          .as_ref()
          .and_then(|e| serde_json::from_str::<serde_json::Value>(e).ok())
      });
      (vid.clone(), is_favorite, extra)
    })
    .collect();

  let encoded_update = {
    let mut txn = folder.collab.transact_mut();
    for (vid, is_favorite, extra) in &view_data {
      let current_is_favorite = extra
        .as_ref()
        .and_then(|json| json.get("was_favorite"))
        .and_then(|v| v.as_bool())
        .unwrap_or(*is_favorite);

      let extra_str = if let Some(mut e) = extra.clone() {
        e["was_favorite"] = serde_json::Value::Bool(current_is_favorite);
        e.to_string()
      } else {
        json!({"was_favorite": current_is_favorite}).to_string()
      };

      folder.body.views.update_view(
        &mut txn,
        vid,
        |update| update.set_extra(extra_str).set_trash(true).done(),
        uid,
      );
    }
    txn.encode_update_v1()
  };
  Ok(encoded_update)
}

async fn move_view_out_from_trash(
  view_id: &str,
  folder: &mut Folder,
  uid: i64,
) -> Result<Vec<u8>, AppError> {
  // Read is_favorite from extra["was_favorite"] (saved by move_view_to_trash).
  // Fall back to the current is_favorite field for backward compatibility.
  let (was_favorite, extra_json_for_clear) = folder
    .get_view(view_id, uid)
    .map(|v| {
      let extra = v
        .extra
        .as_ref()
        .and_then(|e| serde_json::from_str::<serde_json::Value>(e).ok());
      let was = extra
        .as_ref()
        .and_then(|json| json.get("was_favorite").and_then(|b| b.as_bool()));
      let has_was = extra.as_ref().map_or(false, |e| e.get("was_favorite").is_some());
      (was.unwrap_or(v.is_favorite), if has_was { extra } else { None })
    })
    .unwrap_or((false, None));

  let encoded_update = {
    let mut txn = folder.collab.transact_mut();
    // Remove from trash
    folder.body.views.update_view(
      &mut txn,
      view_id,
      |update| update.set_trash(false).done(),
      uid,
    );
    // Restore favorite status and add to favorite section if it was favorited before
    if was_favorite {
      folder.body.views.update_view(
        &mut txn,
        view_id,
        |update| update.set_favorite(true).done(),
        uid,
      );
      // Add to favorite section
      if let Some(op) = folder
        .body
        .section
        .section_op(&txn, collab_folder::Section::Favorite, uid)
      {
        op.add_sections_item(&mut txn, vec![SectionItem::new(view_id.to_string())]);
      }
    }
    // Clear the was_favorite flag from extra after restore
    if let Some(extra) = extra_json_for_clear {
      let mut new_extra = extra;
      new_extra
        .as_object_mut()
        .map(|obj| obj.remove("was_favorite"));
      folder.body.views.update_view(
        &mut txn,
        view_id,
        |update| update.set_extra(new_extra.to_string()).done(),
        uid,
      );
    }
    txn.encode_update_v1()
  };
  Ok(encoded_update)
}

async fn extend_recent_views(
  recent_view_ids: &[String],
  folder: &mut Folder,
  uid: i64,
) -> Result<Vec<u8>, AppError> {
  let existing_recent_sections: HashSet<String> = folder
    .get_all_recent_sections(uid)
    .iter()
    .map(|s| s.id.clone())
    .collect();
  let section_id_to_be_removed = existing_recent_sections
    .intersection(&recent_view_ids.iter().cloned().collect())
    .cloned()
    .collect_vec();
  let section_item_to_be_added = recent_view_ids
    .iter()
    .map(|id| SectionItem::new(id.clone()))
    .collect_vec();
  let encoded_update = {
    let mut txn = folder.collab.transact_mut();
    if let Some(op) = folder
      .body
      .section
      .section_op(&txn, collab_folder::Section::Recent, uid)
    {
      op.delete_section_items_with_txn(&mut txn, section_id_to_be_removed);
      op.add_sections_item(&mut txn, section_item_to_be_added);
    };
    txn.encode_update_v1()
  };

  Ok(encoded_update)
}

async fn move_all_views_out_from_trash(folder: &mut Folder, uid: i64) -> Result<Vec<u8>, AppError> {
  // Get all trash items and check their favorite status before clearing.
  // Read from extra["was_favorite"] first (saved by move_view_to_trash),
  // then fall back to the is_favorite field.
  let trash_items = folder.get_my_trash_info(uid);
  // Read all view data before starting the transaction to avoid borrow conflicts.
  let view_data: Vec<(String, bool, Option<serde_json::Value>)> = trash_items
    .iter()
    .map(|item| {
      let view = folder.get_view(&item.id, uid);
      let extra = view.as_ref().and_then(|v| {
        v.extra
          .as_ref()
          .and_then(|e| serde_json::from_str::<serde_json::Value>(e).ok())
      });
      let was_favorite = extra
        .as_ref()
        .and_then(|json| json.get("was_favorite").and_then(|b| b.as_bool()))
        .unwrap_or_else(|| view.as_ref().map(|v| v.is_favorite).unwrap_or(false));
      (item.id.clone(), was_favorite, extra)
    })
    .collect();

  let favorite_ids: Vec<String> = view_data
    .iter()
    .filter(|(_, was_favorite, _)| *was_favorite)
    .map(|(id, _, _)| id.clone())
    .collect();

  let items_needing_extra_clear: Vec<(String, serde_json::Value)> = view_data
    .iter()
    .filter(|(_, _, extra)| extra.as_ref().map_or(false, |e| e.get("was_favorite").is_some()))
    .map(|(id, _, extra)| (id.clone(), extra.clone().unwrap_or_default()))
    .collect();

  let encoded_update = {
    let mut txn = folder.collab.transact_mut();

    // Clear the trash section
    if let Some(op) = folder
      .body
      .section
      .section_op(&txn, collab_folder::Section::Trash, uid)
    {
      op.clear(&mut txn);
    };

    // Restore favorite status and add to favorite section for items that were favorites
    if !favorite_ids.is_empty() {
      for view_id in &favorite_ids {
        folder.body.views.update_view(
          &mut txn,
          view_id,
          |update| update.set_favorite(true).done(),
          uid,
        );
      }
      // Add all favorite items to favorite section
      if let Some(op) = folder
        .body
        .section
        .section_op(&txn, collab_folder::Section::Favorite, uid)
      {
        let section_items: Vec<SectionItem> = favorite_ids
          .iter()
          .map(|id| SectionItem::new(id.clone()))
          .collect();
        op.add_sections_item(&mut txn, section_items);
      }
    }

    // Clear was_favorite from extra for all restored items
    for (view_id, extra) in &items_needing_extra_clear {
      let mut new_extra = extra.clone();
      new_extra
        .as_object_mut()
        .map(|obj| obj.remove("was_favorite"));
      folder.body.views.update_view(
        &mut txn,
        view_id,
        |update| update.set_extra(new_extra.to_string()).done(),
        uid,
      );
    }

    txn.encode_update_v1()
  };

  Ok(encoded_update)
}

async fn delete_view_from_trash(
  view_id: &str,
  folder: &mut Folder,
  uid: i64,
) -> Result<Vec<u8>, AppError> {
  let encoded_update = {
    let mut txn = folder.collab.transact_mut();
    folder.body.views.update_view(
      &mut txn,
      view_id,
      |update| update.set_trash(false).done(),
      uid,
    );
    folder.body.views.delete_views(&mut txn, vec![view_id]);
    txn.encode_update_v1()
  };

  Ok(encoded_update)
}

async fn delete_all_views_from_trash(folder: &mut Folder, uid: i64) -> Result<Vec<u8>, AppError> {
  let all_trash_ids: Vec<String> = folder
    .get_all_trash_sections(uid)
    .iter()
    .map(|s| s.id.clone())
    .collect();

  let encoded_update = {
    let mut txn = folder.collab.transact_mut();
    if let Some(op) = folder
      .body
      .section
      .section_op(&txn, collab_folder::Section::Trash, uid)
    {
      op.clear(&mut txn);
    };
    folder.body.views.delete_views(&mut txn, all_trash_ids);
    txn.encode_update_v1()
  };

  Ok(encoded_update)
}

#[allow(clippy::too_many_arguments)]
async fn create_document_page(
  state: &AppState,
  user: RealtimeUser,
  workspace_id: Uuid,
  parent_view_id: &Uuid,
  name: Option<&str>,
  page_data: Option<&serde_json::Value>,
  view_id_override: Option<Uuid>,
  collab_id_override: Option<Uuid>,
) -> Result<Page, AppError> {
  let client_id = default_client_id();
  let collab_id = collab_id_override.unwrap_or(Uuid::new_v4());

  let new_document_collab_params = match page_data {
    Some(page_data) => {
      prepare_document_collab_param_with_initial_data(client_id, page_data.clone(), collab_id).await
    },
    None => prepare_default_document_collab_param(client_id, collab_id).await,
  }?;
  let view_id = view_id_override.unwrap_or(collab_id);
  store_document_page(
    state,
    user,
    workspace_id,
    parent_view_id,
    view_id,
    name,
    new_document_collab_params,
    DocumentPlacement::Normal,
  )
  .await
}

pub(crate) fn is_private_root_page(folder: &Folder, uid: i64, workspace: Uuid, id: &str) -> bool {
  folder
    .get_view(id, uid)
    .is_some_and(|view| view.parent_view_id == workspace.to_string())
    && folder
      .get_my_private_sections(uid)
      .iter()
      .any(|item| item.id == id)
    && !folder
      .get_all_trash_sections(uid)
      .iter()
      .any(|item| item.id == id)
}

pub(crate) fn is_owned_private_page(folder: &Folder, uid: i64, workspace: Uuid, id: &str) -> bool {
  owned_private_root(folder, uid, workspace, id).is_some()
}

pub(crate) fn is_synced_private_page(
  folder: &Folder,
  uid: i64,
  workspace: Uuid,
  space: Uuid,
  id: &str,
) -> bool {
  owned_private_root(folder, uid, workspace, id).is_some_and(|root| {
    if root != id {
      root == space.to_string()
    } else {
      // Older syncs wrote documents directly into the private section.
      folder
        .get_view(id, uid)
        .is_some_and(|view| !view.space_info().is_some_and(|info| info.is_space))
    }
  })
}

fn owned_private_root(folder: &Folder, uid: i64, workspace: Uuid, id: &str) -> Option<String> {
  let workspace_id = workspace.to_string();
  let trash: HashSet<_> = folder
    .get_all_trash_sections(uid)
    .into_iter()
    .map(|item| item.id)
    .collect();
  let private: HashSet<_> = folder
    .get_my_private_sections(uid)
    .into_iter()
    .map(|item| item.id)
    .collect();
  let mut current = id.to_owned();
  let mut visited = HashSet::new();
  while visited.insert(current.clone()) && !trash.contains(&current) {
    let view = folder.get_view(&current, uid)?;
    if view.created_by != Some(uid) || view.layout != collab_folder::ViewLayout::Document {
      return None;
    }
    if view.parent_view_id == workspace_id {
      return private.contains(&current).then_some(current);
    }
    current.clone_from(&view.parent_view_id);
  }
  None
}

pub(crate) async fn place_synced_private_page(
  state: &AppState,
  user: RealtimeUser,
  workspace: Uuid,
  space: Uuid,
  id: Uuid,
  parent: Uuid,
) -> Result<bool, AppError> {
  let mut folder = state.ws_server.get_folder(workspace).await?;
  let Some(update) = synced_private_page_move(&mut folder, user.uid, workspace, space, id, parent)?
  else {
    return Ok(false);
  };
  update_workspace_folder_data(
    &state.metrics.appflowy_web_metrics,
    &state.ws_server,
    user,
    workspace,
    update,
  )
  .await?;
  Ok(true)
}

fn synced_private_page_move(
  folder: &mut Folder,
  uid: i64,
  workspace: Uuid,
  space: Uuid,
  id: Uuid,
  parent: Uuid,
) -> Result<Option<Vec<u8>>, AppError> {
  let (id, parent_id) = (id.to_string(), parent.to_string());
  let safe = || AppError::InvalidRequest("Sync destination changed".into());
  let view = folder.get_view(&id, uid).ok_or_else(safe)?;
  if !is_synced_private_page(folder, uid, workspace, space, &id)
    || !is_sync_parent(folder, uid, workspace, space, &parent_id)?
  {
    return Err(safe());
  }
  let root_id = workspace.to_string();
  let stale_root_refs = folder
    .get_views_belong_to(&root_id, uid)
    .iter()
    .filter(|child| child.id == id)
    .count();
  let stale_private = folder
    .get_my_private_sections(uid)
    .iter()
    .any(|item| item.id == id);
  let moving = view.parent_view_id != parent_id;
  if !moving && stale_root_refs == 0 && !stale_private {
    return Ok(None);
  }
  let mut ancestor = parent_id.clone();
  while ancestor != root_id {
    if ancestor == id {
      return Err(safe());
    }
    ancestor = folder
      .get_view(&ancestor, uid)
      .ok_or_else(safe)?
      .parent_view_id
      .clone();
  }
  let previous = folder
    .get_views_belong_to(&parent_id, uid)
    .last()
    .map(|view| view.id.clone());
  {
    let mut txn = folder.collab.transact_mut();
    if moving {
      folder
        .body
        .move_nested_view(&mut txn, &id, &parent_id, previous, uid)
        .ok_or_else(safe)?;
    }
    // move_nested_view removes only one relation to the previous parent.
    let removed_by_move =
      usize::from(moving && view.parent_view_id == root_id && stale_root_refs > 0);
    for _ in removed_by_move..stale_root_refs {
      folder
        .body
        .views
        .dissociate_parent_child_with_txn(&mut txn, &root_id, &id);
    }
    folder
      .body
      .views
      .update_view(&mut txn, &id, |view| view.set_private(false).done(), uid);
    Ok(Some(txn.encode_update_v1()))
  }
}

fn insert_document_view(folder: &mut Folder, view: View, uid: i64, private_root: bool) -> Vec<u8> {
  let id = view.id.clone();
  let mut txn = folder.collab.transact_mut();
  folder.body.views.insert(&mut txn, view, None, uid);
  if private_root {
    folder
      .body
      .views
      .update_view(&mut txn, &id, |update| update.set_private(true).done(), uid);
  }
  txn.encode_update_v1()
}

fn check_sync_space(
  folder: &Folder,
  uid: i64,
  workspace: Uuid,
  id: Uuid,
) -> Result<bool, AppError> {
  let id = id.to_string();
  let unavailable = || AppError::InvalidRequest("Sync space is unavailable".into());
  if folder
    .get_all_trash_sections(uid)
    .iter()
    .any(|item| item.id == id)
  {
    return Err(unavailable());
  }
  let Some(view) = folder.get_view(&id, uid) else {
    return Ok(false);
  };
  if !view.space_info().is_some_and(|info| {
    info.is_space && info.space_permission == to_space_permission(&SpacePermission::Private)
  }) || !is_private_root_page(folder, uid, workspace, &id)
    || !is_owned_private_page(folder, uid, workspace, &id)
  {
    return Err(unavailable());
  }
  Ok(true)
}

fn is_sync_parent(
  folder: &Folder,
  uid: i64,
  workspace: Uuid,
  space: Uuid,
  parent: &str,
) -> Result<bool, AppError> {
  Ok(
    check_sync_space(folder, uid, workspace, space)?
      && owned_private_root(folder, uid, workspace, parent).as_deref()
        == Some(space.to_string().as_str()),
  )
}

fn private_sync_space_extra(
  extra: collab_folder::hierarchy_builder::ViewExtraBuilder,
) -> serde_json::Value {
  extra
    .with_space_info(SpaceInfo {
      space_permission: to_space_permission(&SpacePermission::Private),
      ..Default::default()
    })
    .build()
}

pub(crate) async fn ensure_sync_source_space(
  state: &AppState,
  user: RealtimeUser,
  workspace: Uuid,
  id: Uuid,
  name: &str,
) -> Result<(), AppError> {
  let folder = state.ws_server.get_folder(workspace).await?;
  if check_sync_space(&folder, user.uid, workspace, id)? {
    return Ok(());
  }
  drop(folder);
  let document = prepare_default_document_collab_param(default_client_id(), id).await?;
  store_document_page(
    state,
    user,
    workspace,
    &workspace,
    id,
    Some(name),
    document,
    DocumentPlacement::SyncSpace,
  )
  .await?;
  Ok(())
}

#[derive(Clone, Copy)]
pub(crate) enum DocumentPlacement {
  Normal,
  Synced { space: Uuid },
  SyncSpace,
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn store_document_page(
  state: &AppState,
  user: RealtimeUser,
  workspace_id: Uuid,
  parent_view_id: &Uuid,
  view_id: Uuid,
  name: Option<&str>,
  new_document_collab_params: CollabParams,
  placement: DocumentPlacement,
) -> Result<Page, AppError> {
  let mut folder = state.ws_server.get_folder(workspace_id).await?;
  let mut builder = NestedChildViewBuilder::new(user.uid, parent_view_id.to_string())
    .with_view_id(&view_id)
    .with_name(name.unwrap_or_default())
    .with_layout(collab_folder::ViewLayout::Document);
  if matches!(placement, DocumentPlacement::SyncSpace) {
    if check_sync_space(&folder, user.uid, workspace_id, view_id)? {
      return Ok(Page { view_id });
    }
    builder = builder.with_extra(private_sync_space_extra);
  }
  let view = builder.build().view;
  let private_sync = !matches!(placement, DocumentPlacement::Normal);
  let private_root = matches!(placement, DocumentPlacement::SyncSpace);
  let valid_parent = match placement {
    DocumentPlacement::Normal => true,
    DocumentPlacement::SyncSpace => parent_view_id == &workspace_id,
    DocumentPlacement::Synced { space } => is_sync_parent(
      &folder,
      user.uid,
      workspace_id,
      space,
      &parent_view_id.to_string(),
    )?,
  };
  if private_sync
    && (!valid_parent
      || folder.get_view(&view.id, user.uid).is_some()
      || folder
        .get_all_trash_sections(user.uid)
        .iter()
        .any(|item| item.id == view.id))
  {
    return Err(AppError::InvalidRequest("Sync destination changed".into()));
  }
  let folder_update = insert_document_view(&mut folder, view, user.uid, private_root);
  let mut transaction = state.pg_pool.begin().await?;
  let start = Instant::now();
  let action = format!("Create new collab: {}", view_id);
  state
    .collab_storage
    .upsert_new_collab_with_transaction(
      workspace_id,
      &user.uid,
      new_document_collab_params,
      &mut transaction,
      &action,
    )
    .await?;
  if private_sync {
    sqlx::query(
      "UPDATE af_collab SET requires_explicit_access = true WHERE oid = $1 AND workspace_id = $2",
    )
    .bind(view_id)
    .bind(workspace_id)
    .execute(&mut *transaction)
    .await?;
  }
  transaction.commit().await?;

  update_workspace_folder_data(
    &state.metrics.appflowy_web_metrics,
    &state.ws_server,
    user,
    workspace_id,
    folder_update,
  )
  .await?;
  state.metrics.collab_metrics.observe_pg_tx(start.elapsed());
  Ok(Page { view_id })
}

#[cfg(test)]
#[test]
fn synced_document_moves_under_its_private_parent_without_duplication() {
  use collab::preclude::updates::decoder::Decode;
  use collab_folder::{FolderData, Workspace};

  let uid = 1;
  let workspace = Uuid::new_v4();
  let root = workspace.to_string();
  let id = Uuid::new_v4();
  let collab = Collab::new_with_options(
    CollabOrigin::Empty,
    CollabOptions::new(root.clone(), default_client_id()),
  )
  .unwrap();
  let mut folder = Folder::create(
    collab,
    None,
    FolderData::new(uid, Workspace::new(root.clone(), "Test".into(), uid)),
  );
  let snapshot = folder.encode_collab().unwrap();
  let view = NestedChildViewBuilder::new(uid, root.clone())
    .with_view_id(&id)
    .with_name("Wiki note")
    .with_layout(collab_folder::ViewLayout::Document)
    .build()
    .view;
  let update = insert_document_view(&mut folder, view, uid, true);
  let mut replica = Folder::from_collab_doc_state(
    CollabOrigin::Empty,
    snapshot.into(),
    &root,
    default_client_id(),
  )
  .unwrap();
  replica
    .collab
    .transact_mut()
    .apply_update(yrs::Update::decode_v1(&update).unwrap())
    .unwrap();
  assert!(is_private_root_page(
    &replica,
    uid,
    workspace,
    &id.to_string()
  ));
  assert!(!is_private_root_page(
    &replica,
    uid + 1,
    workspace,
    &id.to_string()
  ));
  for (user, expected) in [(uid, true), (uid + 1, false)] {
    let view = crate::biz::collab::folder_view::collab_folder_to_folder_view(
      workspace,
      &workspace,
      &replica,
      1,
      &HashSet::new(),
      user,
    )
    .unwrap();
    assert_eq!(
      view
        .children
        .iter()
        .any(|item| item.view_id == id && item.is_private && !item.is_space),
      expected
    );
  }
  let parent = Uuid::new_v4();
  assert!(!check_sync_space(&replica, uid, workspace, parent).unwrap());
  assert!(check_sync_space(&replica, uid, workspace, id).is_err());
  let parent_view = NestedChildViewBuilder::new(uid, root.clone())
    .with_view_id(&parent)
    .with_name("Notion")
    .with_layout(collab_folder::ViewLayout::Document)
    .with_extra(private_sync_space_extra)
    .build()
    .view;
  insert_document_view(&mut replica, parent_view, uid, true);
  assert!(check_sync_space(&replica, uid, workspace, parent).unwrap());
  assert!(check_sync_space(&replica, uid + 1, workspace, parent).is_err());
  let other_space = Uuid::new_v4();
  let other_view = NestedChildViewBuilder::new(uid, root.clone())
    .with_view_id(&other_space)
    .with_layout(collab_folder::ViewLayout::Document)
    .with_extra(private_sync_space_extra)
    .build()
    .view;
  insert_document_view(&mut replica, other_view, uid, true);
  assert!(synced_private_page_move(&mut replica, uid, workspace, parent, id, other_space).is_err());
  assert!(
    synced_private_page_move(&mut replica, uid, workspace, parent, id, parent)
      .unwrap()
      .is_some()
  );
  let id_str = id.to_string();
  let parent_str = parent.to_string();
  assert_eq!(
    replica.get_view(&id_str, uid).unwrap().parent_view_id,
    parent_str
  );
  assert!(!is_private_root_page(&replica, uid, workspace, &id_str));
  assert!(!replica
    .get_my_private_sections(uid)
    .iter()
    .any(|item| item.id == id_str));
  assert!(is_owned_private_page(&replica, uid, workspace, &id_str));
  assert!(!is_owned_private_page(
    &replica,
    uid + 1,
    workspace,
    &id_str
  ));
  assert!(
    synced_private_page_move(&mut replica, uid, workspace, parent, id, parent)
      .unwrap()
      .is_none()
  );
  {
    let mut txn = replica.collab.transact_mut();
    replica
      .body
      .views
      .associate_parent_child_with_txn(&mut txn, &root, &id_str, None);
    replica
      .body
      .views
      .update_view(&mut txn, &id_str, |view| view.set_private(true).done(), uid);
  }
  assert!(
    synced_private_page_move(&mut replica, uid, workspace, parent, id, parent)
      .unwrap()
      .is_some()
  );
  assert!(!replica
    .get_views_belong_to(&root, uid)
    .iter()
    .any(|view| view.id == id_str));
  assert!(!replica
    .get_my_private_sections(uid)
    .iter()
    .any(|item| item.id == id_str));
  assert!(
    synced_private_page_move(&mut replica, uid, workspace, parent, id, parent)
      .unwrap()
      .is_none()
  );
  assert!(!is_synced_private_page(
    &replica,
    uid,
    workspace,
    other_space,
    &id_str
  ));
  let nested = Uuid::new_v4();
  let nested_view = NestedChildViewBuilder::new(uid, id_str.clone())
    .with_view_id(&nested)
    .with_layout(collab_folder::ViewLayout::Document)
    .build()
    .view;
  insert_document_view(&mut replica, nested_view, uid, false);
  assert!(is_owned_private_page(
    &replica,
    uid,
    workspace,
    &nested.to_string()
  ));
  assert_eq!(
    replica
      .get_view(&nested.to_string(), uid)
      .unwrap()
      .parent_view_id,
    id_str
  );
  assert!(synced_private_page_move(&mut replica, uid, workspace, parent, id, nested).is_err());
  let sidebar = crate::biz::collab::folder_view::collab_folder_to_folder_view(
    workspace,
    &workspace,
    &replica,
    3,
    &HashSet::new(),
    uid,
  )
  .unwrap();
  let space = sidebar
    .children
    .iter()
    .find(|item| item.view_id == parent)
    .unwrap();
  assert!(space.is_private && space.is_space);
  assert_eq!(space.children[0].view_id, id);
  assert_eq!(space.children[0].children[0].view_id, nested);
  assert!(synced_private_page_move(&mut replica, uid, workspace, parent, id, workspace).is_err());
  let member_sidebar = crate::biz::collab::folder_view::collab_folder_to_folder_view(
    workspace,
    &workspace,
    &replica,
    3,
    &HashSet::new(),
    uid + 1,
  )
  .unwrap();
  assert!(!member_sidebar
    .children
    .iter()
    .any(|item| item.view_id == parent));
}
#[allow(clippy::too_many_arguments)]
async fn create_grid_page(
  state: &AppState,
  user: RealtimeUser,
  workspace_id: Uuid,
  parent_view_id: &Uuid,
  name: Option<&str>,
) -> Result<Page, AppError> {
  let view_id = Uuid::new_v4();
  let database_id: Uuid = gen_database_id().parse().unwrap();
  let default_grid_encoded_database =
    prepare_default_grid_encoded_database(&view_id, &database_id, name.unwrap_or_default()).await?;
  create_database_page(
    state,
    user,
    workspace_id,
    parent_view_id,
    &view_id,
    collab_folder::ViewLayout::Grid,
    name,
    &default_grid_encoded_database,
  )
  .await
}

#[allow(clippy::too_many_arguments)]
async fn create_board_page(
  state: &AppState,
  user: RealtimeUser,
  workspace_id: Uuid,
  parent_view_id: &Uuid,
  name: Option<&str>,
) -> Result<Page, AppError> {
  let view_id = Uuid::new_v4();
  let database_id = Uuid::new_v4();
  let default_board_encoded_database =
    prepare_default_board_encoded_database(&view_id, &database_id, name.unwrap_or_default())
      .await?;
  create_database_page(
    state,
    user,
    workspace_id,
    parent_view_id,
    &view_id,
    collab_folder::ViewLayout::Board,
    name,
    &default_board_encoded_database,
  )
  .await
}

#[allow(clippy::too_many_arguments)]
async fn create_calendar_page(
  state: &AppState,
  user: RealtimeUser,
  workspace_id: Uuid,
  parent_view_id: &Uuid,
  name: Option<&str>,
) -> Result<Page, AppError> {
  let view_id = Uuid::new_v4();
  let database_id = Uuid::new_v4();
  let default_calendar_encoded_database =
    prepare_default_calendar_encoded_database(&view_id, &database_id, name.unwrap_or_default())
      .await?;
  create_database_page(
    state,
    user,
    workspace_id,
    parent_view_id,
    &view_id,
    collab_folder::ViewLayout::Calendar,
    name,
    &default_calendar_encoded_database,
  )
  .await
}

#[allow(clippy::too_many_arguments)]
async fn create_database_page(
  state: &AppState,
  user: RealtimeUser,
  workspace_id: Uuid,
  parent_view_id: &Uuid,
  view_id: &Uuid,
  view_layout: collab_folder::ViewLayout,
  name: Option<&str>,
  encoded_database: &EncodedDatabase,
) -> Result<Page, AppError> {
  let collab_origin = GetCollabOrigin::User { uid: user.uid };
  let mut folder = state.ws_server.get_folder(workspace_id).await?;
  let folder_update = add_new_view_to_folder(
    user.uid,
    parent_view_id,
    view_id,
    &mut folder,
    name,
    view_layout,
  )
  .await?;
  let (workspace_database_id, mut workspace_database) = get_latest_workspace_database(
    &state.collab_storage,
    &state.pg_pool,
    collab_origin,
    workspace_id,
  )
  .await?;
  let database_id = encoded_database.encoded_database_collab.object_id;
  let workspace_database_update =
    add_new_database_to_workspace(&mut workspace_database, &database_id, view_id).await?;
  let database_collab_params = CollabParams {
    object_id: database_id,
    encoded_collab_v1: encoded_database
      .encoded_database_collab
      .encoded_collab
      .encode_to_bytes()?
      .into(),
    collab_type: CollabType::Database,
    updated_at: None,
  };
  let row_collab_params_list = encoded_database
    .encoded_row_collabs
    .iter()
    .flat_map(|row_collab| {
      Some(CollabParams {
        object_id: row_collab.object_id,
        encoded_collab_v1: row_collab.encoded_collab.encode_to_bytes().unwrap().into(),
        collab_type: CollabType::DatabaseRow,
        updated_at: None,
      })
    })
    .collect();

  let mut transaction = state.pg_pool.begin().await?;
  let start = Instant::now();
  let action = format!("Create new database collab: {}", database_id);
  state
    .collab_storage
    .upsert_new_collab_with_transaction(
      workspace_id,
      &user.uid,
      database_collab_params,
      &mut transaction,
      &action,
    )
    .await?;
  state
    .collab_storage
    .batch_insert_new_collab(workspace_id, &user.uid, row_collab_params_list)
    .await?;
  // Commit transaction before updating folder and workspace database.
  // the collab object is persisted even if the subsequent Redis stream updates fail.
  transaction.commit().await?;

  update_workspace_folder_data(
    &state.metrics.appflowy_web_metrics,
    &state.ws_server,
    user.clone(),
    workspace_id,
    folder_update,
  )
  .await?;
  update_workspace_database_data(
    &state.metrics.appflowy_web_metrics,
    &state.ws_server,
    user,
    workspace_id,
    workspace_database_id,
    workspace_database_update,
  )
  .await?;
  state.metrics.collab_metrics.observe_pg_tx(start.elapsed());
  Ok(Page { view_id: *view_id })
}

async fn get_rag_ids(folder: &Folder, parent_view_id: &Uuid, uid: i64) -> Vec<Uuid> {
  let parent_view_id_str = parent_view_id.to_string();
  if let Some(view) = folder.get_view(&parent_view_id_str, uid) {
    if view.space_info().is_some() {
      return vec![];
    }
  };
  let trash_ids: HashSet<String> = folder
    .get_all_trash_sections(uid)
    .iter()
    .map(|s| s.id.clone())
    .collect();
  let mut rag_ids: Vec<_> = folder
    .get_views_belong_to(&parent_view_id_str, uid)
    .iter()
    .filter(|v| v.layout.is_document() && !trash_ids.contains(&v.id))
    .flat_map(|v| Uuid::parse_str(&v.id).ok())
    .collect();
  rag_ids.push(*parent_view_id);
  rag_ids
}

#[allow(clippy::too_many_arguments)]
async fn create_chat_page(
  state: &AppState,
  user: RealtimeUser,
  workspace_id: Uuid,
  parent_view_id: &Uuid,
  name: Option<&str>,
) -> Result<Page, AppError> {
  let view_id = Uuid::new_v4();
  let mut folder = state.ws_server.get_folder(workspace_id).await?;
  let rag_ids = get_rag_ids(&folder, parent_view_id, user.uid).await;
  create_chat(
    &state.pg_pool,
    CreateChatParams {
      chat_id: view_id.to_string(),
      name: name.unwrap_or_default().to_string(),
      rag_ids,
    },
    &workspace_id,
  )
  .await?;
  let folder_update = add_new_view_to_folder(
    user.uid,
    parent_view_id,
    &view_id,
    &mut folder,
    name,
    collab_folder::ViewLayout::Chat,
  )
  .await?;
  update_workspace_folder_data(
    &state.metrics.appflowy_web_metrics,
    &state.ws_server,
    user.clone(),
    workspace_id,
    folder_update,
  )
  .await?;
  Ok(Page { view_id })
}

#[allow(clippy::too_many_arguments)]
pub async fn move_page(
  state: &AppState,
  user: RealtimeUser,
  workspace_id: Uuid,
  view_id: &str,
  new_parent_view_id: &str,
  prev_view_id: Option<String>,
) -> Result<(), AppError> {
  let mut folder = state.ws_server.get_folder(workspace_id).await?;
  let folder_update = move_view(
    view_id,
    new_parent_view_id,
    prev_view_id,
    &mut folder,
    user.uid,
  )
  .await?;
  update_workspace_folder_data(
    &state.metrics.appflowy_web_metrics,
    &state.ws_server,
    user,
    workspace_id,
    folder_update,
  )
  .await?;
  Ok(())
}

/// 把文档在「私有空间」与「协作区」之间移动。
///
/// 与 [`move_page`] 的区别：这里会同时改变文档的归属 —— folder 里该 uid 的
/// Private section 增删一条记录。目标归属由服务端 folder 推导，不能信任客户端
/// 的 `to_private`；移入协作区需 Member 及以上，移出需 Owner。
#[allow(clippy::too_many_arguments)]
pub async fn move_page_cross_space(
  state: &AppState,
  user: RealtimeUser,
  workspace_id: Uuid,
  view_id: &str,
  new_parent_view_id: &str,
  prev_view_id: Option<String>,
  to_private: bool,
) -> Result<Vec<u8>, AppError> {
  let mut folder = state.ws_server.get_folder(workspace_id).await?;

  // move_nested_view 对不存在的视图或父级是**静默空操作**：不校验的话接口会
  // 返回成功而实际什么都没发生，客户端据此认为移动完成，界面与服务端就此分叉。
  // 线上实测确认过这一点（传入全零 uuid 作父级 → code=0，文档纹丝未动）。
  let view = folder
    .get_view(view_id, user.uid)
    .ok_or_else(|| AppError::InvalidRequest(format!("待移动的视图不存在: {}", view_id)))?;
  // 目标父级可以是空间或普通视图；工作区根节点单独放行。
  if new_parent_view_id != workspace_id.to_string()
    && folder.get_view(new_parent_view_id, user.uid).is_none()
  {
    return Err(AppError::InvalidRequest(format!(
      "目标父级视图不存在: {}",
      new_parent_view_id
    )));
  }

  let target_is_private = new_parent_view_id != workspace_id.to_string()
    && check_if_view_is_private(&folder, new_parent_view_id, user.uid);
  validate_cross_space_target(to_private, target_is_private)?;

  let required_role = if target_is_private {
    AFRole::Owner
  } else {
    AFRole::Member
  };
  state
    .workspace_access_control
    .enforce_role_weak(&user.uid, &workspace_id, required_role)
    .await?;

  if is_whiteboard_view(&view) && view.created_by != Some(user.uid) {
    return Err(AppError::NotEnoughPermissions);
  }

  let folder_update = move_view_cross_space(
    view_id,
    new_parent_view_id,
    prev_view_id,
    target_is_private,
    &mut folder,
    user.uid,
  )
  .await?;
  update_workspace_folder_data(
    &state.metrics.appflowy_web_metrics,
    &state.ws_server,
    user,
    workspace_id,
    folder_update.clone(),
  )
  .await?;
  Ok(folder_update)
}

fn relation_parent_ids_for_view<T: ReadTxn>(
  body: &FolderBody,
  txn: &T,
  view_id: &str,
  uid: i64,
) -> Vec<String> {
  body
    .views
    .get_all_views(txn, uid)
    .into_iter()
    .flat_map(|parent| {
      let occurrence_count = parent
        .children
        .iter()
        .filter(|child| child.id == view_id)
        .count();
      std::iter::repeat_n(parent.id.clone(), occurrence_count)
    })
    .collect()
}

fn redundant_relation_parent_ids(
  canonical_parent_id: &str,
  parent_ids: Vec<String>,
) -> Vec<String> {
  let keep_index = parent_ids
    .iter()
    .position(|parent_id| parent_id == canonical_parent_id);
  parent_ids
    .into_iter()
    .enumerate()
    .filter_map(|(index, parent_id)| (Some(index) != keep_index).then_some(parent_id))
    .collect()
}

/// 挪树节点 + 改 Private section，**必须在同一个 yrs 事务内完成**。
///
/// 拆成两个事务会产生两条独立更新：若第二条丢失或乱序，文档会停在
/// 「已经在协作区的树里、但仍留在 private section」的中间态 —— 看起来共享了，
/// 其他成员却看不到。合并为一条更新即可从根上排除这种中间态。
#[allow(clippy::too_many_arguments)]
async fn move_view_cross_space(
  view_id: &str,
  new_parent_view_id: &str,
  prev_view_id: Option<String>,
  to_private: bool,
  folder: &mut Folder,
  uid: i64,
) -> Result<Vec<u8>, AppError> {
  let encoded_update = {
    let (collab, body) = (&mut folder.collab, &folder.body);
    let mut txn = collab.transact_mut();
    let canonical_parent_id = body
      .views
      .get_view(&txn, view_id, uid)
      .map(|view| view.parent_view_id.clone())
      .ok_or_else(|| AppError::InvalidRequest(format!("待移动的视图不存在: {}", view_id)))?;
    let relation_parent_ids = relation_parent_ids_for_view(body, &txn, view_id, uid);
    for parent_id in redundant_relation_parent_ids(&canonical_parent_id, relation_parent_ids) {
      body
        .views
        .dissociate_parent_child_with_txn(&mut txn, &parent_id, view_id);
    }

    let moved = body.move_nested_view(&mut txn, view_id, new_parent_view_id, prev_view_id, uid);
    if moved.is_none() {
      return Err(AppError::InvalidRequest(format!(
        "无法移动视图 {} 到父级 {}",
        view_id, new_parent_view_id
      )));
    }
    body.views.update_view(
      &mut txn,
      view_id,
      |update| update.set_private(to_private).set_trash(false).done(),
      uid,
    );
    txn.encode_update_v1()
  };
  Ok(encoded_update)
}

fn validate_cross_space_target(requested: bool, actual: bool) -> Result<(), AppError> {
  if requested == actual {
    Ok(())
  } else {
    Err(AppError::InvalidRequest(format!(
      "目标空间归属不匹配: requested_private={}, actual_private={}",
      requested, actual
    )))
  }
}

fn is_whiteboard_view(view: &View) -> bool {
  view
    .extra
    .as_deref()
    .and_then(|extra| serde_json::from_str::<serde_json::Value>(extra).ok())
    .and_then(|extra| extra.get("view_type")?.as_str().map(str::to_owned))
    .is_some_and(|view_type| view_type == "whiteboard")
}

#[cfg(test)]
mod cross_space_move_tests {
  use super::{redundant_relation_parent_ids, validate_cross_space_target};

  #[test]
  fn target_privacy_must_match_request() {
    assert!(validate_cross_space_target(false, false).is_ok());
    assert!(validate_cross_space_target(true, true).is_ok());
    assert!(validate_cross_space_target(false, true).is_err());
    assert!(validate_cross_space_target(true, false).is_err());
  }

  #[test]
  fn removes_every_relation_except_one_canonical_parent() {
    let removals = redundant_relation_parent_ids(
      "new-parent",
      vec![
        "old-parent".to_string(),
        "new-parent".to_string(),
        "new-parent".to_string(),
      ],
    );

    assert_eq!(
      removals,
      vec!["old-parent".to_string(), "new-parent".to_string()]
    );
  }
}

#[allow(clippy::too_many_arguments)]
pub async fn reorder_favorite_page(
  state: &AppState,
  user: RealtimeUser,
  workspace_id: Uuid,
  view_id: &str,
  prev_view_id: Option<&str>,
) -> Result<(), AppError> {
  let mut folder = state.ws_server.get_folder(workspace_id).await?;
  let folder_update =
    reorder_favorite_section(view_id, prev_view_id, &mut folder, user.uid).await?;
  update_workspace_folder_data(
    &state.metrics.appflowy_web_metrics,
    &state.ws_server,
    user,
    workspace_id,
    folder_update,
  )
  .await?;
  Ok(())
}

pub async fn move_page_to_trash(
  state: &AppState,
  user: RealtimeUser,
  workspace_id: Uuid,
  view_id: &str,
) -> Result<(), AppError> {
  let mut folder = state.ws_server.get_folder(workspace_id).await?;
  let trash_info = folder.get_my_trash_info(user.uid);
  if trash_info.into_iter().any(|info| info.id == view_id) {
    return Ok(());
  }
  let folder_update = move_view_to_trash(view_id, &mut folder, user.uid).await?;
  update_workspace_folder_data(
    &state.metrics.appflowy_web_metrics,
    &state.ws_server,
    user,
    workspace_id,
    folder_update,
  )
  .await?;
  Ok(())
}

pub async fn restore_page_from_trash(
  state: &AppState,
  user: RealtimeUser,
  workspace_id: Uuid,
  view_id: &str,
) -> Result<(), AppError> {
  let mut folder = state.ws_server.get_folder(workspace_id).await?;
  let folder_update = move_view_out_from_trash(view_id, &mut folder, user.uid).await?;
  update_workspace_folder_data(
    &state.metrics.appflowy_web_metrics,
    &state.ws_server,
    user,
    workspace_id,
    folder_update,
  )
  .await?;
  Ok(())
}

pub async fn add_recent_pages(
  state: &AppState,
  user: RealtimeUser,
  workspace_id: Uuid,
  recent_view_ids: Vec<String>,
) -> Result<(), AppError> {
  let mut folder = state.ws_server.get_folder(workspace_id).await?;
  let folder_update = extend_recent_views(&recent_view_ids, &mut folder, user.uid).await?;
  update_workspace_folder_data(
    &state.metrics.appflowy_web_metrics,
    &state.ws_server,
    user,
    workspace_id,
    folder_update,
  )
  .await?;
  Ok(())
}

pub async fn restore_all_pages_from_trash(
  state: &AppState,
  user: RealtimeUser,
  workspace_id: Uuid,
) -> Result<(), AppError> {
  let mut folder = state.ws_server.get_folder(workspace_id).await?;
  let folder_update = move_all_views_out_from_trash(&mut folder, user.uid).await?;
  update_workspace_folder_data(
    &state.metrics.appflowy_web_metrics,
    &state.ws_server,
    user,
    workspace_id,
    folder_update,
  )
  .await?;
  Ok(())
}

pub async fn delete_trash(
  state: &AppState,
  user: RealtimeUser,
  workspace_id: Uuid,
  view_id: &str,
) -> Result<(), AppError> {
  let mut folder = state.ws_server.get_folder(workspace_id).await?;
  let update = delete_view_from_trash(view_id, &mut folder, user.uid).await?;
  update_workspace_folder_data(
    &state.metrics.appflowy_web_metrics,
    &state.ws_server,
    user,
    workspace_id,
    update,
  )
  .await?;
  Ok(())
}

pub async fn delete_all_pages_from_trash(
  state: &AppState,
  user: RealtimeUser,
  workspace_id: Uuid,
) -> Result<(), AppError> {
  let mut folder = state.ws_server.get_folder(workspace_id).await?;
  let update = delete_all_views_from_trash(&mut folder, user.uid).await?;
  update_workspace_folder_data(
    &state.metrics.appflowy_web_metrics,
    &state.ws_server,
    user,
    workspace_id,
    update,
  )
  .await?;
  Ok(())
}

#[allow(clippy::too_many_arguments)]
pub async fn update_page(
  state: &AppState,
  user: RealtimeUser,
  workspace_id: Uuid,
  view_id: &str,
  name: &str,
  icon: Option<&ViewIcon>,
  is_locked: Option<bool>,
  extra: Option<impl AsRef<str>>,
) -> Result<(), AppError> {
  let mut folder = state.ws_server.get_folder(workspace_id).await?;
  let folder_update =
    update_view_properties(view_id, &mut folder, name, icon, is_locked, extra, user.uid).await?;
  update_workspace_folder_data(
    &state.metrics.appflowy_web_metrics,
    &state.ws_server,
    user,
    workspace_id,
    folder_update,
  )
  .await?;

  Ok(())
}

pub async fn update_page_name(
  state: &AppState,
  user: RealtimeUser,
  workspace_id: Uuid,
  view_id: &str,
  name: &str,
) -> Result<(), AppError> {
  let mut folder = state.ws_server.get_folder(workspace_id).await?;
  let folder_update = update_view_name(view_id, &mut folder, name, user.uid).await?;
  update_workspace_folder_data(
    &state.metrics.appflowy_web_metrics,
    &state.ws_server,
    user,
    workspace_id,
    folder_update,
  )
  .await?;

  Ok(())
}

pub async fn update_page_icon(
  state: &AppState,
  user: RealtimeUser,
  workspace_id: Uuid,
  view_id: &str,
  icon: Option<&ViewIcon>,
) -> Result<(), AppError> {
  let mut folder = state.ws_server.get_folder(workspace_id).await?;
  let folder_update = update_view_icon(view_id, &mut folder, icon, user.uid).await?;
  update_workspace_folder_data(
    &state.metrics.appflowy_web_metrics,
    &state.ws_server,
    user,
    workspace_id,
    folder_update,
  )
  .await?;

  Ok(())
}

pub async fn update_page_extra(
  state: &AppState,
  user: RealtimeUser,
  workspace_id: Uuid,
  view_id: &str,
  extra: &str,
) -> Result<(), AppError> {
  let mut folder = state.ws_server.get_folder(workspace_id).await?;
  let folder_update = update_view_extra(view_id, &mut folder, extra, user.uid).await?;
  update_workspace_folder_data(
    &state.metrics.appflowy_web_metrics,
    &state.ws_server,
    user,
    workspace_id,
    folder_update,
  )
  .await?;

  Ok(())
}

#[allow(clippy::too_many_arguments)]
pub async fn favorite_page(
  state: &AppState,
  user: RealtimeUser,
  workspace_id: Uuid,
  view_id: &str,
  is_favorite: bool,
  is_pinned: bool,
) -> Result<(), AppError> {
  let mut folder = state.ws_server.get_folder(workspace_id).await?;
  let folder_update =
    update_favorite_view(view_id, &mut folder, is_favorite, is_pinned, user.uid).await?;
  update_workspace_folder_data(
    &state.metrics.appflowy_web_metrics,
    &state.ws_server,
    user,
    workspace_id,
    folder_update,
  )
  .await?;

  Ok(())
}

static INVALID_URL_CHARS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^\w-]").unwrap());

fn replace_invalid_url_chars(input: &str) -> String {
  INVALID_URL_CHARS.replace_all(input, "-").to_string()
}

fn generate_publish_name(view_id: &str, name: &str) -> String {
  let id_len = view_id.len();
  let name = replace_invalid_url_chars(name);
  let name_len = name.len();
  // The backend limits the publish name to a maximum of 50 characters.
  // If the combined length of the ID and the name exceeds 50 characters,
  // we will truncate the name to ensure the final result is within the limit.
  // The name should only contain alphanumeric characters and hyphens.
  let result = format!(
    "{}-{}",
    &name[..std::cmp::min(49 - id_len, name_len)],
    view_id
  );
  result
}

#[allow(clippy::too_many_arguments)]
pub async fn publish_page(
  state: &AppState,
  uid: i64,
  user_uuid: Uuid,
  workspace_id: Uuid,
  view_id: Uuid,
  visible_database_view_ids: Option<Vec<Uuid>>,
  publish_name: Option<impl ToString>,
  comments_enabled: bool,
  duplicate_enabled: bool,
) -> Result<(), AppError> {
  let folder = state.ws_server.get_folder(workspace_id).await?;
  let view = folder
    .get_view(&view_id.to_string(), uid)
    .ok_or(AppError::InvalidFolderView(format!(
      "View {} not found",
      view_id
    )))?;
  let icon = view
    .icon
    .as_ref()
    .map(|icon| to_dto_view_icon(icon.clone()));
  let metadata = PublishViewMetaData {
    view: PublishViewInfo {
      view_id: view_id.to_string(),
      name: view.name.clone(),
      icon,
      layout: to_dto_view_layout(&view.layout),
      extra: view.extra.clone(),
      created_by: view.created_by,
      last_edited_by: view.last_edited_by,
      last_edited_time: view.last_edited_time,
      created_at: view.created_at,
      child_views: None,
    },
    // Note: The use of child views and ancestor views are going to be deprecated in
    // appflowy web as there is now endpoint to obtain published outline.
    child_views: vec![],
    ancestor_views: vec![],
  };

  let publish_data = match view.layout {
    collab_folder::ViewLayout::Document => {
      generate_publish_data_for_document(&state.collab_storage, uid, workspace_id, view_id).await
    },
    collab_folder::ViewLayout::Grid
    | collab_folder::ViewLayout::Board
    | collab_folder::ViewLayout::Calendar => {
      generate_publish_data_for_database(
        &state.pg_pool,
        &state.collab_storage,
        uid,
        workspace_id,
        view_id,
        visible_database_view_ids,
      )
      .await
    },
    collab_folder::ViewLayout::Chat => Err(AppError::InvalidRequest(
      "AI Chat cannot be published".to_string(),
    )),
  }?;
  state
    .published_collab_store
    .publish_collabs(
      vec![PublishCollabItem {
        meta: PublishCollabMetadata {
          view_id,
          publish_name: publish_name
            .map(|name| name.to_string())
            .unwrap_or_else(|| generate_publish_name(&view.id, &view.name)),
          metadata: serde_json::value::to_value(metadata).unwrap(),
        },
        data: publish_data,
        comments_enabled,
        duplicate_enabled,
      }],
      &workspace_id,
      &user_uuid,
    )
    .await?;
  Ok(())
}

async fn generate_publish_data_for_document(
  collab_storage: &Arc<dyn CollabStore>,
  uid: i64,
  workspace_id: Uuid,
  view_id: Uuid,
) -> Result<Vec<u8>, AppError> {
  let collab = collab_storage
    .get_full_encode_collab(
      GetCollabOrigin::User { uid },
      &workspace_id,
      &view_id,
      CollabType::Document,
    )
    .await
    .map(|v| v.encoded_collab)?;
  Ok(collab.doc_state.to_vec())
}

async fn generate_publish_data_for_database(
  pg_pool: &PgPool,
  collab_storage: &Arc<dyn CollabStore>,
  uid: i64,
  workspace_id: Uuid,
  view_id: Uuid,
  visible_database_view_ids: Option<Vec<Uuid>>,
) -> Result<Vec<u8>, AppError> {
  let (_, ws_db) = get_latest_workspace_database(
    collab_storage,
    pg_pool,
    GetCollabOrigin::User { uid },
    workspace_id,
  )
  .await?;
  let db_oid = {
    ws_db
      .get_database_meta_with_view_id(&view_id.to_string())
      .ok_or(AppError::NoRequiredData(format!(
        "Database view {} not found",
        view_id
      )))?
      .database_id
  };
  let db_oid = Uuid::parse_str(&db_oid)?;
  let (db_collab, db_body) =
    get_latest_collab_database_body(collab_storage, workspace_id, db_oid).await?;
  let inline_view_id = {
    let txn = db_collab.transact();
    db_body.get_inline_view_id(&txn)
  };
  let row_ids: Vec<_> = {
    let txn = db_collab.transact();
    db_body
      .views
      .get_row_orders(&txn, &inline_view_id)
      .iter()
      .flat_map(|ro| Uuid::parse_str(&ro.id))
      .collect()
  };
  let encoded_rows = batch_get_latest_collab_encoded(
    collab_storage,
    GetCollabOrigin::User { uid },
    workspace_id,
    &row_ids,
    CollabType::DatabaseRow,
  )
  .await?;
  let row_data: HashMap<_, Vec<u8>> = encoded_rows
    .into_iter()
    .map(|(oid, encoded_collab)| (oid, encoded_collab.doc_state.to_vec()))
    .collect();

  let row_document_ids: Vec<_> = row_ids
    .iter()
    .filter_map(|row_id| {
      db_body
        .block
        .get_row_document_id(&RowId::from(row_id.to_owned()))
        .and_then(|doc_id| Uuid::parse_str(&doc_id).ok())
    })
    .collect();
  let encoded_row_documents = batch_get_latest_collab_encoded(
    collab_storage,
    GetCollabOrigin::User { uid },
    workspace_id,
    &row_document_ids,
    CollabType::Document,
  )
  .await?;
  let row_document_data: HashMap<_, _> = encoded_row_documents
    .into_iter()
    .map(|(oid, encoded_collab)| (oid, encoded_collab.doc_state.to_vec()))
    .collect();

  let data = PublishDatabaseData {
    database_collab: collab_to_doc_state(db_collab, CollabType::Database).await?,
    database_row_collabs: row_data,
    database_row_document_collabs: row_document_data,
    visible_database_view_ids: visible_database_view_ids.unwrap_or(vec![view_id]),
    database_relations: HashMap::from([(db_oid, view_id)]),
  };
  Ok(serde_json::ser::to_vec(&data)?)
}

pub async fn unpublish_page(
  publish_collab_store: &dyn PublishedCollabStore,
  workspace_id: Uuid,
  user_uuid: Uuid,
  view_id: Uuid,
) -> Result<(), AppError> {
  publish_collab_store
    .unpublish_collabs(&workspace_id, &[view_id], &user_uuid)
    .await
}

pub async fn get_page_view_collab(
  pg_pool: &PgPool,
  collab_storage: &Arc<dyn CollabStore>,
  collab_instance_cache: &impl WorkspaceCollabInstanceCache,
  uid: i64,
  workspace_id: Uuid,
  view_id: Uuid,
) -> Result<PageCollab, AppError> {
  let folder = collab_instance_cache.get_folder(workspace_id).await?;
  let view = folder.get_view(&view_id.to_string(), uid);
  if let Some(view) = view {
    get_page_view_collab_for_view_with_parent(
      &folder,
      &view,
      pg_pool,
      collab_storage,
      &workspace_id,
      &view_id,
      uid,
    )
    .await
  } else {
    get_page_view_collab_for_orphaned_view(pg_pool, collab_storage, &view_id, uid, &workspace_id)
      .await
  }
}

async fn get_page_view_collab_for_orphaned_view(
  pg_pool: &PgPool,
  collab_storage: &Arc<dyn CollabStore>,
  view_id: &Uuid,
  uid: i64,
  workspace_id: &Uuid,
) -> Result<PageCollab, AppError> {
  // Query af_collab_member_invite to detect the actual view layout.
  // When a view is not found in the folder (e.g. collaborator's uid not in the folder context),
  // we must not blindly assume Document type — Grid/Board/Calendar views store data differently.
  #[derive(sqlx::FromRow)]
  struct InviteInfo {
    view_layout: i32,
    send_uid: i64,
  }
  let invite_info = sqlx::query_as::<_, InviteInfo>(
    "SELECT view_layout, send_uid FROM af_collab_member_invite WHERE oid = $1 LIMIT 1",
  )
  .bind(view_id.to_string())
  .fetch_optional(pg_pool)
  .await
  .unwrap_or(None);

  // view_layout: 0=Document, 1=Grid, 2=Board, 3=Calendar, 4=Chat
  let is_database_view = invite_info
    .as_ref()
    .map(|i| i.view_layout >= 1 && i.view_layout <= 3)
    .unwrap_or(false);

  if is_database_view {
    let layout = match invite_info.as_ref().map(|i| i.view_layout).unwrap_or(1) {
      2 => ViewLayout::Board,
      3 => ViewLayout::Calendar,
      _ => ViewLayout::Grid,
    };
    let data = get_page_collab_data_for_database(pg_pool, collab_storage, uid, workspace_id, view_id)
      .await
      .map_err(|err| {
        AppError::InvalidFolderView(format!(
          "Unable to get page collab data for database view {}: {}",
          view_id, err
        ))
      })?;
    let owner_uid = invite_info.as_ref().map(|i| i.send_uid);
    let owner = match owner_uid {
      Some(o_uid) => select_web_user_from_uid(pg_pool, o_uid).await?,
      None => None,
    };
    return Ok(PageCollab {
      view: FolderView {
        view_id: *view_id,
        parent_view_id: None,
        prev_view_id: None,
        name: "".to_string(),
        icon: None,
        is_space: false,
        is_private: false,
        is_published: false,
        is_favorite: false,
        layout,
        created_at: Default::default(),
        created_by: owner_uid,
        last_edited_by: None,
        last_edited_time: Default::default(),
        is_locked: Some(false),
        extra: None,
        children: vec![],
      },
      data,
      owner,
      last_editor: None,
    });
  }

  let data = get_page_collab_data_for_document(collab_storage, uid, workspace_id, view_id)
    .await
    .map_err(|err| {
      AppError::InvalidFolderView(format!(
        "Unable to get page collab data for view {}: {}",
        view_id, err
      ))
    })?;
  let metadata = select_collab_meta_from_af_collab(pg_pool, view_id, &CollabType::Document)
    .await?
    .ok_or(AppError::Internal(anyhow::anyhow!(
      "unable to find collab metadata"
    )))?;
  let owner = select_web_user_from_uid(pg_pool, metadata.owner_uid).await?;

  Ok(PageCollab {
    view: FolderView {
      view_id: *view_id,
      parent_view_id: None,
      prev_view_id: None,
      name: "".to_string(),
      icon: None,
      is_space: false,
      is_private: false,
      is_published: false,
      is_favorite: false,
      layout: ViewLayout::Document,
      created_at: metadata.created_at.unwrap_or_default(),
      created_by: Some(metadata.owner_uid),
      last_edited_by: None,
      last_edited_time: Default::default(),
      is_locked: Some(false),
      extra: None,
      children: vec![],
    },
    data,
    owner: owner.clone(),
    last_editor: None,
  })
}

async fn get_page_view_collab_for_view_with_parent(
  folder: &Folder,
  view: &View,
  pg_pool: &PgPool,
  collab_storage: &Arc<dyn CollabStore>,
  workspace_id: &Uuid,
  view_id: &Uuid,
  uid: i64,
) -> Result<PageCollab, AppError> {
  let owner = match view.created_by {
    Some(uid) => select_web_user_from_uid(pg_pool, uid).await?,
    None => None,
  };
  let last_editor = match view.last_edited_by {
    Some(uid) => select_web_user_from_uid(pg_pool, uid).await?,
    None => None,
  };
  let publish_view_ids = select_published_view_ids_for_workspace(pg_pool, *workspace_id)
    .await
    .map_err(|err| {
      AppError::Internal(anyhow::anyhow!(
        "Unable to obtain published view id for workspace {}: {}",
        workspace_id,
        err
      ))
    })?;
  let publish_view_ids: HashSet<_> = publish_view_ids.into_iter().collect();
  let parent_view_id = Uuid::parse_str(&view.parent_view_id).ok();
  let folder_view = FolderView {
    view_id: *view_id,
    parent_view_id,
    prev_view_id: get_prev_view_id(folder, view_id, uid),
    name: view.name.clone(),
    icon: view
      .icon
      .as_ref()
      .map(|icon| to_dto_view_icon(icon.clone())),
    is_space: check_if_view_is_space(view),
    is_private: false,
    is_favorite: view.is_favorite,
    is_published: publish_view_ids.contains(view_id),
    layout: to_dto_view_layout(&view.layout),
    created_at: DateTime::from_timestamp(view.created_at, 0).unwrap_or_default(),
    created_by: view.created_by,
    last_edited_by: view.last_edited_by,
    last_edited_time: DateTime::from_timestamp(view.last_edited_time, 0).unwrap_or_default(),
    is_locked: view.is_locked,
    extra: view.extra.as_ref().map(|e| parse_extra_field_as_json(e)),
    children: vec![],
  };
  let page_collab_data = match view.layout {
    collab_folder::ViewLayout::Document => {
      get_page_collab_data_for_document(collab_storage, uid, workspace_id, view_id).await
    },
    collab_folder::ViewLayout::Grid
    | collab_folder::ViewLayout::Board
    | collab_folder::ViewLayout::Calendar => {
      get_page_collab_data_for_database(pg_pool, collab_storage, uid, workspace_id, view_id).await
    },
    collab_folder::ViewLayout::Chat => Err(AppError::InvalidRequest(
      "Page view for AI chat is not supported at the moment".to_string(),
    )),
  }?;

  let page_collab = PageCollab {
    view: folder_view,
    data: page_collab_data,
    owner,
    last_editor,
  };

  Ok(page_collab)
}

async fn get_page_collab_data_for_database(
  pg_pool: &PgPool,
  collab_storage: &Arc<dyn CollabStore>,
  uid: i64,
  workspace_id: &Uuid,
  view_id: &Uuid,
) -> Result<PageCollabData, AppError> {
  let client_id = default_client_id();
  let ws_db_oid = select_workspace_database_oid(pg_pool, workspace_id)
    .await
    .map_err(|err| {
      AppError::Internal(anyhow::anyhow!(
        "Unable to find workspace database oid for {}: {}",
        workspace_id,
        err
      ))
    })?;
  let ws_db_collab = get_latest_collab(
    collab_storage,
    GetCollabOrigin::Server, // WorkspaceDatabase is a workspace-level resource; collaborators don't have direct member access to it
    *workspace_id,
    ws_db_oid,
    CollabType::WorkspaceDatabase,
    client_id,
  )
  .await?;
  let ws_db_body = WorkspaceDatabase::open(ws_db_collab).map_err(|err| {
    AppError::Internal(anyhow!("Failed to open workspace database body: {}", err))
  })?;
  let db_oid = {
    ws_db_body
      .get_database_meta_with_view_id(&view_id.to_string())
      .ok_or(AppError::NoRequiredData(format!(
        "Database view {} not found",
        view_id
      )))?
      .database_id
  };
  let db = collab_storage
    .get_full_encode_collab(
      GetCollabOrigin::User { uid },
      workspace_id,
      &Uuid::parse_str(&db_oid)?,
      CollabType::Database,
    )
    .await
    .map(|v| v.encoded_collab)?;
  let options =
    CollabOptions::new(db_oid.to_string(), client_id).with_data_source(db.clone().into());
  let db_collab = Collab::new_with_options(CollabOrigin::Server, options).map_err(|err| {
    AppError::Internal(anyhow!(
      "Unable to create collab from object id {}: {}",
      &db_oid,
      err
    ))
  })?;
  let db_body = DatabaseBody::from_collab(
    &db_collab,
    Arc::new(NoPersistenceDatabaseCollabService::new(client_id)),
    None,
  )
  .ok_or_else(|| AppError::RecordNotFound("no database body found".to_string()))?;
  let inline_view_id = {
    let txn = db_collab.transact();
    db_body.get_inline_view_id(&txn)
  };
  let row_ids: Vec<_> = {
    let txn = db_collab.transact();
    db_body
      .views
      .get_row_orders(&txn, &inline_view_id)
      .iter()
      .flat_map(|ro| Uuid::parse_str(&ro.id).ok())
      .collect()
  };
  let queries: Vec<QueryCollab> = row_ids
    .iter()
    .map(|row_id| QueryCollab {
      object_id: *row_id,
      collab_type: CollabType::DatabaseRow,
    })
    .collect();
  let row_query_collab_results = collab_storage
    .batch_get_collab(&uid, *workspace_id, queries)
    .await;
  let row_data = tokio::task::spawn_blocking(move || {
    let row_collabs: HashMap<_, _> = row_query_collab_results
      .into_par_iter()
      .filter_map(|(row_id, query_collab_result)| match query_collab_result {
        QueryCollabResult::Success { encode_collab_v1 } => {
          let decoded_result = EncodedCollab::decode_from_bytes(&encode_collab_v1);
          match decoded_result {
            Ok(decoded) => Some((row_id, decoded.doc_state.to_vec())),
            Err(err) => {
              tracing::error!("Failed to decode collab for row {}: {}", row_id, err);
              None
            },
          }
        },
        QueryCollabResult::Failed { error } => {
          tracing::error!("Failed to get collab: {:?}", error);
          None
        },
      })
      .collect();
    row_collabs
  })
  .await
  .map_err(|err| {
    AppError::Internal(anyhow::anyhow!(
      "Unable to get row data for database {}: {}",
      &db_oid,
      err
    ))
  })?;

  Ok(PageCollabData {
    encoded_collab: db.doc_state.to_vec(),
    row_data,
  })
}

async fn get_page_collab_data_for_document(
  collab_storage: &Arc<dyn CollabStore>,
  uid: i64,
  workspace_id: &Uuid,
  view_id: &Uuid,
) -> Result<PageCollabData, AppError> {
  let collab = collab_storage
    .get_full_encode_collab(
      GetCollabOrigin::User { uid },
      workspace_id,
      view_id,
      CollabType::Document,
    )
    .await
    .map(|v| v.encoded_collab)?;

  Ok(PageCollabData {
    encoded_collab: collab.doc_state.clone().to_vec(),
    row_data: HashMap::default(),
  })
}

#[allow(clippy::too_many_arguments)]
pub async fn create_database_view(
  state: &AppState,
  user: RealtimeUser,
  workspace_id: Uuid,
  database_view_id: &Uuid,
  view_layout: &ViewLayout,
  name: Option<&str>,
) -> Result<(), AppError> {
  let database_layout = match view_layout {
    ViewLayout::Grid => DatabaseLayout::Grid,
    ViewLayout::Board => DatabaseLayout::Board,
    ViewLayout::Calendar => DatabaseLayout::Calendar,
    _ => {
      return Err(AppError::InvalidRequest(
        "The layout type is not supported for database view creation".to_string(),
      ))
    },
  };

  let client_id = default_client_id();
  let timestamp = collab_database::database::timestamp();
  let uid = user.uid;
  let collab_origin = GetCollabOrigin::User { uid };
  let (_, workspace_database) = get_latest_workspace_database(
    &state.collab_storage,
    &state.pg_pool,
    collab_origin,
    workspace_id,
  )
  .await?;
  let database_id: Uuid = workspace_database
    .get_database_meta_with_view_id(&database_view_id.to_string())
    .ok_or(AppError::NoRequiredData(format!(
      "Database view {} not found",
      database_view_id
    )))?
    .database_id
    .parse()?;
  let mut database_collab = get_latest_collab(
    &state.collab_storage,
    GetCollabOrigin::User { uid },
    workspace_id,
    database_id,
    CollabType::Database,
    client_id,
  )
  .await?;

  let database_body = DatabaseBody::from_collab(
    &database_collab,
    Arc::new(NoPersistenceDatabaseCollabService::new(client_id)),
    None,
  )
  .ok_or_else(|| AppError::RecordNotFound("no database body found".to_string()))?;
  let (row_orders, field_orders, fields) = {
    let txn = database_collab.transact();
    let inline_view_id = database_body.get_inline_view_id(&txn);
    let row_orders = database_body.views.get_row_orders(&txn, &inline_view_id);
    let field_orders = database_body.views.get_field_orders(&txn, &inline_view_id);
    let fields = database_body.fields.get_all_fields(&txn);
    (row_orders, field_orders, fields)
  };
  let LinkedViewDependencies {
    layout_settings,
    field_settings,
    group_settings,
    deps_fields,
  } = resolve_dependencies_when_create_database_linked_view(database_layout, &fields)?;
  let new_view_id = Uuid::new_v4();
  let database_encoded_update = {
    let mut txn = database_collab.transact_mut();
    let deps_field_setting = vec![default_field_settings_by_layout_map()];
    let params = CreateViewParams {
      database_id: database_id.to_string(),
      view_id: new_view_id.to_string(),
      name: name.unwrap_or_default().to_string(),
      layout: database_layout,
      layout_settings,
      filters: vec![],
      group_settings,
      sorts: vec![],
      field_settings,
      created_at: timestamp,
      modified_at: timestamp,
      deps_fields,
      deps_field_setting,
    };
    database_body
      .create_linked_view(&mut txn, params, field_orders, row_orders)
      .map_err(|err| {
        AppError::Internal(anyhow!(
          "Unable to create linked view for database view {}: {}",
          database_view_id,
          err
        ))
      })?;
    txn.encode_update_v1()
  };
  let collab_origin = GetCollabOrigin::User { uid };
  let (workspace_database_id, mut workspace_database) = get_latest_workspace_database(
    &state.collab_storage,
    &state.pg_pool,
    collab_origin.clone(),
    workspace_id,
  )
  .await?;
  let workspace_database_update = add_new_database_view_for_workspace_database(
    &mut workspace_database,
    &database_id.to_string(),
    &new_view_id,
  )
  .await?;
  let mut folder = state.ws_server.get_folder(workspace_id).await?;
  let folder_update = add_new_view_to_folder(
    uid,
    database_view_id,
    &new_view_id,
    &mut folder,
    name,
    to_folder_view_layout(view_layout.clone()),
  )
  .await?;

  update_database_data(
    &state.metrics.appflowy_web_metrics,
    &state.ws_server,
    user.clone(),
    workspace_id,
    database_id,
    database_encoded_update,
  )
  .await?;
  update_workspace_database_data(
    &state.metrics.appflowy_web_metrics,
    &state.ws_server,
    user.clone(),
    workspace_id,
    workspace_database_id,
    workspace_database_update,
  )
  .await?;
  update_workspace_folder_data(
    &state.metrics.appflowy_web_metrics,
    &state.ws_server,
    user,
    workspace_id,
    folder_update,
  )
  .await?;

  Ok(())
}

#[instrument(level = "debug", skip_all)]
#[allow(clippy::too_many_arguments)]
async fn update_collab_data_with_timeout(
  appflowy_web_metrics: &AppFlowyWebMetrics,
  update_publisher: &impl CollabUpdatePublisher,
  user: RealtimeUser,
  workspace_id: Uuid,
  object_id: Uuid,
  collab_type: CollabType,
  update: Vec<u8>,
  error_context: &str,
) -> Result<(), AppError> {
  appflowy_web_metrics.record_update_size_bytes(update.len());

  let origin = CollabOrigin::Client(CollabClient::new(user.uid, user.device_id.clone()));
  let result =
    update_publisher.publish_update(workspace_id, object_id, collab_type, &origin, update);

  let resp = timeout_at(
    tokio::time::Instant::now() + Duration::from_millis(2000),
    result,
  )
  .await
  .map_err(|err| {
    appflowy_web_metrics.incr_apply_update_timeout_count(1);
    AppError::Internal(anyhow!(
      "Failed to receive apply update within timeout: {}",
      err
    ))
  })?;

  match resp {
    Ok(_) => Ok(()),
    Err(err) => {
      appflowy_web_metrics.incr_apply_update_failure_count(1);
      Err(AppError::Internal(anyhow!(
        "Failed to apply {} update: {}",
        error_context,
        err
      )))
    },
  }
}

#[instrument(level = "debug", skip_all)]
pub async fn update_page_collab_data(
  state: &AppState,
  user: RealtimeUser,
  workspace_id: Uuid,
  object_id: Uuid,
  collab_type: CollabType,
  doc_state: Vec<u8>,
) -> Result<(), AppError> {
  state
    .metrics
    .appflowy_web_metrics
    .record_update_size_bytes(doc_state.len());
  let origin = CollabOrigin::Client(CollabClient::new(user.uid, user.device_id.clone()));
  state
    .ws_server
    .publish_update(workspace_id, object_id, collab_type, &origin, doc_state)
    .await?;

  Ok(())
}

#[instrument(level = "debug", skip_all)]
pub async fn update_workspace_folder_data(
  appflowy_web_metrics: &AppFlowyWebMetrics,
  update_publisher: &impl CollabUpdatePublisher,
  user: RealtimeUser,
  workspace_id: Uuid,
  update: Vec<u8>,
) -> Result<(), AppError> {
  update_collab_data_with_timeout(
    appflowy_web_metrics,
    update_publisher,
    user,
    workspace_id,
    workspace_id,
    CollabType::Folder,
    update,
    "folder",
  )
  .await
}

#[instrument(level = "debug", skip_all)]
pub async fn update_workspace_database_data(
  appflowy_web_metrics: &AppFlowyWebMetrics,
  update_publisher: &impl CollabUpdatePublisher,
  user: RealtimeUser,
  workspace_id: Uuid,
  workspace_database_id: Uuid,
  update: Vec<u8>,
) -> Result<(), AppError> {
  update_collab_data_with_timeout(
    appflowy_web_metrics,
    update_publisher,
    user,
    workspace_id,
    workspace_database_id,
    CollabType::WorkspaceDatabase,
    update,
    "workspace database",
  )
  .await
}

#[instrument(level = "debug", skip_all)]
pub async fn update_database_data(
  appflowy_web_metrics: &AppFlowyWebMetrics,
  update_publisher: &impl CollabUpdatePublisher,
  user: RealtimeUser,
  workspace_id: Uuid,
  database_id: Uuid,
  update: Vec<u8>,
) -> Result<(), AppError> {
  update_collab_data_with_timeout(
    appflowy_web_metrics,
    update_publisher,
    user,
    workspace_id,
    database_id,
    CollabType::Database,
    update,
    "database",
  )
  .await
}

pub async fn update_page_mention(
  pg_pool: &PgPool,
  workspace_id: &Uuid,
  view_id: &Uuid,
  uid: i64,
  update: &PageMentionUpdate,
) -> Result<(), AppError> {
  upsert_page_mention(pg_pool, workspace_id, view_id, uid, update).await?;

  if update.require_notification {
    // 获取提及者名称
    let mentioner_name = database::user::select_name_from_uid(pg_pool, uid)
      .await
      .unwrap_or_else(|_| "有人".to_string());

    let payload = serde_json::json!({
      "view_id": view_id,
      "view_name": update.view_name,
      "block_id": update.block_id,
      "mentioned_by": uid,
      "title": "有人提到你",
      "message": format!("{}（{}）在「{}」中@你了，立即查看", mentioner_name, mentioner_name, update.view_name),
    });

    // 获取被提到的人的 UID
    let recipient_uid = database::user::select_uid_from_uuid(pg_pool, &update.person_id).await?;

    use crate::biz::notification::ops::create_workspace_notification;
    if let Err(err) = create_workspace_notification(
      pg_pool,
      workspace_id,
      "mention",
      &payload,
      Some(recipient_uid),
    )
    .await {
      tracing::error!("Failed to create mention notification: {:?}", err);
    }
  }

  Ok(())
}

pub async fn list_page_mentionable_persons_with_access(
  collab_instance_cache: &impl WorkspaceCollabInstanceCache,
  pg_pool: &PgPool,
  workspace_id: &Uuid,
  view_id: &Uuid,
) -> Result<Vec<MentionablePersonWithAccess>, AppError> {
  let mentionable_workspace_members_or_guests =
    select_workspace_mentionable_members_or_guests(pg_pool, workspace_id).await?;
  let user_uuid_with_access =
    get_all_user_uuids_with_access_to_page(collab_instance_cache, pg_pool, workspace_id, view_id)
      .await?;
  let mentionable_persons: Vec<MentionablePerson> = mentionable_workspace_members_or_guests
    .into_iter()
    .map(|person| person.into())
    .collect();
  let mentionable_persons_with_access: Vec<MentionablePersonWithAccess> = mentionable_persons
    .into_iter()
    .map(|person| {
      let person_id = person.uuid;
      MentionablePersonWithAccess {
        person,
        can_access_page: user_uuid_with_access.contains(&person_id),
      }
    })
    .collect();
  Ok(mentionable_persons_with_access)
}

pub async fn get_all_user_uuids_with_access_to_page(
  collab_instance_cache: &impl WorkspaceCollabInstanceCache,
  pg_pool: &PgPool,
  workspace_id: &Uuid,
  view_id: &Uuid,
) -> Result<Vec<Uuid>, AppError> {
  let folder = collab_instance_cache.get_folder(*workspace_id).await?;
  let space = get_space_view_for_current_view(&folder, &view_id.to_string(), DUMMY_UID).ok_or(
    AppError::Internal(anyhow::anyhow!(
      "unable to get space for view id {}",
      view_id
    )),
  )?;
  let is_private = check_if_space_is_private(&folder, &space.id);
  let mut all_access: Vec<Uuid> = vec![];
  let member_access = if is_private {
    let space_owner_uid = space.created_by.ok_or(AppError::Internal(anyhow::anyhow!(
      "unable to find view owner for view: {}",
      view_id
    )))?;
    let space_owner_uuid = select_uuid_from_uid(pg_pool, space_owner_uid).await?;
    vec![space_owner_uuid]
  } else {
    select_workspace_member_uuid_exclude_guest(pg_pool, workspace_id).await?
  };
  let guest_access =
    get_all_user_uuids_with_guest_access_to_page(&folder, pg_pool, workspace_id, view_id).await?;
  all_access.extend(member_access);
  all_access.extend(guest_access);
  Ok(all_access)
}

async fn get_all_user_uuids_with_guest_access_to_page(
  _folder: &Folder,
  _pg_pool: &PgPool,
  _workspace_id: &Uuid,
  _view_id: &Uuid,
) -> Result<Vec<Uuid>, AppError> {
  // Note: the open source version of AppFlowy Cloud does not support guest access, hence this will always return empty.
  Ok(vec![])
}
