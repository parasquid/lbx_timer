import test from 'node:test';
import assert from 'node:assert/strict';

const baseUrl = process.env.LBX_PB_URL ?? 'http://127.0.0.1:8090';
const superuserToken = process.env.LBX_TEST_SUPERUSER_TOKEN ?? '';
const unrelatedUserToken = process.env.LBX_TEST_UNRELATED_USER_TOKEN ?? '';
const signupPassword = process.env.LBX_TEST_SIGNUP_PASSWORD ?? '';

function headers(token) {
  return token ? { Authorization: token } : {};
}

async function jsonResponse(path, options = {}) {
  const response = await fetch(`${baseUrl}${path}`, options);
  let body = null;
  try {
    body = await response.json();
  } catch {
    body = null;
  }
  return { response, body };
}

async function command(workspaceId, payload) {
  return jsonResponse(`/api/lbx/workspaces/${workspaceId}/commands`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(payload),
  });
}

async function getWorkspace(workspaceId) {
  return jsonResponse(`/api/lbx/workspaces/${workspaceId}`);
}

async function requestHandoff(workspaceId, payload) {
  return jsonResponse(`/api/lbx/workspaces/${workspaceId}/handoff-requests`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(payload),
  });
}

async function currentHandoffRequest(workspaceId, ownerHostId, generation) {
  const query = new URLSearchParams({ owner_host_id: ownerHostId, generation: String(generation) });
  return jsonResponse(`/api/lbx/workspaces/${workspaceId}/handoff-requests/current?${query}`);
}

async function handoffRequestStatus(workspaceId, requestId) {
  return jsonResponse(`/api/lbx/workspaces/${workspaceId}/handoff-requests/${requestId}`);
}

function expectStatus(result, expected, label) {
  assert.equal(result.response.status, expected, `${label}: ${JSON.stringify(result.body)}`);
}

function historyFor(suffix, sessionId = `session-${suffix}`) {
  const started = '2026-12-16T12:00:00.000Z';
  const ended = '2026-12-16T12:00:01.000Z';
  const timerId = `timer-${suffix}`;
  return {
    format_version: 1,
    sessions: [{
      parallel: false,
      id: sessionId,
      started_at: started,
      ended_at: ended,
      end_reason: 'user',
    }],
    tasks: [{
      id: timerId,
      session_id: sessionId,
      position: 1,
      series_id: timerId,
      continues_task_id: null,
      name: `Readable task ${suffix}`,
      notes: `Timer notes ${suffix}`,
      state: 'completed',
      created_at: started,
      updated_at: ended,
      completed_at: ended,
      elapsed_ms: 1000,
    }],
    events: [
      {
        sync_id: `event-${suffix}-start`, session_position: 0, task_id: timerId,
        kind: 'start', occurred_at: started, elapsed_ms: 0, details: null, cause: null, related_task_id: null,
      },
      {
        sync_id: `event-${suffix}-stop`, session_position: 1, task_id: timerId,
        kind: 'stop', occurred_at: ended, elapsed_ms: 1000, details: 'Finished', cause: 'end_session', related_task_id: null,
      },
    ],
    verifications: [{
      sync_id: `verification-${suffix}`,
      task_id: timerId,
      started_at: started,
      ended_at: null,
      elapsed_start_ms: 1000,
      elapsed_end_ms: null,
      state: 'unverified',
      reason: '',
      evidence: '',
      excluded_ranges: [],
      excluded_ms: 0,
    }],
  };
}

function claimPayload(hostId, operationId, expectedRevision = 0) {
  return { kind: 'claim', expected_revision: expectedRevision, host_id: hostId, operation_id: operationId };
}

test('PocketBase server exposes its health endpoint', async () => {
  const response = await fetch(`${baseUrl}/api/health`);
  assert.equal(response.status, 200);
});

test('LBX route is public while raw LBX collections remain unavailable', async () => {
  const publicWorkspace = await getWorkspace('public-check');
  assert.equal(publicWorkspace.response.status, 200, JSON.stringify(publicWorkspace.body));
  assert.equal(publicWorkspace.body.workspace_id, 'public-check');

  const rawWorkspaceRecords = await jsonResponse('/api/collections/lbx_workspaces/records', { headers: headers(unrelatedUserToken) });
  assert.ok([401, 403].includes(rawWorkspaceRecords.response.status));

  const rawUserRecords = await jsonResponse('/api/collections/lbx_users/records', { headers: headers(unrelatedUserToken) });
  assert.ok([401, 403].includes(rawUserRecords.response.status));

  const rawHandoffRequests = await jsonResponse('/api/collections/lbx_handoff_requests/records', {
    headers: headers(unrelatedUserToken),
  });
  assert.ok([401, 403].includes(rawHandoffRequests.response.status));

  const signup = await jsonResponse('/api/collections/lbx_users/records', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ email: 'guest@lbx.invalid', password: signupPassword, passwordConfirm: signupPassword }),
  });
  assert.ok(signup.response.status >= 400);
});

test('missing workspace is an empty revision-zero document in the personal namespace', async () => {
  const { response, body } = await getWorkspace('same-name');
  assert.equal(response.status, 200, JSON.stringify(body));
  assert.deepEqual(body, {
    workspace_id: 'same-name',
    revision: 0,
    generation: 0,
    owner_host_id: null,
    active_session: null,
    history: { format_version: 1, sessions: [], tasks: [], events: [], verifications: [] },
    deduplicated: false,
  });

  const secondClient = await getWorkspace('same-name', '');
  assert.equal(secondClient.response.status, 200);
  assert.equal(secondClient.body.revision, 0);
  assert.equal(secondClient.body.owner_host_id, null);
  assert.deepEqual(secondClient.body.history, body.history);
});

test('claims serialize races and retries in the shared personal namespace', async () => {
  const results = await Promise.all([
    command('race', claimPayload('host-a', 'race-op-a')),
    command('race', claimPayload('host-b', 'race-op-b')),
  ]);
  assert.equal(results.filter((item) => item.response.status === 200).length, 1, JSON.stringify(results.map((item) => ({ status: item.response.status, body: item.body }))));
  assert.equal(results.filter((item) => item.response.status === 409).length, 1, JSON.stringify(results.map((item) => ({ status: item.response.status, body: item.body }))));

  const first = await command('retry', claimPayload('host-a', 'retry-op'));
  expectStatus(first, 200, 'initial retry claim');
  assert.equal(first.body.revision, 1);
  assert.equal(first.body.generation, 1);

  const replay = await command('retry', claimPayload('host-a', 'retry-op'));
  assert.equal(replay.response.status, 200);
  assert.equal(replay.body.revision, 1);
  assert.equal(replay.body.deduplicated, true);

  const changed = await command('retry', claimPayload('host-b', 'retry-op'));
  assert.equal(changed.response.status, 409);

  const stale = await command('retry', claimPayload('host-a', 'stale-op', 0));
  assert.equal(stale.response.status, 409);

  const otherClient = await getWorkspace('retry');
  assert.equal(otherClient.response.status, 200);
  assert.equal(otherClient.body.revision, 1);
  assert.equal(otherClient.body.owner_host_id, 'host-a');
});

test('idle history merges preserve IDs, reject divergence, and create readable dashboard records', async () => {
  const first = await command('history', {
    kind: 'merge', expected_revision: 0, operation_id: 'history-op-1', host_id: 'optional-host', history: historyFor('one'),
  });
  expectStatus(first, 200, 'first history merge');
  assert.equal(first.body.revision, 1);
  assert.equal(first.body.history.sessions.length, 1);
  assert.equal(first.body.owner_host_id, null);

  const second = await command('history', {
    kind: 'merge', expected_revision: 1, operation_id: 'history-op-2', history: historyFor('two'),
  });
  expectStatus(second, 200, 'second history merge');
  assert.equal(second.body.history.sessions.length, 2);
  assert.equal(second.body.history.tasks.length, 2);
  assert.equal(second.body.owner_host_id, null);

  const repeatHistory = await command('history', {
    kind: 'merge', expected_revision: 2, operation_id: 'history-op-3', history: historyFor('one'),
  });
  expectStatus(repeatHistory, 200, 'repeated history merge');
  assert.equal(repeatHistory.body.history.sessions.length, 2);

  const divergent = historyFor('one');
  divergent.tasks[0].name = 'Different content for the same timer ID';
  const conflict = await command('history', {
    kind: 'merge', expected_revision: 3, operation_id: 'history-op-4', history: divergent,
  });
  assert.equal(conflict.response.status, 409);

  const sessions = await jsonResponse('/api/collections/lbx_sessions/records', { headers: headers(superuserToken) });
  const timers = await jsonResponse('/api/collections/lbx_timers/records', { headers: headers(superuserToken) });
  const events = await jsonResponse('/api/collections/lbx_events/records', { headers: headers(superuserToken) });
  assert.equal(sessions.response.status, 200);
  assert.equal(timers.response.status, 200);
  assert.equal(events.response.status, 200);
  assert.ok(sessions.body.items.some((record) => record.session_id === 'session-one'));
  assert.ok(timers.body.items.some((record) => record.name === 'Readable task one' && record.notes === 'Timer notes one'));
  assert.ok(events.body.items.some((record) => record.details === 'Finished' && record.kind === 'stop'));

  const busyClaim = await command('history', claimPayload('owner-host', 'history-claim', 3));
  expectStatus(busyClaim, 200, 'history claim');
  const busyMerge = await command('history', {
    kind: 'merge', expected_revision: 4, operation_id: 'history-busy-merge', history: emptyHistoryForTest(),
  });
  assert.equal(busyMerge.response.status, 409);
});

test('pause releases ownership and a new claim advances generation', async () => {
  const claim = await command('handoff', claimPayload('first-host', 'handoff-claim'));
  expectStatus(claim, 200, 'initial handoff claim');
  assert.equal(claim.body.active_session, null, 'the running session is represented by ownership before it is paused');

  const requestPayload = {
    request_id: 'handoff-request-1',
    requester_host_id: 'second-host',
    owner_host_id: 'first-host',
    generation: 1,
  };
  const requested = await requestHandoff('handoff', requestPayload);
  expectStatus(requested, 200, 'request active ownership handoff');
  assert.equal(requested.body.status, 'pending');
  assert.equal(requested.body.request_id, requestPayload.request_id);
  assert.equal(requested.body.requester_host_id, 'second-host');
  assert.equal(requested.body.owner_host_id, 'first-host');
  assert.equal(requested.body.generation, 1);
  const expiry = Date.parse(requested.body.expires_at);
  assert.ok(Number.isFinite(expiry), 'handoff request needs a server expiry');
  assert.ok(expiry > Date.now() && expiry <= Date.now() + 30_000, 'handoff request TTL must be at most 30 seconds');

  const current = await currentHandoffRequest('handoff', 'first-host', 1);
  expectStatus(current, 200, 'owner polling for a request');
  assert.equal(current.body.request.request_id, requestPayload.request_id);
  assert.deepEqual((await currentHandoffRequest('handoff', 'wrong-host', 1)).body, { request: null });
  assert.deepEqual((await currentHandoffRequest('handoff', 'first-host', 2)).body, { request: null });
  assert.equal((await handoffRequestStatus('handoff', requestPayload.request_id)).body.request.status, 'pending');

  const retry = await requestHandoff('handoff', requestPayload);
  expectStatus(retry, 200, 'retry handoff request');
  assert.equal(retry.body.expires_at, requested.body.expires_at, 'retry must not extend the request TTL');
  const unchangedOwner = await getWorkspace('handoff');
  assert.equal(unchangedOwner.body.revision, 1, 'requesting a handoff must not change the workspace revision');
  assert.equal(unchangedOwner.body.owner_host_id, 'first-host');

  const reusedId = await requestHandoff('handoff', { ...requestPayload, requester_host_id: 'third-host' });
  assert.equal(reusedId.response.status, 409, 'request ID reuse with a changed payload must conflict');
  const competing = await requestHandoff('handoff', { ...requestPayload, request_id: 'handoff-request-2' });
  assert.equal(competing.response.status, 409, 'a different pending request must not replace the first one');

  const handoff = {
    format_version: 1,
    revision: 99,
    generation: 99,
    session_id: 'handoff-session',
    started_at: '2026-12-16T12:00:00.000Z',
    parallel: false,
    persisted: true,
    timers: [{
      id: 'handoff-timer', position: 1, name: 'Paused timer', notes: 'handoff notes', state: 'paused',
      created_at: '2026-12-16T12:00:00.000Z', updated_at: '2026-12-16T12:00:01.000Z', completed_at: null,
      elapsed_ms: 2500, raw_elapsed_ms: 3000, excluded_ms: 500, series_id: 'handoff-timer',
      continues_task_id: null, prior_total_ms: 0, prior_sessions: 0,
    }],
    events: [],
    verifications: [],
  };
  const paused = await command('handoff', {
    kind: 'pause', expected_revision: 1, host_id: 'first-host', generation: 1,
    operation_id: 'handoff-pause', handoff, history: emptyHistoryForTest(),
  });
  expectStatus(paused, 200, 'pause handoff');
  assert.equal(paused.body.owner_host_id, null);
  assert.equal(paused.body.active_session.revision, 2);
  assert.equal(paused.body.active_session.generation, 1);
  assert.equal((await handoffRequestStatus('handoff', requestPayload.request_id)).body.request.status, 'acknowledged');
  assert.deepEqual((await currentHandoffRequest('handoff', 'first-host', 1)).body, { request: null });
  const acknowledgedRetry = await requestHandoff('handoff', requestPayload);
  expectStatus(acknowledgedRetry, 200, 'retry acknowledged request');
  assert.equal(acknowledgedRetry.body.status, 'acknowledged');
  assert.equal(acknowledgedRetry.body.expires_at, requested.body.expires_at);

  const claimed = await command('handoff', claimPayload('second-host', 'handoff-reclaim', 2));
  expectStatus(claimed, 200, 'claim after handoff');
  assert.equal(claimed.body.revision, 3);
  assert.equal(claimed.body.generation, 2);
  assert.equal(claimed.body.active_session.generation, 2);
  assert.equal(claimed.body.active_session.revision, 3);
  assert.equal(claimed.body.owner_host_id, 'second-host');
});

test('expired handoff requests stay non-owning and replace one bounded workspace row', async () => {
  const claim = await command('request-expiry', claimPayload('expiry-owner', 'expiry-claim'));
  expectStatus(claim, 200, 'claim for request expiry');
  assert.equal((await requestHandoff('request-expiry', {
    request_id: 'expiry-stale-generation', requester_host_id: 'expiry-requester',
    owner_host_id: 'expiry-owner', generation: 2,
  })).response.status, 409, 'a stale owner generation must not accept a request');
  assert.equal((await requestHandoff('request-expiry', {
    request_id: 'expiry-stale-owner', requester_host_id: 'expiry-requester',
    owner_host_id: 'other-owner', generation: 1,
  })).response.status, 409, 'a non-owner must not accept a request');
  const original = {
    request_id: 'expiry-request-1',
    requester_host_id: 'expiry-requester',
    owner_host_id: 'expiry-owner',
    generation: 1,
  };
  const created = await requestHandoff('request-expiry', original);
  expectStatus(created, 200, 'create expiring request');

  const raw = await jsonResponse('/api/collections/lbx_handoff_requests/records?perPage=500', {
    headers: headers(superuserToken),
  });
  expectStatus(raw, 200, 'inspect bounded internal request rows');
  const row = raw.body.items.find((item) => item.workspace_id === 'request-expiry');
  assert.ok(row, 'request row should be persisted for restart-safe polling');
  const forcedExpiry = new Date(Date.now() - 1000).toISOString();
  const expiredRow = await jsonResponse(`/api/collections/lbx_handoff_requests/records/${row.id}`, {
    method: 'PATCH',
    headers: { ...headers(superuserToken), 'Content-Type': 'application/json' },
    body: JSON.stringify({ expires_at: forcedExpiry }),
  });
  expectStatus(expiredRow, 200, 'expire a request in the disposable test database');

  const status = await handoffRequestStatus('request-expiry', original.request_id);
  expectStatus(status, 200, 'read expired request status');
  assert.equal(status.body.request.status, 'expired');
  assert.deepEqual((await currentHandoffRequest('request-expiry', 'expiry-owner', 1)).body, { request: null });
  const stillOwned = await getWorkspace('request-expiry');
  assert.equal(stillOwned.body.owner_host_id, 'expiry-owner', 'request expiry must not release ownership');
  assert.equal(stillOwned.body.revision, 1, 'request expiry must not change workspace revision');

  const exactRetry = await requestHandoff('request-expiry', original);
  expectStatus(exactRetry, 200, 'retry expired request');
  assert.equal(exactRetry.body.status, 'expired');
  assert.equal(exactRetry.body.expires_at, forcedExpiry, 'retry must not refresh an expired request');

  const replacement = await requestHandoff('request-expiry', { ...original, request_id: 'expiry-request-2' });
  expectStatus(replacement, 200, 'replace expired request with a new operation');
  assert.equal(replacement.body.status, 'pending');
  const rawAfter = await jsonResponse('/api/collections/lbx_handoff_requests/records?perPage=500', {
    headers: headers(superuserToken),
  });
  assert.equal(rawAfter.body.items.filter((item) => item.workspace_id === 'request-expiry').length, 1);
  assert.equal(rawAfter.body.items.find((item) => item.workspace_id === 'request-expiry').request_id, 'expiry-request-2');
});

test('a pause racing a handoff request either acknowledges it or rejects it as stale', async () => {
  const claim = await command('handoff-race', claimPayload('race-owner', 'handoff-race-claim'));
  expectStatus(claim, 200, 'claim for handoff request race');
  const requestId = 'handoff-race-request';
  const handoff = {
    format_version: 1, revision: 1, generation: 1, session_id: 'handoff-race-session',
    started_at: '2026-12-16T12:00:00.000Z', parallel: false, persisted: true,
    timers: [{
      id: 'handoff-race-timer', position: 1, name: 'Race timer', notes: '', state: 'paused',
      created_at: '2026-12-16T12:00:00.000Z', updated_at: '2026-12-16T12:00:01.000Z', completed_at: null,
      elapsed_ms: 1000, raw_elapsed_ms: 1000, excluded_ms: 0, series_id: 'handoff-race-timer',
      continues_task_id: null, prior_total_ms: 0, prior_sessions: 0,
    }],
    events: [], verifications: [],
  };
  const [request, paused] = await Promise.all([
    requestHandoff('handoff-race', {
      request_id: requestId, requester_host_id: 'race-requester', owner_host_id: 'race-owner', generation: 1,
    }),
    command('handoff-race', {
      kind: 'pause', expected_revision: 1, host_id: 'race-owner', generation: 1,
      operation_id: 'handoff-race-pause', handoff, history: emptyHistoryForTest(),
    }),
  ]);
  expectStatus(paused, 200, 'owner pause during request race');
  const workspace = await getWorkspace('handoff-race');
  assert.equal(workspace.body.revision, 2);
  assert.equal(workspace.body.owner_host_id, null);
  assert.equal(workspace.body.active_session.session_id, 'handoff-race-session');
  if (request.response.status === 200) {
    assert.equal(request.body.status, 'pending');
    const status = await handoffRequestStatus('handoff-race', requestId);
    assert.equal(status.body.request.status, 'acknowledged');
  } else {
    assert.equal(request.response.status, 409);
    assert.deepEqual((await handoffRequestStatus('handoff-race', requestId)).body, { request: null });
  }
});

test('handoff validation requires paused timer timestamps and known event timers', async () => {
  const started = '2026-12-16T12:00:00.000Z';
  const timer = {
    id: 'validation-timer', position: 1, name: 'Paused timer', notes: '', state: 'paused',
    created_at: started, updated_at: started, completed_at: null,
    elapsed_ms: 0, raw_elapsed_ms: 0, excluded_ms: 0, series_id: 'validation-timer',
    continues_task_id: null, prior_total_ms: 0, prior_sessions: 0,
  };
  const handoff = (overrides = {}) => ({
    format_version: 1, revision: 1, generation: 1, session_id: 'validation-session',
    started_at: started, parallel: false, persisted: true, timers: [{ ...timer }],
    events: [], verifications: [], ...overrides,
  });

  const firstClaim = await command('handoff-missing-time', claimPayload('host', 'claim-missing-time'));
  expectStatus(firstClaim, 200, 'claim before missing-timestamp validation');
  const missingTimestamps = handoff();
  delete missingTimestamps.timers[0].created_at;
  delete missingTimestamps.timers[0].updated_at;
  const timestampReply = await command('handoff-missing-time', {
    kind: 'pause', expected_revision: 1, host_id: 'host', generation: 1,
    operation_id: 'reject-missing-timestamps', handoff: missingTimestamps, history: emptyHistoryForTest(),
  });
  assert.equal(timestampReply.response.status, 400);

  const secondClaim = await command('handoff-missing-event-timer', claimPayload('host', 'claim-missing-event-timer'));
  expectStatus(secondClaim, 200, 'claim before missing-event-timer validation');
  const missingTimerEvent = {
    sync_id: 'missing-timer-event', session_position: 0, task_id: 'not-in-handoff',
    kind: 'start', occurred_at: started, elapsed_ms: 0, details: null, cause: null, related_task_id: null,
  };
  const eventReply = await command('handoff-missing-event-timer', {
    kind: 'pause', expected_revision: 1, host_id: 'host', generation: 1,
    operation_id: 'reject-missing-event-timer', handoff: handoff({ events: [missingTimerEvent] }),
    history: emptyHistoryForTest(),
  });
  assert.equal(eventReply.response.status, 400);
});

test('free text supports long Unicode values without weakening ID limits', async () => {
  const boundary = historyFor('free-text-256');
  const text256 = 'b'.repeat(256);
  boundary.tasks[0].name = text256;
  boundary.tasks[0].notes = text256;
  boundary.events[0].details = text256;
  boundary.verifications[0].reason = text256;
  boundary.verifications[0].evidence = text256;
  const boundaryReply = await command('free-text-256', {
    kind: 'merge', expected_revision: 0, operation_id: 'free-text-256-op', history: boundary,
  });
  assert.equal(boundaryReply.response.status, 200, '256-character free text should be accepted');
  assert.equal(boundaryReply.body.history.events[0].details, text256);
  assert.equal(boundaryReply.body.history.tasks[0].name, text256);
  assert.equal(boundaryReply.body.history.tasks[0].notes, text256);
  assert.equal(boundaryReply.body.history.verifications[0].reason, text256);
  assert.equal(boundaryReply.body.history.verifications[0].evidence, text256);

  const multiline257 = 'λ'.repeat(256) + '\n';
  assert.equal(multiline257.length, 257);
  const detail257 = historyFor('free-text-257-detail');
  detail257.events[0].details = multiline257;
  const detailReply = await command('free-text-257-detail', {
    kind: 'merge', expected_revision: 0, operation_id: 'free-text-257-detail-op', history: detail257,
  });
  assert.equal(detailReply.response.status, 200, '257-character Unicode multiline event details should be accepted');
  assert.equal(detailReply.body.history.events[0].details, multiline257);

  const unicodeNotes = ('時間 🕒\nsecond line — café\n').repeat(320);
  const longHistory = historyFor('free-text-long-history');
  longHistory.tasks[0].name = ('名前\n').repeat(100);
  longHistory.tasks[0].notes = unicodeNotes;
  longHistory.events[0].details = multiline257;
  longHistory.verifications[0].reason = ('Reason\n').repeat(100);
  longHistory.verifications[0].evidence = unicodeNotes;
  const longHistoryReply = await command('free-text-long-history', {
    kind: 'merge', expected_revision: 0, operation_id: 'free-text-long-history-op', history: longHistory,
  });
  assert.equal(longHistoryReply.response.status, 200, 'long Unicode history fields should be accepted');
  assert.equal(longHistoryReply.body.history.tasks[0].name, longHistory.tasks[0].name);
  assert.equal(longHistoryReply.body.history.tasks[0].notes, unicodeNotes);
  assert.equal(longHistoryReply.body.history.events[0].details, multiline257);
  assert.equal(longHistoryReply.body.history.verifications[0].reason, longHistory.verifications[0].reason);
  assert.equal(longHistoryReply.body.history.verifications[0].evidence, unicodeNotes);

  const maxText = 'm'.repeat(65536);
  const maxLengthHistory = historyFor('free-text-max-length');
  maxLengthHistory.tasks[0].notes = maxText;
  const maxLengthReply = await command('free-text-max-length', {
    kind: 'merge', expected_revision: 0, operation_id: 'free-text-max-length-op', history: maxLengthHistory,
  });
  assert.equal(maxLengthReply.response.status, 200, 'the bounded 65536-character free-text limit should be inclusive');
  assert.equal(maxLengthReply.body.history.tasks[0].notes, maxText, 'free text must not be truncated');

  const invalidIdHistory = historyFor('free-text-invalid-id');
  const tooLongId = 'i'.repeat(257);
  invalidIdHistory.events[0].sync_id = tooLongId;
  const invalidIdReply = await command('free-text-invalid-id', {
    kind: 'merge', expected_revision: 0, operation_id: 'free-text-invalid-id-op', history: invalidIdHistory,
  });
  assert.equal(invalidIdReply.response.status, 400, 'identifiers must retain their 256-character limit');
  const invalidIdResponse = JSON.stringify(invalidIdReply.body);
  assert.ok(invalidIdResponse.length < 2048);
  assert.ok(!invalidIdResponse.includes(tooLongId), 'malformed identifier data must not be echoed');
  assert.match(invalidIdReply.body.message, /^Invalid sync data:/, 'malformed input should return a safe validation category');

  const tooLongText = 'DO_NOT_ECHO:' + 'x'.repeat(65536);
  const rejectedTextHistory = historyFor('free-text-over-limit');
  rejectedTextHistory.events[0].details = tooLongText;
  const rejectedTextReply = await command('free-text-over-limit', {
    kind: 'merge', expected_revision: 0, operation_id: 'free-text-over-limit-op', history: rejectedTextHistory,
  });
  assert.equal(rejectedTextReply.response.status, 400, 'free text above the explicit bound must be rejected');
  const rejectedTextResponse = JSON.stringify(rejectedTextReply.body);
  assert.ok(rejectedTextResponse.length < 2048);
  assert.ok(!rejectedTextResponse.includes('DO_NOT_ECHO'));
  assert.match(rejectedTextReply.body.message, /^Invalid sync data:/, 'oversized free text should return a safe validation category');

  const claim = await command('free-text-pause', claimPayload('long-text-host', 'free-text-pause-claim'));
  assert.equal(claim.response.status, 200, 'claim before long-text pause should succeed');
  const pausedHistory = historyFor('free-text-pause');
  const pausedHandoff = {
    format_version: 1, revision: 1, generation: 1, session_id: 'free-text-pause-session',
    started_at: '2026-12-16T12:00:00.000Z', parallel: false, persisted: true,
    timers: [{
      id: 'free-text-pause-timer', position: 1, name: ('handoff 名\n').repeat(100),
      notes: unicodeNotes, state: 'paused',
      created_at: '2026-12-16T12:00:00.000Z', updated_at: '2026-12-16T12:00:01.000Z', completed_at: null,
      elapsed_ms: 0, raw_elapsed_ms: 0, excluded_ms: 0, series_id: 'free-text-pause-timer',
      continues_task_id: null, prior_total_ms: 0, prior_sessions: 0,
    }],
    events: [{
      sync_id: 'free-text-pause-event', session_position: 0, task_id: 'free-text-pause-timer',
      kind: 'start', occurred_at: '2026-12-16T12:00:00.000Z', elapsed_ms: 0,
      details: multiline257, cause: null, related_task_id: null,
    }],
    verifications: [{
      sync_id: 'free-text-pause-verification', task_id: 'free-text-pause-timer',
      started_at: '2026-12-16T12:00:00.000Z', ended_at: null, elapsed_start_ms: 0,
      elapsed_end_ms: null, state: 'unverified', reason: ('paused reason\n').repeat(40),
      evidence: unicodeNotes, excluded_ranges: [], excluded_ms: 0,
    }],
  };
  const pauseReply = await command('free-text-pause', {
    kind: 'pause', expected_revision: 1, host_id: 'long-text-host', generation: 1,
    operation_id: 'free-text-pause-op', handoff: pausedHandoff, history: pausedHistory,
  });
  assert.equal(pauseReply.response.status, 200, 'long Unicode pause payload should be accepted');
  assert.equal(pauseReply.body.active_session.timers[0].name, pausedHandoff.timers[0].name);
  assert.equal(pauseReply.body.active_session.timers[0].notes, unicodeNotes);
  assert.equal(pauseReply.body.active_session.events[0].details, multiline257);
  assert.equal(pauseReply.body.active_session.verifications[0].reason, pausedHandoff.verifications[0].reason);
  assert.equal(pauseReply.body.active_session.verifications[0].evidence, unicodeNotes);
});

test('aggregate operation receipts survive growth beyond the former text limit', async () => {
  const workspaceId = 'receipt-growth';
  let finalPayload;
  const operationCount = 100;
  for (let revision = 0; revision < operationCount; revision += 1) {
    finalPayload = {
      kind: 'merge',
      expected_revision: revision,
      operation_id: `receipt-growth-${String(revision).padStart(3, '0')}`,
      history: emptyHistoryForTest(),
    };
    const applied = await command(workspaceId, finalPayload);
    assert.equal(applied.response.status, 200, `receipt ${revision} should be stored`);
  }

  const readRaw = async () => {
    const records = await jsonResponse('/api/collections/lbx_workspaces/records', {
      headers: headers(superuserToken),
    });
    assert.equal(records.response.status, 200);
    const record = records.body.items.find((item) => item.workspace_id === workspaceId);
    assert.ok(record);
    return { record, receipts: JSON.parse(record.receipts_json) };
  };
  const beforeReplay = await readRaw();
  assert.equal(beforeReplay.receipts.length, operationCount);
  assert.ok(beforeReplay.record.receipts_json.length > 5000, 'receipt storage should grow beyond the previous PocketBase field limit');

  const replay = await command(workspaceId, finalPayload);
  assert.equal(replay.response.status, 200);
  assert.equal(replay.body.revision, operationCount);
  assert.equal(replay.body.deduplicated, true);

  const changedPayload = { ...finalPayload, expected_revision: operationCount - 2 };
  const changedReplay = await command(workspaceId, changedPayload);
  assert.equal(changedReplay.response.status, 409, 'a changed receipt payload must still conflict');
  const afterReplay = await readRaw();
  assert.equal(afterReplay.receipts.length, operationCount, 'replaying must not prune or duplicate receipts');
});

test('end_session accepts direct completion without a previous pause', async () => {
  const claimed = await command('direct-end', claimPayload('direct-host', 'direct-claim'));
  expectStatus(claimed, 200, 'direct-end claim');
  const ended = await command('direct-end', {
    kind: 'end_session', expected_revision: 1, host_id: 'direct-host', generation: 1,
    operation_id: 'direct-end-op', history: historyFor('direct', 'direct-session'),
  });
  expectStatus(ended, 200, 'direct end_session');
  assert.equal(ended.body.owner_host_id, null);
  assert.equal(ended.body.active_session, null);
  assert.equal(ended.body.history.sessions[0].id, 'direct-session');
});

test('malformed commands are rejected before persistence and state survives restart', async () => {
  const malformed = await command('malformed', {
    kind: 'merge', expected_revision: 0, operation_id: 'bad-history',
    history: { format_version: 9, sessions: [], tasks: [], events: [], verifications: [] },
  });
  assert.equal(malformed.response.status, 400);
  const unchanged = await getWorkspace('malformed');
  assert.equal(unchanged.body.revision, 0);

  const invalidJson = await jsonResponse('/api/lbx/workspaces/malformed/commands', {
    method: 'POST', headers: { 'Content-Type': 'application/json' }, body: '{not-json',
  });
  assert.equal(invalidJson.response.status, 400);

  const persisted = await command('persist', claimPayload('persistent-host', 'persist-op'));
  expectStatus(persisted, 200, 'persistent workspace claim');
  assert.equal(persisted.body.revision, 1);
});

test('owner mapping fails closed while multiple dedicated owner records exist', async () => {
  const created = await jsonResponse('/api/collections/lbx_users/records', {
    method: 'POST',
    headers: { ...headers(superuserToken), 'Content-Type': 'application/json' },
    body: JSON.stringify({
      email: `ambiguous-${Date.now()}@lbx.invalid`,
      password: signupPassword,
      passwordConfirm: signupPassword,
      name: 'Temporary ambiguity test',
      emailVisibility: false,
    }),
  });
  expectStatus(created, 200, 'create temporary second internal owner');

  const unavailableRead = await getWorkspace('ambiguous-owner');
  assert.equal(unavailableRead.response.status, 503);
  const unavailableWrite = await command('ambiguous-owner', claimPayload('host-a', 'ambiguous-owner-op'));
  assert.equal(unavailableWrite.response.status, 503);

  const deleted = await jsonResponse(`/api/collections/lbx_users/records/${created.body.id}`, {
    method: 'DELETE',
    headers: headers(superuserToken),
  });
  assert.equal(deleted.response.status, 204);
  assert.equal((await getWorkspace('ambiguous-owner')).response.status, 200);
});

function emptyHistoryForTest() {
  return { format_version: 1, sessions: [], tasks: [], events: [], verifications: [] };
}
