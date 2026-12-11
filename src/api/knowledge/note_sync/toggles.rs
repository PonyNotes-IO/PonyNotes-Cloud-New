use anyhow::Result;
use collab_document::{
  blocks::{BlockType, DocumentData},
  importer::md_importer::MDImporter,
};
use serde_json::Value;
use std::collections::{HashMap, HashSet};

pub(super) fn import(id: &str, markdown: String) -> Result<DocumentData> {
  let importer = MDImporter::new(None);
  let has_details = markdown.contains("<details");
  let mut data = importer.import(id, markdown)?;
  if !has_details {
    return Ok(data);
  }
  let root = data.blocks[id].children.clone();
  let Some(siblings) = data.meta.children_map.get(&root) else {
    return Ok(data);
  };
  let mut pending = Vec::new();
  let mut pairs = HashMap::new();
  let mut closing = HashSet::new();
  let Some(texts) = data.meta.text_map.as_ref() else {
    return Ok(data);
  };
  for child in siblings {
    let block = &data.blocks[child];
    if block.ty != BlockType::Paragraph.as_str() {
      continue;
    }
    let Some(text) = block.external_id.as_ref().and_then(|id| texts.get(id)) else {
      continue;
    };
    let delta: Vec<Value> = serde_json::from_str(text)?;
    let [run] = delta.as_slice() else { continue };
    if run
      .get("attributes")
      .is_some_and(|v| v.as_object().is_some_and(|a| !a.is_empty()))
    {
      continue;
    }
    let Some(line) = run["insert"].as_str().map(str::trim) else {
      continue;
    };
    if line == "</details>" {
      if let Some((start, title, open)) = pending.pop() {
        pairs.insert(start, (title, open));
        closing.insert(child.clone());
      }
    } else if let Some((title, open)) = summary(line) {
      pending.push((child.clone(), title.to_owned(), open));
    }
  }
  if pairs.is_empty() {
    return Ok(data);
  }
  let siblings = data.meta.children_map.remove(&root).unwrap_or_default();
  let mut parents = vec![id.to_owned()];
  for child in siblings {
    if closing.contains(&child) {
      parents.pop();
      if let Some(block) = data.blocks.remove(&child) {
        if let Some(text) = block.external_id {
          data.meta.text_map.as_mut().unwrap().remove(&text);
        }
      }
      continue;
    }
    let parent = parents.last().unwrap();
    let children = data.blocks[parent].children.clone();
    data
      .meta
      .children_map
      .entry(children)
      .or_default()
      .push(child.clone());
    let block = data.blocks.get_mut(&child).unwrap();
    block.parent.clone_from(parent);
    if let Some((title, open)) = pairs.remove(&child) {
      // Parse the summary as inline Markdown, just like the title of a heading.
      let title = importer.import(
        id,
        format!("# {}", title.lines().collect::<Vec<_>>().join(" ")),
      )?;
      let title = title
        .meta
        .text_map
        .as_ref()
        .and_then(|texts| {
          title
            .meta
            .children_map
            .get(id)?
            .first()
            .and_then(|key| texts.get(title.blocks.get(key)?.external_id.as_ref()?))
        })
        .cloned()
        .unwrap_or_else(|| "[]".into());
      block.ty = BlockType::ToggleList.to_string();
      block.data.clear();
      block.data.insert("collapsed".into(), (!open).into());
      if let Some(text) = &block.external_id {
        data
          .meta
          .text_map
          .as_mut()
          .unwrap()
          .insert(text.clone(), title);
      }
      parents.push(child);
    }
  }
  Ok(data)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn imports_notion_details_as_native_toggle_blocks() {
    let data = import("page", concat!(
      "Before\n\n<details><summary>Useful **links**</summary>\n\n",
      "- [Notion help](https://notion.com/help)\n\n",
      "<details open>\n<summary>More links</summary>\n\n",
      "1. Nested\n\n</details>\n\n</details>\n\n",
      "```html\n<details><summary>Example</summary></details>\n```\n\n",
      "After\n",
    ).into()).unwrap();
    let root = &data.meta.children_map["page"];
    let toggle = &data.blocks[&root[1]];
    let texts = data.meta.text_map.unwrap();
    assert_eq!(root.len(), 4);
    assert_eq!(toggle.ty, "toggle_list");
    assert_eq!(toggle.data["collapsed"], true);
    assert!(texts[&toggle.id].contains("\"bold\":true"));
    let children = &data.meta.children_map[&toggle.children];
    assert_eq!(children.len(), 2);
    let bullet = &data.blocks[&children[0]];
    assert_eq!(bullet.ty, BlockType::BulletedList.as_str());
    assert!(texts[&bullet.id].contains("https://notion.com/help"));
    let nested = &data.blocks[&children[1]];
    assert_eq!(nested.ty, "toggle_list");
    assert_eq!(nested.data["collapsed"], false);
    assert_eq!(nested.parent, toggle.id);
    assert_eq!(data.blocks[&data.meta.children_map[&nested.children][0]].ty,
        BlockType::NumberedList.as_str());
    assert_eq!(data.blocks[&root[2]].ty, BlockType::Code.as_str());
    assert!(texts[&root[3]].contains("After"));
  }
}

fn summary(line: &str) -> Option<(&str, bool)> {
  let (line, open) = if let Some(rest) = line.strip_prefix("<details>") {
    (rest, false)
  } else {
    (line.strip_prefix("<details open>")?, true)
  };
  let title = line
    .trim()
    .strip_prefix("<summary>")?
    .strip_suffix("</summary>")?;
  Some((title, open))
}
