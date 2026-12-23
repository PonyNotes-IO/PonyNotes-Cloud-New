use std::collections::{hash_map::Entry, HashMap, HashSet};
use std::str::FromStr;
use std::sync::Arc;

use crate::biz::collab::folder_view::private_space_and_trash_view_ids;
use crate::biz::workspace::page_view::generate_publish_data_for_database;
use crate::state::AppState;
use app_error::AppError;
use appflowy_collaborate::ws2::WorkspaceCollabInstanceCache;
use collab::core::collab::default_client_id;
use collab_database::database::DatabaseBody;
use collab_database::database_trait::NoPersistenceDatabaseCollabService;
use collab_database::entity::{DatabaseView, FieldType};
use collab_database::fields::checkbox_type_option::CheckboxTypeOption;
use collab_database::fields::date_type_option::DateCellData;
use collab_database::fields::media_type_option::{MediaCellData, MediaFileType};
use collab_database::fields::select_type_option::{
  MultiSelectTypeOption, SelectOption, SelectOptionColor, SelectOptionIds, SingleSelectTypeOption,
};
use collab_database::fields::{type_option_cell_reader, Field, TypeOptionCellReader};
use collab_database::rows::{get_field_type_from_cell, Cell, DatabaseRow, Row};
use collab_database::template::entity::CELL_DATA;
use collab_database::template::timestamp_parse::TimestampCellData;
use collab_database::views::{DatabaseLayout, GroupSetting};
use prost::Message;
use serde_json::{json, Value};
use shared_entity::dto::publish_dto::PublishDatabaseData;
use uuid::Uuid;
use yrs::{block::ClientID, Any};

use super::enforce_text_limit;
use crate::biz::collab::utils::collab_from_doc_state;

pub(super) async fn load_inline(
  state: &AppState,
  workspace: Uuid,
  uid: i64,
  blocks: &[(String, Uuid)],
  text: &mut String,
) -> Result<Value, AppError> {
  {
    let folder = state.ws_server.get_folder(workspace).await?;
    let sections = private_space_and_trash_view_ids(uid, &folder)?;
    let inaccessible = || AppError::InvalidRequest("文档引用的数据库不存在或不可访问".into());
    for (_, id) in blocks {
      let mut current = *id;
      let mut visited = HashSet::new();
      while current != workspace {
        if !visited.insert(current)
          || sections.other_private_space_ids.contains(&current)
          || sections.view_ids_in_trash.contains(&current)
        {
          return Err(inaccessible());
        }
        let view = folder
          .get_view(&current.to_string(), uid)
          .ok_or_else(inaccessible)?;
        if current == *id
          && !matches!(
            view.layout,
            collab_folder::ViewLayout::Grid
              | collab_folder::ViewLayout::Board
              | collab_folder::ViewLayout::Calendar
          )
        {
          return Err(inaccessible());
        }
        current = Uuid::parse_str(&view.parent_view_id).map_err(|_| inaccessible())?;
      }
      if visited.is_empty() {
        return Err(inaccessible());
      }
    }
  }
  let mut by_view = HashMap::new();
  let mut snapshots = serde_json::Map::new();
  for (block, view_id) in blocks {
    let snapshot = match by_view.entry(*view_id) {
      Entry::Occupied(entry) => entry.into_mut(),
      Entry::Vacant(entry) => {
        let bytes = generate_publish_data_for_database(
          &state.pg_pool,
          &state.collab_storage,
          uid,
          workspace,
          *view_id,
          None,
        )
        .await?;
        entry.insert(build(text, *view_id, &bytes)?)
      },
    };
    snapshots.insert(block.clone(), Value::clone(snapshot));
  }
  Ok(Value::Object(snapshots))
}

pub(super) fn build(out: &mut String, view_id: Uuid, data: &[u8]) -> Result<Value, AppError> {
  let PublishDatabaseData {
    database_collab,
    database_row_collabs,
    visible_database_view_ids,
    ..
  } = serde_json::from_slice(data).map_err(|_| invalid_database())?;
  let client_id = default_client_id();
  let collab =
    collab_from_doc_state(database_collab, &view_id, client_id).map_err(|_| invalid_database())?;
  let body = DatabaseBody::from_collab(
    &collab,
    Arc::new(NoPersistenceDatabaseCollabService::new(client_id)),
    None,
  )
  .ok_or_else(invalid_database)?;
  let txn = collab.transact();
  let fields = body.fields.get_all_fields(&txn);
  let fields = fields.iter().map(|f| (f.id.as_str(), f)).collect();
  let mut rows = SnapshotRows {
    encoded: database_row_collabs,
    decoded: HashMap::new(),
    client_id,
  };
  let mut views = Vec::new();
  let mut seen = HashSet::new();
  let selected = if visible_database_view_ids.is_empty() {
    std::slice::from_ref(&view_id)
  } else {
    &visible_database_view_ids
  };
  for id in selected.iter().filter(|id| seen.insert(**id)) {
    let view = body
      .views
      .get_view(&txn, &id.to_string())
      .ok_or_else(invalid_database)?;
    views.push(project_view(out, &view, &fields, &mut rows)?);
  }
  Ok(json!({ "version": 2, "views": views }))
}

// flowy-database2 DateCellDataPB stores timestamps as protobuf, whereas
// collab's DateTypeOption reads strings. Ignore private reminder/repeat data.
#[derive(Message)]
struct PublishedDateCell {
  #[prost(int64, optional, tag = "1")]
  timestamp: Option<i64>,
  #[prost(int64, optional, tag = "2")]
  end_timestamp: Option<i64>,
  #[prost(bool, tag = "3")]
  include_time: bool,
  #[prost(bool, tag = "4")]
  is_range: bool,
}

fn normalize_date(cell: &mut Cell) -> Result<(), AppError> {
  let Some(Any::Buffer(bytes)) = cell.get(CELL_DATA) else {
    return Ok(());
  };
  let date = PublishedDateCell::decode(bytes.as_ref()).map_err(|_| invalid_database())?;
  *cell = Cell::from(&DateCellData {
    timestamp: date.timestamp,
    end_timestamp: date.end_timestamp,
    include_time: date.include_time,
    is_range: date.is_range,
    ..Default::default()
  });
  Ok(())
}

struct SnapshotRows {
  encoded: HashMap<Uuid, Vec<u8>>,
  decoded: HashMap<Uuid, Row>,
  client_id: ClientID,
}

impl SnapshotRows {
  fn get(&mut self, id: Uuid) -> Result<&mut Row, AppError> {
    Ok(match self.decoded.entry(id) {
      Entry::Occupied(entry) => entry.into_mut(),
      Entry::Vacant(entry) => {
        let bytes = self.encoded.remove(&id).ok_or_else(invalid_database)?;
        let collab =
          collab_from_doc_state(bytes, &id, self.client_id).map_err(|_| invalid_database())?;
        let row = DatabaseRow::open(id.into(), collab, None)
          .ok()
          .and_then(|row| row.get_row())
          .ok_or_else(invalid_database)?;
        if Uuid::parse_str(&row.id).ok() != Some(id) {
          return Err(invalid_database());
        }
        entry.insert(row)
      },
    })
  }
}

fn project_view(
  out: &mut String,
  view: &DatabaseView,
  fields: &HashMap<&str, &Field>,
  snapshot: &mut SnapshotRows,
) -> Result<Value, AppError> {
  let layout = match view.layout {
    DatabaseLayout::Grid => 1,
    DatabaseLayout::Board => 2,
    DatabaseLayout::Calendar => 3,
  };
  // Row orders are stored independently of client-side filters; publishing them all leaks rows.
  if !view.filters.is_empty() {
    return Err(AppError::InvalidRequest(
      "暂不支持发布启用了筛选的数据库视图，请取消筛选后重试".into(),
    ));
  }
  let ordered_fields: Vec<_> = view
    .field_orders
    .iter()
    .filter_map(|order| fields.get(order.id.as_str()).copied())
    .collect();
  let mut board = if view.layout == DatabaseLayout::Board {
    Board::new(view, &ordered_fields)?
  } else {
    None
  };
  let calendar = if view.layout == DatabaseLayout::Calendar {
    let is_date = |field: &&Field| field.field_type == FieldType::DateTime.value();
    let field = match layout_setting(view, "field_id") {
      Some(Any::String(id)) if !id.is_empty() => ordered_fields
        .iter()
        .copied()
        .find(|field| field.id == id.as_ref())
        .filter(is_date),
      None | Some(Any::String(_)) => {
        let mut dates = ordered_fields.iter().copied().filter(is_date);
        // Only infer a legacy date field when there is no competing date column.
        dates.next().filter(|_| dates.next().is_none())
      },
      _ => None,
    };
    field.filter(|field| visible(view, field))
  } else {
    None
  };
  let columns: Vec<_> = ordered_fields
    .iter()
    .copied()
    .filter(|field| visible(view, field) && board.as_ref().is_none_or(|g| field.id != g.field.id))
    .filter_map(|field| {
      let ty = FieldType::from(field.field_type);
      // Relation cells contain row identifiers, not the related labels shown in the app.
      if ty == FieldType::Relation || field.field_type != ty.value() {
        None
      } else {
        Some((field, ty, reader(field, ty)))
      }
    })
    .collect();
  append(out, &view.name)?;
  let mut names = Vec::with_capacity(columns.len());
  let mut widths = Vec::with_capacity(columns.len());
  let mut wrap = Vec::with_capacity(columns.len());
  let column_types: Vec<_> = columns
    .iter()
    .map(|(_, ty, _)| match ty {
      FieldType::Checkbox => "checkbox",
      FieldType::SingleSelect => "select",
      FieldType::MultiSelect => "multi_select",
      _ => "text",
    })
    .collect();
  let select_columns: HashMap<_, _> = columns
    .iter()
    .enumerate()
    .filter_map(|(index, (field, ty, _))| {
      select_options(field, *ty).map(|options| {
        (
          index,
          options
            .into_iter()
            .map(|option| (option.id, (option.name, option.color)))
            .collect::<HashMap<_, _>>(),
        )
      })
    })
    .collect();
  for (field, _, _) in &columns {
    append(out, &field.name)?;
    names.push(&field.name);
    let settings = view.field_settings.get(&field.id);
    wrap.push(!matches!(
      settings.and_then(|s| s.get("wrap")),
      Some(Any::Bool(false))
    ));
    let width = settings.and_then(|s| s.get("width"));
    widths.push(
      match width {
        Some(Any::BigInt(n)) => Some(*n),
        Some(Any::Number(n)) => Some(*n as i64),
        _ => None,
      }
      .filter(|n| (40..=1000).contains(n)),
    );
  }
  let date_index = calendar.and_then(|date| columns.iter().position(|(f, _, _)| f.id == date.id));
  let mut rows = Vec::new();
  let ungrouped: &[Option<usize>] = if view.layout == DatabaseLayout::Board
    && matches!(
      layout_setting(view, "hide_ungrouped_column"),
      Some(Any::Bool(true))
    ) {
    &[]
  } else {
    &[None]
  };
  // SortMap requires client-only comparators; preserve the snapshot's explicit row order.
  for order in &view.row_orders {
    let id = Uuid::parse_str(&order.id).map_err(|_| invalid_database())?;
    let row = snapshot.get(id)?;
    if !row.visibility || (!row.database_id.is_empty() && row.database_id != view.database_id) {
      continue;
    }
    let board_groups = board.as_mut().map(|board| board.groups(row));
    let groups = board_groups.as_deref().unwrap_or(ungrouped);
    if groups.is_empty() {
      continue;
    }
    let mut date = None;
    if columns.is_empty() && groups.iter().all(Option::is_none) {
      continue;
    }
    let mut media = serde_json::Map::new();
    let mut typed = serde_json::Map::new();
    let mut cells = Vec::with_capacity(columns.len());
    for (index, (field, ty, reader)) in columns.iter().enumerate() {
      let mut cell = row
        .cells
        .get_mut(&field.id)
        .filter(|cell| get_field_type_from_cell::<i64>(cell) == Some(ty.value()));
      if let (FieldType::DateTime, Some(value)) = (*ty, cell.as_deref_mut()) {
        normalize_date(value)?;
        if Some(index) == date_index {
          date = calendar_date(value, reader.as_ref());
        }
      }
      let cell = cell.as_deref();
      let value = match ty {
        FieldType::CreatedTime => {
          reader.stringify_cell(&TimestampCellData::new(Some(row.created_at)).to_cell(*ty))
        },
        FieldType::LastEditedTime => {
          reader.stringify_cell(&TimestampCellData::new(Some(row.modified_at)).to_cell(*ty))
        },
        FieldType::Media => {
          let mut assets = Vec::new();
          let mut links = Vec::new();
          if let Some(cell) = cell {
            for file in MediaCellData::from(cell).files {
              let name = file.name.trim();
              if matches!(file.file_type, MediaFileType::Link) {
                links.push(if name.is_empty() {
                  file.url
                } else {
                  name.to_owned()
                });
              } else {
                let name = if name.is_empty() { "附件" } else { name };
                append(out, name)?;
                assets.push(json!({"name":name,"url":file.url}));
              }
            }
          }
          if !assets.is_empty() {
            media.insert(index.to_string(), json!(assets));
          }
          links.join("\n")
        },
        _ => cell.map_or_else(String::new, |cell| reader.stringify_cell(cell)),
      };
      append(out, &value)?;
      if *ty == FieldType::Checkbox {
        typed.insert(index.to_string(), json!(checkbox_value(cell)));
      } else if let Some(options) = select_columns.get(&index) {
        let ids = cell_text(cell)
          .and_then(|data| SelectOptionIds::from_str(data).ok())
          .unwrap_or_default();
        let mut selected = Vec::new();
        for (name, color) in ids.into_inner().iter().filter_map(|id| options.get(id)) {
          append(out, name)?;
          selected.push(json!({"name": name, "color": format!("{color:?}")}));
        }
        typed.insert(index.to_string(), json!(selected));
      }
      cells.push(value);
    }
    for &group in groups {
      let mut row = json!({ "cells": cells });
      if !typed.is_empty() {
        row["typed"] = json!(typed);
      }
      if !media.is_empty() {
        row["media"] = json!(media);
      }
      if let (Some(board), Some(index)) = (&board, group) {
        let label = &board.labels[index];
        append(out, label)?;
        row["group"] = json!(label);
        row["group_id"] = json!(format!("g{index}"));
      }
      // Only boards fan out a row; a calendar event always has one destination.
      if let Some(date) = date.take() {
        for value in date.values().filter_map(Value::as_str) {
          append(out, value)?;
        }
        row.as_object_mut().unwrap().extend(date);
      }
      rows.push(row);
    }
  }
  let mut projected = json!({ "name": view.name, "layout": layout, "fields": names,
    "widths": widths, "wrap_cell_content": wrap, "column_types": column_types,
    "groups": [], "rows": rows });
  if let Some(index) = columns.iter().position(|(field, _, _)| field.is_primary) {
    projected["primary_index"] = json!(index);
  }
  if view.layout == DatabaseLayout::Calendar {
    if let Some(index) = date_index {
      projected["date_index"] = json!(index);
    }
    for (key, output, max) in [
      ("first_day_of_week", "first_day_of_week", 6),
      ("layout_ty", "calendar_layout", 2),
    ] {
      let value = match layout_setting(view, key) {
        Some(Any::BigInt(n)) => *n,
        Some(Any::Number(n)) if n.fract() == 0.0 => *n as i64,
        _ => continue,
      };
      if (0..=max).contains(&value) {
        projected[output] = json!(value);
      }
    }
    for key in ["show_weekends", "show_week_numbers"] {
      if let Some(Any::Bool(value)) = layout_setting(view, key) {
        projected[key] = json!(value);
      }
    }
  }
  if view.layout == DatabaseLayout::Board {
    for key in ["hide_ungrouped_column", "collapse_hidden_groups"] {
      if let Some(Any::Bool(value)) = layout_setting(view, key) {
        projected[key] = json!(value);
      }
    }
  }
  if let Some(board) = board.filter(|board| board.show_labels) {
    let mut ids = Vec::with_capacity(board.labels.len());
    let mut colors = serde_json::Map::new();
    for (index, label) in board.labels.iter().enumerate() {
      append(out, label)?;
      let id = format!("g{index}");
      if label != "未分组" {
        if let Some(color) = board.colors.get(&id) {
          colors.insert(label.clone(), json!(color));
        }
      }
      ids.push(id);
    }
    projected["groups"] = json!(board.labels);
    projected["group_ids"] = json!(ids);
    projected["group_colors"] = Value::Object(colors);
    projected["group_colors_by_id"] = json!(board.colors);
    if board.ty == FieldType::Checkbox {
      projected["checkbox_groups"] = json!(true);
    }
  }
  Ok(projected)
}

fn calendar_date(
  cell: &Cell,
  reader: &dyn TypeOptionCellReader,
) -> Option<serde_json::Map<String, Value>> {
  let data = DateCellData::from(cell);
  let start = data.timestamp?;
  // The collab reader resolves IANA zones and DST; never pass through arbitrary type options.
  let value = reader.json_cell(cell);
  let day = |key: &str| value[key].as_str().filter(|s| s.len() == 10);
  let time = |key: &str| value[key].as_str()?.get(..5);
  let mut result = serde_json::Map::new();
  result.insert("date".into(), json!(day("pretty_start_date")?));
  result.insert("all_day".into(), json!(!data.include_time));
  if let Some(zone) = value["timezone"].as_str() {
    result.insert("timezone".into(), json!(zone));
  }
  if data.include_time {
    result.insert("start_time".into(), json!(time("pretty_start_time")?));
  }
  if data.is_range && data.end_timestamp.is_some_and(|end| end >= start) {
    if let Some(end) = day("pretty_end_date") {
      result.insert("end_date".into(), json!(end));
      if data.include_time {
        result.insert("end_time".into(), json!(time("pretty_end_time")?));
      }
    }
  }
  Some(result)
}

fn layout_setting<'a>(view: &'a DatabaseView, key: &str) -> Option<&'a Any> {
  view.layout_settings.get(&view.layout)?.get(key)
}

fn visible(view: &DatabaseView, field: &Field) -> bool {
  !matches!(
    view
      .field_settings
      .get(&field.id)
      .and_then(|settings| settings.get("visibility")),
    Some(Any::BigInt(2) | Any::Number(2.0))
  )
}

fn typed_cell<'a>(row: &'a Row, field: &Field, ty: FieldType) -> Option<&'a Cell> {
  let cell = row.cells.get(&field.id)?;
  // A changed field can still contain the old cell's data (including a media URL).
  (get_field_type_from_cell::<i64>(cell) == Some(ty.value())).then_some(cell)
}

fn checkbox_value(cell: Option<&Cell>) -> bool {
  cell.is_some_and(|cell| CheckboxTypeOption.json_cell(cell).as_bool() == Some(true))
}

fn cell_text(cell: Option<&Cell>) -> Option<&str> {
  match cell?.get(CELL_DATA)? {
    Any::String(data) => Some(data.as_ref()),
    _ => None,
  }
}

fn select_options(field: &Field, ty: FieldType) -> Option<Vec<SelectOption>> {
  let data = || field.get_any_type_option(ty.type_id()).unwrap_or_default();
  match ty {
    FieldType::SingleSelect => Some(SingleSelectTypeOption::from(data()).0.options),
    FieldType::MultiSelect => Some(MultiSelectTypeOption::from(data()).0.options),
    _ => None,
  }
}

fn reader(field: &Field, ty: FieldType) -> Box<dyn TypeOptionCellReader> {
  type_option_cell_reader(
    field.get_any_type_option(ty.type_id()).unwrap_or_default(),
    &ty,
  )
}

struct Board<'a> {
  field: &'a Field,
  ty: FieldType,
  labels: Vec<String>,
  colors: HashMap<String, String>,
  indices: HashMap<String, usize>,
  hidden: HashSet<String>,
  show_labels: bool,
}

impl<'a> Board<'a> {
  fn new(view: &DatabaseView, ordered: &[&'a Field]) -> Result<Option<Self>, AppError> {
    let setting = view
      .group_settings
      .first()
      .map(|setting| GroupSetting::try_from(setting.clone()))
      .transpose()
      .map_err(|_| invalid_database())?;
    let field = match &setting {
      Some(setting) => ordered
        .iter()
        .copied()
        .find(|field| field.id == setting.field_id),
      None => ordered
        .iter()
        .copied()
        .find(|field| FieldType::from(field.field_type).can_be_group()),
    };
    let Some(field) = field else {
      return if setting.is_some() {
        Err(invalid_database())
      } else {
        Ok(None)
      };
    };
    let ty = FieldType::from(field.field_type);
    let options = if ty == FieldType::Checkbox {
      Vec::new()
    } else {
      // shortcut: only text-safe status groupings; add other groupings when their visibility is supported.
      select_options(field, ty)
        .ok_or_else(|| AppError::InvalidRequest("暂不支持发布使用此分组方式的看板".into()))?
    };
    let groups = setting.as_ref().map_or(&[][..], |s| s.groups.as_slice());
    let order = groups.iter().map(|group| group.id.as_str());
    let mut hidden: HashSet<_> = groups
      .iter()
      .filter(|group| !group.visible)
      .map(|group| group.id.clone())
      .collect();
    if matches!(
      layout_setting(view, "hide_ungrouped_column"),
      Some(Any::Bool(true))
    ) {
      hidden.insert(field.id.clone());
    }
    let mut board = Self {
      field,
      ty,
      labels: Vec::new(),
      colors: HashMap::new(),
      indices: HashMap::new(),
      hidden,
      show_labels: visible(view, field),
    };
    if ty == FieldType::Checkbox {
      for id in order.chain(["Yes", "No"]) {
        if matches!(id, "Yes" | "No") {
          board.add_group(id, id, None);
        }
      }
    } else {
      let by_id: HashMap<_, _> = options.iter().map(|o| (o.id.as_str(), o)).collect();
      for id in order.chain(options.iter().map(|o| o.id.as_str())) {
        if id == field.id {
          board.add_group(id, "未分组", None);
        } else if let Some(option) = by_id.get(id) {
          board.add_group(id, &option.name, Some(&option.color));
        }
      }
    }
    Ok(Some(board))
  }

  fn add_group(&mut self, id: &str, label: &str, color: Option<&SelectOptionColor>) {
    if self.hidden.contains(id) || self.indices.contains_key(id) {
      return;
    }
    let index = self.labels.len();
    self.indices.insert(id.to_owned(), index);
    self.labels.push(label.to_owned());
    if let Some(color) = color {
      self.colors.insert(format!("g{index}"), format!("{color:?}"));
    }
  }

  fn groups(&mut self, row: &Row) -> Vec<Option<usize>> {
    let cell = typed_cell(row, self.field, self.ty);
    if self.ty == FieldType::Checkbox {
      let id = if checkbox_value(cell) { "Yes" } else { "No" };
      return self
        .indices
        .get(id)
        .map(|&i| self.show_labels.then_some(i))
        .into_iter()
        .collect();
    }
    let ids = cell_text(cell)
      .and_then(|value| SelectOptionIds::from_str(value).ok())
      .unwrap_or_default();
    let mut known = false;
    let mut groups = Vec::new();
    for id in ids.into_inner() {
      // Even a deleted option may still have a hidden group in the stored settings.
      if self.hidden.contains(&id) {
        known = true;
      } else if let Some(&index) = self.indices.get(&id) {
        known = true;
        let group = self.show_labels.then_some(index);
        if !groups.contains(&group) {
          groups.push(group);
        }
      }
    }
    if !known && !self.hidden.contains(&self.field.id) {
      let id = &self.field.id;
      self.add_group(id, "未分组", None);
      groups.push(self.show_labels.then_some(self.indices[id]));
    }
    groups
  }
}

fn append(out: &mut String, text: &str) -> Result<(), AppError> {
  out.push_str(text);
  out.push('\n');
  enforce_text_limit(out)
}

fn invalid_database() -> AppError {
  AppError::InvalidRequest("发布审核无法读取数据库，请检查要发布的视图和数据后重试".into())
}

#[cfg(test)]
mod tests {
  use super::*;
  use collab_database::entity::{CreateDatabaseParams, CreateViewParams};
  use collab_database::fields::date_type_option::DateTypeOption;
  use collab_database::rows::{new_cell_builder, CreateRowParams};
  use collab_database::views::{CalendarLayoutSetting, Group};
  use workspace_template::database::database_collab::create_database_collab;

  #[tokio::test]
  async fn projects_and_moderates_only_selected_snapshot_content() {
    let db = Uuid::from_u128(1);
    let root = Uuid::from_u128(2);
    let board = Uuid::from_u128(3);
    let calendar = Uuid::from_u128(4);
    let legacy_calendar = Uuid::from_u128(8);
    let hidden_calendar = Uuid::from_u128(9);
    let title = Field::from_field_type("Title", FieldType::RichText, true);
    let hidden = Field::from_field_type("Private column", FieldType::RichText, false);
    let media = Field::from_field_type("Media column", FieldType::Media, false);
    let done = Field::from_field_type("Done", FieldType::Checkbox, false);
    let chosen = SelectOption::with_color("Reviewed tag", SelectOptionColor::Purple);
    let chosen_id = chosen.id.clone();
    let unused = SelectOption::with_color("Unused tag", SelectOptionColor::Pink);
    let mut options = SingleSelectTypeOption::default();
    options.options.extend([chosen, unused]);
    let status = Field::from_field_type("Status", FieldType::SingleSelect, false)
      .with_type_option_data(FieldType::SingleSelect, options.into());
    let date = Field::from_field_type("When", FieldType::DateTime, false)
      .with_type_option_data(FieldType::DateTime, DateTypeOption::default_utc().into());
    let board_view = CreateViewParams::new(
      db.to_string(),
      board.to_string(),
      "Board".into(),
      DatabaseLayout::Board,
    )
    .with_groups(vec![GroupSetting {
      groups: vec![Group {
        id: "No".into(),
        visible: false,
      }],
      ..GroupSetting::new(done.id.clone(), FieldType::Checkbox.value(), String::new())
    }
    .into()]);
    let calendar_view = CreateViewParams::new(
      db.to_string(),
      calendar.to_string(),
      "Calendar".into(),
      DatabaseLayout::Calendar,
    )
    .with_layout_setting(
      CalendarLayoutSetting {
        first_day_of_week: 1,
        show_weekends: false,
        ..CalendarLayoutSetting::new(date.id.clone())
      }
      .into(),
    );
    let mut views = vec![
      CreateViewParams::new(
        db.to_string(),
        root.to_string(),
        "Unselected grid".into(),
        DatabaseLayout::Grid,
      ),
      board_view,
      calendar_view,
      CreateViewParams::new(
        db.to_string(),
        legacy_calendar.to_string(),
        "Legacy calendar".into(),
        DatabaseLayout::Calendar,
      ),
      CreateViewParams::new(
        db.to_string(),
        hidden_calendar.to_string(),
        "Hidden dates".into(),
        DatabaseLayout::Calendar,
      )
      .with_layout_setting(CalendarLayoutSetting::new(date.id.clone()).into()),
    ];
    for view in &mut views {
      for id in [&hidden.id, &media.id] {
        view.field_settings.insert(
          id.clone(),
          HashMap::from([("visibility".into(), Any::BigInt(2))]),
        );
      }
      view.field_settings.insert(
        title.id.clone(),
        HashMap::from([
          ("width".into(), Any::BigInt(240)),
          ("wrap".into(), Any::Bool(false)),
        ]),
      );
    }
    views[4].field_settings.insert(
      date.id.clone(),
      HashMap::from([("visibility".into(), Any::BigInt(2))]),
    );
    let cell = |ty, text: &str| {
      let mut cell = new_cell_builder(ty);
      cell.insert(CELL_DATA.into(), text.into());
      cell
    };
    let mut native_date = new_cell_builder(FieldType::DateTime);
    native_date.insert(
      CELL_DATA.into(),
      PublishedDateCell {
        timestamp: Some(1_767_225_600),
        ..Default::default()
      }
      .encode_to_vec()
      .into(),
    );
    let row = CreateRowParams::new(Uuid::from_u128(5), db.to_string()).with_cells(HashMap::from([
      (title.id.clone(), cell(FieldType::RichText, "Reviewed text")),
      (hidden.id.clone(), cell(FieldType::RichText, "Private cell")),
      (
        media.id.clone(),
        cell(FieldType::Media, "https://example.invalid/private-media"),
      ),
      (done.id.clone(), cell(FieldType::Checkbox, "true")),
      (
        status.id.clone(),
        SelectOptionIds::from(vec![chosen_id]).to_cell(FieldType::SingleSelect),
      ),
      (date.id.clone(), native_date),
    ]));
    let encoded = create_database_collab(CreateDatabaseParams {
      database_id: db.to_string(),
      fields: vec![title.clone(), hidden, media, done, date, status],
      rows: vec![
        row,
        CreateRowParams::new(Uuid::from_u128(6), db.to_string()).with_cells(HashMap::from([(
          title.id,
          cell(FieldType::RichText, "Unchecked card"),
        )])),
      ],
      views,
    })
    .await
    .unwrap();
    let mut data = PublishDatabaseData {
      database_collab: encoded
        .encoded_database_collab
        .encoded_collab
        .doc_state
        .to_vec(),
      database_row_collabs: encoded
        .encoded_row_collabs
        .into_iter()
        .map(|row| (row.object_id, row.encoded_collab.doc_state.to_vec()))
        .collect(),
      database_row_document_collabs: HashMap::from([(
        Uuid::from_u128(7),
        b"Private row doc".to_vec(),
      )]),
      visible_database_view_ids: vec![board, calendar, legacy_calendar, hidden_calendar],
      ..Default::default()
    };
    let mut text = String::new();
    let projection = build(&mut text, root, &serde_json::to_vec(&data).unwrap()).unwrap();
    assert_eq!(projection["version"], 2);
    assert_eq!(projection["views"][0]["primary_index"], 0);
    assert_eq!(projection["views"][0]["wrap_cell_content"][0], false);
    assert_eq!(projection["views"][0]["group_ids"], json!(["g0"]));
    assert_eq!(projection["views"][0]["rows"][0]["group_id"], "g0");
    assert_eq!(projection["views"][1]["calendar_layout"], 0);
    let calendar = &projection["views"][1];
    let index = calendar["date_index"].as_u64().unwrap() as usize;
    assert_eq!(calendar["fields"][index], "When");
    assert!(!calendar["rows"][0]["cells"][index]
      .as_str()
      .unwrap()
      .is_empty());
    assert!(projection["views"][3].get("date_index").is_none());
    assert_eq!(projection["views"][1]["rows"][0]["all_day"], true);
    assert_eq!(projection["views"][1]["rows"][0]["timezone"], "Etc/UTC");
    assert!(projection["views"][1]["rows"][0].get("start_time").is_none());
    assert!(projection["views"][3]["rows"][0].get("timezone").is_none());
    assert_eq!(projection["views"].as_array().unwrap().len(), 4);
    assert_eq!(projection["views"][0]["layout"], 2);
    assert_eq!(projection["views"][0]["rows"].as_array().unwrap().len(), 1);
    assert_eq!(projection["views"][0]["rows"][0]["group"], "Yes");
    assert_eq!(projection["views"][0]["groups"], json!(["Yes"]));
    assert_eq!(projection["views"][0]["checkbox_groups"], true);
    assert_eq!(projection["views"][0]["widths"][0], 240);
    assert_eq!(projection["views"][1]["layout"], 3);
    assert_eq!(projection["views"][1]["first_day_of_week"], 1);
    assert_eq!(projection["views"][1]["show_weekends"], false);
    assert_eq!(projection["views"][1]["rows"][0]["date"], "2026-01-01");
    assert!(projection["views"][1]["rows"][1].get("date").is_none());
    assert_eq!(projection["views"][2]["rows"][0]["date"], "2026-01-01");
    assert!(projection["views"][3]["rows"][0].get("date").is_none());
    assert!(!projection["views"][3]["fields"]
      .as_array()
      .unwrap()
      .contains(&json!("When")));
    for visible in [
      "Board",
      "Calendar",
      "Title",
      "Reviewed text",
      "Yes",
      "2026-01-01",
    ] {
      assert!(
        text.lines().any(|line| line == visible),
        "missing {visible}"
      );
    }
    let public_json = projection.to_string();
    for hidden in [
      "Unselected grid",
      "Private column",
      "Private cell",
      "Private row doc",
      "Media column",
      "private-media",
      "Unused tag",
    ] {
      assert!(!text.contains(hidden), "moderated {hidden}");
      assert!(!public_json.contains(hidden), "projected {hidden}");
    }
    data.visible_database_view_ids.clear();
    let bytes = serde_json::to_vec(&data).unwrap();
    let fallback = build(&mut String::new(), root, &bytes).unwrap();
    assert_eq!(fallback["views"][0]["layout"], 1);
    assert_eq!(fallback["views"][0]["name"], "Unselected grid");
    assert_eq!(
      fallback["views"][0]["column_types"],
      json!(["text", "checkbox", "text", "select"])
    );
    assert_eq!(
      fallback["views"][0]["rows"][0]["typed"],
      json!({"1": true, "3": [{"name": "Reviewed tag", "color": "Purple"}]})
    );
    assert_eq!(
      fallback["views"][0]["rows"][1]["typed"],
      json!({"1": false, "3": []})
    );
    assert!(build(&mut "x".repeat(super::super::MAX_TEXT_BYTES), root, &bytes).is_err());
  }

  #[test]
  fn native_calendar_bytes_keep_the_local_day_and_ignore_reminders() {
    let mut option = DateTypeOption::default_utc();
    option.timezone_id = "Asia/Hong_Kong".into();
    let mut cell = new_cell_builder(FieldType::DateTime);
    // 2026-12-21 16:00 UTC, midnight on the 22nd in the field's zone.
    let data = vec![8_u8, 128, 154, 165, 217, 6, 48, 0, 58, 0];
    cell.insert(CELL_DATA.into(), data.into());
    normalize_date(&mut cell).unwrap();
    let date = calendar_date(&cell, &option).unwrap();
    assert_eq!(date["date"], "2026-12-22");
    assert_eq!(date["all_day"], true);
    assert!(!option.stringify_cell(&cell).is_empty());
    cell.insert(CELL_DATA.into(), vec![8_u8, 128].into());
    assert!(normalize_date(&mut cell).is_err());
    cell.insert(CELL_DATA.into(), Vec::<u8>::new().into());
    normalize_date(&mut cell).unwrap();
    assert!(calendar_date(&cell, &option).is_none());
  }

  #[test]
  fn calendar_uses_the_field_zone_and_disallows_stale_range_data() {
    let mut option = DateTypeOption::default_utc();
    option.timezone_id = "Asia/Shanghai".into();
    let mut data = DateCellData::new(1_767_225_600 + 15 * 3600, true, true, "private".into());
    data.end_timestamp = Some(1_767_225_600 + 16 * 3600 + 30 * 60);
    let date = calendar_date(&Cell::from(&data), &option).unwrap();
    assert_eq!(
      Value::Object(date),
      json!({
        "date": "2026-01-01", "start_time": "23:00", "all_day": false,
        "end_date": "2026-01-02", "end_time": "00:30", "timezone": "Asia/Shanghai"
      })
    );
    data.is_range = false;
    let date = calendar_date(&Cell::from(&data), &option).unwrap();
    assert!(!date.contains_key("end_date"));
    assert!(!date.contains_key("end_time"));
    data.is_range = true;
    data.end_timestamp = Some(1_767_225_600);
    assert!(!calendar_date(&Cell::from(&data), &option)
      .unwrap()
      .contains_key("end_date"));
  }

  #[test]
  fn same_named_groups_keep_separate_colors_and_hide_removed_groups() {
    let first = SelectOption::with_color("Same", SelectOptionColor::Pink);
    let second = SelectOption::with_color("Same", SelectOptionColor::Purple);
    let ids = vec![first.id.clone(), second.id.clone()];
    let mut options = MultiSelectTypeOption::default();
    options.0.options.extend([first, second]);
    let field = Field::from_field_type("Tags", FieldType::MultiSelect, false)
      .with_type_option_data(FieldType::MultiSelect, options.into());
    let view = DatabaseView {
      layout: DatabaseLayout::Board,
      group_settings: vec![GroupSetting {
        groups: vec![Group {
          id: "removed".into(),
          visible: false,
        }],
        ..GroupSetting::new(field.id.clone(), field.field_type, String::new())
      }
      .into()],
      ..Default::default()
    };
    let mut board = Board::new(&view, &[&field]).unwrap().unwrap();
    let mut row = Row::new(Uuid::from_u128(1), "db");
    row.cells.insert(
      field.id.clone(),
      SelectOptionIds::from(ids).to_cell(FieldType::MultiSelect),
    );
    assert_eq!(board.groups(&row), vec![Some(0), Some(1)]);
    assert_eq!(board.colors["g0"], "Pink");
    assert_eq!(board.colors["g1"], "Purple");
    row.cells.insert(
      field.id.clone(),
      SelectOptionIds::from(vec!["removed".to_string()]).to_cell(FieldType::MultiSelect),
    );
    assert!(board.groups(&row).is_empty());
    row.cells.clear();
    assert_eq!(board.groups(&row), vec![Some(2)]);
    assert_eq!(board.labels[2], "未分组");
  }

  #[test]
  fn refuses_filtered_views_instead_of_projecting_unfiltered_rows() {
    let view = DatabaseView {
      filters: vec![Default::default()],
      ..Default::default()
    };
    let mut empty = SnapshotRows {
      encoded: HashMap::new(),
      decoded: HashMap::new(),
      client_id: default_client_id(),
    };
    assert!(project_view(&mut String::new(), &view, &HashMap::new(), &mut empty).is_err());
  }
}
