#![cfg(not(feature = "sync-v2"))]

#[path = "collab/util.rs"]
mod util;

use client_api::entity::AFRole;
use client_api_test::TestClient;
use collab_entity::CollabType;

#[tokio::test]
async fn document_deletes_survive_reopen_and_reach_an_open_peer() {
  use util::empty_document_editor;
  use collab_document::{blocks::TextDelta, document::DocumentBody};
  use tokio::time::{sleep, timeout, Duration};
  use yrs::ReadTxn;

  let kind = CollabType::Document;
  let id = uuid::Uuid::new_v4();
  let mut author = TestClient::new_user().await;
  let mut reader = TestClient::new_user().await;
  let workspace = author.workspace_id().await;
  author
    .invite_and_accepted_workspace_member(&workspace, &reader, AFRole::Member)
    .await
    .unwrap();

  let mut seed = empty_document_editor(&id);
  seed.clear();
  seed.insert_paragraphs(vec!["abc".into(), "obsolete".into(), "keep".into()]);
  let page = seed.document.get_page_id().unwrap();
  let blocks = seed.document.get_block_children_ids(&page);
  let first = seed
    .document
    .get_block(&blocks[0])
    .unwrap()
    .external_id
    .unwrap();
  let third = seed
    .document
    .get_block(&blocks[2])
    .unwrap()
    .external_id
    .unwrap();
  let initial = seed.encode_collab();
  author
    .create_collab_with_data(workspace, id, kind, initial.clone())
    .await
    .unwrap();
  for peer in [&mut author, &mut reader] {
    peer
      .open_collab_with_doc_state(workspace, id, kind, initial.doc_state.to_vec())
      .await;
    peer.wait_object_sync_complete(&id).await.unwrap();
  }
  author.disconnect().await;
  {
    let mut lock = author.collabs[&id].collab.write().await;
    let body = DocumentBody::from_collab(&lock).unwrap();
    let before = lock.transact().state_vector();
    let mut txn = lock.transact_mut();
    body.text_operation.apply_delta(
      &mut txn,
      &first,
      vec![TextDelta::Retain(1, None), TextDelta::Deleted(1)],
    );
    body.delete_block(&mut txn, &blocks[1]).unwrap();
    assert_eq!(before, txn.state_vector());
  }
  let saved = author.collabs[&id].encode_collab().await;
  author.collabs.remove(&id); // discard the entire in-memory send queue
  {
    let mut lock = reader.collabs[&id].collab.write().await;
    let body = DocumentBody::from_collab(&lock).unwrap();
    body.text_operation.apply_delta(
      &mut lock.transact_mut(),
      &third,
      vec![TextDelta::Retain(4, None), TextDelta::Inserted("!".into(), None)],
    );
  }
  reader.wait_object_sync_complete(&id).await.unwrap();
  author.reconnect().await;
  author
    .open_collab_with_doc_state(workspace, id, kind, saved.doc_state.to_vec())
    .await;
  let expected = vec!["ac".to_string(), "keep!".to_string()];
  timeout(Duration::from_secs(30), async {
    loop {
      let mut converged = true;
      for peer in [&author, &reader] {
        let lock = peer.collabs[&id].collab.read().await;
        let body = DocumentBody::from_collab(&lock).unwrap();
        let lines: Vec<_> = body
          .to_plain_text(lock.transact())
          .into_iter()
          .filter(|s| !s.is_empty())
          .collect();
        converged &= lines == expected;
      }
      if converged {
        break;
      }
      sleep(Duration::from_millis(100)).await;
    }
  })
  .await
  .expect("both open documents should converge without another edit");
}
