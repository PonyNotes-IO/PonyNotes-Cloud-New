# WeKnora Wiki history

PonyNotes reads and restores snapshots through WeKnora's revisions and revert APIs. Its source-level access checks require the original document references. The patch targets the WeKnora commit pinned in `deploy/47.94.42.183/deploy-weknora.py`.

## Build the engine image

From this directory, in a Linux shell with Git and Docker BuildKit available, run the following commands.

```sh
set -eu
patch_file="$PWD/wiki-revision-sources.patch"
checkout="$(mktemp -d)"
git -C "$checkout" init -q
git -C "$checkout" fetch --depth=1 https://github.com/Tencent/WeKnora.git f17ee8a8da901bd658a4cb25f40b5fd41adbfdd7
git -C "$checkout" checkout --detach FETCH_HEAD
git -C "$checkout" apply --check "$patch_file" && git -C "$checkout" apply "$patch_file"
docker build -f "$checkout/docker/Dockerfile.app" -t ponynotes/weknora-app:wiki-history-f17ee8a8 "$checkout"
```

Release the image as WeKnora's Compose `app` service, with its included database migration, alongside the matching Rust Cloud and Flutter versions. For the pinned deployment, select the built image after the stock image lock using `compose.wiki-history.json` in the Compose directory.

```json
{"services":{"app":{"image":"ponynotes/weknora-app:wiki-history-f17ee8a8"}}}
```

The migration adds nullable source and chunk references to the native revision table. New snapshots capture those references with the superseded text in the existing version transaction. Legacy rows keep their original version metadata. Their historical source permissions cannot be reconstructed from today's page. A guarded restore checks the native page ID and expected head version, restores the historical source and chunk references, and records the restore as a new edit.
