use client_api_test::generate_unique_registered_user_client;
use shared_entity::dto::auth_dto::{UpdateUserParams, UserMetaData};

#[tokio::test]
async fn upload_and_retrieve_image_asset() {
  let (client, _) = generate_unique_registered_user_client().await;
  let asset_source = client
    .upload_user_image_asset("tests/user/asset/avatar.png")
    .await
    .unwrap();
  let file_id = asset_source.file_id;
  let person_id = client.get_profile().await.unwrap().uuid;
  client
    .get_user_image_asset(&person_id, &file_id)
    .await
    .unwrap();

  let url = format!(
    "{}/api/user/asset/image/person/{person_id}/file/{file_id}",
    client.base_url()
  );
  let mut metadata = UserMetaData::new();
  metadata.insert("icon_url", url.clone());
  metadata.insert("keep", true);
  client
    .update_user(UpdateUserParams::new().with_metadata(metadata))
    .await
    .unwrap();
  let (other, _) = generate_unique_registered_user_client().await;
  assert!(other.delete_blob(&url).await.is_err());
  let before = client.get_profile().await.unwrap().metadata.unwrap();
  assert!(before["avatar_file_size"].as_i64().unwrap() > 0);
  client.delete_blob(&url).await.unwrap();
  let after = client.get_profile().await.unwrap().metadata.unwrap();
  assert!(after.get("avatar_file_size").is_none());
  assert!(after.get("icon_url").is_none());
  assert_eq!(after["keep"], true);
  assert!(client.get_user_image_asset(&person_id, &file_id).await.is_err());
}
