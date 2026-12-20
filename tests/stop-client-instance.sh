#!/usr/bin/env bash
set -euo pipefail

instance_file="${1:?usage: stop-client-instance.sh INSTANCE_INFO_FILE [--remove-data]}"
remove_data=false
if [[ "${2:-}" == "--remove-data" && $# -eq 2 ]]; then
  remove_data=true
elif [[ $# -ne 1 ]]; then
  printf '%s\n' 'usage: stop-client-instance.sh INSTANCE_INFO_FILE [--remove-data]' >&2
  exit 2
fi

instance_file="$(realpath -- "$instance_file")"
client_directory="$(dirname -- "$instance_file")"
state_file="$client_directory/project"
if [[ ! -f "$instance_file" || ! -f "$state_file" ]]; then
  printf '%s\n' 'The instance info file or state file is missing.' >&2
  exit 1
fi
project="$(<"$state_file")"
if [[ ! "$project" =~ ^lbx-client-[a-f0-9]{10}$ ]]; then
  printf '%s\n' 'The instance state file contains an invalid Compose project name.' >&2
  exit 1
fi

service_root="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
compose_file="$service_root/deploy/pocketbase/compose.yaml"
if [[ "$remove_data" == true ]]; then
  docker compose -p "$project" -f "$compose_file" down -v --remove-orphans
  rm -f -- "$instance_file" "$state_file"
  rmdir -- "$client_directory"
else
  docker compose -p "$project" -f "$compose_file" down --remove-orphans
  printf '%s\n' 'The isolated test volume and instance info file are retained for a later restart.'
fi
