#!/usr/bin/env bash
set -euo pipefail
umask 077

service_root="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
compose_file="$service_root/deploy/pocketbase/compose.yaml"
if ! docker image inspect pocketbase-local >/dev/null 2>&1; then
  printf '%s\n' 'The pocketbase-local image is missing; run tests/run-local.mjs once to build it.' >&2
  exit 1
fi

client_directory="$(mktemp -d "${TMPDIR:-/tmp}/lbx-pb-client.XXXXXX")"
chmod 0700 "$client_directory"
project="lbx-client-$(python3 -c 'import secrets; print(secrets.token_hex(5))')"
instance_file="$client_directory/instance-info.json"
bootstrap_file="$client_directory/bootstrap.json"
client_ready=false

cleanup_failed_start() {
  if [[ "$client_ready" != true ]]; then
    docker compose -p "$project" -f "$compose_file" down -v --remove-orphans >/dev/null 2>&1 || true
    rm -f -- "$bootstrap_file" "$instance_file" "$client_directory/project"
    rmdir -- "$client_directory" 2>/dev/null || true
  fi
}
trap cleanup_failed_start EXIT HUP INT TERM

python3 - "$instance_file" "$bootstrap_file" "$project" <<'PY'
import json
import os
import secrets
import sys

instance_path, bootstrap_path, project = sys.argv[1:]
suffix = secrets.token_hex(6)
superuser = {
    "email": f"pb-admin-{suffix}@lbx.invalid",
    "password": secrets.token_urlsafe(36),
}
host_port = os.environ.get("LBX_PB_HOST_PORT", "8090")
with open(instance_path, "x", encoding="utf-8") as file:
    os.chmod(instance_path, 0o600)
    json.dump({"url": f"http://127.0.0.1:{host_port}", "project": project}, file)
    file.write("\n")
with open(bootstrap_path, "x", encoding="utf-8") as file:
    os.chmod(bootstrap_path, 0o600)
    json.dump({"superuser": superuser}, file)
    file.write("\n")
PY
chmod 0644 "$bootstrap_file"

docker compose -p "$project" -f "$compose_file" run \
  --rm --no-deps \
  -v "$bootstrap_file:/run/secrets/lbx-bootstrap.json:ro" \
  --entrypoint /usr/local/bin/pocketbase \
  pocketbase --dev=false --dir=/pb/pb_data --migrationsDir=/pb/pb_migrations migrate up
rm -f -- "$bootstrap_file"

docker compose -p "$project" -f "$compose_file" up --no-build -d pocketbase

node --input-type=commonjs <<'JS'
const deadline = Date.now() + 90000;
(async () => {
  while (Date.now() < deadline) {
    try {
      const response = await fetch(`http://127.0.0.1:${process.env.LBX_PB_HOST_PORT ?? '8090'}/api/health`, { signal: AbortSignal.timeout(1500) });
      if (response.status === 200) return;
    } catch {}
    await new Promise((resolve) => setTimeout(resolve, 1000));
  }
  throw new Error('PocketBase client instance did not become healthy within 90 seconds');
})().catch((error) => {
  process.stderr.write(error.message + '\n');
  process.exitCode = 1;
});
JS

printf '%s\n' "$project" > "$client_directory/project"
chmod 0600 "$client_directory/project"
client_ready=true
printf 'PocketBase client-test instance is ready at http://127.0.0.1:%s\n' "${LBX_PB_HOST_PORT:-8090}"
printf 'Instance info file: %s\n' "$instance_file"
printf 'Compose project: %s\n' "$project"
printf 'Stop while retaining its test database: docker compose -p %s -f %s down\n' "$project" "$compose_file"
printf 'Remove the test database too: docker compose -p %s -f %s down -v\n' "$project" "$compose_file"
