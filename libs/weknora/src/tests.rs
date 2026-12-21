use super::*;
use crate::notes::{document_markdown, note_parts, quick_markdown};
use sha2::Digest;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::thread;

#[tokio::test]
async fn starter_questions_stay_inside_the_granted_documents_and_bases() {
  let allowed = Uuid::new_v4().to_string();
  let sibling = Uuid::new_v4();
  let base = Uuid::new_v4();
  let other = Uuid::new_v4();
  let sources = std::collections::BTreeMap::from([
    (allowed.clone(), json!({"native_base_id":base})),
  ]);
  let (client, task) = mock(vec![(
    format!("GET /api/v1/agents/builtin-smart-reasoning/suggested-questions?limit=6&knowledge_ids={allowed} "),
    200,
    json!({"data":{"questions":[
      {"question":"Sibling question","source":"document","knowledge_id":sibling,"knowledge_base_id":base},
      {"question":"Moved document","source":"document","knowledge_id":allowed,"knowledge_base_id":other},
      {"question":"Allowed question","source":"faq","knowledge_id":allowed,"knowledge_base_id":base}
    ]}}),
  )]);
  let suggestions = agent_library::sample_starter_questions(&client, "key", &sources, true, 6)
    .await
    .unwrap();
  assert_eq!(suggestions.len(), 1);
  assert_eq!(suggestions[0]["question"], "Allowed question");
  task.join().unwrap();
}

#[tokio::test]
async fn ask_ai_lists_all_accessible_business_bases_and_maps_each_workspace() {
  let uid = Uuid::new_v4();
  let wid = Uuid::new_v4();
  let other = Uuid::new_v4();
  let bid = Uuid::new_v4();
  let private = Uuid::new_v4();
  let doc = Uuid::new_v4();
  let engine = Uuid::new_v4();
  let session = library::Session {
    uid,
    user_id: 2,
    workspaces: vec![
      json!({"workspace_id":wid,"workspace_name":"My Workspace","owner_uid":1,"knowledge_role":"member"}),
      json!({"workspace_id":other,"workspace_name":"胡迪","owner_uid":1,"knowledge_role":"member"}),
    ],
  };
  let state = json!({"service":{"api_key":"service-secret"},"workspaces":{
    wid.to_string():{"ready":false},other.to_string():{"ready":true,"id":engine}
  }});
  let config = json!({"bases":{
    bid.to_string():{"workspace_id":wid,"name":"神","visibility":"shared","ready":false},
    private.to_string():{"workspace_id":wid,"name":"Hidden private base","visibility":"private","owner_uuid":Uuid::new_v4()}
  }});
  let (client, task, requests) = mock_recorded(vec![
    (
      format!("GET /api/workspace/{other}/folder?depth=10&root_view_id={other} "),
      200,
      json!({"data":{"view_id":other,"name":"胡迪","children":[]}}),
    ),
    (
      format!("GET /api/v1/knowledge-bases/{engine}/knowledge?page=1&page_size=100 "),
      200,
      json!({"data":[{"id":doc,"knowledge_base_id":engine,"title":"Other workspace import","type":"url","parse_status":"completed"}],"total":1}),
    ),
    (
      format!("POST /api/v1/knowledge-bases/{engine}/hybrid-search "),
      200,
      json!({"data":[{"knowledge_id":doc,"content":"Authorized answer","score":1.0}]}),
    ),
    (
      format!("GET /api/v1/chunks/{doc}?page=1&page_size=25 "),
      200,
      json!({"data":[{"id":"chunk","content":"Original content"}],"total":1}),
    ),
  ]);
  let catalog = agent_library::catalog_with_state(&client, &session, "token", wid, &state, &config)
    .await
    .unwrap();
  let bases = catalog
    .items
    .iter()
    .filter(|item| item["kind"] == "base")
    .collect::<Vec<_>>();
  assert_eq!(
    bases
      .iter()
      .map(|item| item["name"].as_str().unwrap())
      .collect::<Vec<_>>(),
    vec!["My Workspace", "神", "胡迪"]
  );
  assert_eq!(bases[0]["id"], wid.to_string());
  assert_eq!(bases[0]["knowledge_ids"], json!([]));
  assert_eq!(bases[1]["knowledge_ids"], json!([]));
  assert_eq!(bases[2]["knowledge_ids"], json!([doc]));
  let (_, implicit) = agent_library::grant_libraries(
    &catalog, wid, &json!({"kb_selection_mode":"all"}), None, &Default::default(),
  );
  assert!(!implicit.contains_key(&doc.to_string()));
  assert!(catalog
    .items
    .iter()
    .all(|item| item["id"] != private.to_string()));
  assert_eq!(
    catalog.sources[&doc.to_string()]["workspace_id"],
    other.to_string()
  );
  let selected = catalog
    .resolve(
      &[references::Reference {
        kind: "base".into(),
        id: other.to_string(),
      }],
      true,
    )
    .unwrap();
  let (_, selected) = agent_library::grant_libraries(
    &catalog, wid, &json!({"kb_selection_mode":"none"}), Some(selected), &Default::default(),
  );
  assert!(selected.contains_key(&doc.to_string()));
  let result = agent_library::execute_with_state(
    &client,
    &catalog,
    wid,
    &state,
    &config,
    "search_library",
    &json!({"query":"question","base_id":other}),
    Default::default(),
  )
  .await
  .unwrap();
  assert_eq!(result["sources"][0]["content"], "Authorized answer");
  let read = agent_library::execute_with_state(
    &client,
    &catalog,
    wid,
    &state,
    &config,
    "read_library_document",
    &json!({"document_id":doc}),
    Default::default(),
  )
  .await
  .unwrap();
  assert_eq!(read["chunks"][0]["content"], "Original content");
  let mut moved = references::Catalog {
    items: vec![],
    sources: selected.clone(),
  };
  moved.sources.get_mut(&doc.to_string()).unwrap()["workspace_id"] = json!(wid);
  agent_library::retain_grant(&mut moved, &selected);
  assert!(moved.sources.is_empty());
  let mut shared = catalog;
  agent_library::retain_shared(&mut shared, wid);
  assert_eq!(shared.items.len(), 2);
  assert!(shared.sources.is_empty());
  assert!(shared
    .resolve(
      &[references::Reference {
        kind: "base".into(),
        id: other.to_string()
      }],
      true
    )
    .is_err());
  task.join().unwrap();
  assert_eq!(requests.lock().unwrap()[2].1["knowledge_ids"], json!([doc]));
}

#[tokio::test]
async fn mcp_knowledge_checks_titles_and_filters_graph_in_the_mapped_base() {
  let wid = Uuid::new_v4();
  let kb = Uuid::new_v4();
  let id = Uuid::new_v4();
  let session = library::Session {
    uid: Uuid::new_v4(),
    user_id: 1,
    workspaces: vec![json!({"knowledge_role":"admin","workspace_id":wid,"owner_uid":1,"role":"Owner"})],
  };
  let state = json!({"service":{"api_key":"test"},"workspaces":{wid.to_string():{"ready":true,"id":kb}}});
  let folder = (
    format!("GET /api/workspace/{wid}/folder?depth=10&root_view_id={wid} "),
    200,
    json!({"data":{"view_id":wid,"name":"Workspace","children":[]}}),
  );
  let entry = json!({"id":id,"knowledge_base_id":kb,"type":"file","title":"before"});
  let get = (format!("GET /api/v1/knowledge/{id} "), 200, json!({"data":entry}));
  let (client, task, requests) = mock_recorded(vec![
    folder.clone(), get.clone(), folder.clone(), get,
    (
      format!("PUT /api/v1/knowledge/{id} "),
      200,
      json!({"data":{"id":id,"knowledge_base_id":kb,"title":"after"}}),
    ),
    folder,
    (
      format!("POST /api/v1/knowledge-bases/{kb}/graph-search "),
      200,
      json!({"data":{"knowledge_base_id":kb,"entities":[{"id":"entity","knowledge_id":id}],
        "source_chunks":[{"id":"private","knowledge_id":Uuid::new_v4()}]}}),
    ),
    (
      format!("GET /api/v1/knowledge/batch?kb_id={kb}&ids={id} "),
      200,
      json!({"data":[entry]}),
    ),
  ]);
  let mut payload = json!({"workspace_id":wid,"document_id":id,"expected_title":"stale","title":"after"});
  let config = json!({});
  let stale = library::read(&client, &session, "t", "rename_document", &payload, &state, &config).await.unwrap_err();
  assert_eq!(library::status(&stale), 409, "{stale:?}");
  payload["expected_title"] = json!("before");
  let updated = library::read(&client, &session, "t", "rename_document", &payload, &state, &config).await.unwrap();
  assert_eq!(updated["title"], "after");
  let graph = library::read(
    &client, &session, "t", "graph_search", &json!({"workspace_id":wid,"query":"entity"}), &state, &config,
  ).await.unwrap();
  assert_eq!(graph["entities"][0]["id"], "entity");
  assert_eq!(graph["source_chunks"], json!([]));
  task.join().unwrap();
  let requests = requests.lock().unwrap();
  assert_eq!(requests[4].1, json!({"title":"after"}));
  assert_eq!(requests[6].1, json!({"query":"entity"}));
}

#[tokio::test]
async fn document_status_batch_only_returns_requested_visible_entries_in_the_mapped_base() {
  let wid = Uuid::new_v4();
  let kb = Uuid::new_v4();
  let pdf = Uuid::new_v4();
  let foreign = Uuid::new_v4();
  let hidden = Uuid::new_v4();
  let session = library::Session {
    uid: Uuid::new_v4(),
    user_id: 1,
    workspaces: vec![json!({"knowledge_role":"member","workspace_id":wid,"owner_uid":1})],
  };
  let (client, task) = mock(vec![
    (
      format!("GET /api/workspace/{wid}/folder?depth=10&root_view_id={wid} "),
      200,
      json!({"data":{"view_id":wid,"name":"Workspace","children":[]}}),
    ),
    (
      format!("GET /api/v1/knowledge/batch?kb_id={kb}&ids={pdf}&ids={foreign}&ids={hidden} "),
      200,
      json!({"data":[
        {"id":pdf,"knowledge_base_id":kb,"type":"file","parse_status":"completed",
          "created_at":"2026-10-30T15:41:00Z","description":"文".repeat(301),
          "tags":[{"id":"tag-id","name":"Review"}]},
        {"id":foreign,"knowledge_base_id":wid,"type":"file","description":"outside scope"},
        {"id":hidden,"knowledge_base_id":kb,"type":"manual","channel":format!("pn:{}", "a".repeat(40))},
        {"id":Uuid::new_v4(),"knowledge_base_id":kb,"type":"file"}
      ]}),
    ),
  ]);
  let result = library::read(
    &client,
    &session,
    "token",
    "documents",
    &json!({"workspace_id":wid,"document_ids":[pdf,foreign,hidden]}),
    &json!({"service":{"api_key":"test"},"workspaces":{wid.to_string():{"ready":true,"id":kb}}}),
    &json!({}),
  )
  .await
  .unwrap();
  let entries = result["documents"].as_array().unwrap();
  assert_eq!(entries.len(), 1);
  assert_eq!(entries[0]["id"], pdf.to_string());
  assert_eq!(entries[0]["status"], "completed");
  assert_eq!(entries[0]["created_at"], "2026-10-30T15:41:00Z");
  assert_eq!(entries[0]["summary"], "文".repeat(300));
  assert_eq!(entries[0]["tags"], json!(["Review"]));
  task.join().unwrap();
}

#[tokio::test]
async fn history_batches_only_requested_documents_and_rechecks_library_access() {
  let uid = Uuid::new_v4();
  let wid = Uuid::new_v4();
  let other = Uuid::new_v4();
  let private = Uuid::new_v4();
  let local_kb = Uuid::new_v4();
  let other_kb = Uuid::new_v4();
  let first = Uuid::new_v4().to_string();
  let second = Uuid::new_v4().to_string();
  let revoked = Uuid::new_v4().to_string();
  let pending = Uuid::new_v4().to_string();
  let note = Uuid::new_v4().to_string();
  let unrelated = Uuid::new_v4().to_string();
  let session = library::Session {
    uid,
    user_id: 2,
    workspaces: vec![json!({"knowledge_role":"member","workspace_id":wid}), json!({"knowledge_role":"member","workspace_id":other})],
  };
  let state = json!({"service":{"api_key":"service-key"},"workspaces":{
    wid.to_string():{"ready":true,"id":local_kb},
    other.to_string():{"ready":true,"id":other_kb}
  }});
  let config = json!({"bases":{
    private.to_string():{"workspace_id":wid,"visibility":"private","owner_uuid":Uuid::new_v4(),
      "ready":true,"id":private}
  }});
  let entry = |id: &str, kb: Uuid, status: &str| json!({"id":id,"knowledge_base_id":kb,"title":"Imported","type":"url","parse_status":status});
  let mut old_note = entry(&note, local_kb, "completed");
  old_note["channel"] = json!(format!("pn:{}", "a".repeat(40)));
  let ids = [&first, &second, &revoked, &pending, &note]
    .into_iter()
    .map(String::as_str)
    .collect::<std::collections::BTreeSet<_>>()
    .into_iter()
    .collect::<Vec<_>>();
  let query = ids
    .iter()
    .map(|id| format!("ids={id}"))
    .collect::<Vec<_>>()
    .join("&");
  let response = (
    format!("GET /api/v1/knowledge/batch?{query} "),
    200,
    json!({"data":[entry(&first,local_kb,"completed"),entry(&second,other_kb,"completed"),
      entry(&revoked,private,"completed"),entry(&pending,local_kb,"processing"),
      entry(&unrelated,local_kb,"completed"),old_note]}),
  );

  let (client, task) = mock(vec![response.clone(), response]);
  for shared in [false, true] {
    let sources = agent_library::history_sources_with_state(
      &client, &session, wid, shared, &ids, &state, &config,
    )
    .await
    .unwrap();
    assert_eq!(sources.len(), if shared { 1 } else { 2 });
    assert_eq!(sources.contains_key(&second), !shared);
    assert_eq!(sources[&first]["library_id"], wid.to_string());
    assert_eq!(
      sources[&first]["url"],
      format!("ponynotes://knowledge-file?id={first}")
    );
  }
  task.join().unwrap();
}

#[tokio::test]
async fn history_checks_only_saved_note_sources() {
  let workspace = Uuid::new_v4();
  let kb = Uuid::new_v4();
  let visible = Uuid::new_v4();
  let hidden = Uuid::new_v4();
  let visible_copy = Uuid::new_v4().to_string();
  let hidden_copy = Uuid::new_v4().to_string();
  let account = json!({"api_key":"personal-key","workspaces":{
    workspace.to_string():{"id":kb}
  }});
  let entry = |id: &str, view: Uuid| {
    json!({"id":id,"knowledge_base_id":kb,"title":"Synced note",
      "channel":format!("pn:{}", "a".repeat(40)),
      "metadata":{"content":format!("ponynotes://open?viewId={view}&workspaceId={workspace}")}})
  };
  let (client, task) = mock(vec![
    (
      format!("GET /api/v1/knowledge/batch?ids={visible_copy}&ids={hidden_copy} "),
      200,
      json!({"data":[entry(&visible_copy,visible),entry(&hidden_copy,hidden)]}),
    ),
    (
      format!("GET /api/workspace/{workspace}/folder?depth=10&root_view_id={workspace} "),
      200,
      json!({"data":{"view_id":workspace,"name":"Workspace","children":[
        {"view_id":visible,"name":"Note","layout":0,"children":[]}
      ]}}),
    ),
  ]);
  assert!(client
    .agent_history_note_sources(
      &account,
      "cloud-token",
      workspace,
      None,
      &[],
      &HashSet::new()
    )
    .await
    .unwrap()
    .is_empty());
  let visible_id = visible.to_string();
  let hidden_id = hidden.to_string();
  let sources = client
    .agent_history_note_sources(
      &account,
      "cloud-token",
      workspace,
      Some(visible),
      &[&visible_copy, &hidden_copy],
      &HashSet::from([visible_id.as_str(), hidden_id.as_str()]),
    )
    .await
    .unwrap();
  assert_eq!(sources.len(), 2);
  assert_eq!(sources[&visible_copy]["title"], "Synced note");
  assert_eq!(sources[&format!("note:{visible}")]["title"], "Note");
  task.join().unwrap();
}

#[tokio::test]
async fn ask_ai_library_catalog_search_read_and_revocation_use_cloud_permissions() {
  let uid = Uuid::new_v4();
  let wid = Uuid::new_v4();
  let bid = Uuid::new_v4().to_string();
  let private = Uuid::new_v4().to_string();
  let foreign = Uuid::new_v4().to_string();
  let doc = Uuid::new_v4().to_string();
  let other_doc = Uuid::new_v4().to_string();
  let pending = Uuid::new_v4().to_string();
  let session = library::Session {
    uid,
    user_id: 2,
    workspaces: vec![
      json!({"workspace_id":wid,"workspace_name":"Workspace","owner_uid":1,"role":"Member","knowledge_role":"member"}),
    ],
  };
  let state =
    json!({"service":{"api_key":"service-secret"},"workspaces":{wid.to_string():{"ready":false}}});
  let mut config = json!({"bases":{
    &bid:{"id":bid,"workspace_id":wid,"name":"Imported library","owner_uuid":Uuid::new_v4(),"visibility":"shared","ready":true},
    &private:{"id":private,"workspace_id":wid,"name":"Other owner's private library","owner_uuid":Uuid::new_v4(),"visibility":"private","ready":true},
    &foreign:{"id":foreign,"workspace_id":Uuid::new_v4(),"name":"Other workspace","owner_uuid":uid,"visibility":"shared","ready":true}
  }});
  let folder = (
    format!("GET /api/workspace/{wid}/folder?depth=10&root_view_id={wid} "),
    200,
    json!({"data":{"view_id":wid,"name":"Workspace","children":[]}}),
  );
  let entry = |id: &str, status: &str| json!({"id":id,"knowledge_base_id":bid,"title":"Imported web page","type":"url","parse_status":status});
  let (client, task, requests) = mock_recorded(vec![
    folder,
    (
      format!("GET /api/v1/knowledge-bases/{bid}/knowledge?page=1&page_size=100 "),
      200,
      json!({"data":[entry(&doc,"completed"),entry(&other_doc,"completed"),entry(&pending,"processing"),
        {"id":Uuid::new_v4(),"knowledge_base_id":bid,"title":"Hidden note","type":"manual","channel":format!("pn:{}","a".repeat(40)),
          "parse_status":"completed","metadata":{"content":"来源：小马笔记\n\n目录：秘密\n\n页面ID：hidden\n\nprivate"}},
        {"id":Uuid::new_v4(),"knowledge_base_id":bid,"title":"Old quick note copy","type":"manual","channel":format!("pn:{}","b".repeat(40)),
          "parse_status":"completed","metadata":{"content":format!("来源：小马笔记\n\n目录：随手记\n\n所属用户：{uid}\n\nOld note")}}],"total":5}),
    ),
    (
      format!("POST /api/v1/knowledge-bases/{bid}/hybrid-search "),
      200,
      json!({"data":[{"knowledge_id":other_doc,"content":"unselected secret","score":1.0},
        {"knowledge_id":doc,"content":"An imported answer","score":0.9}]}),
    ),
    (
      format!("GET /api/v1/chunks/{doc}?page=1&page_size=25 "),
      200,
      json!({"data":[{"id":"chunk","content":"Full parsed URL content","chunk_index":0,"file_path":"private-storage-secret"}],"total":1}),
    ),
  ]);
  let mut catalog =
    agent_library::catalog_with_state(&client, &session, "cloud-token", wid, &state, &config)
      .await
      .unwrap();
  assert!(catalog
    .items
    .iter()
    .any(|item| item["kind"] == "base" && item["id"] == bid));
  assert!(catalog
    .items
    .iter()
    .any(|item| item["kind"] == "file" && item["id"] == doc));
  assert!(!catalog
    .items
    .iter()
    .any(|item| item["id"] == private || item["id"] == foreign || item["id"] == pending));
  assert_eq!(catalog.sources.len(), 2);
  let selected = catalog
    .resolve(
      &[references::Reference {
        kind: "file".into(),
        id: doc.clone(),
      }],
      true,
    )
    .unwrap();
  let (_, selected) = agent_library::grant_libraries(
    &catalog, wid, &json!({"kb_selection_mode":"all"}), Some(selected), &Default::default(),
  );
  agent_library::retain_grant(&mut catalog, &selected);
  let found = agent_library::execute_with_state(
    &client,
    &catalog,
    wid,
    &state,
    &config,
    "search_library",
    &json!({"query":"imported"}),
    Default::default(),
  )
  .await
  .unwrap();
  assert_eq!(found["sources"].as_array().unwrap().len(), 1);
  assert_eq!(found["sources"][0]["content"], "An imported answer");
  assert_eq!(
    found["sources"][0]["url"],
    format!("ponynotes://knowledge-file?id={doc}")
  );
  let read = agent_library::execute_with_state(
    &client,
    &catalog,
    wid,
    &state,
    &config,
    "read_library_document",
    &json!({"document_id":doc}),
    Default::default(),
  )
  .await
  .unwrap();
  assert_eq!(read["chunks"][0]["content"], "Full parsed URL content");
  assert_eq!(read["has_more"], false);
  assert!(!read.to_string().contains("private-storage-secret"));
  task.join().unwrap();
  let requests = requests.lock().unwrap();
  let search = requests
    .iter()
    .find(|(headers, _)| headers.starts_with("POST "))
    .unwrap();
  assert_eq!(search.1["knowledge_ids"], json!([doc]));
  assert_eq!(search.1["skip_context_enrichment"], true);
  assert!(search
    .0
    .to_ascii_lowercase()
    .contains("x-api-key: service-secret"));
  assert!(!found.to_string().contains("service-secret"));

  config["bases"][&bid]["visibility"] = json!("private");
  let (client, task) = mock(vec![]);
  let mut revoked =
    agent_library::catalog_with_state(&client, &session, "cloud-token", wid, &state, &config)
      .await
      .unwrap();
  agent_library::retain_grant(&mut revoked, &selected);
  assert!(revoked.sources.is_empty());
  assert!(revoked
    .resolve(
      &[references::Reference {
        kind: "file".into(),
        id: doc.clone()
      }],
      true
    )
    .is_err());
  assert_eq!(
    library::status(
      &agent_library::execute_with_state(
        &client,
        &revoked,
        wid,
        &state,
        &config,
        "read_library_document",
        &json!({"document_id":doc}),
        Default::default(),
      )
      .await
      .unwrap_err()
    ),
    403
  );
  assert!(agent_library::catalog_with_state(
    &client,
    &session,
    "cloud-token",
    Uuid::new_v4(),
    &state,
    &config
  )
  .await
  .is_err());
  task.join().unwrap();
}

#[tokio::test]
async fn ask_ai_searches_documents_and_enabled_faq_by_default_and_respects_mentions() {
  use agent_library::{execute_with_state, grant_libraries, SearchOptions};
  let wid = Uuid::from_u128(1);
  let native = Uuid::from_u128(2);
  let faq = Uuid::from_u128(3);
  let doc = Uuid::from_u128(4);
  let container = Uuid::from_u128(5);
  let session = library::Session {
    uid: Uuid::new_v4(),
    user_id: 1,
    workspaces: vec![json!({"workspace_id":wid,"knowledge_role":"member","workspace_name":"项目"})],
  };
  let state = json!({"service":{"api_key":"test"},"workspaces":{wid.to_string():{"ready":true,"id":native}}});
  let config = json!({"bases":{faq.to_string():{"workspace_id":wid,"id":faq,"name":"财务问答","type":"faq","ready":true}}});
  let entry = json!({"knowledge_base_id":faq,"knowledge_id":container,"is_enabled":true,
    "standard_question":"怎样开票？","answers":["申请电子发票。"],"score":0.65});
  let mut disabled = entry.clone();
  disabled["is_enabled"] = json!(false);
  disabled["answers"] = json!(["停用答案"]);
  let mut foreign = entry.clone();
  foreign["knowledge_base_id"] = json!(native);
  let mut moved = entry.clone();
  moved["knowledge_id"] = json!(doc);
  let search_faq = (
    format!("POST /api/v1/knowledge-bases/{faq}/faq/search "),
    200,
    json!({"data":[disabled,foreign,moved,entry]}),
  );
  let search_doc = (
    format!("POST /api/v1/knowledge-bases/{native}/hybrid-search "),
    200,
    json!({"data":[{"knowledge_id":doc,"content":"财务流程","score":0.75}]}),
  );
  let (client, task, requests) = mock_recorded(vec![
    (
      format!("GET /api/workspace/{wid}/folder?depth=10&root_view_id={wid} "),
      200,
      json!({"data":{"view_id":wid,"name":"项目","children":[]}}),
    ),
    (
      format!("GET /api/v1/knowledge-bases/{native}/knowledge?page=1&page_size=100 "),
      200,
      json!({"total":1,"data":[{"id":doc,"knowledge_base_id":native,"type":"file","parse_status":"completed","title":"报销制度"}]}),
    ),
    (
      format!("GET /api/v1/knowledge-bases/{faq}/faq/entries?page=1&page_size=1&is_enabled=true "),
      200,
      json!({"data":{"total":1,"data":[entry]}}),
    ),
    search_doc.clone(), search_faq.clone(), search_doc, search_faq.clone(), search_faq,
    (
      format!("GET /api/v1/knowledge-bases/{faq}/faq/entries?page=1&page_size=25&is_enabled=true "),
      200,
      json!({"data":{"total":1,"data":[disabled,foreign,moved,entry]}}),
    ),
  ]);
  let mut catalog = agent_library::catalog_with_state(&client, &session, "token", wid, &state, &config)
    .await.unwrap();
  let all = json!({"kb_selection_mode":"all","agent_mode":"smart-reasoning","faq_priority_enabled":true,"faq_score_boost":1.2});
  let only_at = json!({"kb_selection_mode":"all","retrieve_kb_only_when_mentioned":true});
  let native_ids = std::collections::BTreeMap::from([(wid.to_string(), native.to_string())]);
  for preset in [&only_at, &json!({"kb_selection_mode":"none"})] {
    let (bases, sources) = grant_libraries(&catalog, wid, preset, None, &native_ids);
    assert!(bases.is_empty() && sources.is_empty());
  }
  let (_, selected) = grant_libraries(&catalog, wid,
    &json!({"kb_selection_mode":"selected","knowledge_bases":[native]}), None, &native_ids);
  assert_eq!(selected.keys().collect::<Vec<_>>(), [&doc.to_string()]);
  let (bases, sources) = grant_libraries(&catalog, wid, &all, None, &native_ids);
  let listing = agent_library::granted_listing(&catalog.items, wid, &bases, &json!({})).unwrap();
  assert_eq!(listing["bases"][1]["type"], "faq");
  agent_library::retain_grant(&mut catalog, &sources);
  let answer = execute_with_state(&client, &catalog, wid, &state, &config, "search_library",
    &json!({"query":"怎样开票？"}), SearchOptions::from_config(&all, false)).await.unwrap();
  assert_eq!(answer["sources"].as_array().unwrap().len(), 2);
  assert_eq!(answer["sources"][0]["content"], "问：怎样开票？\n答：申请电子发票。");
  assert_eq!(answer["sources"][0]["url"], format!("ponynotes://knowledge-file?id={container}"));
  assert_eq!(answer["sources"][1]["content"], "财务流程");
  let mut quick = all.clone();
  quick["agent_mode"] = json!("quick-answer");
  quick["faq_priority_enabled"] = json!(false);
  quick["vector_threshold"] = json!(0.55);
  let answer = execute_with_state(&client, &catalog, wid, &state, &config, "search_library",
    &json!({"query":"查知识库，怎样开票？"}), SearchOptions::from_config(&quick, false)).await.unwrap();
  assert_eq!(answer["sources"][0]["content"], "财务流程");
  assert_eq!(answer["sources"][1]["type"], "faq");
  let explicit = catalog.resolve(&[references::Reference { kind:"base".into(), id:faq.to_string() }], true).unwrap();
  let (_, sources) = grant_libraries(&catalog, wid, &only_at, Some(explicit), &native_ids);
  agent_library::retain_grant(&mut catalog, &sources);
  let answer = execute_with_state(&client, &catalog, wid, &state, &config, "search_library",
    &json!({"query":"怎样开票？"}), Default::default()).await.unwrap();
  assert_eq!(answer["sources"].as_array().unwrap().len(), 1);
  assert_eq!(answer["sources"][0]["document_id"], container.to_string());
  let read = execute_with_state(&client, &catalog, wid, &state, &config, "read_library_document",
    &json!({"document_id":container}), Default::default()).await.unwrap();
  assert_eq!(read["chunks"].as_array().unwrap().len(), 1);
  assert_eq!(read["chunks"][0]["content"], answer["sources"][0]["content"]);
  task.join().unwrap();
  let requests = requests.lock().unwrap();
  assert_eq!(requests[3].1["knowledge_ids"], json!([doc]));
  assert_eq!(requests[4].1["query_text"], "怎样开票？");
  assert_eq!(requests[4].1["vector_threshold"], 0.5);
  assert_eq!(requests[6].1["query_text"], "查知识库，怎样开票？");
  assert_eq!(requests[6].1["vector_threshold"], 0.55);
}

#[tokio::test]
async fn knowledge_search_reads_faq_answers_without_ever_listing_notes() {
  let wid = Uuid::new_v4();
  let kb = Uuid::new_v4();
  let id = Uuid::new_v4();
  let session = library::Session {
    uid: Uuid::new_v4(),
    user_id: 2,
    workspaces: vec![json!({"workspace_id":wid,"knowledge_role":"member","note_guest":true})],
  };
  let state = json!({"service":{"api_key":"test"}});
  let mut config = json!({"bases":{kb.to_string():{"workspace_id":wid,"id":kb,"name":"售后","type":"faq","ready":true}}});
  let args = json!({"workspace_id":wid,"base_id":kb,"query":"保修多久"});
  let entry = json!({"is_enabled":true,"knowledge_base_id":kb,"knowledge_id":id,"standard_question":"保修多久","answers":["三年"]});
  let mut disabled = entry.clone();
  disabled["is_enabled"] = json!(false);
  let mut foreign = entry.clone();
  foreign["knowledge_base_id"] = json!(Uuid::new_v4());
  let path = format!("POST /api/v1/knowledge-bases/{kb}/faq/search ");
  let (client, task) = mock(vec![
    (path.clone(), 200, json!({"data":[disabled,foreign,entry]})),
    (path, 200, json!({"data":[disabled,foreign]})),
  ]);
  let answer = library::read(&client, &session, "token", "search", &args, &state, &config).await.unwrap();
  assert_eq!(answer["sources"].as_array().unwrap().len(), 1);
  assert_eq!(answer["sources"][0]["content"], "问：保修多久\n答：三年");
  let empty = library::read(&client, &session, "token", "search", &args, &state, &config).await.unwrap();
  assert_eq!(empty, json!({"status":"no_match","sources":[]}));
  config["bases"][kb.to_string()]["visibility"] = json!("private");
  let denied = library::read(&client, &session, "token", "search", &args, &state, &config).await.unwrap_err();
  assert_eq!(library::status(&denied), 403);
  task.join().unwrap();
}

#[tokio::test]
async fn ask_ai_library_search_batches_document_filters_without_widening_the_turn() {
  let wid = Uuid::new_v4();
  let bid = wid.to_string();
  let engine_base = Uuid::new_v4();
  let sources = (0..21)
    .map(|_| {
      (
        Uuid::new_v4().to_string(),
        json!({"title":"Document","library_id":bid,"workspace_id":wid}),
      )
    })
    .collect();
  let mut catalog = references::Catalog {
    items: vec![],
    sources,
  };
  let allowed = catalog.sources.clone();
  let moved = Uuid::new_v4().to_string();
  catalog
    .sources
    .insert(moved.clone(), json!({"library_id":"different-base"}));
  let mut grant = allowed.clone();
  grant.insert(moved, json!({"library_id":bid}));
  agent_library::retain_grant(&mut catalog, &grant);
  assert_eq!(catalog.sources.len(), 21);
  let (client, task, requests) = mock_recorded(
    (0..2)
      .map(|_| {
        (
          format!("POST /api/v1/knowledge-bases/{engine_base}/hybrid-search "),
          200,
          json!({"data":[]}),
        )
      })
      .collect(),
  );
  let result = agent_library::execute_with_state(
    &client,
    &catalog,
    wid,
    &json!({"service":{"api_key":"secret"},"workspaces":{&bid:{"id":engine_base}}}),
    &json!({}),
    "search_library",
    &json!({"query":"question"}),
    Default::default(),
  )
  .await
  .unwrap();
  assert_eq!(result["status"], "no_match");
  task.join().unwrap();
  let sent = requests
    .lock()
    .unwrap()
    .iter()
    .flat_map(|(_, body)| body["knowledge_ids"].as_array().unwrap().clone())
    .collect::<Vec<_>>();
  assert_eq!(sent.len(), 21);
  assert!(sent
    .iter()
    .all(|id| allowed.contains_key(id.as_str().unwrap())));
}

#[tokio::test]
async fn agent_fork_uses_the_reply_id_and_returns_the_native_branch() {
  let source = Uuid::new_v4();
  let message = Uuid::new_v4();
  let branch = Uuid::new_v4();
  let (client, task, requests) = mock_recorded(vec![(
    format!("POST /api/v1/sessions/{source}/fork "),
    200,
    json!({"success":true,"data":{"session_id":branch,"degraded":true}}),
  )]);
  assert_eq!(
    client
      .agent_fork("token", &source.to_string(), message, "Branch")
      .await
      .unwrap(),
    (branch, true),
  );
  task.join().unwrap();
  assert_eq!(
    requests.lock().unwrap()[0].1,
    json!({"message_id":message,"title":"Branch"})
  );
}

#[tokio::test]
async fn save_answer_publishes_markdown_only_to_an_owned_library() {
  let uid = Uuid::new_v4();
  let workspace = Uuid::new_v4();
  let base = Uuid::new_v4();
  let engine = Uuid::new_v4();
  let entry = Uuid::new_v4();
  let mut session = library::Session {
    uid,
    user_id: 2,
    workspaces: vec![json!({
      "workspace_id":workspace,"workspace_name":"Library","owner_uid":1,"role":"Member"
    })],
  };
  let state = json!({"service":{"api_key":"server-only-key"}});
  let config = json!({"bases":{base.to_string():{
    "id":engine,"workspace_id":workspace,"owner_uuid":uid,"visibility":"private","ready":true
  }}});
  let payload = json!({
    "workspace_id":workspace,"base_id":base,"title":"Agent answer","content":"**Markdown**"
  });
  let (client, task, requests) = mock_recorded(vec![(
    format!("POST /api/v1/knowledge-bases/{engine}/knowledge/manual "),
    200,
    json!({"success":true,"data":{"id":entry,"knowledge_base_id":engine}}),
  )]);
  session.workspaces[0]["knowledge_role"] = json!("member");
  let mut shared = config.clone();
  shared["bases"][base.to_string()]["visibility"] = json!("shared");
  let error = library::read(
    &client,
    &session,
    "token",
    "save_answer",
    &payload,
    &state,
    &shared,
  )
  .await
  .unwrap_err();
  assert_eq!(library::status(&error), 403);
  session.workspaces[0]["knowledge_role"] = json!("none");
  let saved = library::read(
    &client,
    &session,
    "token",
    "save_answer",
    &payload,
    &state,
    &config,
  )
  .await
  .unwrap();
  assert_eq!(saved, json!({"id":entry}));
  task.join().unwrap();
  let requests = requests.lock().unwrap();
  assert_eq!(requests.len(), 1);
  assert_eq!(
    requests[0].1,
    json!({"title":"Agent answer","content":"**Markdown**","status":"publish"})
  );
}

#[tokio::test]
async fn data_source_management_uses_library_ownership_and_workspace_write_access() {
  let uid = Uuid::new_v4();
  let wid = Uuid::new_v4().to_string();
  let bid = Uuid::new_v4().to_string();
  let mut session = library::Session {
    uid,
    user_id: 2,
    workspaces: vec![
      json!({"knowledge_role":"member","workspace_id":wid,"workspace_name":"Library","owner_uid":1,"role":"Member"}),
    ],
  };
  let config = json!({"bases":{&bid:{"id":bid,"workspace_id":wid,"name":"Owned library","owner_uuid":uid,"visibility":"shared","ready":true}}});
  let state = json!({"service":{"api_key":"server-only-key"},"workspaces":{&wid:{"id":"default-kb","ready":true}}});
  let (client, task) = mock(vec![]);
  for (target, owner, role, expected) in [
    (&wid, 1, "Member", 403),
    (&wid, 2, "Guest", 403),
    (&bid, 1, "Guest", 403),
    (&Uuid::new_v4().to_string(), 2, "Owner", 403),
  ] {
    session.workspaces[0]["owner_uid"] = json!(owner);
    session.workspaces[0]["role"] = json!(role);
    session.workspaces[0]["knowledge_role"] = json!(if role == "Owner" { "admin" } else { "member" });
    for action in ["data_source", "base_sync", "wiki_enable"] {
      let result = library::read(
        &client,
        &session,
        "token",
        action,
        &json!({"workspace_id":wid,"base_id":target,"operation":"types"}),
        &state,
        &config,
      )
      .await;
      assert_eq!(library::status(&result.unwrap_err()), expected);
    }
  }
  task.join().unwrap();
  session.workspaces[0]["owner_uid"] = json!(1);
  session.workspaces[0]["role"] = json!("Member");
  session.workspaces[0]["knowledge_role"] = json!("admin");
  let (client, task, requests) = mock_recorded(vec![(
    format!("GET /api/v1/datasource?kb_id={bid} "),
    200,
    json!([]),
  )]);
  assert_eq!(
    library::read(
      &client,
      &session,
      "token",
      "data_source",
      &json!({"workspace_id":wid,"base_id":bid,"operation":"list","knowledge_base_id":"forged"}),
      &state,
      &config
    )
    .await
    .unwrap(),
    json!({"sources":[]})
  );
  task.join().unwrap();
  assert!(requests.lock().unwrap()[0]
    .0
    .to_ascii_lowercase()
    .contains("x-api-key: server-only-key"));
  let (client, task) = mock(vec![]);
  let mut not_ready = config.clone();
  not_ready["bases"][&bid]["ready"] = json!(false);
  assert_eq!(
    library::status(
      &library::read(
        &client,
        &session,
        "token",
        "data_source",
        &json!({"workspace_id":wid,"base_id":bid,"operation":"types"}),
        &state,
        &not_ready
      )
      .await
      .unwrap_err()
    ),
    503
  );
  task.join().unwrap();
}

#[tokio::test]
async fn data_source_native_lifecycle_redacts_secrets_and_preserves_explicit_scope() {
  use crate::data_source::execute;
  let kb = Uuid::new_v4().to_string();
  let rid = Uuid::new_v4();
  let sid = Uuid::new_v5(
    &Uuid::NAMESPACE_URL,
    format!("ponynotes:datasource:{kb}:{rid}").as_bytes(),
  );
  let path = format!("/api/v1/datasource/{sid}");
  let secret = "never-return-secret";
  let source = json!({"id":sid,"knowledge_base_id":kb,"name":"My Notion","type":"notion","status":"paused",
    "config":{"resource_ids":[],"credentials":{"api_key":secret},"settings":{"api_key":secret}},
    "credentials":{"credentials":{"configured":true}},"last_sync_cursor":secret,"error_message":secret,
    "latest_sync_log":{"id":"log","status":"success","items_created":1,"error_message":secret}});
  let mut saved = source.clone();
  saved["config"]["resource_ids"] = json!(["space"]);
  saved["sync_schedule"] = json!("0 0 */6 * * *");
  let create = json!({"operation":"create","type":"notion","name":"My Notion","credentials":{"api_key":secret},
    "request_id":rid,"settings":{},"resource_ids":[],"tenant_id":999,"knowledge_base_id":"forged"});
  let save = json!({"operation":"save","source_id":sid,"resource_ids":["space"],"sync_schedule":"0 0 */6 * * *",
    "sync_mode":"incremental","conflict_strategy":"overwrite","sync_deletions":false});
  let mut responses = vec![
    (
      "GET /api/v1/datasource/types ".into(),
      200,
      json!([
      {"type":"notion","name":"Notion","description":"Notion"},{"type":"unknown"}]),
    ),
    (
      "POST /api/v1/datasource/validate-credentials ".into(),
      200,
      json!({"status":"connected"}),
    ),
    (
      "POST /api/v1/datasource/validate-credentials ".into(),
      200,
      json!({"status":"connected"}),
    ),
    (format!("GET {path} "), 404, json!({})),
    ("POST /api/v1/datasource ".into(), 201, source.clone()),
    (format!("GET {path} "), 200, source.clone()),
  ];
  for _ in 0..3 {
    responses.push((format!("GET {path} "), 200, source.clone()));
  }
  responses.extend([
    (format!("GET {path} "), 200, source.clone()),
    (format!("PATCH {path}/sync-settings "), 200, saved.clone()),
    (format!("GET /api/v1/datasource?kb_id={kb} "), 200, json!([saved, {"knowledge_base_id":"foreign"}])),
    (format!("GET {path} "), 200, saved.clone()),
    (format!("GET {path}/resources?parent_id=space%26other "), 200,
      json!([{"external_id":"page","parent_id":"space","name":"Page","has_children":false,"url":secret}])),
    (format!("GET {path} "), 200, saved.clone()),
    (format!("PUT {path}/credentials "), 200, json!({"success":true,"data":{}})),
    (format!("GET {path} "), 200, saved.clone()),
    (format!("GET {path}/logs?limit=1&offset=0 "), 200, json!([])),
    (format!("POST {path}/sync "), 200, json!({"id":"log","status":"running","error_message":secret})),
    (format!("GET {path} "), 200, saved.clone()),
    (format!("GET {path}/logs?limit=1&offset=0 "), 200, json!([{"status":"running"}])),
    (format!("GET {path} "), 200, saved.clone()),
    (format!("GET {path}/logs?limit=20&offset=0 "), 200, json!([{"status":"failed","error_message":secret,"items_failed":1}])),
  ]);
  for operation in ["pause", "resume", "validate"] {
    responses.push((format!("GET {path} "), 200, saved.clone()));
    responses.push((
      format!("POST {path}/{operation} "),
      200,
      json!({"status":"connected"}),
    ));
  }
  for _ in 0..9 {
    responses.push((
      format!("GET {path} "),
      200,
      json!({"knowledge_base_id":"foreign"}),
    ));
  }
  responses.extend([
    (format!("GET {path} "), 200, saved),
    (format!("DELETE {path} "), 204, Value::Null),
  ]);
  let (client, task, requests) = mock_recorded(responses);
  let types = execute(&client, "server-key", &kb, &json!({"operation":"types"}))
    .await
    .unwrap();
  assert_eq!(types["types"].as_array().unwrap().len(), 1);
  assert_eq!(types["types"][0]["fields"][0]["key"], "api_key");
  for payload in [
    json!({"operation":"test","type":[],"credentials":{}}),
    json!({"operation":"test","type":"notion","credentials":{"api_key":secret,"injected":secret}}),
    json!({"operation":"test","type":"notion","credentials":{}}),
    json!({"operation":"create","type":"notion","credentials":{"api_key":secret},"resource_ids":["same","same"]}),
  ] {
    assert_eq!(
      library::status(
        &execute(&client, "server-key", &kb, &payload)
          .await
          .unwrap_err()
      ),
      400
    );
  }
  execute(
    &client,
    "server-key",
    &kb,
    &json!({"operation":"test","type":"notion","credentials":{"api_key":secret}}),
  )
  .await
  .unwrap();
  execute(&client, "server-key", &kb, &json!({"operation":"test","type":"rss","credentials":{},"settings":{"feed_urls":"https://example.test/feed"}})).await.unwrap();
  let created = execute(&client, "server-key", &kb, &create).await.unwrap();
  assert_eq!(created["source"]["id"], sid.to_string());
  assert!(!created.to_string().contains(secret));
  assert_eq!(
    execute(&client, "server-key", &kb, &create).await.unwrap(),
    created
  );
  for payload in [
    json!({"operation":"sync","source_id":sid}),
    json!({"operation":"save","source_id":sid,"resource_ids":[]}),
    json!({"operation":"save","source_id":sid,"resource_ids":["space"],"sync_deletions":"true"}),
  ] {
    assert_eq!(
      library::status(
        &execute(&client, "server-key", &kb, &payload)
          .await
          .unwrap_err()
      ),
      400
    );
  }
  let saved = execute(&client, "server-key", &kb, &save).await.unwrap();
  assert_eq!(saved["source"]["config"]["resource_ids"], json!(["space"]));
  let list = execute(&client, "server-key", &kb, &json!({"operation":"list"}))
    .await
    .unwrap();
  assert_eq!(list["sources"].as_array().unwrap().len(), 1);
  assert!(!list.to_string().contains(secret));
  let resources = execute(
    &client,
    "server-key",
    &kb,
    &json!({"operation":"resources","source_id":sid,"parent_id":"space&other"}),
  )
  .await
  .unwrap();
  assert_eq!(resources["resources"][0]["external_id"], "page");
  assert!(!resources.to_string().contains(secret));
  execute(
    &client,
    "server-key",
    &kb,
    &json!({"operation":"credentials","source_id":sid,"credentials":{"api_key":"replacement"}}),
  )
  .await
  .unwrap();
  assert_eq!(
    execute(
      &client,
      "server-key",
      &kb,
      &json!({"operation":"sync","source_id":sid})
    )
    .await
    .unwrap()["log"]["status"],
    "running"
  );
  assert_eq!(
    library::status(
      &execute(
        &client,
        "server-key",
        &kb,
        &json!({"operation":"sync","source_id":sid})
      )
      .await
      .unwrap_err()
    ),
    409
  );
  let logs = execute(
    &client,
    "server-key",
    &kb,
    &json!({"operation":"logs","source_id":sid}),
  )
  .await
  .unwrap();
  assert_eq!(logs["logs"][0]["items_failed"], 1);
  assert!(!logs.to_string().contains(secret));
  for operation in ["pause", "resume", "validate"] {
    execute(
      &client,
      "server-key",
      &kb,
      &json!({"operation":operation,"source_id":sid}),
    )
    .await
    .unwrap();
  }
  for operation in [
    "resources",
    "validate",
    "sync",
    "pause",
    "resume",
    "logs",
    "delete",
    "save",
    "credentials",
  ] {
    for id in [format!("../{sid}"), sid.to_string()] {
      assert_eq!(
        library::status(
          &execute(
            &client,
            "server-key",
            &kb,
            &json!({"operation":operation,"source_id":id})
          )
          .await
          .unwrap_err()
        ),
        if id.starts_with("../") { 400 } else { 403 }
      );
    }
  }
  assert_eq!(
    execute(
      &client,
      "server-key",
      &kb,
      &json!({"operation":"delete","source_id":sid})
    )
    .await
    .unwrap(),
    json!({"deleted":true})
  );
  task.join().unwrap();
  let requests = requests.lock().unwrap();
  let create = &requests
    .iter()
    .find(|(header, _)| header.starts_with("POST /api/v1/datasource "))
    .unwrap()
    .1;
  assert_eq!(create["knowledge_base_id"], kb);
  assert!(create.get("tenant_id").is_none());
  assert_eq!(create["status"], "paused");
  assert_eq!(create["sync_schedule"], "");
  assert_eq!(create["sync_deletions"], false);
  let patch = &requests
    .iter()
    .find(|(header, _)| header.starts_with("PATCH"))
    .unwrap()
    .1;
  assert_eq!(patch.as_object().unwrap().len(), 5);
  assert!(patch.get("credentials").is_none() && patch.get("status").is_none());
  let rss = &requests[2].1;
  assert_eq!(rss["credentials"]["feed_urls"], "https://example.test/feed");
}

#[tokio::test]
async fn data_source_import_uses_the_bound_base_and_reports_native_progress() {
  use crate::data_source::execute_import;
  let kb = Uuid::new_v4().to_string();
  let sid = Uuid::new_v4();
  let actor = Uuid::new_v4();
  let page = Uuid::new_v4();
  let path = format!("/api/v1/datasource/{sid}");
  let source = json!({
    "id":sid,"knowledge_base_id":kb,"type":"notion","status":"active",
    "config":{"resource_ids":[page],"settings":{"ponynotes_note_scope":true}},
    "sync_schedule":"@every 30m"
  });
  let mut finished = source.clone();
  finished["latest_sync_log"] = json!({"status":"partial","items_failed":1,
    "finished_at":"2026-12-11T02:00:00Z","result":{"errors":[{"title":"Page","code":"ingest_failed",
      "message":"private upstream error"}],"next_cursor":"private cursor"}});
  let (client, task, requests) = mock_recorded(vec![
    (format!("GET {path} "), 200, source.clone()),
    (format!("GET {path}/logs?limit=1&offset=0 "), 200, json!([])),
    (format!("PATCH {path}/sync-settings "), 200, source.clone()),
    (format!("GET {path} "), 200, source),
    (format!("GET {path}/logs?limit=1&offset=0 "), 200, json!([])),
    (
      format!("POST {path}/sync "),
      200,
      json!({"status":"running"}),
    ),
    (
      format!("GET /api/v1/datasource?kb_id={kb} "),
      200,
      json!([finished]),
    ),
    (
      format!("GET {path} "),
      200,
      json!({"knowledge_base_id":Uuid::new_v4()}),
    ),
  ]);
  let saved = execute_import(
    &client,
    "server-key",
    &kb,
    actor,
    &json!({
      "operation":"save","source_id":sid,"resource_ids":[page],"sync_interval_minutes":30,
      "sync_mode":"full","conflict_strategy":"skip","sync_deletions":false,
    }),
  )
  .await
  .unwrap();
  assert_eq!(saved["source"]["sync_interval_minutes"], 30);
  let run = execute_import(
    &client,
    "server-key",
    &kb,
    actor,
    &json!({"operation":"note_sync","source_id":sid,"actor_user_id":"forged"}),
  )
  .await
  .unwrap();
  assert_eq!(run["status"], "running");
  let list = execute_import(
    &client,
    "server-key",
    &kb,
    actor,
    &json!({"operation":"list"}),
  )
  .await
  .unwrap();
  assert_eq!(list["sources"][0]["note_sync"]["status"], "partial");
  assert_eq!(
    list["sources"][0]["note_sync"]["issues"],
    json!([{"title":"Page","reason":"save_failed"}])
  );
  assert!(!list.to_string().contains("private"));
  assert_eq!(
    crate::library::status(
      &execute_import(
        &client,
        "server-key",
        &kb,
        actor,
        &json!({"operation":"delete","source_id":sid})
      )
      .await
      .unwrap_err()
    ),
    403
  );
  task.join().unwrap();
  let recorded = requests.lock().unwrap();
  assert_eq!(recorded[2].1["sync_schedule"], "@every 30m");
  assert_eq!(recorded[2].1["ponynotes_note_scope"], true);
  assert!(recorded[5]
    .0
    .to_ascii_lowercase()
    .contains(&format!("x-ponynotes-audit-actor: {actor}")));
}

#[tokio::test]
async fn web_import_v2_preserves_explicit_choices_and_rejects_untrusted_settings() {
  let base = json!({"summary_model_id":"summary","chunking_config":{"chunk_size":640,"chunk_overlap":80,"separators":["\n\n"],"enable_parent_child":true},
    "vlm_config":{"enabled":true,"model_id":"vision"},"question_generation_config":{"enabled":true,"question_count":3}});
  let service = json!({"parse_models":[{"id":"vision","name":"Vision","type":"VLLM","parameters":{"api_key":"never-return"}}],
    "parse_engines":[{"id":"builtin","name":"Builtin","credentials":"never-return"}]});
  let mut config = web_import::defaults(&base, &service);
  config["summary_enabled"] = json!(false);
  config["enable_multimodel"] = json!(false);
  config["vlm_config"]["enabled"] = json!(false);
  config["question_generation_config"]["enabled"] = json!(false);
  config["chunking_config"]["chunk_overlap"] = json!(0);
  config["chunking_config"]["enable_parent_child"] = json!(false);
  config["parser_engine_rules"][0]["engine"] = json!("builtin");
  let forwarded = web_import::validate(&config, &base, &service).unwrap();
  assert_eq!(forwarded["chunking_config"]["separators"], json!(["\n\n"]));
  for (pointer, value) in [
    ("/vlm_config/model_id", json!("foreign-model")),
    ("/vlm_config/api_key", json!("injected")),
    ("/parser_engine_rules/0/engine", json!("foreign-engine")),
    ("/chunking_config/chunk_size", json!(99)),
    ("/chunking_config/chunk_overlap", json!(640)),
  ] {
    let mut bad = config.clone();
    if pointer == "/vlm_config/api_key" {
      bad["vlm_config"]["api_key"] = value;
    } else {
      *bad.pointer_mut(pointer).unwrap() = value;
    }
    assert_eq!(
      library::status(&web_import::validate(&bad, &base, &service).unwrap_err()),
      400
    );
  }
  let base_response = json!({"data":base});
  let tag_response = json!({"data":{"data":[{"id":"tag","name":"Learning"}],"total":1}});
  let (client, task, requests) = mock_recorded(vec![
    (
      "GET /api/v1/knowledge-bases/kb ".into(),
      200,
      base_response.clone(),
    ),
    (
      "GET /api/v1/knowledge-bases/kb/tags?page=1&page_size=100 ".into(),
      200,
      tag_response.clone(),
    ),
    (
      "GET /api/v1/knowledge-bases/kb ".into(),
      200,
      base_response.clone(),
    ),
    (
      "GET /api/v1/knowledge-bases/kb/tags?page=1&page_size=100 ".into(),
      200,
      tag_response.clone(),
    ),
    (
      "POST /api/v1/knowledge-bases/kb/knowledge/url ".into(),
      200,
      json!({"data":{"id":"document"}}),
    ),
    ("GET /api/v1/knowledge-bases/kb ".into(), 200, base_response),
    (
      "GET /api/v1/knowledge-bases/kb/tags?page=1&page_size=100 ".into(),
      200,
      tag_response,
    ),
  ]);
  let options = web_import::execute(
    &client,
    "key",
    "kb",
    &service,
    "web_import_options",
    &json!({}),
  )
  .await
  .unwrap();
  assert!(!options.to_string().contains("never-return"));
  let mut payload = json!({"url":"https://example.test","tag_ids":["tag"],"process_config":config});
  assert_eq!(
    web_import::execute(&client, "key", "kb", &service, "import_url", &payload)
      .await
      .unwrap()["document_id"],
    "document"
  );
  payload["tag_ids"] = json!(["foreign"]);
  assert_eq!(
    library::status(
      &web_import::execute(&client, "key", "kb", &service, "import_url", &payload)
        .await
        .unwrap_err()
    ),
    403
  );
  task.join().unwrap();
  let requests = requests.lock().unwrap();
  assert_eq!(
    requests[4].1,
    json!({"url":"https://example.test","tag_ids":["tag"],"process_config":forwarded})
  );
  assert_eq!(
    requests.iter().filter(|r| r.0.starts_with("POST")).count(),
    1
  );
  assert_eq!(base["chunking_config"]["chunk_overlap"], 80);
}

#[tokio::test]
async fn note_reference_catalog_preserves_space_visibility_across_folder_batches() {
  for (private, expected) in [
    (Some(true), Some("private")),
    (Some(false), Some("shared")),
    (None, None),
  ] {
    let uid = Uuid::new_v4();
    let wid = Uuid::new_v4();
    let space = Uuid::new_v4();
    let folder = Uuid::new_v4();
    let note = Uuid::new_v4();
    // At depth 10 the folder appears, but its note only appears after re-fetching it.
    let nested = (0..8).fold(
      json!({"view_id":folder,"name":"项目","children":[]}),
      |child, _| json!({"view_id":Uuid::new_v4(),"name":"目录","layout":1,"children":[child]}),
    );
    let account = json!({"email":"test@example.test","password":"test-password","user_id":"user","tenant_id":7,"workspaces":{}});
    let (client, task) = mock(vec![
      ("GET /gotrue/user".into(), 200, json!({"id":uid})),
      (
        "GET /api/feature-roles ".into(),
        200,
        json!({"data":[{"workspace_id":wid,"knowledge_role":"member"}]}),
      ),
      (
        format!("GET /api/workspace/{wid}/folder?depth=10&root_view_id={wid}"),
        200,
        json!({"data":{"view_id":wid,"name":"工作区","children":[{
          "view_id":space,"name":"资料 / 空间","is_space":true,
          "is_private":private,"layout":0,"children":[nested]
        }]}}),
      ),
      (
        format!("GET /api/workspace/{wid}/folder?depth=10&root_view_id={folder}"),
        200,
        // Cloud starts a standalone non-space root with false, even under a private space.
        json!({"data":{"view_id":folder,"name":"项目","is_private":private.map(|_|false),
          "layout":1,"children":[{"view_id":note,"name":"私有协作笔记","layout":0,"children":[]}]}}),
      ),
      (
        "POST /api/v1/auth/login".into(),
        200,
        json!({"token":"agent-token","user":{"id":"user"},"active_tenant":{"id":7}}),
      ),
    ]);
    let session = library::Session::authenticate(&client, uid, 1, "cloud-token")
      .await
      .unwrap();
    let scope = client
      .agent_scope(&account, &session, "cloud-token", wid, None)
      .await
      .unwrap();
    assert_eq!(scope.notes.len(), 1);
    assert_eq!(
      scope.notes[&note.to_string()]["visibility"],
      json!(expected)
    );
    let catalog = references::Catalog::notes(&scope);
    assert_eq!(catalog.items.len(), 1);
    let item = &catalog.items[0];
    assert_eq!(item["kind"], "note");
    assert_eq!(item["id"], note.to_string());
    assert_eq!(item["visibility"], json!(expected));
    assert_eq!(item["space_name"], "资料 / 空间");
    assert_eq!(
      item["subtitle"],
      format!(
        "工作区 / 资料 / 空间 / {}项目 / 私有协作笔记",
        "目录 / ".repeat(8)
      )
    );
    assert!(catalog
      .resolve(
        &[references::Reference {
          kind: "note".into(),
          id: note.to_string(),
        }],
        true,
      )
      .is_ok());
    task.join().unwrap();
  }
}

#[test]
fn reference_catalog_uses_live_notes_and_excludes_personal_knowledge_copies() {
  let note = Uuid::new_v4().to_string();
  let legacy = Uuid::new_v4().to_string();
  let scope = agent::Scope {
    token: "session-token".into(),
    workspace_name: "Workspace".into(),
    documents: std::collections::BTreeMap::from([(
      legacy.clone(),
      json!({"title":"Legacy personal copy","base_id":"personal-base"}),
    )]),
    notes: std::collections::BTreeMap::from([(
      note.clone(),
      json!({"title":"Current note","path":"Private","visibility":"private","space_name":"My space","url":"ponynotes://open"}),
    )]),
  };
  let catalog = references::Catalog::notes(&scope);
  assert_eq!(catalog.items.len(), 1);
  assert_eq!(catalog.items[0]["kind"], "note");
  assert_eq!(catalog.items[0]["visibility"], "private");
  assert_eq!(catalog.items[0]["space_name"], "My space");
  assert!(catalog.sources.is_empty());
  let selected = catalog
    .resolve(
      &[references::Reference {
        kind: "note".into(),
        id: note.clone(),
      }],
      true,
    )
    .unwrap();
  assert!(selected.contains_key(&format!("note:{note}")));
  assert!(catalog
    .resolve(
      &[references::Reference {
        kind: "file".into(),
        id: legacy
      }],
      true
    )
    .is_err());
}

#[tokio::test]
async fn independent_conversation_needs_workspace_access_but_no_note_document() {
  let uid = Uuid::new_v4();
  let wid = Uuid::new_v4();
  let account = json!({"email":"test@example.test","password":"test-password","user_id":"user","tenant_id":7,"api_key":"sync-key","workspaces":{}});
  let (client, task) = mock(vec![
    ("GET /gotrue/user".into(), 200, json!({"id":uid})),
    (
      "GET /api/feature-roles ".into(),
      200,
      json!({"data":[{"workspace_id":wid,"knowledge_role":"member"}]}),
    ),
    (
      format!("GET /api/workspace/{wid}/folder?depth=10&root_view_id={wid}"),
      200,
      json!({"data":{"view_id":wid,"name":"root","children":[]}}),
    ),
    (
      "POST /api/v1/auth/login".into(),
      200,
      json!({"token":"independent-token","user":{"id":"user"},"active_tenant":{"id":7}}),
    ),
  ]);
  let session = library::Session::authenticate(&client, uid, 1, "cloud-token")
    .await
    .unwrap();
  let scope = client
    .agent_scope(&account, &session, "cloud-token", wid, None)
    .await
    .unwrap();
  assert_eq!(scope.token, "independent-token");
  assert!(scope.documents.is_empty());
  let catalog = agent_library::catalog_with_state(
    &client,
    &session,
    "cloud-token",
    wid,
    &json!({}),
    &json!({}),
  )
  .await
  .unwrap();
  assert_eq!(catalog.items.len(), 1);
  assert_eq!(catalog.items[0]["id"], wid.to_string());
  task.join().unwrap();
}

#[tokio::test]
async fn smart_reasoning_uses_builtin_tuning_and_provisions_a_user_sandbox() {
  let (client, task) = mock(vec![
    (
      "GET /api/v1/agents/builtin-smart-reasoning".into(),
      200,
      json!({"data":{"config":{"agent_mode":"smart-reasoning","max_iterations":50,"max_completion_tokens":0,"allowed_tools":["thinking","search_knowledge","search_conversations"]}}}),
    ),
    (
      "GET /api/v1/sandbox-configs".into(),
      200,
      json!({"data":[]}),
    ),
    (
      "POST /api/v1/sandbox-configs".into(),
      200,
      json!({"data":{"id":"isolated-docker"}}),
    ),
  ]);
  let cfg = client
    .agent_config("token", "smart-reasoning", "own-model", true, false)
    .await
    .unwrap();
  assert_eq!(cfg["sandbox_config_id"], "isolated-docker");
  assert_eq!(cfg["vlm_model_id"], "own-model");
  assert_eq!(cfg["attachment_image_understanding"], true);
  assert_eq!(
    cfg["supported_file_types"],
    json!(crate::attachments::NATIVE_EXTENSIONS)
  );
  assert_eq!(cfg["max_iterations"], 50);
  assert_eq!(cfg["max_completion_tokens"], 0);
  assert_eq!(
    cfg["allowed_tools"],
    json!(["thinking", "search_knowledge", "ask_user"])
  );
  task.join().unwrap();
}

#[tokio::test]
async fn quick_answer_keeps_rag_defaults_without_provisioning_a_sandbox() {
  let (client, task) = mock(vec![(
    "GET /api/v1/agents/builtin-quick-answer".into(),
    200,
    json!({"data":{"config":{"agent_mode":"quick-answer","enable_rewrite":true,"faq_score_boost":1.2,"sandbox_config_id":"must-not-execute"}}}),
  )]);
  let cfg = client
    .agent_config("token", "quick-answer", "own-model", false, true)
    .await
    .unwrap();
  assert_eq!(cfg["sandbox_config_id"], "");
  assert_eq!(cfg["enable_rewrite"], true);
  assert_eq!(cfg["faq_score_boost"], 1.2);
  task.join().unwrap();
}

#[tokio::test]
async fn agent_login_binds_identity_and_limits_knowledge_to_visible_pages() {
  let uid = Uuid::new_v4();
  let wid = Uuid::new_v4();
  let page = Uuid::new_v4();
  let hidden = Uuid::new_v4();
  let entry = |id: Uuid| json!({"id":id,"knowledge_base_id":"kb","title":"笔记","channel":format!("pn:{}","a".repeat(40)),"metadata":{"content":format!("ponynotes://open?viewId={id}&workspaceId={wid}")}});
  let account = json!({"email":"test@example.test","password":"test-password","user_id":"user","tenant_id":7,"api_key":"sync-key","workspaces":{wid.to_string():{"id":"kb"}}});
  let (client, task) = mock(vec![
    ("GET /gotrue/user".into(), 200, json!({"id":uid})),
    (
      "GET /api/feature-roles ".into(),
      200,
      json!({"data":[{"workspace_id":wid,"knowledge_role":"member"}]}),
    ),
    (
      format!("GET /api/workspace/{wid}/folder?depth=10&root_view_id={wid}"),
      200,
      json!({"data":{"view_id":wid,"name":"root","children":[
        {"view_id":page,"name":"note","children":[]}
      ]}}),
    ),
    (
      "POST /api/v1/auth/login".into(),
      200,
      json!({"token":"agent-token","user":{"id":"user"},"active_tenant":{"id":7}}),
    ),
    (
      "GET /api/v1/knowledge-bases/kb/knowledge?".into(),
      200,
      json!({"data":[entry(page),entry(hidden)],"total":2}),
    ),
  ]);
  let session = library::Session::authenticate(&client, uid, 1, "cloud-token")
    .await
    .unwrap();
  let scope = client
    .agent_scope(&account, &session, "cloud-token", wid, Some(page))
    .await
    .unwrap();
  assert_eq!(scope.token, "agent-token");
  assert_eq!(scope.documents.len(), 1);
  assert!(scope.documents.contains_key(&page.to_string()));
  task.join().unwrap();
}

#[tokio::test]
async fn agent_history_reads_all_pages_in_order() {
  let session = Uuid::new_v4();
  let page:Vec<Value>=(1..=100).rev().map(|i|json!({"id":format!("{i:03}"),"created_at":format!("2026-11-11T00:00:00.{i:03}Z"),"role":"assistant","is_completed":true})).collect();
  let (client, task) = mock(vec![
    (
      format!("GET /api/v1/messages/{session}/load?limit=100 "),
      200,
      json!({"data":page}),
    ),
    (
      format!("GET /api/v1/messages/{session}/load?limit=100&before_time="),
      200,
      json!({"data":[{"id":"000","created_at":"2026-11-11T00:00:00.000Z","role":"user"}]}),
    ),
  ]);
  let history = client
    .agent_history("agent-token", &session.to_string())
    .await
    .unwrap();
  assert_eq!(history.len(), 101);
  assert_eq!(history[0]["id"], "000");
  assert_eq!(history[100]["id"], "100");
  task.join().unwrap();
}

/// Tiny local HTTP server; exercises real requests without credentials or external services.
fn mock(responses: Vec<(String, u16, Value)>) -> (Client, thread::JoinHandle<()>) {
  let (client, task, _) = mock_recorded(responses);
  (client, task)
}

type Requests = std::sync::Arc<std::sync::Mutex<Vec<(String, Value)>>>;
pub(super) fn mock_recorded(
  responses: Vec<(String, u16, Value)>,
) -> (Client, thread::JoinHandle<()>, Requests) {
  mock_http(
    responses
      .into_iter()
      .map(|(path, status, payload)| (path, status, "application/json", payload.to_string()))
      .collect(),
  )
}

fn mock_http(
  responses: Vec<(String, u16, &'static str, String)>,
) -> (Client, thread::JoinHandle<()>, Requests) {
  let listener = TcpListener::bind("127.0.0.1:0").unwrap();
  let address = format!("http://{}", listener.local_addr().unwrap());
  let requests: Requests = Default::default();
  let captured = requests.clone();
  let task = thread::spawn(move || {
    for (expected, status, content_type, response_body) in responses {
      let (mut stream, _) = listener.accept().unwrap();
      stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
      let mut data = Vec::new();
      let mut byte = [0u8; 1];
      while !data.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte).unwrap();
        data.push(byte[0]);
      }
      let header = String::from_utf8(data).unwrap();
      assert!(
        header.starts_with(&expected),
        "expected {expected}; got {}",
        header.lines().next().unwrap()
      );
      let length = header
        .lines()
        .find_map(|line| {
          line
            .to_ascii_lowercase()
            .strip_prefix("content-length: ")
            .and_then(|v| v.parse::<usize>().ok())
        })
        .unwrap_or(0);
      let mut body = vec![0u8; length];
      stream.read_exact(&mut body).unwrap();
      captured.lock().unwrap().push((
        header,
        serde_json::from_slice(&body)
          .unwrap_or_else(|_| json!({"raw_body":String::from_utf8_lossy(&body),"raw_bytes":body})),
      ));
      let body = if status == 204 { "" } else { &response_body };
      write!(stream,"HTTP/1.1 {status} OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();
    }
  });
  (
    Client::new(address.clone() + "/api/v1/", address).unwrap(),
    task,
    requests,
  )
}

#[tokio::test]
async fn attachment_delete_targets_the_session_and_rejects_bad_ids() {
  let session = Uuid::new_v4().to_string();
  let agent = Uuid::new_v4().to_string();
  let staged = Uuid::new_v4().to_string();
  let (client, task, requests) = mock_recorded(vec![
    (
      format!("POST /api/v1/sessions/{session}/attachments "),
      202,
      json!({"success":true,"data":{"id":staged,"session_id":session}}),
    ),
    (
      format!("DELETE /api/v1/sessions/{session}/attachments/{staged} "),
      200,
      json!({"success":true}),
    ),
  ]);
  assert!(client
    .agent_upload("owner-token", &session, &agent, "first.pdf", vec![1])
    .await
    .is_ok());
  assert!(client
    .agent_delete_attachment("owner-token", &session, &staged)
    .await
    .is_ok());
  // Path traversal must never reach upstream.
  assert!(client
    .agent_delete_attachment("owner-token", &session, "../escape")
    .await
    .is_err());
  task.join().unwrap();
  let requests = requests.lock().unwrap();
  let cleanup = requests
    .iter()
    .find(|request| request.0.starts_with("DELETE "))
    .expect("delete request was never sent");
  assert!(cleanup.0.contains(&staged));
  assert!(cleanup
    .0
    .to_lowercase()
    .contains("authorization: bearer owner-token"));
}

#[tokio::test]
async fn session_upload_keeps_original_bytes_and_checks_returned_session() {
  let session = Uuid::new_v4().to_string();
  let agent = Uuid::new_v4().to_string();
  let id = Uuid::new_v4().to_string();
  let (client, task, requests) = mock_recorded(vec![
    (
      format!("POST /api/v1/sessions/{session}/attachments "),
      202,
      json!({"success":true,"data":{"id":id,"session_id":session,"status":"uploaded"}}),
    ),
    (
      format!("POST /api/v1/sessions/{session}/attachments "),
      202,
      json!({"success":true,"data":{"id":id,"session_id":Uuid::new_v4()}}),
    ),
  ]);
  let pdf = b"%PDF-1.4\noriginal PDF bytes".to_vec();
  assert_eq!(
    client
      .agent_upload("owner-token", &session, &agent, "scan.pdf", pdf.clone())
      .await
      .unwrap(),
    id
  );
  assert!(client
    .agent_upload("owner-token", &session, &agent, "scan.pdf", pdf)
    .await
    .is_err());
  assert!(client
    .agent_upload("owner-token", &session, &agent, "../private.pdf", vec![1])
    .await
    .is_err());
  task.join().unwrap();
  let requests = requests.lock().unwrap();
  assert!(requests[0]
    .0
    .to_lowercase()
    .contains("authorization: bearer owner-token"));
  assert!(requests[0].0.contains("multipart/form-data; boundary="));
  let body = requests[0].1["raw_body"].as_str().unwrap();
  assert!(body.contains("filename=\"scan.pdf\""));
  assert!(body.contains("name=\"agent_id\""));
  assert!(body.contains(&agent));
  assert!(body.contains("%PDF-1.4\noriginal PDF bytes"));
}

#[tokio::test]
async fn history_exposes_parse_failure_and_expiry_without_storage_handles() {
  let session = Uuid::new_v4().to_string();
  let file = Uuid::new_v4().to_string();
  let (client, task) = mock(vec![
    (
      format!("GET /api/v1/messages/{session}/load?"),
      200,
      json!({"data":[{"id":"question","created_at":"2026-11-12","attachments":[
        {"id":file,"file_name":"scan.pdf"},{"id":Uuid::new_v4(),"file_name":"old.pdf"}]}]}),
    ),
    (
      format!("GET /api/v1/sessions/{session}/attachments "),
      200,
      json!({"data":[{"id":file,"status":"failed","error_message":"parser unavailable","resource_ref":"private://original"}]}),
    ),
  ]);
  let messages = client.agent_history("owner-token", &session).await.unwrap();
  assert_eq!(messages[0]["attachments"][0]["status"], "failed");
  assert_eq!(
    messages[0]["attachments"][0]["error_message"],
    "parser unavailable"
  );
  assert_eq!(messages[0]["attachments"][1]["status"], "expired");
  assert!(!serde_json::to_string(&messages)
    .unwrap()
    .contains("private://"));
  task.join().unwrap();
}

#[tokio::test]
async fn mainstream_attachments_keep_bytes_mime_and_original_display_names() {
  use crate::attachments::{
    mime_type, restore_names, upload_name, CODE_EXTENSIONS, NATIVE_EXTENSIONS,
  };
  let session = Uuid::new_v4().to_string();
  let agent = Uuid::new_v4().to_string();
  let extensions = NATIVE_EXTENSIONS
    .iter()
    .chain(CODE_EXTENSIONS)
    .copied()
    .chain(["tif", "htm", "text"])
    .collect::<Vec<_>>();
  let ids = extensions
    .iter()
    .map(|_| Uuid::new_v4().to_string())
    .collect::<Vec<_>>();
  let responses = ids
    .iter()
    .map(|id| {
      (
        format!("POST /api/v1/sessions/{session}/attachments "),
        202,
        json!({"success":true,"data":{"id":id,"session_id":session}}),
      )
    })
    .collect();
  let (client, task, requests) = mock_recorded(responses);
  let original = vec![0, 255, 128, 13, 10, 1, 42];
  let mut names = json!({});
  let mut message = json!({"attachments":[]});
  for (ext, expected_id) in extensions.iter().zip(&ids) {
    let name = format!("附件.{ext}");
    let id = client
      .agent_upload("owner-token", &session, &agent, &name, original.clone())
      .await
      .unwrap();
    assert_eq!(&id, expected_id);
    names[&id] = json!(name);
    message["attachments"]
      .as_array_mut()
      .unwrap()
      .push(json!({"id":id,"file_name":upload_name(&name).unwrap()}));
  }
  task.join().unwrap();
  restore_names(&mut message, &names);
  for ((ext, (header, body)), attachment) in extensions
    .iter()
    .zip(requests.lock().unwrap().iter())
    .zip(message["attachments"].as_array().unwrap())
  {
    let name = format!("附件.{ext}");
    let adapted = upload_name(&name).unwrap();
    let raw = body["raw_bytes"]
      .as_array()
      .unwrap()
      .iter()
      .map(|b| b.as_u64().unwrap() as u8)
      .collect::<Vec<_>>();
    assert!(raw.windows(original.len()).any(|part| part == original));
    let multipart = body["raw_body"].as_str().unwrap();
    assert!(multipart.contains(&format!("filename=\"{adapted}\"")));
    assert!(multipart
      .to_lowercase()
      .contains(&format!("content-type: {}", mime_type(&adapted))));
    assert!(header
      .to_lowercase()
      .contains("authorization: bearer owner-token"));
    assert_eq!(attachment["file_name"], name);
  }
  assert_eq!(upload_name("PHOTO.JPG").unwrap(), "PHOTO.jpg");
  assert_eq!(upload_name("source.tsx").unwrap(), "source.tsx.txt");
  assert!(upload_name("program.exe").is_err());
  assert!(upload_name("archive.zip").is_err());
  assert!(upload_name("../private.txt").is_err());
}

#[test]
fn document_export_keeps_text_when_a_block_has_no_text_entry() {
  let doc = json!({"page_id":"root","blocks":{
    "root":{"ty":"page","children":"ordered"},
    "empty":{"ty":"paragraph","external_id":"missing","external_type":"text"},
    "non_text":{"ty":"paragraph","external_id":"array","external_type":"array"},
    "body":{"ty":"paragraph","external_id":"body","external_type":"text"}},
    "meta":{"children_map":{"ordered":["empty","non_text","body"]},"text_map":{"body":"正文"}}});
  assert_eq!(document_markdown(&doc).unwrap(), "正文");
}

#[test]
fn exports_live_blocks_and_splits_without_losing_text() {
  let mut doc = json!({"page_id":"root","blocks":{
    "root":{"ty":"page","children":"ordered"},
    "a":{"ty":"heading","external_id":"ta","data":"{\"level\":2}"},
    "b":{"ty":"paragraph","external_id":"tb"},
    "deleted":{"ty":"paragraph","external_id":"private"}},
    "meta":{"children_map":{"ordered":["a","b"]},"text_map":{"ta":"标题","tb":"正文","private":"deleted"}}});
  assert_eq!(document_markdown(&doc).unwrap(), "## 标题\n\n正文");
  doc["meta"]["children_map"]["ordered"]
    .as_array_mut()
    .unwrap()
    .push(json!("root"));
  assert!(document_markdown(&doc).is_err());
  assert_eq!(
    quick_markdown(&json!({"type":"paragraph","attributes":{"delta":[{"insert":"内容"}]}}))
      .unwrap(),
    "内容\n"
  );
  let body = "笔记😀".repeat(140000);
  let parts = note_parts("w", "document", "d", "Title", &body, "", None).unwrap();
  assert_eq!(parts.len(), 3);
  assert!(parts
    .values()
    .all(|p| p["content"].as_str().unwrap().chars().count() <= 190000));
  let empty = note_parts("w", "document", "d", "Title", "", "", None).unwrap();
  let header = empty.values().next().unwrap()["content"]
    .as_str()
    .unwrap()
    .strip_suffix("（空白笔记）")
    .unwrap();
  let mut expected_parts = (0..3).map(|i| {
    let key = format!(
      "pn:{:x}",
      sha2::Sha256::digest(format!("w/document/d/{i}").as_bytes())
    )[..43]
      .to_owned();
    parts[&key]["content"]
      .as_str()
      .unwrap()
      .strip_prefix(header)
      .unwrap()
      .to_owned()
  });
  assert_eq!(expected_parts.by_ref().collect::<String>(), body);
}

#[test]
fn source_visibility_and_managed_channels_fail_closed() {
  let wid = Uuid::new_v4().to_string();
  let own = Uuid::new_v4().to_string();
  let private = Uuid::new_v4().to_string();
  let visible = HashSet::from([own.clone()]);
  let link = format!("ponynotes://open?viewId={own}&workspaceId={wid}");
  assert_eq!(
    source_url(&format!("[打开]({link})"), &wid, &visible),
    Some(link)
  );
  assert_eq!(
    source_url(
      &format!("ponynotes://open?viewId={private}&workspaceId={wid}"),
      &wid,
      &visible
    ),
    None
  );
  assert_eq!(
    source_url(
      &format!("ponynotes://open?viewId={own}&workspaceId={private}"),
      &wid,
      &visible
    ),
    None
  );
  assert!(!managed("pn:bogus"));
  assert!(managed(&format!("pn:{}", "a".repeat(40))));
}

#[tokio::test]
async fn current_visibility_filters_stale_private_pages_and_deduplicates() {
  let uid = Uuid::new_v4();
  let wid = Uuid::new_v4();
  let own = Uuid::new_v4();
  let private = Uuid::new_v4();
  let channel = format!("pn:{}", "a".repeat(40));
  let folder =
    |id: Uuid, children: Value| json!({"data":{"view_id":id,"name":"page","children":children}});
  let entry = |id: Uuid| json!({"data":{"knowledge_base_id":"kb-a","channel":channel,"title":"Note","metadata":{"content":format!("ponynotes://open?viewId={id}&workspaceId={wid}")}}});
  let responses = vec![
    ("GET /gotrue/user".into(), 200, json!({"id":uid})),
    (
      "GET /api/feature-roles ".into(),
      200,
      json!({"data":[{"workspace_id":wid,"knowledge_role":"member"}]}),
    ),
    (
      format!("GET /api/workspace/{wid}/folder?depth=10&root_view_id={wid}"),
      200,
      folder(wid, json!([folder(own, json!([]))["data"]])),
    ),
    (
      "GET /api/v1/knowledge-bases/kb-a ".into(),
      200,
      json!({"data":{"embedding_model_id":"embedding"}}),
    ),
    (
      "POST /api/v1/knowledge-bases/kb-a/hybrid-search".into(),
      200,
      json!({"data":[{"knowledge_id":"hidden","content":"secret"},{"knowledge_id":"own","content":"Visible text"},{"knowledge_id":"own","content":"duplicate"}]}),
    ),
    ("GET /api/v1/knowledge/hidden".into(), 200, entry(private)),
    ("GET /api/v1/knowledge/own".into(), 200, entry(own)),
  ];
  let (client, task, requests) = mock_recorded(responses);
  let session = library::Session::authenticate(&client, uid, 1, "session")
    .await
    .unwrap();
  let state = json!({"service":{"api_key":"service"},"workspaces":{wid.to_string():{"id":"kb-a","ready":true}}});
  let result = library::read(
    &client,
    &session,
    "session",
    "search",
    &json!({"workspace_id":wid,"query":"query"}),
    &state,
    &json!({"workspaces":{wid.to_string():{"model_bindings":{"rerank_model_id":"rank","rerank_top_k":7}}}}),
  )
  .await
  .unwrap();
  assert_eq!(result["sources"].as_array().unwrap().len(), 1);
  assert_eq!(result["sources"][0]["content"], "Visible text");
  assert!(!result.to_string().contains("secret"));
  task.join().unwrap();
  let requests = requests.lock().unwrap();
  let search = &requests
    .iter()
    .find(|(header, _)| header.contains("/hybrid-search"))
    .unwrap()
    .1;
  assert_eq!(
    search["rerank"],
    json!({"enabled":true,"model_id":"rank","top_k":7})
  );
}

#[tokio::test]
async fn failed_write_cannot_delete_existing_notes_and_lost_create_recovers() {
  let desired = note_parts("w", "document", "doc", "Title", "Body", "", None).unwrap();
  let channel = desired.keys().next().unwrap();
  let stale =
    json!({"id":"stale","channel":format!("pn:{}","b".repeat(40)),"parse_status":"completed"});
  let (client, task) = mock(vec![
    (
      "GET /api/v1/knowledge-bases/kb/knowledge?".into(),
      200,
      json!({"data":[stale],"total":1}),
    ),
    (
      "POST /api/v1/knowledge-bases/kb/knowledge/manual".into(),
      500,
      json!({}),
    ),
  ]);
  assert!(
    sync::reconcile(&client, "key", &json!({"id":"kb"}), &desired)
      .await
      .is_err()
  );
  task.join().unwrap();
  // A prior create succeeded but its HTTP response was lost: recover by channel.
  let entry = json!({"id":"already-created","channel":channel,"title":"Title","metadata":{"content":desired[channel]["content"]},"parse_status":"draft"});
  let (client, task) = mock(vec![(
    "GET /api/v1/knowledge-bases/kb/knowledge?".into(),
    200,
    json!({"data":[entry],"total":1}),
  )]);
  let result = sync::reconcile(&client, "key", &json!({"id":"kb"}), &desired)
    .await
    .unwrap();
  assert_eq!(result["unchanged"], 1);
  assert_eq!(result["created"], 0);
  task.join().unwrap();
}

#[tokio::test]
async fn source_failure_stops_scan_before_reconcile() {
  let wid = Uuid::new_v4();
  let boundary = Uuid::new_v4();
  let subtree = (0..9).fold(
    json!({"view_id":boundary,"name":"boundary","children":[]}),
    |child, _| json!({"view_id":Uuid::new_v4(),"name":"folder","children":[child]}),
  );
  let (client, task) = mock(vec![
    (
      format!("GET /api/workspace/{wid}/folder?depth=10&root_view_id={wid} "),
      200,
      json!({"data":{"view_id":wid,"name":"root","children":[subtree]}}),
    ),
    (
      format!("GET /api/workspace/{wid}/folder?depth=10&root_view_id={boundary} "),
      503,
      json!({}),
    ),
  ]);
  let error = client
    .scan("token", &wid.to_string(), "owner")
    .await
    .unwrap_err();
  assert_eq!(
    error.downcast_ref::<crate::UpstreamStatus>().unwrap().0,
    reqwest::StatusCode::SERVICE_UNAVAILABLE
  );
  task.join().unwrap();
}

#[tokio::test]
async fn scan_handles_deep_folders_and_quick_note_pagination() {
  let ids = (0..15).map(|_| Uuid::new_v4()).collect::<Vec<_>>();
  let wid = ids[0];
  let mut responses = Vec::new();
  for (start, end) in [(0, 10), (10, 14)] {
    let mut children = vec![];
    for index in (start..=end).rev() {
      children = vec![json!({
        "view_id":ids[index],"name":"nested","children":children,"is_space":index<14,"layout":0
      })];
    }
    responses.push((
      format!(
        "GET /api/workspace/{wid}/folder?depth=10&root_view_id={}",
        ids[start]
      ),
      200,
      json!({"data":children.pop().unwrap()}),
    ));
  }
  responses.push((format!("GET /api/workspace/v1/{wid}/collab/{}/json",ids[14]),200,
    json!({"data":{"collab":{"document":{"page_id":"root","blocks":{"root":{"ty":"paragraph","external_id":"t"}},"meta":{"text_map":{"t":"Document"},"children_map":{}}}}}})));
  responses.push((
    format!("GET /api/workspace/{wid}/database"),
    200,
    json!({"data":[]}),
  ));
  for (offset, count) in [(0, 100), (100, 1)] {
    let notes=(offset..offset+count).map(|i|json!({"id":format!("q{i}"),"created_at":"2026-11-06","data":[{"type":"paragraph","delta":[{"insert":format!("Quick {i}")}]}]})).collect::<Vec<_>>();
    responses.push((
      format!("GET /api/workspace/{wid}/quick-note?offset={offset}"),
      200,
      json!({"data":{"quick_notes":notes,"has_more":offset==0}}),
    ));
  }
  let (client, task) = mock(responses);
  let notes = client
    .scan("token", &wid.to_string(), "owner")
    .await
    .unwrap();
  assert_eq!(notes.len(), 102);
  assert!(notes
    .values()
    .any(|n| n["content"].as_str().unwrap().contains("Quick 100")));
  task.join().unwrap();
}

#[tokio::test]
async fn model_promotion_updates_in_place_and_only_prunes_managed_entries() {
  let desired = note_parts("w", "document", "doc", "Title", "Body", "", None).unwrap();
  let channel = desired.keys().next().unwrap();
  let entries = json!([
    {"id":"draft","channel":channel,"title":"Old title","metadata":{"content":"Old body"},"parse_status":"draft"},
    {"id":"stale","channel":format!("pn:{}","b".repeat(40)),"parse_status":"completed"},
    {"id":"manual-user-note","channel":"","parse_status":"completed"}
  ]);
  let (client, task) = mock(vec![
    (
      "GET /api/v1/knowledge-bases/kb/knowledge?".into(),
      200,
      json!({"data":entries,"total":3}),
    ),
    (
      "PUT /api/v1/knowledge/manual/draft".into(),
      200,
      json!({"success":true}),
    ),
    (
      "DELETE /api/v1/knowledge/stale".into(),
      200,
      json!({"success":true}),
    ),
  ]);
  let counts = sync::reconcile(
    &client,
    "tenant-a-key",
    &json!({"id":"kb","embedding_model_id":"model"}),
    &desired,
  )
  .await
  .unwrap();
  assert_eq!(counts["updated"], 1);
  assert_eq!(counts["deleted"], 1);
  assert_eq!(counts["created"], 0);
  task.join().unwrap();
}

#[tokio::test]
async fn forged_identity_and_foreign_workspace_cannot_reach_weknora() {
  let uid = Uuid::new_v4();
  let wid = Uuid::new_v4();
  let (client, task) = mock(vec![(
    "GET /gotrue/user".into(),
    200,
    json!({"id":Uuid::new_v4()}),
  )]);
  assert!(library::Session::authenticate(&client, uid, 1, "token")
    .await
    .is_err());
  task.join().unwrap();
  let (client, task) = mock(vec![
    ("GET /gotrue/user".into(), 200, json!({"id":uid})),
    (
      "GET /api/feature-roles ".into(),
      200,
      json!({"data":[{"workspace_id":Uuid::new_v4(),"knowledge_role":"member"}]}),
    ),
  ]);
  let session = library::Session::authenticate(&client, uid, 1, "token")
    .await
    .unwrap();
  let scope = client
    .agent_scope(&json!({}), &session, "token", wid, None)
    .await;
  assert_eq!(library::status(&scope.err().unwrap()), 403);
  let result = library::read(
    &client,
    &session,
    "token",
    "search",
    &json!({"workspace_id":wid,"query":"query"}),
    &json!({}),
    &json!({}),
  )
  .await;
  assert_eq!(library::status(&result.unwrap_err()), 403);
  task.join().unwrap();
}

#[tokio::test]
async fn document_details_and_chunks_use_the_same_library_access() {
  use library::{read, Session};
  let uid = Uuid::new_v4();
  let wid = Uuid::new_v4();
  let bid = Uuid::new_v4();
  let doc = Uuid::new_v4();
  let session = Session {
    uid,
    user_id: 2,
    workspaces: vec![
      json!({"knowledge_role":"admin","workspace_id":wid,"workspace_name":"Space","owner_uid":1,"role":"Member"}),
    ],
  };
  let config = json!({"bases":{bid.to_string():{"id":bid,"workspace_id":wid,"visibility":"private","owner_uuid":uid,"ready":true}}});
  let state = json!({"service":{"api_key":"secret"}});
  let payload = json!({"workspace_id":wid,"base_id":bid,"document_id":doc});
  let folder = (
    format!("GET /api/workspace/{wid}/folder?depth=10&root_view_id={wid} "),
    200,
    json!({"data":{"view_id":wid,"name":"Space","children":[]}}),
  );
  let knowledge_path = format!("GET /api/v1/knowledge/{doc} ");
  let details = (
    knowledge_path.clone(),
    200,
    json!({"data":{
      "id":doc,"knowledge_base_id":bid,"title":"Roadmap","type":"file","file_type":"pdf",
      "file_size":4096,"parse_status":"completed","summary_status":"completed",
      "description":"A roadmap","created_at":"2026-12-03T00:00:00Z",
      "tags":[{"name":"Product","tenant_id":42}],
      "custom_metadata":{"version":3},"metadata":{"internal":"hidden"},
      "file_path":"hidden"
    }}),
  );
  let chunk = Uuid::new_v4();
  let (client, task) = mock(vec![
    folder.clone(),
    details.clone(),
    folder.clone(),
    details,
    (
      format!("GET /api/v1/chunks/{doc}?page=2&page_size=12 "),
      200,
      json!({"data":[
        {"id":chunk,"knowledge_id":doc,"knowledge_base_id":bid,"chunk_index":12,"content":"Next section","metadata":{"internal":"hidden"}},
        {"knowledge_id":Uuid::new_v4(),"knowledge_base_id":bid,"chunk_index":13,"content":"hidden"}
      ],"total":13,"page_size":12}),
    ),
    folder,
    (
      knowledge_path,
      200,
      json!({"data":{"id":doc,"knowledge_base_id":Uuid::new_v4(),"type":"file"}}),
    ),
  ]);
  let detail = read(
    &client, &session, "t", "document", &payload, &state, &config,
  )
  .await
  .unwrap();
  assert_eq!(detail["file_size"], 4096);
  assert_eq!(detail["summary"], "A roadmap");
  assert_eq!(detail["tags"], json!(["Product"]));
  assert_eq!(detail["custom_metadata"], json!({"version":3}));
  assert_eq!(detail["has_chunks"], true);
  assert!(!detail.to_string().contains("hidden"));
  let mut payload = payload;
  payload["chunks_page"] = json!(2);
  let chunks = read(
    &client, &session, "t", "document", &payload, &state, &config,
  )
  .await
  .unwrap();
  assert_eq!(chunks["total"], 13);
  assert_eq!(
    chunks["chunks"],
    json!([{"id":chunk,"index":12,"content":"Next section"}])
  );
  let denied = read(
    &client, &session, "t", "document", &payload, &state, &config,
  )
  .await
  .unwrap_err();
  assert_eq!(library::status(&denied), 403);
  task.join().unwrap();
}

#[tokio::test]
async fn notion_document_preview_preserves_a_fold_split_across_search_chunks() {
  let uid = Uuid::new_v4();
  let wid = Uuid::new_v4();
  let bid = Uuid::new_v4();
  let doc = Uuid::new_v4();
  let session = library::Session {
    uid,
    user_id: 2,
    workspaces: vec![
      json!({"knowledge_role":"member","workspace_id":wid,"workspace_name":"Space","owner_uid":1,"role":"Guest"}),
    ],
  };
  let state = json!({"service":{"api_key":"secret"}});
  let config = json!({"bases":{bid.to_string():{"id":bid,"workspace_id":wid,"visibility":"shared","owner_uuid":Uuid::new_v4(),"ready":true}}});
  let payload = json!({"workspace_id":wid,"base_id":bid,"document_id":doc});
  let folder = (
    format!("GET /api/workspace/{wid}/folder?depth=10&root_view_id={wid} "),
    200,
    "application/json",
    json!({"data":{"view_id":wid,"name":"Space","children":[]}}).to_string(),
  );
  let details = (
    format!("GET /api/v1/knowledge/{doc} "),
    200,
    "application/json",
    json!({"data":{
      "id":doc,"knowledge_base_id":bid,"title":"Notion","type":"file","file_type":"md",
      "channel":"notion","parse_status":"completed","file_path":"private-storage"
    }})
    .to_string(),
  );
  let bullet = "- [Marketplace](https://notion.com/marketplace)";
  let first = format!("<details><summary>实用链接</summary>\n\n{bullet}");
  let tail = "\n  了解模板\n- [帮助](https://notion.com/help)\n\n</details>";
  let second = format!("{bullet}{tail}");
  let original = format!("{first}{tail}\n\n折叠之后\n");
  let (client, task, _) = mock_http(vec![
    folder.clone(),
    details.clone(),
    (
      format!("GET /api/v1/knowledge/{doc}/preview "),
      200,
      "text/plain",
      original.clone(),
    ),
    folder,
    details,
    (
      format!("GET /api/v1/chunks/{doc}?page=1&page_size=12 "),
      200,
      "application/json",
      json!({"data":[
        {"id":Uuid::new_v4(),"knowledge_id":doc,"knowledge_base_id":bid,"chunk_index":0,"content":first},
        {"id":Uuid::new_v4(),"knowledge_id":doc,"knowledge_base_id":bid,"chunk_index":1,"content":second}
      ],"total":2,"page_size":12}).to_string(),
    ),
  ]);
  let preview = library::read(
    &client, &session, "t", "document", &payload, &state, &config,
  )
  .await
  .unwrap();
  assert_eq!(preview["content"], original);
  assert_eq!(preview["truncated"], false);
  assert_eq!(preview["has_chunks"], true);
  assert_eq!(preview["can_download"], false);

  let mut payload = payload;
  payload["chunks_page"] = json!(1);
  let chunks = library::read(
    &client, &session, "t", "document", &payload, &state, &config,
  )
  .await
  .unwrap();
  assert_eq!(chunks["chunks"][0]["content"], first);
  assert_eq!(chunks["chunks"][1]["content"], second);
  task.join().unwrap();
}

#[tokio::test]
async fn native_library_permissions_import_and_connector_redaction() {
  use library::{read, Session};
  let uid = Uuid::new_v4();
  let wid = Uuid::new_v4();
  let bid = Uuid::new_v4();
  let mut session = Session {
    uid,
    user_id: 2,
    workspaces: vec![
      json!({"workspace_id":wid,"workspace_name":"空间","owner_uid":1,"role":"Member","knowledge_role":"admin"}),
    ],
  };
  let mut config = json!({"bases":{bid.to_string():{"id":bid,"workspace_id":wid,"name":"神","owner_uuid":uid,"visibility":"private","ready":true}},"workspaces":{wid.to_string():{"visibility":"private"}}});
  let state = json!({"service":{"api_key":"server-secret"},"workspaces":{wid.to_string():{"id":"workspace-kb","ready":true}}});
  let (client, task) = mock(vec![]);
  let list = read(
    &client,
    &session,
    "token",
    "bases",
    &json!({}),
    &state,
    &config,
  )
  .await
  .unwrap();
  assert_eq!(list["bases"].as_array().unwrap().len(), 1);
  assert_eq!(list["bases"][0]["name"], "神");
  assert_eq!(list["bases"][0]["can_manage"], true);
  assert!(!list.to_string().contains("server-secret"));
  let payload = json!({"workspace_id":wid,"base_id":bid,"url":" https://example.test/article ","chunk_size":800,"chunk_overlap":100,"strategy":"heading","kb_id":"forged","user_id":"forged"});
  session.workspaces[0]["knowledge_role"] = json!("member");
  config["bases"][bid.to_string()]["visibility"] = json!("shared");
  assert_eq!(
    library::status(
      &read(
        &client,
        &session,
        "t",
        "import_url",
        &payload,
        &state,
        &config
      )
      .await
      .unwrap_err()
    ),
    403
  );
  session.workspaces[0]["knowledge_role"] = json!("admin");
  config["bases"][bid.to_string()]["visibility"] = json!("private");
  config["bases"][bid.to_string()]["owner_uuid"] = json!(Uuid::new_v4());
  assert_eq!(
    library::status(
      &read(
        &client,
        &session,
        "t",
        "documents",
        &payload,
        &state,
        &config
      )
      .await
      .unwrap_err()
    ),
    403
  );
  task.join().unwrap();

  let base = json!({"data":{"chunking_config":{"chunk_size":640,"chunk_overlap":80,"strategy":"auto","separators":["\n\n"],"enable_multimodal":true}}});
  let (client, task, requests) = mock_recorded(vec![
    (
      format!("GET /api/v1/knowledge-bases/{bid} "),
      200,
      base.clone(),
    ),
    (
      format!("GET /api/v1/knowledge-bases/{bid}/tags?page=1&page_size=100 "),
      200,
      json!({"data":{"data":[],"total":0}}),
    ),
    (
      format!("GET /api/v1/knowledge-bases/{bid} "),
      200,
      base.clone(),
    ),
    (
      format!("POST /api/v1/knowledge-bases/{bid}/knowledge/url "),
      200,
      json!({"data":{"id":"web-document"}}),
    ),
    (
      format!("GET /api/v1/knowledge-bases/{bid} "),
      200,
      base.clone(),
    ),
    (
      format!("POST /api/v1/knowledge-bases/{bid}/knowledge/url "),
      409,
      json!({"message":"private upstream body"}),
    ),
    (
      format!("GET /api/v1/datasource?kb_id={bid} "),
      200,
      json!([
      {"knowledge_base_id":bid,"id":"connector","name":"飞书","type":"feishu","status":"ready","api_key":"never-return","settings":{"secret":"never-return"}},
      {"knowledge_base_id":"foreign","id":"foreign-secret"}]),
    ),
    (
      format!("GET /api/workspace/{wid}/folder?depth=10&root_view_id={wid} "),
      200,
      json!({"data":{"view_id":wid,"name":"Workspace","children":[]}}),
    ),
    (
      format!("GET /api/v1/knowledge-bases/{bid}/knowledge?page=1&page_size=100 "),
      200,
      json!({"data":[
        {"id":"web-document","knowledge_base_id":bid,"title":"Imported web page","type":"url"},
        {"id":"pdf-document","knowledge_base_id":bid,"title":"Project plan","type":"file","file_type":"pdf"},
        {"id":"foreign-document","knowledge_base_id":Uuid::new_v4(),"title":"Foreign page","type":"url"}
      ],"total":3}),
    ),
  ]);
  session.workspaces[0]["knowledge_role"] = json!("none");
  config["bases"][bid.to_string()]["owner_uuid"] = json!(uid);
  let options = read(
    &client,
    &session,
    "t",
    "web_import_options",
    &payload,
    &state,
    &config,
  )
  .await
  .unwrap();
  assert_eq!(
    options["process_config"]["chunking_config"]["chunk_size"],
    640
  );
  assert_eq!(options["version"], 2);
  assert_eq!(options["tags"], json!([]));
  assert_eq!(
    read(
      &client,
      &session,
      "t",
      "import_url",
      &payload,
      &state,
      &config
    )
    .await
    .unwrap()["document_id"],
    "web-document"
  );
  assert_eq!(
    library::status(
      &read(
        &client,
        &session,
        "t",
        "import_url",
        &payload,
        &state,
        &config
      )
      .await
      .unwrap_err()
    ),
    409
  );
  let sources = read(&client, &session, "t", "sources", &payload, &state, &config)
    .await
    .unwrap();
  assert_eq!(sources["sources"].as_array().unwrap().len(), 1);
  assert!(!sources.to_string().contains("never-return"));
  assert!(!sources.to_string().contains("foreign-secret"));
  let listing = read(
    &client,
    &session,
    "t",
    "documents",
    &payload,
    &state,
    &config,
  )
  .await
  .unwrap();
  let documents = listing["documents"].as_array().unwrap();
  assert_eq!(documents.len(), 2);
  assert_eq!(documents[0]["type"], "url");
  assert_eq!(documents[1]["type"], "file");
  assert_eq!(documents[1]["file_type"], "pdf");
  task.join().unwrap();
  let requests = requests.lock().unwrap();
  assert_eq!(
    requests[3].1,
    json!({"url":"https://example.test/article","process_config":{"chunking_config":{
    "chunk_size":800,"chunk_overlap":100,"strategy":"heading","separators":["\n\n"],"enable_multimodal":true}}})
  );
  assert!(requests[3]
    .0
    .to_ascii_lowercase()
    .contains("x-api-key: server-secret"));
  drop(requests);
  for invalid in [
    "file:///etc/passwd",
    "https://user:pass@example.test/",
    "https://example.test/a b",
    "https://example.test/\nsecret",
  ] {
    let (client, task) = mock(vec![(
      format!("GET /api/v1/knowledge-bases/{bid} "),
      200,
      base.clone(),
    )]);
    let mut payload = payload.clone();
    payload["url"] = json!(invalid);
    assert_eq!(
      library::status(
        &read(
          &client,
          &session,
          "t",
          "import_url",
          &payload,
          &state,
          &config
        )
        .await
        .unwrap_err()
      ),
      400
    );
    task.join().unwrap();
  }
}

#[tokio::test]
async fn embedding_and_wiki_boundaries_fail_closed() {
  let proxy = json!({"token":"workspace-secret","name":"local-model","parameters":{"dimension":2,"truncate_prompt_tokens":2048,"supports_dimension_override":true}});
  let payload =
    json!({"input":"text","model":"local-model","user_id":"forged","base_url":"http://evil"});
  let request = embedding::prepare(&proxy, "Bearer workspace-secret", &payload).unwrap();
  assert_eq!(
    request,
    json!({"model":"local-model","input":["text"],"truncate":true,"options":{"num_ctx":2048},"dimensions":2})
  );
  assert_eq!(
    library::status(&embedding::prepare(&proxy, "Bearer user-login", &payload).unwrap_err()),
    401
  );
  assert_eq!(
    library::status(
      &embedding::prepare(&Value::Null, "Bearer workspace-secret", &payload).unwrap_err()
    ),
    401
  );
  for input in [json!([1]), json!([]), json!(true)] {
    let mut p = payload.clone();
    p["input"] = input;
    assert_eq!(
      library::status(&embedding::prepare(&proxy, "Bearer workspace-secret", &p).unwrap_err()),
      400
    );
  }
  let (mut client, task) = mock(vec![(
    "POST /api/embed ".into(),
    200,
    json!({"embeddings":[[0.5,0.25]],"prompt_eval_count":7}),
  )]);
  client.ollama = client.cloud.clone();
  let response = embedding::infer(&client, &request).await.unwrap();
  assert_eq!(embedding::tokens(&response).unwrap(), 7);
  assert_eq!(
    embedding::response(&proxy, &request, &response, 7).unwrap()["usage"]["total_tokens"],
    7
  );
  for tokens in [json!(true), json!(-1), Value::Null, json!(u64::MAX)] {
    assert!(embedding::tokens(&json!({"prompt_eval_count":tokens})).is_err());
  }
  assert!(embedding::response(&proxy, &request, &json!({"embeddings":[[0.5]]}), 7).is_err());
  task.join().unwrap();
  let visible = HashSet::from(["own".into()]);
  assert!(library::wiki_readable(
    &json!({"knowledge_base_id":"kb","status":"published","source_refs":["own|chunk"]}),
    "kb",
    &visible,
  ));
  assert!(!library::wiki_readable(
    &json!({"knowledge_base_id":"kb","status":"published","source_refs":["own","hidden|chunk"]}),
    "kb",
    &visible,
  ));
  assert!(!library::wiki_readable(
    &json!({"knowledge_base_id":"kb","status":"published"}),
    "kb",
    &visible,
  ));
  assert!(!library::wiki_readable(
    &json!({"knowledge_base_id":"foreign","status":"published","source_refs":["own|chunk"]}),
    "kb",
    &visible,
  ));
  assert!(!library::wiki_readable(
    &json!({"knowledge_base_id":"kb","status":"draft","source_refs":["own"]}),
    "kb",
    &visible,
  ));
  let uid = Uuid::new_v4().to_string();
  let channel = format!("pn:{}", "c".repeat(40));
  let entry = json!({"knowledge_base_id":"kb","title":"quick","channel":channel,"metadata":{"content":format!("来源：小马笔记\n\n目录：随手记\n\n所属用户：{uid}\n\n正文")}});
  assert!(library::entry_source(&entry, "kb", "wid", &uid, &visible).is_some());
  assert!(library::entry_source(&entry, "kb", "wid", "foreign", &visible).is_none());
}

#[tokio::test]
async fn wiki_enable_patches_only_wiki_and_queues_accessible_completed_entries() {
  let base = |enabled| {
    json!({"data":{"id":"kb","summary_model_id":"chat",
    "indexing_strategy":{"wiki_enabled":enabled,"vector_enabled":true,
      "keyword_enabled":true,"graph_enabled":false}}})
  };
  let (client, task, requests) = mock_recorded(vec![
    ("GET /api/v1/knowledge-bases/kb ".into(), 200, base(false)),
    ("PATCH /api/v1/knowledge-bases/kb ".into(), 200, base(true)),
    (
      "GET /api/v1/knowledge-bases/kb/knowledge?".into(),
      200,
      json!({"total":4,"data":[
        {"id":"doc","knowledge_base_id":"kb","type":"file","parse_status":"completed"},
        {"id":"draft","knowledge_base_id":"kb","type":"manual","parse_status":"draft"},
        {"id":"disabled","knowledge_base_id":"kb","type":"file","parse_status":"completed","enable_status":"disabled"},
        {"id":"hidden","knowledge_base_id":"kb","type":"manual","parse_status":"completed",
          "channel":format!("pn:{}","c".repeat(40)),
          "metadata":{"content":"来源：小马笔记\n\n目录：随手记\n\n所属用户：someone-else\n\n正文"}}
      ]}),
    ),
    (
      "POST /api/v1/knowledge/batch-reparse ".into(),
      200,
      json!({"success":true,"data":{"task_id":"task"}}),
    ),
    ("GET /api/v1/knowledge-bases/kb ".into(), 200, base(true)),
  ]);
  let visible = HashSet::new();
  library::enable_wiki(&client, "key", "kb", "wid", "owner", &visible, false)
    .await
    .unwrap();
  library::enable_wiki(&client, "key", "kb", "wid", "owner", &visible, true)
    .await
    .unwrap();
  task.join().unwrap();
  let requests = requests.lock().unwrap();
  assert_eq!(
    requests[1].1,
    json!({"indexing_strategy":{"wiki_enabled":true,"vector_enabled":true,
      "keyword_enabled":true,"graph_enabled":false}})
  );
  assert_eq!(requests[3].1, json!({"kb_id":"kb","ids":["doc"]}));

  let (client, task) = mock(vec![(
    "GET /api/v1/knowledge-bases/kb ".into(),
    200,
    json!({"data":{"id":"kb","summary_model_id":""}}),
  )]);
  let error = library::enable_wiki(&client, "key", "kb", "wid", "owner", &visible, false)
    .await
    .unwrap_err();
  assert_eq!(library::status(&error), 422);
  task.join().unwrap();
}

/// Uses only an explicitly named disposable database. Run with --ignored --test-threads=1.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL ending in /weknora_native_test"]
async fn native_database_create_recovery_concurrent_settings_and_workspace_sync() {
  let url = std::env::var("TEST_DATABASE_URL").expect("TEST_DATABASE_URL");
  assert!(url.ends_with("/weknora_native_test"));
  let pool = sqlx::postgres::PgPoolOptions::new()
    .max_connections(6)
    .connect(&url)
    .await
    .unwrap();
  sqlx::raw_sql("CREATE SCHEMA IF NOT EXISTS auth;
    CREATE TABLE IF NOT EXISTS auth.users(id uuid PRIMARY KEY,deleted_at timestamptz,banned_until timestamptz);
    CREATE TABLE IF NOT EXISTS af_weknora_agent_sessions(id uuid);
    CREATE TABLE IF NOT EXISTS af_user(uid bigint PRIMARY KEY,uuid uuid,email text);
    CREATE TABLE IF NOT EXISTS af_workspace(workspace_id uuid PRIMARY KEY,workspace_name text,owner_uid bigint,deleted_at timestamptz,is_initialized bool);
    CREATE TABLE IF NOT EXISTS af_workspace_member(workspace_id uuid,uid bigint,role_id int);
    ALTER TABLE af_user ADD COLUMN IF NOT EXISTS name text;
    ALTER TABLE af_user ADD COLUMN IF NOT EXISTS deleted_at timestamptz;
    CREATE TABLE IF NOT EXISTS af_workspace_agent(id uuid,service_agent_id uuid,uid bigint,visibility text,workspace_id uuid,deleted_at timestamptz);
    TRUNCATE auth.users,af_user,af_workspace,af_workspace_member,af_workspace_agent;")
    .execute(&pool).await.unwrap();
  sqlx::raw_sql(include_str!(
    "../../../migrations/20261106020000_weknora_sync_state.sql"
  ))
  .execute(&pool)
  .await
  .unwrap();
  sqlx::raw_sql("TRUNCATE af_weknora_sync_state")
    .execute(&pool)
    .await
    .unwrap();
  sqlx::raw_sql(include_str!(
    "../../../migrations/20261112010000_weknora_library_settings.sql"
  ))
  .execute(&pool)
  .await
  .unwrap();
  let uid = Uuid::new_v4();
  let member = Uuid::new_v4();
  let wid = Uuid::new_v4();
  let request_id = Uuid::new_v4();
  let (client, task) = mock(vec![]);
  assert!(sync::run_once(&pool, &client).await.is_err()); // No writes before legacy import.
  task.join().unwrap();
  let bid = Uuid::new_v5(
    &Uuid::NAMESPACE_URL,
    format!("ponynotes:base:{uid}:{wid}:{request_id}").as_bytes(),
  );
  let proxy = json!({"token":"workspace-secret","name":"local-model","source_id":"original-embedding","id":"workspace-embedding","ready":true,
    "parameters":{"dimension":2,"truncate_prompt_tokens":2048}});
  let state = json!({"native_library_version":0,"users":{uid.to_string():{"user_id":"old-account","api_key":"test-key","workspaces":{wid.to_string():{"id":"legacy-kb","notes":{"existing":{}}}}}},"service":{"api_key":"service-key","tenant_id":1},
    "workspaces":{wid.to_string():{"id":"workspace-kb","ready":true,"notes":{"existing":{}},"embedding_proxy":proxy}}});
  sqlx::query("UPDATE af_weknora_sync_state SET state=$1,settings='{}'::jsonb WHERE singleton")
    .bind(&state)
    .execute(&pool)
    .await
    .unwrap();
  let session = library::Session {
    uid,
    user_id: 1,
    workspaces: vec![
      json!({"workspace_id":wid,"workspace_name":"空间","owner_uid":1,"role":"Owner","knowledge_role":"admin"}),
    ],
  };
  let payload =
    json!({"workspace_id":wid,"request_id":request_id,"name":"神","visibility":"private"});
  let (client, task) = mock(vec![
    (
      format!("GET /api/v1/knowledge-bases/{bid} "),
      404,
      json!({}),
    ),
    ("POST /api/v1/knowledge-bases ".into(), 500, json!({})),
    (
      format!("GET /api/v1/knowledge-bases/{bid} "),
      200,
      json!({"data":{"id":bid,"embedding_model_id":"workspace-embedding"}}),
    ),
  ]);
  assert!(
    library::execute(&pool, &client, &session, "t", "create", &payload)
      .await
      .is_err()
  );
  let config: Value =
    sqlx::query_scalar("SELECT settings FROM af_weknora_sync_state WHERE singleton")
      .fetch_one(&pool)
      .await
      .unwrap();
  assert_eq!(config["bases"][bid.to_string()]["ready"], false);
  assert_eq!(
    config["bases"][bid.to_string()]["owner_uuid"],
    uid.to_string()
  );
  for _ in 0..2 {
    assert_eq!(
      library::execute(&pool, &client, &session, "t", "create", &payload)
        .await
        .unwrap()["base"]["id"],
      bid.to_string()
    );
  }
  task.join().unwrap();
  let (client, task) = mock(vec![]);
  let favorite = json!({"workspace_id":wid,"base_id":bid,"is_favorite":true});
  let visibility = json!({"workspace_id":wid,"base_id":bid,"visibility":"shared"});
  let private_only = library::Session {
    uid,
    user_id: 1,
    workspaces: vec![json!({"knowledge_role":"none","workspace_id":wid,"owner_uid":2})],
  };
  // A role change affects the next request even for the creator. The server
  // uses the saved visibility, ignoring a forged private flag on shared bases.
  let mut shared_create = payload.clone();
  shared_create["visibility"] = json!("shared");
  shared_create["request_id"] = json!(Uuid::new_v4());
  for (action, body) in [("visibility", &visibility), ("create", &shared_create)] {
    let error = library::execute(&pool, &client, &private_only, "t", action, body)
      .await
      .unwrap_err();
    assert_eq!(library::status(&error), 403);
  }
  let private_list = library::execute(&pool, &client, &private_only, "t", "bases", &json!({}))
    .await
    .unwrap();
  assert_eq!(private_list["private_count"], 1);
  assert_eq!(private_list["shared_count"], 0);
  assert_eq!(private_list["bases"][0]["can_manage"], true);
  assert_eq!(private_list["bases"][0]["can_change_visibility"], false);
  library::execute(&pool, &client, &private_only, "t", "favorite", &favorite)
    .await
    .unwrap();
  let (fav, vis) = tokio::join!(
    library::execute(&pool, &client, &session, "t", "favorite", &favorite),
    library::execute(&pool, &client, &session, "t", "visibility", &visibility)
  );
  fav.unwrap();
  vis.unwrap();
  let forged = json!({"workspace_id":wid,"base_id":bid,"visibility":"private","owner_uuid":uid});
  for action in ["documents", "rename", "delete", "faq_read", "save_base_settings"] {
    let error = library::execute(&pool, &client, &private_only, "t", action, &forged)
      .await
      .unwrap_err();
    assert_eq!(library::status(&error), 403);
  }
  // Worker writes cannot clobber independently locked library settings.
  sync::persist(
    &mut pool.acquire().await.unwrap(),
    "service",
    None,
    &json!({"tenant_id":1,"api_key":"service-key"}),
  )
  .await
  .unwrap();
  let list = library::execute(&pool, &client, &session, "t", "bases", &json!({}))
    .await
    .unwrap();
  let base = list["bases"]
    .as_array()
    .unwrap()
    .iter()
    .find(|b| b["id"] == bid.to_string())
    .unwrap();
  assert_eq!(base["is_favorite"], true);
  assert_eq!(base["visibility"], "shared");
  task.join().unwrap();

  let rename = json!({"workspace_id":wid,"base_id":bid,"name":" 研究资料 "});
  let icon =
    json!({"workspace_id":wid,"base_id":bid,"icon":"space_icon_2","icon_color":"0xFFA34AFD"});
  let duplicate_request = Uuid::new_v4();
  let duplicate =
    json!({"workspace_id":wid,"base_id":bid,"name":"研究资料 副本","request_id":duplicate_request});
  let copy_id = Uuid::new_v5(
    &Uuid::NAMESPACE_URL,
    format!("ponynotes:base:{uid}:{wid}:{duplicate_request}").as_bytes(),
  );
  let (client, task, calls) = mock_recorded(vec![
    (
      format!("PATCH /api/v1/knowledge-bases/{bid} "),
      200,
      json!({}),
    ),
    (
      format!("GET /api/v1/knowledge-bases/{copy_id} "),
      404,
      json!({}),
    ),
    (
      format!("GET /api/v1/knowledge-bases/{bid} "),
      200,
      json!({"data":{"id":bid,"chunking_config":{"chunk_size":512}}}),
    ),
    (
      "POST /api/v1/knowledge-bases ".into(),
      200,
      json!({"data":{"id":copy_id,"embedding_model_id":"workspace-embedding"}}),
    ),
    (
      format!("DELETE /api/v1/knowledge-bases/{bid} "),
      500,
      json!({}),
    ),
    (
      format!("DELETE /api/v1/knowledge-bases/{bid} "),
      404,
      json!({}),
    ),
  ]);
  let member_session = library::Session {
    uid: member,
    user_id: 2,
    workspaces: vec![
      json!({"workspace_id":wid,"workspace_name":"空间","owner_uid":1,"role":"Member","knowledge_role":"member"}),
    ],
  };
  for (action, payload) in [
    ("rename", &rename),
    ("icon", &icon),
    ("duplicate", &duplicate),
    ("delete", &rename),
  ] {
    assert_eq!(
      library::status(
        &library::execute(&pool, &client, &member_session, "t", action, payload)
          .await
          .unwrap_err()
      ),
      403
    );
  }
  assert_eq!(
    library::status(
      &library::execute(
        &pool,
        &client,
        &session,
        "t",
        "delete",
        &json!({"workspace_id":wid})
      )
      .await
      .unwrap_err()
    ),
    403
  );
  library::execute(&pool, &client, &session, "t", "rename", &rename)
    .await
    .unwrap();
  library::execute(&pool, &client, &session, "t", "icon", &icon)
    .await
    .unwrap();
  for _ in 0..2 {
    let copy = library::execute(&pool, &client, &session, "t", "duplicate", &duplicate)
      .await
      .unwrap();
    assert_eq!(copy["base"]["id"], copy_id.to_string());
    assert_eq!(copy["base"]["name"], "研究资料 副本");
    assert_eq!(copy["base"]["icon"]["name"], "space_icon_2");
    assert_eq!(copy["base"]["visibility"], "private");
    assert_eq!(copy["base"]["is_favorite"], false);
  }
  assert!(
    library::execute(&pool, &client, &session, "t", "delete", &rename)
      .await
      .is_err()
  );
  let list = library::execute(&pool, &client, &session, "t", "bases", &json!({}))
    .await
    .unwrap();
  assert!(list["bases"]
    .as_array()
    .unwrap()
    .iter()
    .any(|base| base["id"] == bid.to_string() && base["name"] == "研究资料"));
  for _ in 0..2 {
    library::execute(&pool, &client, &session, "t", "delete", &rename)
      .await
      .unwrap();
  }
  let list = library::execute(&pool, &client, &session, "t", "bases", &json!({}))
    .await
    .unwrap();
  assert!(!list["bases"]
    .as_array()
    .unwrap()
    .iter()
    .any(|base| base["id"] == bid.to_string()));
  assert!(
    library::execute(&pool, &client, &session, "t", "create", &payload)
      .await
      .is_err()
  );
  task.join().unwrap();
  let calls = calls.lock().unwrap();
  let created = &calls
    .iter()
    .find(|(head, _)| head.starts_with("POST /api/v1/knowledge-bases "))
    .unwrap()
    .1;
  assert_eq!(created["chunking_config"]["chunk_size"], 512);
  assert_eq!(created["id"], copy_id.to_string());

  sqlx::query("INSERT INTO af_user(uid,uuid,email,name) VALUES(1,$1,'owner@test','Owner'),(2,$2,'member@test','Member')")
    .bind(uid)
    .bind(member)
    .execute(&pool)
    .await
    .unwrap();
  sqlx::query("INSERT INTO auth.users(id) VALUES($1),($2)")
    .bind(uid)
    .bind(member)
    .execute(&pool)
    .await
    .unwrap();
  sqlx::query("INSERT INTO af_workspace VALUES($1,'空间',1,NULL,true)")
    .bind(wid)
    .execute(&pool)
    .await
    .unwrap();
  sqlx::query("INSERT INTO af_workspace_member VALUES($1,1,1),($1,2,2)")
    .bind(wid)
    .execute(&pool)
    .await
    .unwrap();
  let captured_owner = embedding::owner(&pool, wid).await.unwrap();
  sqlx::query("UPDATE af_workspace SET owner_uid=2 WHERE workspace_id=$1")
    .bind(wid)
    .execute(&pool)
    .await
    .unwrap();
  assert_eq!(captured_owner, 1);
  assert_eq!(embedding::owner(&pool, wid).await.unwrap(), 2);
  sqlx::query("UPDATE auth.users SET banned_until=now()+interval '1 hour' WHERE id=$1")
    .bind(member)
    .execute(&pool)
    .await
    .unwrap();
  assert_eq!(
    library::status(&embedding::owner(&pool, wid).await.unwrap_err()),
    403
  );
  sqlx::query("UPDATE auth.users SET banned_until=NULL WHERE id=$1")
    .bind(member)
    .execute(&pool)
    .await
    .unwrap();
  sqlx::query("UPDATE af_workspace SET deleted_at=now() WHERE workspace_id=$1")
    .bind(wid)
    .execute(&pool)
    .await
    .unwrap();
  assert_eq!(
    library::status(&embedding::owner(&pool, wid).await.unwrap_err()),
    403
  );
  sqlx::query("UPDATE af_workspace SET owner_uid=1,deleted_at=NULL WHERE workspace_id=$1")
    .bind(wid)
    .execute(&pool)
    .await
    .unwrap();
  let admin_path =
    std::env::temp_dir().join(format!("weknora-native-test-{}.json", Uuid::new_v4()));
  std::fs::write(&admin_path, "{}").unwrap();
  std::env::set_var("PONYNOTES_WEKNORA_ADMIN_FILE", &admin_path);
  std::env::set_var("APPFLOWY_GOTRUE_JWT_SECRET", "native-test-secret");
  std::env::set_var(
    "PONYNOTES_WEKNORA_EMBEDDING_URL",
    "http://appflowy_cloud:8000/internal/knowledge",
  );
  let remote = |url: &str| {
    json!({"id":"workspace-embedding","type":"Embedding","source":"remote","name":"local-model",
    "description":format!("PonyNotes workspace embedding {wid}"),"parameters":{"base_url":url,"embedding_parameters":proxy["parameters"]}})
  };
  let legacy_url = format!("http://old-python:18083/internal/knowledge/{wid}/v1");
  let native_url = format!("http://appflowy_cloud:8000/internal/knowledge/{wid}/v1");
  let provision = || {
    vec![
      (
        "POST /api/v1/auth/login ".into(),
        200,
        json!({"token":"admin","active_tenant":{"id":1}}),
      ),
      (
        "GET /api/v1/tenants/1/api-keys ".into(),
        200,
        json!({"data":[{"id":1,"name":"PonyNotes workspaces","capabilities":["retrieve","ingest","manage_kbs","manage_datasources","read_agents"]}]}),
      ),
      (
        "GET /api/v1/models ".into(),
        200,
        json!({"data":[remote(&legacy_url)]}),
      ),
      (
        "GET /api/v1/system/parser-engines ".into(),
        200,
        json!({"data":[]}),
      ),
      (
        "PUT /api/v1/knowledge-bases/ponynotes/metadata ".into(),
        200,
        json!({}),
      ),
    ]
  };
  let mut responses = provision();
  responses.extend(vec![
    (
      "GET /api/v1/knowledge-bases/workspace-kb ".into(),
      200,
      json!({"data":{"id":"workspace-kb","embedding_model_id":"workspace-embedding"}}),
    ),
    (
      "GET /api/v1/models ".into(),
      200,
      json!({"data":[remote(&legacy_url)]}),
    ),
    (
      "PUT /api/v1/models/workspace-embedding ".into(),
      200,
      json!({"data":remote(&native_url)}),
    ),
  ]);
  let membership = (
    "GET /api/workspace ".to_owned(),
    200,
    json!({"data":[{"workspace_id":wid}]}),
  );
  responses.push(membership.clone());
  let (client, task, requests) = mock_recorded(responses);
  let report = sync::run_once(&pool, &client).await.unwrap();
  assert_eq!(report["errors"], json!([]));
  assert_eq!(report["workspaces"][0]["members"], 2);
  assert_eq!(
    report["agent"]["workspaces"][0]["workspace"],
    wid.to_string()
  );
  task.join().unwrap();
  let requests = requests.lock().unwrap();
  assert!(requests
    .iter()
    .all(|(header, _)| !header.contains("/knowledge/")
      && !header.contains("/folder?")
      && !header.contains("/quick-note?")));
  let update = requests
    .iter()
    .find(|(h, _)| h.starts_with("PUT /api/v1/models/"))
    .unwrap();
  assert_eq!(update.1["parameters"]["base_url"], native_url);
  drop(requests);
  let saved: Value = sqlx::query_scalar("SELECT state FROM af_weknora_sync_state WHERE singleton")
    .fetch_one(&pool)
    .await
    .unwrap();
  assert_eq!(saved["users"], state["users"]);
  assert_eq!(
    saved["workspaces"][wid.to_string()]["notes"],
    json!({"existing":{}})
  );
  let mut responses = provision();
  responses.push((
    "GET /api/v1/knowledge-bases/workspace-kb ".into(),
    503,
    json!({}),
  ));
  responses.push(membership);
  let (client, task) = mock(responses);
  let report = sync::run_once(&pool, &client).await.unwrap();
  assert_eq!(report["errors"].as_array().unwrap().len(), 1);
  task.join().unwrap();
  let after: Value =
    sqlx::query_scalar("SELECT state->'workspaces' FROM af_weknora_sync_state WHERE singleton")
      .fetch_one(&pool)
      .await
      .unwrap();
  assert_eq!(after, saved["workspaces"]); // A provisioning failure must preserve existing knowledge.
  let mut connection = pool.acquire().await.unwrap();
  sqlx::query("SELECT pg_advisory_lock(781142063)")
    .execute(&mut *connection)
    .await
    .unwrap();
  let (client, task) = mock(vec![]);
  assert_eq!(
    sync::run_once(&pool, &client).await.unwrap()["skipped"],
    "already_running"
  );
  task.join().unwrap();
  sqlx::query("SELECT pg_advisory_unlock(781142063)")
    .execute(&mut *connection)
    .await
    .unwrap();
  std::fs::remove_file(admin_path).unwrap();
  pool.close().await;
}

#[tokio::test]
async fn library_models_save_into_the_existing_tenant_and_return_no_credentials() {
  let wid = Uuid::new_v4().to_string();
  let body = crate::models::validate_model(&json!({"name":"my-reranker","type":"Rerank","parameters":{"base_url":"https://rank.example/v1","api_key":"user-secret","provider":"generic"}}),None,&wid).unwrap();
  let mut saved = body.clone();
  saved["id"] = json!(Uuid::new_v4());
  let (client, task, requests) = mock_recorded(vec![(
    "POST /api/v1/models ".into(),
    201,
    json!({"success":true,"data":saved}),
  )]);
  let output = crate::models::save_model(
    &client,
    &json!({"token":"existing-tenant-token"}),
    &body,
    None,
    &wid,
  )
  .await
  .unwrap();
  task.join().unwrap();
  assert_eq!(output["model"]["type"], "Rerank");
  assert!(!output.to_string().contains("user-secret"));
  let requests = requests.lock().unwrap();
  assert!(requests[0]
    .0
    .to_ascii_lowercase()
    .contains("authorization: bearer existing-tenant-token"));
  assert_eq!(requests[0].1["parameters"]["api_key"], "user-secret");
  assert!(requests[0].1.get("tenant_id").is_none());
  assert!(requests[0].1["parameters"]
    .get("embedding_parameters")
    .is_none());
}

#[tokio::test]
async fn agent_catalog_keeps_shared_identity_and_hides_runtime_and_secrets() {
  let private = Uuid::new_v4().to_string();
  let runtime = Uuid::new_v4().to_string();
  let hidden = Uuid::new_v4().to_string();
  let agent = |id: &str| json!({"id":id,"name":"同名助手","config":{"agent_mode":"smart-reasoning","system_prompt":"private prompt","model_id":"secret-model","kb_selection_mode":"selected","multi_turn_enabled":true}});
  let (client, task) = mock(vec![
    (
      "GET /api/v1/agents ".into(),
      200,
      json!({"data":[agent(&private),agent(&runtime),agent(&hidden)],"disabled_own_agent_ids":[hidden]}),
    ),
    (
      "GET /api/v1/shared-agents ".into(),
      200,
      json!({"data":[
      {"agent":agent(&private),"source_tenant_id":17},
      {"agent":agent(&private),"source_tenant_id":18,"disabled_by_me":true}]}),
    ),
  ]);
  let catalog = client
    .agent_catalog("user-token", &[runtime])
    .await
    .unwrap();
  assert_eq!(catalog.len(), 2);
  assert_eq!(catalog[0]["id"], private);
  assert_eq!(catalog[0]["group"], "private");
  assert_eq!(catalog[1]["id"], private);
  assert_eq!(catalog[1]["source_tenant_id"], 17);
  assert_eq!(catalog[1]["group"], "shared");
  assert!(!json!(catalog).to_string().contains("private prompt"));
  assert!(!json!(catalog).to_string().contains("secret-model"));
  task.join().unwrap();
}

#[tokio::test]
async fn revoked_shared_agent_never_falls_back_to_the_callers_same_id() {
  let selection = crate::agent_catalog::Selection {
    id: "builtin-smart-reasoning".into(),
    source_tenant_id: Some(17),
  };
  let (client, task) = mock(vec![(
    "GET /api/v1/shared-agents ".into(),
    200,
    json!({"data":[{"agent":{"id":selection.id},"source_tenant_id":18}]}),
  )]);
  assert!(client
    .selected_agent("user-token", &selection)
    .await
    .is_err());
  task.join().unwrap();
}

#[test]
fn selected_agents_keep_specialist_tools_and_restrict_implicit_knowledge() {
  use crate::agent_catalog::{permits_document, Selection};
  assert!(!Selection {
    id: "../agents".into(),
    source_tenant_id: None
  }
  .valid());
  assert!(!Selection {
    id: "builtin-smart-reasoning".into(),
    source_tenant_id: Some(0)
  }
  .valid());
  let preset = json!({"agent_mode":"smart-reasoning","system_prompt_id":"wiki_researcher",
    "system_prompt":"custom instructions","kb_selection_mode":"selected","knowledge_bases":["allowed"],
    "allowed_tools":["wiki_search","wiki_read_page","data_schema","data_analysis","search_conversations","wiki_delete_page"]});
  let config = crate::agent::config(&preset, "own-model", true, false).unwrap();
  assert_eq!(config["system_prompt_id"], "wiki_researcher");
  assert_eq!(
    config["allowed_tools"],
    json!([
      "wiki_search",
      "wiki_read_page",
      "data_schema",
      "data_analysis",
      "ask_user"
    ])
  );
  assert!(config["system_prompt"]
    .as_str()
    .unwrap()
    .contains("custom instructions"));
  let cloud_only = crate::agent::config(&preset, "own-model", false, false).unwrap();
  assert_eq!(cloud_only["system_prompt_id"], "");
  assert_eq!(cloud_only["knowledge_bases"], json!([]));
  assert_eq!(cloud_only["allowed_tools"], json!(["ask_user"]));
  assert!(cloud_only["system_prompt"]
    .as_str()
    .unwrap()
    .contains("custom instructions"));
  assert!(permits_document(
    &preset,
    &json!({"base_id":"allowed"}),
    None
  ));
  assert!(!permits_document(
    &preset,
    &json!({"base_id":"other"}),
    None
  ));
  assert!(!permits_document(
    &json!({"kb_selection_mode":"none"}),
    &json!({}),
    Some("allowed")
  ));
}

#[test]
fn model_delete_rejects_other_workspaces_builtins_and_bound_models() {
  assert!(crate::library::ACTIONS.contains(&"model_delete"));
  let wid = Uuid::new_v4().to_string();
  let other = Uuid::new_v4().to_string();
  let model = json!({"id":"model-id","description":format!("PonyNotes library model {wid}")});
  let models = vec![model.clone()];
  assert!(crate::models::validate_delete(&models, &wid, "model-id", &json!({})).is_ok());
  for (workspace, id, settings, expected) in [
    (other.as_str(), "model-id", json!({}), 403),
    (wid.as_str(), "missing-id", json!({}), 403),
    (
      wid.as_str(),
      "model-id",
      json!({"workspaces":{wid.clone():{"model_bindings":{"rerank_model_id":"model-id"}}}}),
      409,
    ),
    (
      wid.as_str(),
      "model-id",
      json!({"bases":{"base-id":{"model_bindings":{"summary_model_id":"model-id"}}}}),
      409,
    ),
  ] {
    let error = crate::models::validate_delete(&models, workspace, id, &settings).unwrap_err();
    assert_eq!(crate::library::status(&error), expected);
  }
  let mut builtin = model;
  builtin["is_builtin"] = json!(true);
  assert!(crate::models::validate_delete(&[builtin], &wid, "model-id", &json!({})).is_err());
}

#[test]
fn knowledge_grants_are_independent_of_notes_and_preserve_private_visibility() {
  let uid = Uuid::new_v4();
  let wid = Uuid::new_v4();
  let other = Uuid::new_v4();
  let owned = Uuid::new_v4().to_string();
  let hidden = Uuid::new_v4().to_string();
  let shared = Uuid::new_v4().to_string();
  let config = json!({"bases":{
    (&owned):{"owner_uuid":uid,"visibility":"private","workspace_id":wid},
    (&hidden):{"owner_uuid":Uuid::new_v4(),"visibility":"private","workspace_id":wid},
    (&shared):{"owner_uuid":Uuid::new_v4(),"visibility":"shared","workspace_id":wid}
  }});
  for role in ["none", "member", "admin", "unknown"] {
    let session = library::Session {
      uid,
      user_id: 5,
      workspaces: vec![
        json!({"workspace_id":wid,"knowledge_role":role,"role":"Owner"}),
        json!({"workspace_id":other,"knowledge_role":"none"}),
      ],
    };
    let valid = matches!(role, "none" | "member" | "admin");
    let can_share = matches!(role, "member" | "admin");
    let admin = role == "admin";
    let all = library::bases(&session, &json!({}), &config).unwrap();
    assert_eq!(all.len(), usize::from(valid) + 2 * usize::from(can_share));
    for base in &all {
      let can_edit = admin || base["id"] == owned;
      assert_eq!(base["can_write"], can_edit);
      assert_eq!(base["can_manage"], can_edit);
      assert_eq!(base["can_change_visibility"], admin && base["id"] == owned);
    }
    for (bid, allowed) in [(&owned, valid), (&shared, can_share), (&hidden, false)] {
      assert_eq!(
        session
          .accessible(&wid.to_string(), bid, &config, &json!({}))
          .is_ok(),
        allowed
      );
    }
    assert_eq!(session.can_create(&wid.to_string(), "private").is_ok(), valid);
    assert_eq!(session.can_create(&wid.to_string(), "shared").is_ok(), admin);
    assert!(session.can_create(&wid.to_string(), "public").is_err());
    assert!(session.authorize_knowledge(Uuid::new_v4(), "bases").is_err());
    assert!(session.authorize_knowledge(wid, "new_action").is_err());
    for action in [
      "bases", "document", "search", "wiki", "favorite", "faq_read",
      "create", "delete", "rename", "save_manual", "upload_file", "upload_folder", "faq_write",
    ] {
      assert_eq!(session.authorize_knowledge(wid, action).is_ok(), valid);
    }
    for action in ["visibility", "workspace_sync", "model_save", "model_delete"] {
      assert_eq!(session.authorize_knowledge(wid, action).is_ok(), admin);
    }
  }
}

#[tokio::test]
async fn agent_without_shared_knowledge_permission_only_sees_owned_private_bases() {
  let wid = Uuid::new_v4();
  let other = Uuid::new_v4();
  let session = library::Session {
    uid: Uuid::new_v4(),
    user_id: 1,
    workspaces: vec![
      json!({"workspace_id":wid,"knowledge_role":"none","agent_role":"member"}),
      json!({"workspace_id":other,"knowledge_role":"admin"}),
    ],
  };
  let (client, task) = mock(vec![]);
  let owned = Uuid::new_v4().to_string();
  let settings = json!({"bases":{
    (&owned):{"owner_uuid":session.uid,"visibility":"private","workspace_id":wid},
    (Uuid::new_v4().to_string()):{"owner_uuid":session.uid,"visibility":"shared","workspace_id":wid},
    (Uuid::new_v4().to_string()):{"owner_uuid":Uuid::new_v4(),"visibility":"private","workspace_id":wid}
  }});
  let catalog =
    agent_library::catalog_with_state(&client, &session, "token", wid, &json!({}), &settings)
      .await
      .unwrap();
  assert_eq!(catalog.items.len(), 1);
  assert_eq!(catalog.items[0]["id"], owned);
  assert!(catalog.sources.is_empty());
  task.join().unwrap();
}
