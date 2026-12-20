# PocketBase sync service

This bundle runs PocketBase v0.43.1 for shared LBX Timer sync. It binds
to `127.0.0.1:8090`, keeps its database in the persistent `pb_data` volume,
and applies the checked-in JavaScript migration and route hook at startup.

## Run locally

From the repository root, run the one-time bootstrap before starting the
server. It prompts for a PocketBase superuser only when the database has none. Credentials are written to a temporary JSON file
inside a mode-0700 private directory, mounted read-only for the migration, and
removed when the command finishes. The container needs read permission on the
file; the private directory prevents other host users from reaching it. The
credentials never appear in CLI arguments, the image, or startup logs.

```sh
./deploy/pocketbase/bootstrap.sh
docker compose -f deploy/pocketbase/compose.yaml up --build -d
```

Open <http://127.0.0.1:8090/_/> to manage the local instance as a
PocketBase administrator. Compose publishes only on loopback. For remote
access, proxy this port over HTTPS on a trusted private network.

**Anyone who can reach the LBX API can read and change the timer history.**
The client sends no username, password, token or identity header. A workspace
name is not a secret. Never expose these endpoints to the public internet.
The dashboard still requires administrator credentials. Direct access to
raw LBX records stays locked, and other applications retain their own rules.

Before upgrading an authenticated installation, back up `pb_data` and the
matching extensions. Review who can reach the service. Existing LBX data
will become visible to all those clients. The migration preserves the sole
existing owner record for continuity and disables its password login. If
multiple owners exist, stop and resolve the data-sharing decision separately.
New installations create an internal record automatically.

The sync API is:

```text
GET  /api/lbx/workspaces/{workspace_id}
POST /api/lbx/workspaces/{workspace_id}/commands
POST /api/lbx/workspaces/{workspace_id}/handoff-requests
GET  /api/lbx/workspaces/{workspace_id}/handoff-requests/current?owner_host_id={host}&generation={generation}
GET  /api/lbx/workspaces/{workspace_id}/handoff-requests/{request_id}
```

All clients use one shared owner namespace and the supplied workspace ID. A missing workspace returns an empty revision-zero workspace.
Command bodies use the tagged `SyncCommand` JSON shape, and conflicts return
HTTP 409. The `lbx_sessions`, `lbx_timers`, `lbx_events`, and
`lbx_verifications` collections present merged history as readable dashboard
rows; the workspace collection retains the authoritative revisioned state and
durable idempotency receipts.

The `lbx_handoff_requests` collection keeps one request per workspace.
The controlling computer checks for a request and publishes its final time
through the usual pause command. The requesting computer checks the request
status before fetching the updated session. Requests expire after 30 seconds.
Neither requesting nor timing out releases control. Older clients can still
pause manually.

The service disables PocketBase development logging, and its hooks never
print request bodies, passwords, or auth tokens. Container logs rotate at
10 MB across five files. Existing PocketBase activity-log settings are left
as configured so this bundle does not change logging behavior for other apps.
The volume is intentionally persistent; back it up before replacing or
removing it.

## Verify

The integration tests live outside the Docker image and use a unique disposable
Compose project and data volume:

```sh
node tests/run-local.mjs
```

The runner exercises anonymous reads and writes, concurrent claims,
retry deduplication, malformed data and raw record restrictions. It inspects the dashboard
projections, restarts PocketBase to confirm persistence, verifies that the
default `users` collection and its test record are unchanged, scans both log
stores for test credentials, then removes only its own test volume.

To avoid a slow release download during the test, pass a previously verified
official v0.43.1 Linux x64 ZIP. The runner checks its pinned SHA-256, stages it
in a temporary ignored build context, and removes that copy after the run:

```sh
LBX_PB_ARCHIVE=/path/to/pocketbase_0.43.1_linux_amd64.zip node tests/run-local.mjs
```

The tests use a disposable volume and remove it afterward. To create an
independent instance for a client or Rust integration test, first run the
integration tests once to build the pinned local image, then start a fresh
volume without rebuilding that image:

```sh
tests/start-client-instance.sh
```

Use the loopback URL printed or configured by the test harness. No LBX
credentials are needed. Use `tests/stop-client-instance.sh` with the generated
instance file to stop it. Pass `--remove-data` to remove the isolated test
volume and instance file as well.
