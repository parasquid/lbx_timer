# Bug records

Record reproduced defects here. Keep planned features in [the backlog](todo.md).

## CLI-001 — `--help` launches the timer

**Open.** The desktop executable ignores `--help` and starts the normal GUI
instead of printing usage and exiting. In a headless check the original build
reached graphics initialization and failed there. The graphics failure depends
on the display environment. The defect is entering normal startup at all.

Normal startup can open the default database and perform session recovery.
Whether the original invocation changed any saved state is unconfirmed.

### Safe reproduction

Use a disposable directory and an explicit database path. If a window opens,
close it before inspecting the directory.

```sh
scratch=$(mktemp -d) || exit 1
XDG_DATA_HOME="$scratch" cargo run -- --help --standalone --db "$scratch/check.sqlite3"
ls -la "$scratch"
```

### Acceptance checks

- Both `--help` and `-h` print usage and supported options to stdout and exit
  successfully, including without a display server.
- Handle help before initializing the GUI, opening or locking any database,
  accessing credentials, contacting Hubstaff or starting sync.
- Test the built executable with an isolated default data directory and with
  an explicit database path. Verify no database, lock, WAL or shared-memory
  files are created and an existing disposable database remains unchanged.
- Confirm normal launches still honor `--db` and `--standalone`.

## SYNC-001 — Long history event details block sync

**Fixed and deployed.** Two sync writes returned HTTP 400. PocketBase activity log
classification matched the 256-character validation rule for
`history event.details` in both cases. The desktop discarded the server
reason. See [sync verification](sync.md#verification-and-remaining-work).

An isolated server reproduced the 256/257-character boundary. Once past
that check, a longer history also hit PocketBase's 5,000-character aggregate
text limit. Verify an upgrade with populated collections and a history above
that size, including a restart.

The server now uses a separate free-text validator and retains the
256-character ID limit. Migration `1797684298_lbx_free_text_limits.js` raises
the LBX projection limits to 65,536 and workspace JSON limits to 8 MiB.
Regression tests cover history and paused handoffs, Unicode, exact boundaries,
reopening an upgraded workspace and retry receipt growth.

The live migration passed. The original retry succeeded and the local and
server history counts matched. Check the status and the
diagnostic log beside the database if the error recurs.

## SYNC-002 — Empty checkpoint conflicts with a history upload

**Fixed in the desktop build.** An older build saved the untouched initial timer on close. After
the first history merge advanced the workspace revision, a later fetch
reported a missing paused session. The upload had succeeded. Preventing
new empty checkpoints on close did not address previously saved rows.

Reopen a synced database with completed history, an unreleased revision-zero
checkpoint containing only one untouched unstarted timer, and no pending
operation. Fetch revision one without that session. Verify the app can
start, the warning stays cleared on restart, and all history remains intact.
Contrast with a paused or edited timer and confirm the conflict is retained
and logged without timer content.

The desktop now clears only a verified empty, unreferenced placeholder.
The regression suite preserves completed history and checks edited, linked,
parallel and queued work. The isolated desktop test confirmed that the log
records resolution, Start is enabled with no remote controller, and the
warning stays cleared across restart. Reopen the affected installation with
the updated build to apply the fix.
