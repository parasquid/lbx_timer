import { createHash, randomBytes } from 'node:crypto';
import { spawnSync } from 'node:child_process';
import { copyFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmdirSync, unlinkSync, writeFileSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import assert from 'node:assert/strict';

const root = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const composeFile = resolve(root, 'deploy/pocketbase/compose.yaml');
const project = `lbx-pb-it-${process.pid}-${randomBytes(4).toString('hex')}`;
const hostPort = process.env.LBX_PB_HOST_PORT ?? '8090';
const baseUrl = `http://127.0.0.1:${hostPort}`;
const localArchive = resolve(root, 'deploy/pocketbase/.pb_archive/pocketbase_0.43.1_linux_amd64.zip');
const email = `root-${project}@lbx.invalid`;
const superuserPassword = `Su-${randomBytes(24).toString('hex')}`;
const signupPassword = `Ug-${randomBytes(24).toString('hex')}`;
const unrelatedPassword = `Uu-${randomBytes(24).toString('hex')}`;
const secrets = [superuserPassword, signupPassword, unrelatedPassword];
let superuserToken = '';
let unrelatedUserToken = '';
let unrelatedUserId = '';
let unrelatedCollectionBefore = null;
let unrelatedRecordBefore = null;
let copiedLocalArchive = false;
let bootstrapDirectory = '';
let bootstrapFile = '';

function run(command, args, step, timeout = 240000, env = {}) {
  const result = spawnSync(command, args, {
    cwd: root,
    encoding: 'utf8',
    timeout,
    maxBuffer: 16 * 1024 * 1024,
    env: { ...process.env, ...env },
  });
  if (result.error || result.status !== 0) {
    const detail = redact(`${result.stdout ?? ''}${result.stderr ?? ''}`, secrets).slice(-10000);
    throw new Error(`${step} failed${detail ? `:\n${detail}` : ''}`);
  }
  return result.stdout ?? '';
}

function compose(args, step, timeout) {
  return composeFor(project, composeFile, args, step, timeout);
}

function composeFor(projectName, file, args, step, timeout) {
  return run('docker', ['compose', '-p', projectName, '-f', file, ...args], step, timeout);
}

function assertBootstrapGuarded() {
  const result = spawnSync('docker', [
    'compose', '-p', project, '-f', composeFile,
    'run', '--rm', '--no-deps', 'pocketbase',
  ], { cwd: root, encoding: 'utf8', timeout: 30000, maxBuffer: 2 * 1024 * 1024 });
  const output = redact(`${result.stdout ?? ''}${result.stderr ?? ''}`, secrets);
  assert.ok(result.status !== 0, 'PocketBase unexpectedly started without a pre-created superuser');
  assert.ok(output.includes('startup blocked'), 'missing-superuser startup guard did not explain recovery');
  assert.ok(!output.includes('/_/') && !output.includes('token='), 'anonymous installer credential appeared in startup output');
}

function redact(value, values) {
  let result = value;
  for (const secret of values) if (secret) result = result.split(secret).join('[redacted]');
  for (const token of [superuserToken, unrelatedUserToken]) if (token) result = result.split(token).join('[redacted]');
  return result;
}

async function waitForHealthAt(url) {
  const deadline = Date.now() + 90000;
  while (Date.now() < deadline) {
    try {
      const response = await fetch(`${url}/api/health`, { signal: AbortSignal.timeout(1500) });
      if (response.status === 200) return;
    } catch {}
    await new Promise((resolvePromise) => setTimeout(resolvePromise, 1000));
  }
  throw new Error('PocketBase did not become healthy within 90 seconds');
}

async function api(path, options = {}) {
  return apiAt(baseUrl, path, options);
}

async function apiAt(url, path, options = {}) {
  const response = await fetch(`${url}${path}`, options);
  let body = null;
  try { body = await response.json(); } catch {}
  return { response, body };
}

async function login(collection, loginEmail, password) {
  return loginAt(baseUrl, collection, loginEmail, password);
}

async function loginAt(url, collection, loginEmail, password) {
  const result = await apiAt(url, `/api/collections/${collection}/auth-with-password`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ identity: loginEmail, password }),
  });
  assert.equal(result.response.status, 200, `failed to authenticate ${collection}: ${JSON.stringify(result.body)}`);
  return result.body.token;
}

async function createUser(collectionName, token, userEmail, password, name) {
  const result = await api(`/api/collections/${collectionName}/records`, {
    method: 'POST',
    headers: { Authorization: token, 'Content-Type': 'application/json' },
    body: JSON.stringify({ email: userEmail, password, passwordConfirm: password, name, emailVisibility: false }),
  });
  assert.equal(result.response.status, 200, `failed to provision a local test user: ${JSON.stringify(result.body)}`);
  return result.body;
}

async function createUnrelatedUsersCollection() {
  const existing = await api('/api/collections/users', { headers: { Authorization: superuserToken } });
  if (existing.response.status === 404) {
    const created = await api('/api/collections', {
      method: 'POST',
      headers: { Authorization: superuserToken, 'Content-Type': 'application/json' },
      body: JSON.stringify({
        name: 'users', type: 'auth',
        listRule: null, viewRule: null, createRule: null, updateRule: null, deleteRule: null,
        passwordAuth: { enabled: true, identityFields: ['email'] },
        fields: [{ type: 'text', name: 'name' }],
      }),
    });
    assert.equal(created.response.status, 200, 'failed to prepare unrelated default users collection');
  } else {
    assert.equal(existing.response.status, 200, 'could not inspect unrelated default users collection');
  }

  const userEmail = `unrelated-${project}@lbx.invalid`;
  const record = await createUser('users', superuserToken, userEmail, unrelatedPassword, 'Unrelated Account');
  unrelatedUserId = record.id;
  unrelatedUserToken = await login('users', userEmail, unrelatedPassword);
  const collection = await api('/api/collections/users', { headers: { Authorization: superuserToken } });
  const savedRecord = await api(`/api/collections/users/records/${unrelatedUserId}`, { headers: { Authorization: superuserToken } });
  unrelatedCollectionBefore = collection.body;
  unrelatedRecordBefore = savedRecord.body;
}

function stable(value) {
  if (value === null || typeof value !== 'object') return JSON.stringify(value);
  if (Array.isArray(value)) return `[${value.map(stable).join(',')}]`;
  return `{${Object.keys(value).sort().map((key) => `${JSON.stringify(key)}:${stable(value[key])}`).join(',')}}`;
}

async function testUpgradeMigrationPreservesOwnerAndWorkspace() {
  const upgradeProject = `lbx-pb-upgrade-${process.pid}-${randomBytes(3).toString('hex')}`;
  const upgradePort = 19000 + (randomBytes(2).readUInt16BE(0) % 10000);
  const upgradeUrl = `http://127.0.0.1:${upgradePort}`;
  const directory = mkdtempSync(join('/tmp', 'lbx-pb-upgrade-'));
  const migrationDirectory = join(directory, 'migrations');
  const bootstrapPath = join(directory, 'bootstrap.json');
  const composePath = join(directory, 'compose.yaml');
  mkdirSync(migrationDirectory);
  const migrationBefore = resolve(root, 'deploy/pocketbase/pb_migrations/1797425271_lbx_workspace_sync.js');
  const migrationAfter = resolve(root, 'deploy/pocketbase/pb_migrations/1797474184_lbx_public_single_owner.js');
  const migrationText = resolve(root, 'deploy/pocketbase/pb_migrations/1797684298_lbx_free_text_limits.js');
  const migrationHandoff = resolve(root, 'deploy/pocketbase/pb_migrations/1797751660_lbx_handoff_requests.js');
  copyFileSync(migrationBefore, join(migrationDirectory, '1797425271_lbx_workspace_sync.js'));
  const hookDirectory = resolve(root, 'deploy/pocketbase/pb_hooks');
  writeFileSync(composePath, `services:\n  pocketbase:\n    image: pocketbase-local\n    restart: unless-stopped\n    ports:\n      - "127.0.0.1:${upgradePort}:8090"\n    volumes:\n      - upgrade_data:/pb/pb_data\n      - "${hookDirectory}:/pb/pb_hooks:ro"\n      - "${migrationDirectory}:/pb/pb_migrations:ro"\n    read_only: true\n    tmpfs:\n      - /tmp\n    security_opt:\n      - no-new-privileges:true\n    cap_drop:\n      - ALL\nvolumes:\n  upgrade_data:\n`);
  writeFileSync(bootstrapPath, JSON.stringify({ superuser: { email, password: superuserPassword } }), { mode: 0o644, flag: 'wx' });
  try {
    composeFor(upgradeProject, composePath, [
      'run', '--rm', '--no-deps', '-v', `${bootstrapPath}:/run/secrets/lbx-bootstrap.json:ro`,
      '--entrypoint', '/usr/local/bin/pocketbase', 'pocketbase', '--dev=false',
      '--dir=/pb/pb_data', '--migrationsDir=/pb/pb_migrations', 'migrate', 'up',
    ], 'initial migration for upgrade compatibility test');
    composeFor(upgradeProject, composePath, ['up', '-d', 'pocketbase'], 'start pre-upgrade PocketBase');
    await waitForHealthAt(upgradeUrl);
    let token = await loginAt(upgradeUrl, '_superusers', email, superuserPassword);

    const authEnabled = await apiAt(upgradeUrl, '/api/collections/lbx_users', {
      method: 'PATCH',
      headers: { Authorization: token, 'Content-Type': 'application/json' },
      body: JSON.stringify({ passwordAuth: { enabled: true, identityFields: ['email'] } }),
    });
    assert.equal(authEnabled.response.status, 200, 'could not prepare the pre-upgrade auth setting');
    const ownersBefore = await apiAt(upgradeUrl, '/api/collections/lbx_users/records', {
      headers: { Authorization: token },
    });
    assert.equal(ownersBefore.response.status, 200);
    assert.equal(ownersBefore.body.items.length, 1);
    const ownerId = ownersBefore.body.items[0].id;

    const emptyHistory = { format_version: 1, sessions: [], tasks: [], events: [], verifications: [] };
    const oldWorkspace = await apiAt(upgradeUrl, '/api/lbx/workspaces/personal/commands', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ kind: 'merge', expected_revision: 0, operation_id: 'upgrade-op', history: emptyHistory }),
    });
    assert.equal(oldWorkspace.response.status, 200, 'could not create pre-upgrade workspace state');
    const rowsBefore = await apiAt(upgradeUrl, '/api/collections/lbx_workspaces/records', {
      headers: { Authorization: token },
    });
    const workspaceBefore = rowsBefore.body.items.find((row) => row.workspace_id === 'personal');
    assert.equal(workspaceBefore.owner, ownerId);
    assert.equal(workspaceBefore.revision, 1);

    composeFor(upgradeProject, composePath, ['down'], 'stop pre-upgrade PocketBase');
    copyFileSync(migrationAfter, join(migrationDirectory, '1797474184_lbx_public_single_owner.js'));
    composeFor(upgradeProject, composePath, [
      'run', '--rm', '--no-deps', '--entrypoint', '/usr/local/bin/pocketbase', 'pocketbase',
      '--dev=false', '--dir=/pb/pb_data', '--migrationsDir=/pb/pb_migrations', 'migrate', 'up',
    ], 'apply URL-only owner migration to existing PocketBase data');
    composeFor(upgradeProject, composePath, ['up', '-d', 'pocketbase'], 'restart upgraded PocketBase');
    await waitForHealthAt(upgradeUrl);
    token = await loginAt(upgradeUrl, '_superusers', email, superuserPassword);

    const publicWorkspace = await apiAt(upgradeUrl, '/api/lbx/workspaces/personal');
    assert.equal(publicWorkspace.response.status, 200);
    assert.equal(publicWorkspace.body.revision, 1);
    const collectionAfter = await apiAt(upgradeUrl, '/api/collections/lbx_users', {
      headers: { Authorization: token },
    });
    assert.equal(collectionAfter.body.passwordAuth.enabled, false);
    const ownersAfter = await apiAt(upgradeUrl, '/api/collections/lbx_users/records', {
      headers: { Authorization: token },
    });
    assert.equal(ownersAfter.body.items.length, 1);
    assert.equal(ownersAfter.body.items[0].id, ownerId, 'upgrade must retain its existing owner ID');
    const rowsAfter = await apiAt(upgradeUrl, '/api/collections/lbx_workspaces/records', {
      headers: { Authorization: token },
    });
    const workspaceAfter = rowsAfter.body.items.find((row) => row.workspace_id === 'personal');
    assert.equal(workspaceAfter.id, workspaceBefore.id);
    assert.equal(workspaceAfter.owner, ownerId);
    assert.equal(workspaceAfter.revision, 1);

    composeFor(upgradeProject, composePath, ['down'], 'stop before LBX free-text migration');
    copyFileSync(migrationText, join(migrationDirectory, '1797684298_lbx_free_text_limits.js'));
    composeFor(upgradeProject, composePath, [
      'run', '--rm', '--no-deps', '--entrypoint', '/usr/local/bin/pocketbase', 'pocketbase',
      '--dev=false', '--dir=/pb/pb_data', '--migrationsDir=/pb/pb_migrations', 'migrate', 'up',
    ], 'apply LBX free-text limits migration to existing PocketBase data');
    composeFor(upgradeProject, composePath, ['up', '-d', 'pocketbase'], 'reopen PocketBase after free-text migration');
    await waitForHealthAt(upgradeUrl);
    token = await loginAt(upgradeUrl, '_superusers', email, superuserPassword);

    const expectedLimits = {
      lbx_workspaces: { active_session_json: 8 * 1024 * 1024, history_json: 8 * 1024 * 1024, receipts_json: 8 * 1024 * 1024 },
      lbx_timers: { name: 65536, notes: 65536 },
      lbx_events: { details: 65536 },
      lbx_verifications: { reason: 65536, evidence: 65536 },
    };
    for (const [collectionName, fields] of Object.entries(expectedLimits)) {
      const collection = await apiAt(upgradeUrl, `/api/collections/${collectionName}`, {
        headers: { Authorization: token },
      });
      assert.equal(collection.response.status, 200);
      for (const [fieldName, max] of Object.entries(fields)) {
        const field = collection.body.fields.find((candidate) => candidate.name === fieldName);
        assert.ok(field, `missing ${collectionName}.${fieldName} after migration`);
        assert.equal(field.max, max, `incorrect ${collectionName}.${fieldName} text limit`);
      }
    }

    const reopened = await apiAt(upgradeUrl, '/api/lbx/workspaces/personal');
    assert.equal(reopened.response.status, 200);
    assert.equal(reopened.body.revision, 1);
    const longNote = ('migrated text — café\n').repeat(400);
    const migrationHistory = {
      format_version: 1,
      sessions: [{
        parallel: false, id: 'post-migration-session',
        started_at: '2026-12-16T12:00:00.000Z', ended_at: '2026-12-16T12:00:01.000Z', end_reason: 'user',
      }],
      tasks: [{
        id: 'post-migration-timer', session_id: 'post-migration-session', position: 1,
        series_id: 'post-migration-timer', continues_task_id: null, name: 'Post migration note',
        notes: longNote, state: 'completed', created_at: '2026-12-16T12:00:00.000Z',
        updated_at: '2026-12-16T12:00:01.000Z', completed_at: '2026-12-16T12:00:01.000Z', elapsed_ms: 0,
      }],
      events: [], verifications: [],
    };
    const postMigrationWrite = await apiAt(upgradeUrl, '/api/lbx/workspaces/personal/commands', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({
        kind: 'merge', expected_revision: 1, operation_id: 'post-migration-long-text', history: migrationHistory,
      }),
    });
    assert.equal(postMigrationWrite.response.status, 200, 'existing workspace must accept long text after migration');
    assert.equal(postMigrationWrite.body.history.tasks[0].notes, longNote);

    const rowsReopened = await apiAt(upgradeUrl, '/api/collections/lbx_workspaces/records', {
      headers: { Authorization: token },
    });
    const reopenedRow = rowsReopened.body.items.find((row) => row.workspace_id === 'personal');
    assert.equal(reopenedRow.id, workspaceBefore.id);
    assert.equal(reopenedRow.owner, ownerId);
    assert.equal(reopenedRow.revision, 2);
    assert.equal(JSON.parse(reopenedRow.history_json).tasks[0].notes, longNote);

    composeFor(upgradeProject, composePath, ['down'], 'stop before LBX handoff request migration');
    copyFileSync(migrationHandoff, join(migrationDirectory, '1797751660_lbx_handoff_requests.js'));
    composeFor(upgradeProject, composePath, [
      'run', '--rm', '--no-deps', '--entrypoint', '/usr/local/bin/pocketbase', 'pocketbase',
      '--dev=false', '--dir=/pb/pb_data', '--migrationsDir=/pb/pb_migrations', 'migrate', 'up',
    ], 'apply LBX handoff request migration to existing PocketBase data');
    composeFor(upgradeProject, composePath, ['up', '-d', 'pocketbase'], 'reopen PocketBase after handoff request migration');
    await waitForHealthAt(upgradeUrl);
    token = await loginAt(upgradeUrl, '_superusers', email, superuserPassword);
    const handoffCollection = await apiAt(upgradeUrl, '/api/collections/lbx_handoff_requests', {
      headers: { Authorization: token },
    });
    assert.equal(handoffCollection.response.status, 200, 'LBX handoff request collection was not created on upgrade');
    assert.ok(handoffCollection.body.indexes.some((index) => index.includes('idx_lbx_handoff_request_workspace')));
    const preservedWorkspace = await apiAt(upgradeUrl, '/api/lbx/workspaces/personal');
    assert.equal(preservedWorkspace.response.status, 200);
    assert.equal(preservedWorkspace.body.revision, 2, 'handoff request migration changed workspace revision');
    process.stdout.write('PocketBase migrations preserved the existing owner/workspace, reopened long free text, and added LBX handoff requests.\n');
  } finally {
    try { composeFor(upgradeProject, composePath, ['down', '-v', '--remove-orphans'], 'isolated upgrade cleanup', 60000); } catch {}
    try { unlinkSync(bootstrapPath); } catch {}
    try { unlinkSync(join(migrationDirectory, '1797425271_lbx_workspace_sync.js')); } catch {}
    try { unlinkSync(join(migrationDirectory, '1797474184_lbx_public_single_owner.js')); } catch {}
    try { unlinkSync(join(migrationDirectory, '1797684298_lbx_free_text_limits.js')); } catch {}
    try { unlinkSync(join(migrationDirectory, '1797751660_lbx_handoff_requests.js')); } catch {}
    try { rmdirSync(migrationDirectory); } catch {}
    try { unlinkSync(composePath); } catch {}
    try { rmdirSync(directory); } catch {}
  }
}

try {
  if (process.env.LBX_PB_ARCHIVE) {
    const archiveBytes = readFileSync(process.env.LBX_PB_ARCHIVE);
    const archiveSha256 = createHash('sha256').update(archiveBytes).digest('hex');
    assert.equal(archiveSha256, '1e36956cd0bffa047fc62974cb42d190964eb33658952c9dbf9bd3aa3d5b3d2f', 'local PocketBase archive checksum did not match the pinned release');
    assert.ok(!existsSync(localArchive), 'refusing to overwrite an existing local archive context file');
    mkdirSync(dirname(localArchive), { recursive: true });
    copyFileSync(process.env.LBX_PB_ARCHIVE, localArchive);
    copiedLocalArchive = true;
  }
  compose(['build', 'pocketbase'], 'PocketBase image build');
  assertBootstrapGuarded();
  bootstrapDirectory = mkdtempSync(join(root, '.lbx-bootstrap-test-'));
  bootstrapFile = join(bootstrapDirectory, 'bootstrap.json');
  writeFileSync(bootstrapFile, JSON.stringify({
    superuser: { email, password: superuserPassword },
  }), { mode: 0o644, flag: 'wx' });
  compose([
    'run', '--rm', '--no-deps',
    '-v', `${bootstrapFile}:/run/secrets/lbx-bootstrap.json:ro`,
    '--entrypoint', '/usr/local/bin/pocketbase',
    'pocketbase', '--dev=false', '--dir=/pb/pb_data', '--migrationsDir=/pb/pb_migrations', 'migrate', 'up',
  ], 'protected PocketBase superuser bootstrap');
  unlinkSync(bootstrapFile);
  bootstrapFile = '';
  rmdirSync(bootstrapDirectory);
  bootstrapDirectory = '';
  compose(['up', '-d', 'pocketbase'], 'PocketBase startup');
  await waitForHealthAt(baseUrl);

  superuserToken = await login('_superusers', email, superuserPassword);
  const lbxCollection = await api('/api/collections/lbx_users', { headers: { Authorization: superuserToken } });
  assert.equal(lbxCollection.response.status, 200, 'internal LBX owner collection is missing');
  assert.equal(lbxCollection.body.passwordAuth.enabled, false, 'LBX account authentication must stay disabled');
  const lbxOwners = await api('/api/collections/lbx_users/records', { headers: { Authorization: superuserToken } });
  assert.equal(lbxOwners.response.status, 200, 'could not inspect the internal LBX owner mapping');
  assert.equal(lbxOwners.body.items.length, 1, 'fresh install must create exactly one internal owner without LBX credentials');
  assert.equal(lbxOwners.body.items[0].name, 'LBX personal workspace owner');
  await createUnrelatedUsersCollection();

  const testResult = run(
    process.execPath,
    ['--test', resolve(root, 'tests/service.test.mjs')],
    'HTTP integration tests',
    120000,
    {
      LBX_PB_URL: baseUrl,
      LBX_TEST_SUPERUSER_TOKEN: superuserToken,
      LBX_TEST_UNRELATED_USER_TOKEN: unrelatedUserToken,
      LBX_TEST_SIGNUP_PASSWORD: signupPassword,
    }
  );
  const testOutput = redact(testResult, secrets).trim();
  if (testOutput) process.stdout.write(`${testOutput}\n`);

  compose(['restart', 'pocketbase'], 'PocketBase restart');
  await waitForHealthAt(baseUrl);
  const persisted = await api('/api/lbx/workspaces/persist');
  assert.equal(persisted.response.status, 200, 'persisted workspace request failed after restart');
  assert.equal(persisted.body.revision, 1, 'workspace state did not survive restart');
  const persistedHandoffRequest = await api('/api/lbx/workspaces/handoff/handoff-requests/handoff-request-1');
  assert.equal(persistedHandoffRequest.response.status, 200);
  assert.equal(persistedHandoffRequest.body.request.status, 'acknowledged', 'handoff acknowledgement did not survive restart');
  const expectedLongText = ('時間 🕒\nsecond line — café\n').repeat(320);
  const textHistory = await api('/api/lbx/workspaces/free-text-long-history');
  assert.equal(textHistory.response.status, 200, 'long-text workspace request failed after restart');
  assert.equal(textHistory.body.history.tasks[0].notes, expectedLongText, 'long Unicode history note changed across restart');
  const textPause = await api('/api/lbx/workspaces/free-text-pause');
  assert.equal(textPause.response.status, 200, 'long-text pause workspace request failed after restart');
  assert.equal(textPause.body.active_session.timers[0].notes, expectedLongText, 'long Unicode handoff note changed across restart');
  assert.equal(textPause.body.active_session.events[0].details, 'λ'.repeat(256) + '\n', 'multiline handoff details changed across restart');
  const maxTextHistory = await api('/api/lbx/workspaces/free-text-max-length');
  assert.equal(maxTextHistory.response.status, 200, 'maximum-length text workspace request failed after restart');
  assert.equal(maxTextHistory.body.history.tasks[0].notes, 'm'.repeat(65536), 'maximum-length text was truncated across restart');
  const receiptReplay = await api('/api/lbx/workspaces/receipt-growth/commands', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({
      kind: 'merge',
      expected_revision: 99,
      operation_id: 'receipt-growth-099',
      history: { format_version: 1, sessions: [], tasks: [], events: [], verifications: [] },
    }),
  });
  assert.equal(receiptReplay.response.status, 200, 'receipt replay failed after restart');
  assert.equal(receiptReplay.body.revision, 100);
  assert.equal(receiptReplay.body.deduplicated, true, 'receipts must remain idempotent after restart');

  const unrelatedCollectionAfter = await api('/api/collections/users', { headers: { Authorization: superuserToken } });
  const unrelatedRecordAfter = await api(`/api/collections/users/records/${unrelatedUserId}`, { headers: { Authorization: superuserToken } });
  assert.equal(stable(unrelatedCollectionAfter.body), stable(unrelatedCollectionBefore), 'default users collection was modified');
  assert.equal(stable(unrelatedRecordAfter.body), stable(unrelatedRecordBefore), 'unrelated default user record was modified');

  const logs = compose(['logs', '--no-color', '--tail=200', 'pocketbase'], 'PocketBase log inspection');
  const activityLogs = await api('/api/logs?page=1&perPage=200', { headers: { Authorization: superuserToken } });
  assert.equal(activityLogs.response.status, 200, 'could not inspect PocketBase activity logs');
  const activityLogText = JSON.stringify(activityLogs.body);
  assert.ok(!logs.includes('DO_NOT_ECHO:'));
  assert.ok(!activityLogText.includes('DO_NOT_ECHO:'));
  for (const secret of [superuserPassword, signupPassword, unrelatedPassword, superuserToken, unrelatedUserToken]) {
    assert.ok(!logs.includes(secret), 'a generated test credential appeared in container logs');
    assert.ok(!activityLogText.includes(secret), 'a generated test credential appeared in PocketBase activity logs');
  }
  await testUpgradeMigrationPreservesOwnerAndWorkspace();
  process.stdout.write('PocketBase integration, public LBX routes, handoff request expiry/idempotency, raw collection isolation, claim race, retry, malformed data, dashboard projection, restart persistence, and log checks passed.\n');
} catch (error) {
  process.stderr.write(`${redact(String(error?.message ?? error), secrets)}\n`);
  try {
    const diagnosticLogs = compose(['logs', '--no-color', '--tail=200', 'pocketbase'], 'PocketBase diagnostic logs');
    process.stderr.write(`${redact(diagnosticLogs, secrets).slice(-5000)}\n`);
  } catch {}
  process.exitCode = 1;
} finally {
  try { compose(['down', '-v', '--remove-orphans'], 'isolated test cleanup', 60000); }
  catch { process.stderr.write('Isolated Compose cleanup reported an error.\n'); }
  if (bootstrapFile) {
    try { unlinkSync(bootstrapFile); } catch {}
  }
  if (bootstrapDirectory) {
    try { rmdirSync(bootstrapDirectory); } catch {}
  }
  if (copiedLocalArchive) unlinkSync(localArchive);
}
