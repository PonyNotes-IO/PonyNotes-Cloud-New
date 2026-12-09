#!/usr/bin/env bash
set -euo pipefail
umask 077
cd /opt/ponynotes
release=${1:?release}
[[ "$release" =~ ^test-local-[0-9]{8}-[0-9]{6}-[0-9a-f]{8}$ ]]
stage="releases/$release"
backup="backups/$release"
image="ponynotes/cloud:$release"
exec 9>.deploy.lock
flock -n 9 || { echo 'Another deployment is running.' >&2; exit 1; }
exec > >(tee -a "$stage/deploy.log") 2>&1

health() {
  curl -fsS --retry 5 --retry-all-errors --retry-delay 2 --max-time 10 http://127.0.0.1/health >/dev/null
}

restart_cloud() {
  docker compose up -d --no-build --no-deps --pull never --wait --wait-timeout 180 appflowy_cloud
}

rollback() {
  cp -p "$backup/compose.override.yaml" "$stage/override.rollback" &&
    mv -f "$stage/override.rollback" compose.override.yaml &&
    restart_cloud && health &&
    cp -p "$backup/deployment.json" deployment.json &&
    echo 'PASS restored previous Cloud release'
}

running_image() {
  docker inspect -f '{{.Config.Image}}' "$(docker compose ps -q appflowy_cloud)"
}

if [[ "${2:-}" == --rollback ]]; then
  test "$(running_image)" = "$image"
  rollback
  exit
fi

expected=${2:?image ID}
checksum=${3:?archive checksum}
[[ "$expected" =~ ^sha256:[0-9a-f]{64}$ && "$checksum" =~ ^[0-9a-f]{64}$ ]]
test "$(head -1 compose.override.yaml)" = '# Managed by deploy-test.py'
docker compose config --quiet
health
old=$(running_image)
worker=$(docker compose ps -q appflowy_worker)
docker image inspect "$old" >/dev/null
printf '%s  %s\n' "$checksum" "$stage/cloud-image.tar.gz" | sha256sum -c -
docker image load -i "$stage/cloud-image.tar.gz"
test "$(docker image inspect "$image" --format '{{.Id}}')" = "$expected"
test "$(docker image inspect "$image" --format '{{.Os}}/{{.Architecture}}')" = linux/amd64
echo 'PASS uploaded image ID and architecture'
mkdir -m 700 "$backup"
cp -p compose.override.yaml deployment.json "$backup/"
python3 - "$stage" "$old" "$image" <<'PY'
import json, subprocess, sys
from pathlib import Path
stage, old, image = sys.argv[1:]
override = 'compose.override.yaml'
data = json.loads(subprocess.check_output(['docker', 'compose', '-f', override,
    'config', '--format', 'json', '--no-interpolate'], text=True))
service = data['services']['appflowy_cloud']
assert service['image'] == old, 'Compose image is not the running Cloud image'
service['image'] = image
Path(stage, 'override.next').write_text('# Managed by deploy-test.py\n' + json.dumps(data, indent=2) + '\n')
PY
docker compose -f compose.yaml -f "$stage/override.next" config --quiet
trap 'rc=$?; if ((rc)); then rollback || echo "ROLLBACK FAILED" >&2; fi; exit "$rc"' EXIT
mv -f "$stage/override.next" compose.override.yaml
restart_cloud
test "$(running_image)" = "$image"
test "$(docker compose ps -q appflowy_worker)" = "$worker"
health
python3 - "$stage" "$old" "$image" "$expected" <<'PY'
from datetime import datetime, timezone
import json, sys
from pathlib import Path
stage, old, image, image_id = sys.argv[1:]
path = Path('deployment.json')
data = json.loads(path.read_text())
now = datetime.now(timezone.utc).isoformat()
data['latest_deployment'] = {'release': Path(stage).name, 'previous_image': old,
    'built_on': 'local Docker', 'validated_at': now, 'image_id': image_id,
    'log': str(Path(stage, 'deploy.log').resolve())}
data.setdefault('images', {})['appflowy_cloud'] = {'name': image, 'id': image_id}
data['validated_at'] = now
next_path = Path(stage, 'deployment.next')
next_path.write_text(json.dumps(data, ensure_ascii=False, indent=2) + '\n')
next_path.replace(path)
PY
trap - EXIT
rm -f "$stage/cloud-image.tar.gz"
echo "PASS deployed $image (Worker unchanged); backup: $backup"
