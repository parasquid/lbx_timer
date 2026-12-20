# Full-history sync and session handoff

See [desktop setup](../README.md#sync-between-computers) and the
[server guide](../deploy/pocketbase/README.md). Track remaining verification
and protocol improvements here.

## What should happen

See [desktop setup](../README.md#sync-between-computers) for the controls.

- **Same computer.** With sync on or off, closing pauses all running timers.
  Reopening restores the unfinished session automatically, paused, with its
  timers, names, notes and recorded time intact. Time while closed adds nothing.
  Only **End session** finishes it. The next session starts fresh.
- **Different computer.** Opening B or choosing **Sync now** offers
  **Continue on this computer** for A’s running or paused session. Opening,
  dismissing or declining the offer leaves A untouched.
- **Accepting the offer.** B handles the whole transfer without requiring a
  trip back to A. If timers are running, A pauses them automatically and
  publishes the final totals. B restores the same session once the pause
  is confirmed. If A already published a paused session, use that copy.
  If confirmation fails, explain the delay and offer a retry. Never count
  the same interval twice or let a stale copy overwrite newer work.

### Handoff example

1. Connect A and B to the same sync destination. Start a timer on A.
2. Open B and decline the offer. Verify A keeps tracking.
3. Accept on B when A has recorded 15 minutes. Verify A pauses without
   manual intervention. Resume on B after a ten-minute gap.
4. After five more minutes on B, pause and sync back to A. Both histories
   should show one session, the same timer with 20 minutes and two work
   intervals. Both computers also see every earlier completed session.

Keep **End session** final. History's existing **Resume session** continues to
create linked timers. Closing A after B takes over must leave B alone.

## Implementation order

### 1. Deploy a self-hosted PocketBase service

The owner chose a shared, self-hosted PocketBase instance with a readable
dashboard in place of a managed spreadsheet. Deploy with Docker Compose.
Keep the server independent of the desktop release cycle. The LBX client
uses the configured base URL and defaults to the shared `personal` workspace.
The two `/api/lbx/` endpoints accept anonymous reads and commands. Any
network client that can reach them can read history and submit changes.
Workspace names and host IDs coordinate state and do not provide access
control. Restrict service reachability to the trusted network.

Preserve existing history when upgrading from a single LBX account. Keep
direct access to raw collections locked, and preserve administration and
other applications' permissions. Use one pinned PocketBase instance with
persistent `pb_data`. Back up the database before upgrades.

Perform the revision check, ownership change, data update and operation
receipt in one [PocketBase transaction](https://pocketbase.io/docs/js-database/).
Use the transaction's app handle for every operation in that transaction.
Test two simultaneous claimants, a stale write, a lost response and isolation
from unrelated application collections. Only the successful claimant may start timing.

### 2. Make history portable

- Keep SQLite on each host. Exchange versioned records through a provider
  interface. Never copy a running database or its lock and WAL files.
- Present Sessions, Timers and Events as readable records. Include explicit UTC
  timestamps and readable durations alongside exact milliseconds. Preserve user
  text literally, including multiline notes. Keep protocol metadata
  separate from the readable columns.
- Preserve session, timer and series IDs, positions, continuation and switch
  links, ordered events, notes, end reasons and verification records. Retain
  original timing separately from adjustments and excluded intervals. Give
  events and verifications durable sync IDs mapped to local integer keys.
  Persist these mappings across retries and restores.
- Match by stable
  identity and verify content. For copies of an older database, compare the
  ordered records within matching sessions before assigning shared identities.
  Hold divergent matches for review. Never merge on names or dates alone.
- The initial protocol sends the complete history in one revision. The server
  limits command bodies to 8 MiB. A rejected upload leaves local data in
  place. Never truncate a history to make a request fit.

### 3. Coordinate handoff and recovery

Maintain a workspace revision, controlling host, control generation and
unique operation ID for each change. Claim the latest paused revision before
starting time. Only the current controller may publish its changes. A switch
between timers retains control. A confirmed pause publishes the session and
releases control together. Reacquire control before changing a released
session, including edits on A after B takes over.

Keep downloaded handoffs separate from open SQLite sessions until accepted.
This avoids boot recovery closing a remote session or violating the single
open-session constraint. If another local session is active, show the conflict
and leave both intact. Route Hubstaff-triggered starts through the same
ownership check while preserving existing timing controls.

Commit pending operations with their local changes. On startup, reconcile
unacknowledged operations by ID before applying newer data. Retry safely on
connection failure. A failed pause upload leaves the timer paused locally
and the handoff unavailable. After a crash, recover to the last local
checkpoint and let the owning host publish the recovery. Never infer elapsed
time or release control solely from a timeout. Design explicit recovery for
a lost host before release and explain which unsynced time may be missing.

### 4. Integrate and verify

- Sync at startup, pause, session end and window close. Offer **Sync now**
  on an already-open host. Keep
  network calls off the UI thread and local checkpoints off the network.
  Show last success, pending changes, active host, conflicts and actionable
  retry or reconnect errors. Disconnecting retains local history.
- Use two isolated SQLite databases and a controlled provider to test the
  15 + 5 minute example in both directions. Include different pre-existing
  histories, colliding local event numbers, repeated imports, interrupted
  uploads, unavailable servers, simultaneous claims and stale edits.
  Verify the same totals, IDs, event order and links after reopening.
- Test transactional migration from every supported schema starting at 5,
  including rollback, reopening, unrelated data and unchanged future schemas.
  Run focused persistence tests with iced_test interaction and geometry
  checks. Update the [design guide](design.md) with the implemented controls.
- Repeat the handoff with two real app installations and a disposable workspace
  on the deployed service. Inspect the readable rows and confirm no duplicate intervals after
  retry. Verify closing A after B resumes cannot end B's session. Repeat
  local-only startup, close, recovery and History resume with sync disabled.

## Verification and remaining work

- [SYNC-002](bugs.md#sync-002--empty-checkpoint-conflicts-with-a-history-upload) tracks recovery of old empty checkpoints after a successful history upload.

- [SYNC-001](bugs.md#sync-001--long-history-event-details-block-sync) tracks
  the deployed fix for HTTP 400 on long event details. A controlled desktop
  failure and a restart confirmed that the failure and subsequent recovery
  survive together in the log. Closing an untouched placeholder no longer
  creates a conflicting handoff on retry. History counts matched after the retry from
  the affected host.

- Tested with independent SQLite databases and a disposable PocketBase
  instance. The desktop round trip preserved the same session and excluded
  the gap. A regression test covers a completed session returning to a host
  that still holds its earlier paused copy.
- The server suite covers two competing claims, exact operation retries,
  anonymous access, raw collection isolation and restart
  persistence. A claim must advance both workspace and handoff revisions.
- The desktop suite covers schema upgrades, alternate-database consent,
  destination binding, control claims, synced window-close messages and
  local-only behavior. A native X11 close on a running timer
  produced an identical paused timer on the second isolated client. Test a
  complete transfer between physical hosts and repeat on other platforms.
- Before supporting larger histories, add staged chunks and an atomic final
  revision marker. Test interrupted uploads and reads that straddle publication.
- A first-sync count preview and explicit recovery if the owning computer is
  permanently lost remain open. Test recovery against an old host coming back
  online without allowing it to overwrite newer records.

## Deferred

Simultaneous tracking on multiple hosts, independent offline edits and reconciliation,
and importing direct dashboard edits are outside the first release. Revisit live
updates after measuring manual refresh latency and request volume. Before
offline editing, test divergent changes to the same session and explicit
resolution without losing either history.
