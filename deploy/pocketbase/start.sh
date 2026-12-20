#!/bin/sh
set -eu

data_file=/pb/pb_data/data.db
superuser_count=0
if [ -r "$data_file" ]; then
  superuser_count=$(sqlite3 -readonly "$data_file" 'SELECT count(*) FROM _superusers;' 2>/dev/null || printf '0')
fi

case "$superuser_count" in
  ''|*[!0-9]*) superuser_count=0 ;;
esac

if [ "$superuser_count" -lt 1 ]; then
  printf '%s\n' 'PocketBase startup blocked: initialize accounts with the protected local bootstrap step before starting the service.' >&2
  exit 78
fi

exec /usr/local/bin/pocketbase "$@"
