#!/usr/bin/env bash
set -euo pipefail
umask 077

repo_root="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$repo_root"

bootstrap_directory="$(mktemp -d "${TMPDIR:-/tmp}/lbx-pb-bootstrap.XXXXXX")"
chmod 0700 "$bootstrap_directory"
bootstrap_file="$bootstrap_directory/bootstrap.json"
trap 'unlink -- "$bootstrap_file" 2>/dev/null || true; rmdir -- "$bootstrap_directory" 2>/dev/null || true' EXIT HUP INT TERM

json_quote() {
  local escaped="$1"
  escaped="${escaped//\\/\\\\}"
  escaped="${escaped//\"/\\\"}"
  printf '"%s"' "$escaped"
}

printf '%s\n' 'Enter a PocketBase superuser only if this database does not already have one.'
read -r -p 'New superuser email (blank if one already exists): ' admin_email
admin_password=''
if [[ -n "$admin_email" ]]; then
  read -r -s -p 'New PocketBase superuser password (12+ characters): ' admin_password
  printf '\n'
  if [[ ${#admin_password} -lt 12 || "$admin_password" =~ [[:cntrl:]] ]]; then
    printf '%s\n' 'The superuser password must be at least 12 printable characters.' >&2
    exit 2
  fi
  if [[ "$admin_email" =~ [[:cntrl:]] ]]; then
    printf '%s\n' 'The superuser email contains a control character.' >&2
    exit 2
  fi
fi

{
  printf '{"superuser":'
  if [[ -n "$admin_email" ]]; then
    printf '{"email":'; json_quote "$admin_email"
    printf ',"password":'; json_quote "$admin_password"
    printf '}'
  else
    printf 'null'
  fi
  printf '}\n'
} > "$bootstrap_file"
chmod 0644 "$bootstrap_file"

docker compose -f deploy/pocketbase/compose.yaml run \
  --rm --no-deps \
  -v "$bootstrap_file:/run/secrets/lbx-bootstrap.json:ro" \
  --entrypoint /usr/local/bin/pocketbase \
  pocketbase --dev=false --dir=/pb/pb_data --migrationsDir=/pb/pb_migrations migrate up

unset admin_password
printf '%s\n' 'PocketBase bootstrap is complete. LBX clients need only the sync server URL.'
