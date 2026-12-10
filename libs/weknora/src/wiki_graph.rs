//! Compute the overview or one-hop neighborhood from pages already authorized by Cloud.
use crate::library::Rejected;
use crate::text;
use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};

pub(super) fn render(pages: &[Value], status: &str, payload: &Value) -> Result<Value> {
  let mut by_slug = BTreeMap::new();
  let mut summary_for = BTreeMap::new();
  // Lexical ordering selects the same summary when two summaries reference one document.
  for page in pages {
    by_slug.insert(text(page, "slug")?, page);
  }
  for (&slug, page) in &by_slug {
    if page["page_type"] == "summary" {
      for doc in sources(page) {
        summary_for.entry(doc).or_insert(slug);
      }
    }
  }
  let mut edges = BTreeSet::new();
  let mut source_edges = BTreeSet::new();
  let mut neighbors: BTreeMap<&str, BTreeSet<&str>> = by_slug
    .keys()
    .map(|&slug| (slug, BTreeSet::new()))
    .collect();
  let mut connect = |a, b| {
    if a == b || !by_slug.contains_key(a) || !by_slug.contains_key(b) {
      return false;
    }
    neighbors.get_mut(a).unwrap().insert(b);
    neighbors.get_mut(b).unwrap().insert(a);
    true
  };
  for (&slug, page) in &by_slug {
    for target in strings(&page["out_links"]) {
      if connect(slug, target) {
        edges.insert((slug, target));
      }
    }
    for source in strings(&page["in_links"]) {
      connect(source, slug);
    }
    if page["page_type"] != "summary" {
      for doc in sources(page) {
        if let Some(&summary) = summary_for.get(doc) {
          if connect(summary, slug) {
            source_edges.insert((summary, slug));
          }
        }
      }
    }
  }
  for (a, b) in source_edges {
    if !edges.contains(&(b, a)) {
      edges.insert((a, b));
    }
  }
  let center = payload
    .get("center")
    .map(|_| text(payload, "center"))
    .transpose()?;
  let mut selected: Vec<_> = if let Some(center) = center {
    let adjacent = neighbors
      .get(center)
      .ok_or_else(|| anyhow!(Rejected(404)))?;
    std::iter::once(center)
      .chain(adjacent.iter().copied())
      .take(500)
      .collect()
  } else {
    let mut candidates: Vec<_> = by_slug.keys().copied().collect();
    candidates.sort_by_cached_key(|&slug| {
      let page = by_slug[slug];
      let rank = match page["page_type"].as_str() {
        Some("entity" | "concept") => 0,
        Some("synthesis" | "comparison") => 1,
        Some("summary") => 2,
        _ => 3,
      };
      let timestamp = page["updated_at"]
        .as_str()
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok());
      (
        Reverse(neighbors[slug].len()),
        rank,
        Reverse(timestamp),
        slug,
      )
    });
    candidates.truncate(500);
    candidates
  };
  selected.sort_by_key(|&slug| (Reverse(neighbors[slug].len()), slug));
  let subject = |slug: &str| json!({"id":slug,"title":by_slug[slug]["title"],"page_type":by_slug[slug]["page_type"]});
  let nodes: Vec<_> = selected.iter().map(|slug| subject(slug)).collect();
  let included: BTreeSet<_> = selected.into_iter().collect();
  let edges: Vec<_> = edges
    .into_iter()
    .filter(|(a, b)| included.contains(a) && included.contains(b))
    .map(|(a, b)| json!({"source":a,"target":b}))
    .collect();
  let pages: Vec<_> = by_slug.keys().map(|slug| subject(slug)).collect();
  Ok(json!({"status":status,"pages":pages,"nodes":nodes,"edges":edges,"center":center}))
}
fn strings(value: &Value) -> impl Iterator<Item = &str> {
  value
    .as_array()
    .into_iter()
    .flatten()
    .filter_map(Value::as_str)
}
fn sources(page: &Value) -> impl Iterator<Item = &str> {
  strings(&page["source_refs"])
    .map(|s| s.split('|').next().unwrap_or("").trim())
    .filter(|s| !s.is_empty())
}
