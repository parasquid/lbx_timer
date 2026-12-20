const MAX_SAFE_INTEGER = 9007199254740991;
const MAX_ID_LENGTH = 256;
const MAX_TEXT_LENGTH = 65536;
const HANDOFF_REQUEST_TTL_MS = 30000;
const EVENT_KINDS = ["start", "pause", "resume", "stop", "sleep_pause", "recovery_pause", "close_pause"];
const EVENT_CAUSES = ["switch", "end_session"];
const SESSION_ENDS = ["user", "app_close", "recovered"];
const VERIFICATION_STATES = ["unverified", "confirmed", "adjusted"];

function invalid(message) {
  throw new BadRequestError("Invalid sync data: " + message);
}

function conflict(message) {
  throw new ApiError(409, "Sync conflict: " + message);
}

function objectValue(value, label) {
  if (!value || typeof value !== "object" || Array.isArray(value)) invalid(label + " must be an object");
  return value;
}

function arrayValue(value, label) {
  if (!Array.isArray(value)) invalid(label + " must be an array");
  return value;
}

function stringValue(value, label, allowEmpty) {
  if (typeof value !== "string" || (!allowEmpty && value.trim() === "") || value.length > MAX_ID_LENGTH) {
    invalid(label + " must be a non-empty string of at most " + MAX_ID_LENGTH + " characters");
  }
  return value;
}

function freeTextValue(value, label) {
  if (typeof value !== "string" || value.length > MAX_TEXT_LENGTH) {
    invalid(label + " must be a string of at most " + MAX_TEXT_LENGTH + " characters");
  }
  return value;
}

function nullableString(value, label) {
  if (value !== null && value !== undefined && typeof value !== "string") invalid(label + " must be a string or null");
  if (typeof value === "string" && value.length > 65536) invalid(label + " is too long");
}

function integerValue(value, label, minimum) {
  if (typeof value !== "number" || !isFinite(value) || Math.floor(value) !== value || value < minimum || value > MAX_SAFE_INTEGER) {
    invalid(label + " must be an integer in range");
  }
  return value;
}

function validDate(value, label) {
  if (typeof value !== "string" || !/^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:\d{2})$/.test(value) || isNaN(Date.parse(value))) {
    invalid(label + " must be an RFC3339 timestamp");
  }
  return Date.parse(value);
}

function optionalDate(value, label) {
  if (value !== null && value !== undefined) validDate(value, label);
}

function oneOf(value, choices, label) {
  if (typeof value !== "string" || choices.indexOf(value) === -1) invalid(label + " has an unsupported value");
}

function stableStringify(value) {
  if (value === null || typeof value !== "object") return JSON.stringify(value);
  if (Array.isArray(value)) return "[" + value.map(stableStringify).join(",") + "]";
  const keys = Object.keys(value).sort();
  return "{" + keys.map((key) => JSON.stringify(key) + ":" + stableStringify(value[key])).join(",") + "}";
}

function emptyHistory() {
  return { format_version: 1, sessions: [], tasks: [], events: [], verifications: [] };
}

function emptyWorkspace(workspaceId) {
  return {
    workspace_id: workspaceId,
    revision: 0,
    generation: 0,
    owner_host_id: null,
    active_session: null,
    history: emptyHistory(),
    receipts: [],
  };
}

function validateVerification(item, timerIds, label) {
  objectValue(item, label);
  stringValue(item.sync_id, label + ".sync_id", false);
  stringValue(item.task_id, label + ".task_id", false);
  if (!timerIds[item.task_id]) invalid(label + " references a missing timer");
  const start = validDate(item.started_at, label + ".started_at");
  const ended = item.ended_at === null || item.ended_at === undefined ? null : validDate(item.ended_at, label + ".ended_at");
  const elapsedStart = integerValue(item.elapsed_start_ms, label + ".elapsed_start_ms", 0);
  const elapsedEnd = item.elapsed_end_ms === null || item.elapsed_end_ms === undefined
    ? null
    : integerValue(item.elapsed_end_ms, label + ".elapsed_end_ms", elapsedStart);
  if ((ended === null) !== (elapsedEnd === null) || (ended !== null && ended < start)) invalid(label + " has inconsistent end fields");
  oneOf(item.state, VERIFICATION_STATES, label + ".state");
  freeTextValue(item.reason, label + ".reason");
  freeTextValue(item.evidence, label + ".evidence");
  const ranges = arrayValue(item.excluded_ranges, label + ".excluded_ranges");
  let previousEnd = start;
  for (const range of ranges) {
    if (!Array.isArray(range) || range.length !== 2) invalid(label + ".excluded_ranges entry must have two timestamps");
    const rangeStart = validDate(range[0], label + ".excluded_ranges start");
    const rangeEnd = validDate(range[1], label + ".excluded_ranges end");
    if (rangeStart < previousEnd || rangeEnd <= rangeStart || (ended !== null && rangeEnd > ended) || item.state !== "adjusted") {
      invalid(label + " has invalid excluded ranges");
    }
    previousEnd = rangeEnd;
  }
  integerValue(item.excluded_ms, label + ".excluded_ms", 0);
}

function validateEvent(item, taskById, label) {
  objectValue(item, label);
  stringValue(item.sync_id, label + ".sync_id", false);
  stringValue(item.task_id, label + ".task_id", false);
  if (taskById && !taskById[item.task_id]) invalid(label + " references a missing timer");
  oneOf(item.kind, EVENT_KINDS, label + ".kind");
  validDate(item.occurred_at, label + ".occurred_at");
  integerValue(item.elapsed_ms, label + ".elapsed_ms", 0);
  integerValue(item.session_position, label + ".session_position", 0);
  if (item.details !== null && item.details !== undefined) freeTextValue(item.details, label + ".details");
  if (item.cause !== null && item.cause !== undefined) oneOf(item.cause, EVENT_CAUSES, label + ".cause");
  nullableString(item.related_task_id, label + ".related_task_id");
}

function validateHistory(history) {
  objectValue(history, "history");
  if (history.format_version !== 1) invalid("unsupported history format");
  const sessions = arrayValue(history.sessions, "history.sessions");
  const tasks = arrayValue(history.tasks, "history.tasks");
  const events = arrayValue(history.events, "history.events");
  const verifications = arrayValue(history.verifications, "history.verifications");
  const sessionById = Object.create(null);
  const taskById = Object.create(null);
  const taskPositions = Object.create(null);
  const eventIds = Object.create(null);
  const eventPositions = Object.create(null);
  const verificationIds = Object.create(null);

  for (const session of sessions) {
    objectValue(session, "history session");
    const id = stringValue(session.id, "session.id", false);
    const started = validDate(session.started_at, "session.started_at");
    const ended = validDate(session.ended_at, "session.ended_at");
    if (ended < started || typeof session.parallel !== "boolean") invalid("session timing or parallel flag is invalid");
    oneOf(session.end_reason, SESSION_ENDS, "session.end_reason");
    if (sessionById["$" + id]) invalid("duplicate session identity");
    sessionById["$" + id] = session;
  }

  for (const task of tasks) {
    objectValue(task, "history timer");
    const id = stringValue(task.id, "timer.id", false);
    const sessionId = stringValue(task.session_id, "timer.session_id", false);
    if (!sessionById["$" + sessionId]) invalid("timer references a missing session");
    const position = integerValue(task.position, "timer.position", 1);
    if (taskById["$" + id]) invalid("duplicate timer identity");
    const positionKey = "$" + sessionId + ":" + position;
    if (taskPositions[positionKey]) invalid("duplicate timer position in session");
    taskPositions[positionKey] = true;
    stringValue(task.series_id, "timer.series_id", false);
    nullableString(task.continues_task_id, "timer.continues_task_id");
    freeTextValue(task.name, "timer.name");
    freeTextValue(task.notes, "timer.notes");
    oneOf(task.state, ["paused", "completed"], "timer.state");
    validDate(task.created_at, "timer.created_at");
    validDate(task.updated_at, "timer.updated_at");
    optionalDate(task.completed_at, "timer.completed_at");
    integerValue(task.elapsed_ms, "timer.elapsed_ms", 0);
    taskById["$" + id] = task;
  }

  const taskIndex = Object.create(null);
  for (const task of tasks) taskIndex[task.id] = task;
  for (const event of events) {
    validateEvent(event, taskIndex, "history event");
    const idKey = "$" + event.sync_id;
    if (eventIds[idKey]) invalid("duplicate event identity");
    eventIds[idKey] = true;
    const sessionId = taskIndex[event.task_id].session_id;
    const positionKey = "$" + sessionId;
    if (!eventPositions[positionKey]) eventPositions[positionKey] = [];
    if (eventPositions[positionKey].indexOf(event.session_position) !== -1) invalid("duplicate event order in session");
    eventPositions[positionKey].push(event.session_position);
  }
  for (const key of Object.keys(eventPositions)) {
    const positions = eventPositions[key].sort((left, right) => left - right);
    for (let index = 0; index < positions.length; index++) {
      if (positions[index] !== index) invalid("event order in session has a gap");
    }
  }

  const timerIndex = Object.create(null);
  for (const id of Object.keys(taskIndex)) timerIndex[id] = true;
  for (const item of verifications) {
    validateVerification(item, timerIndex, "history verification");
    const key = "$" + item.sync_id;
    if (verificationIds[key]) invalid("duplicate verification identity");
    verificationIds[key] = true;
  }
}

function validateHandoff(handoff) {
  objectValue(handoff, "handoff");
  if (handoff.format_version !== 1) invalid("unsupported handoff format");
  stringValue(handoff.session_id, "handoff.session_id", false);
  validDate(handoff.started_at, "handoff.started_at");
  if (typeof handoff.parallel !== "boolean" || typeof handoff.persisted !== "boolean") invalid("handoff flags are invalid");
  integerValue(handoff.revision, "handoff.revision", 0);
  integerValue(handoff.generation, "handoff.generation", 0);
  const timers = arrayValue(handoff.timers, "handoff.timers");
  if (timers.length === 0) invalid("handoff has no timers");
  const timerIds = Object.create(null);
  const positions = Object.create(null);
  for (const timer of timers) {
    objectValue(timer, "handoff timer");
    const id = stringValue(timer.id, "handoff timer.id", false);
    const position = integerValue(timer.position, "handoff timer.position", 1);
    if (timerIds["$" + id] || positions["$" + position]) invalid("handoff timer identities or positions repeat");
    timerIds["$" + id] = true;
    timerIds[id] = true;
    positions["$" + position] = true;
    freeTextValue(timer.name, "handoff timer.name");
    freeTextValue(timer.notes, "handoff timer.notes");
    oneOf(timer.state, ["unstarted", "paused"], "handoff timer.state");
    optionalDate(timer.created_at, "handoff timer.created_at");
    optionalDate(timer.updated_at, "handoff timer.updated_at");
    optionalDate(timer.completed_at, "handoff timer.completed_at");
    if (timer.state === "paused" && (timer.created_at === null || timer.created_at === undefined || timer.updated_at === null || timer.updated_at === undefined)) {
      invalid("paused handoff timer requires created and updated timestamps");
    }
    const elapsed = integerValue(timer.elapsed_ms, "handoff timer.elapsed_ms", 0);
    const raw = integerValue(timer.raw_elapsed_ms, "handoff timer.raw_elapsed_ms", elapsed);
    if (integerValue(timer.excluded_ms, "handoff timer.excluded_ms", 0) !== raw - elapsed) invalid("handoff timer exclusion total is inconsistent");
    stringValue(timer.series_id, "handoff timer.series_id", false);
    nullableString(timer.continues_task_id, "handoff timer.continues_task_id");
    integerValue(timer.prior_total_ms, "handoff timer.prior_total_ms", 0);
    integerValue(timer.prior_sessions, "handoff timer.prior_sessions", 0);
  }
  const events = arrayValue(handoff.events, "handoff.events");
  const eventIds = Object.create(null);
  for (const event of events) {
    validateEvent(event, null, "handoff event");
    if (!timerIds["$" + event.task_id]) invalid("handoff event references a missing timer");
    const key = "$" + event.sync_id;
    if (eventIds[key]) invalid("duplicate handoff event identity");
    eventIds[key] = true;
  }
  const verifications = arrayValue(handoff.verifications, "handoff.verifications");
  const verificationIds = Object.create(null);
  for (const item of verifications) {
    validateVerification(item, timerIds, "handoff verification");
    const key = "$" + item.sync_id;
    if (verificationIds[key]) invalid("duplicate handoff verification identity");
    verificationIds[key] = true;
  }
}

function normalizeCommand(body) {
  objectValue(body, "command");
  const operationId = stringValue(body.operation_id, "operation_id", false);
  const expectedRevision = integerValue(body.expected_revision, "expected_revision", 0);
  switch (body.kind) {
    case "merge":
      if (body.host_id !== undefined) stringValue(body.host_id, "host_id", false);
      validateHistory(body.history);
      return { kind: "merge", expected_revision: expectedRevision, operation_id: operationId, history: body.history };
    case "claim":
      stringValue(body.host_id, "host_id", false);
      return { kind: "claim", expected_revision: expectedRevision, host_id: body.host_id, operation_id: operationId };
    case "pause":
      stringValue(body.host_id, "host_id", false);
      integerValue(body.generation, "generation", 0);
      validateHandoff(body.handoff);
      validateHistory(body.history);
      return {
        kind: "pause",
        expected_revision: expectedRevision,
        host_id: body.host_id,
        generation: body.generation,
        operation_id: operationId,
        handoff: body.handoff,
        history: body.history,
      };
    case "end_session":
      stringValue(body.host_id, "host_id", false);
      integerValue(body.generation, "generation", 0);
      validateHistory(body.history);
      return {
        kind: "end_session",
        expected_revision: expectedRevision,
        host_id: body.host_id,
        generation: body.generation,
        operation_id: operationId,
        history: body.history,
      };
    default:
      invalid("unknown command kind");
  }
}

function mergeByIdentity(existing, incoming, identityField, label) {
  const result = existing.slice();
  const index = Object.create(null);
  for (let position = 0; position < existing.length; position++) {
    const identity = stringValue(existing[position][identityField], label + " identity", false);
    const key = "$" + identity;
    if (index[key] !== undefined) invalid("stored history has duplicate " + label + " identity");
    index[key] = position;
  }
  for (const record of incoming) {
    const identity = record[identityField];
    const key = "$" + identity;
    if (index[key] !== undefined) {
      if (stableStringify(result[index[key]]) !== stableStringify(record)) conflict(label + " " + identity + " has different recorded content");
    } else {
      index[key] = result.length;
      result.push(record);
    }
  }
  return result;
}

function mergeHistories(left, right) {
  if (!left || left.format_version !== 1 || !right || right.format_version !== 1) invalid("unknown history format");
  return {
    format_version: 1,
    sessions: mergeByIdentity(left.sessions, right.sessions, "id", "session"),
    tasks: mergeByIdentity(left.tasks, right.tasks, "id", "timer"),
    events: mergeByIdentity(left.events, right.events, "sync_id", "event"),
    verifications: mergeByIdentity(left.verifications, right.verifications, "sync_id", "verification"),
  };
}

function workspaceRecord(app, ownerId, workspaceId) {
  const records = app.findAllRecords("lbx_workspaces", $dbx.hashExp({ owner: ownerId, workspace_id: workspaceId }));
  return records.length === 0 ? null : records[0];
}

function loadWorkspace(app, ownerId, workspaceId) {
  const record = workspaceRecord(app, ownerId, workspaceId);
  if (!record) return emptyWorkspace(workspaceId);
  try {
    const workspace = emptyWorkspace(workspaceId);
    workspace.revision = integerValue(record.get("revision"), "stored revision", 0);
    workspace.generation = integerValue(record.get("generation"), "stored generation", 0);
    const owner = record.getString("owner_host_id");
    workspace.owner_host_id = owner === "" ? null : owner;
    const activeJson = record.getString("active_session_json");
    workspace.active_session = activeJson === "" ? null : JSON.parse(activeJson);
    workspace.history = JSON.parse(record.getString("history_json"));
    workspace.receipts = JSON.parse(record.getString("receipts_json"));
    if (!Array.isArray(workspace.receipts)) throw new Error("invalid receipt list");
    validateHistory(workspace.history);
    if (workspace.active_session) validateHandoff(workspace.active_session);
    return workspace;
  } catch (error) {
    throw new InternalServerError("Stored workspace data is unavailable");
  }
}

function publicWorkspace(workspace, deduplicated) {
  return {
    workspace_id: workspace.workspace_id,
    revision: workspace.revision,
    generation: workspace.generation,
    owner_host_id: workspace.owner_host_id,
    active_session: workspace.active_session,
    history: workspace.history,
    deduplicated: deduplicated,
  };
}

function saveWorkspace(app, ownerId, workspace) {
  let record = workspaceRecord(app, ownerId, workspace.workspace_id);
  if (!record) record = new Record(app.findCollectionByNameOrId("lbx_workspaces"));
  record.set("owner", ownerId);
  record.set("workspace_id", workspace.workspace_id);
  record.set("revision", workspace.revision);
  record.set("generation", workspace.generation);
  record.set("owner_host_id", workspace.owner_host_id || "");
  record.set("active_session_json", workspace.active_session ? JSON.stringify(workspace.active_session) : "");
  record.set("history_json", JSON.stringify(workspace.history));
  record.set("receipts_json", JSON.stringify(workspace.receipts));
  app.save(record);
}

function projectionRecords(app, collectionName, ownerId, workspaceId) {
  return app.findAllRecords(collectionName, $dbx.hashExp({ owner: ownerId, workspace_id: workspaceId }));
}

function saveProjection(app, collectionName, ownerId, workspaceId, fields) {
  const record = new Record(app.findCollectionByNameOrId(collectionName));
  record.set("owner", ownerId);
  record.set("workspace_id", workspaceId);
  for (const key of Object.keys(fields)) record.set(key, fields[key]);
  app.save(record);
}

function identityIndex(records, field) {
  const result = Object.create(null);
  for (const record of records) result["$" + record.getString(field)] = true;
  return result;
}

function projectHistory(app, ownerId, workspaceId, history) {
  const sessionRecords = projectionRecords(app, "lbx_sessions", ownerId, workspaceId);
  const timerRecords = projectionRecords(app, "lbx_timers", ownerId, workspaceId);
  const eventRecords = projectionRecords(app, "lbx_events", ownerId, workspaceId);
  const verificationRecords = projectionRecords(app, "lbx_verifications", ownerId, workspaceId);
  const sessionIndex = identityIndex(sessionRecords, "session_id");
  const timerIndex = identityIndex(timerRecords, "timer_id");
  const eventIndex = identityIndex(eventRecords, "event_id");
  const verificationIndex = identityIndex(verificationRecords, "verification_id");
  const sessionForTimer = Object.create(null);

  for (const session of history.sessions) {
    const key = "$" + session.id;
    if (!sessionIndex[key]) {
      saveProjection(app, "lbx_sessions", ownerId, workspaceId, {
        session_id: session.id,
        started_at: session.started_at,
        ended_at: session.ended_at,
        end_reason: session.end_reason,
        parallel: session.parallel,
      });
      sessionIndex[key] = true;
    }
  }
  for (const timer of history.tasks) {
    sessionForTimer["$" + timer.id] = timer.session_id;
    const key = "$" + timer.id;
    if (!timerIndex[key]) {
      saveProjection(app, "lbx_timers", ownerId, workspaceId, {
        timer_id: timer.id,
        session_id: timer.session_id,
        position: timer.position,
        series_id: timer.series_id,
        continues_task_id: timer.continues_task_id || "",
        name: timer.name,
        notes: timer.notes,
        state: timer.state,
        created_at: timer.created_at,
        updated_at: timer.updated_at,
        completed_at: timer.completed_at || "",
        elapsed_ms: timer.elapsed_ms,
      });
      timerIndex[key] = true;
    }
  }
  for (const event of history.events) {
    const key = "$" + event.sync_id;
    if (!eventIndex[key]) {
      saveProjection(app, "lbx_events", ownerId, workspaceId, {
        event_id: event.sync_id,
        session_id: sessionForTimer["$" + event.task_id],
        timer_id: event.task_id,
        session_position: event.session_position,
        kind: event.kind,
        occurred_at: event.occurred_at,
        elapsed_ms: event.elapsed_ms,
        details: event.details || "",
        cause: event.cause || "",
        related_timer_id: event.related_task_id || "",
      });
      eventIndex[key] = true;
    }
  }
  for (const verification of history.verifications) {
    const key = "$" + verification.sync_id;
    if (!verificationIndex[key]) {
      saveProjection(app, "lbx_verifications", ownerId, workspaceId, {
        verification_id: verification.sync_id,
        timer_id: verification.task_id,
        started_at: verification.started_at,
        ended_at: verification.ended_at || "",
        elapsed_start_ms: verification.elapsed_start_ms,
        elapsed_end_ms: verification.elapsed_end_ms === null ? "" : String(verification.elapsed_end_ms),
        state: verification.state,
        reason: verification.reason,
        evidence: verification.evidence,
        excluded_ranges_json: JSON.stringify(verification.excluded_ranges),
        excluded_ms: verification.excluded_ms,
      });
      verificationIndex[key] = true;
    }
  }
}

function requireOwner(workspace, command) {
  if (workspace.owner_host_id !== command.host_id || workspace.generation !== command.generation) {
    conflict("this host no longer controls the session");
  }
}

function applyCommand(app, ownerId, workspaceId, command, fingerprint) {
  const workspace = loadWorkspace(app, ownerId, workspaceId);
  const prior = workspace.receipts.find((receipt) => receipt.operation_id === command.operation_id);
  if (prior) {
    if (prior.fingerprint !== fingerprint) conflict("operation ID was reused for different content");
    return publicWorkspace(workspace, true);
  }
  if (command.expected_revision !== workspace.revision) conflict("workspace revision changed; sync again before retrying");

  let project = false;
  switch (command.kind) {
    case "merge":
      if (workspace.owner_host_id !== null) conflict("another host currently controls this session");
      workspace.history = mergeHistories(workspace.history, command.history);
      project = true;
      break;
    case "claim":
      if (workspace.owner_host_id !== null) conflict("another host currently controls this session");
      workspace.generation = Math.min(workspace.generation + 1, MAX_SAFE_INTEGER);
      workspace.owner_host_id = command.host_id;
      if (workspace.active_session) workspace.active_session.generation = workspace.generation;
      break;
    case "pause":
      requireOwner(workspace, command);
      if (workspace.active_session && workspace.active_session.session_id !== command.handoff.session_id) {
        conflict("a different session is already available for handoff");
      }
      workspace.history = mergeHistories(workspace.history, command.history);
      command.handoff.generation = workspace.generation;
      command.handoff.revision = Math.min(workspace.revision + 1, MAX_SAFE_INTEGER);
      workspace.active_session = command.handoff;
      workspace.owner_host_id = null;
      acknowledgeHandoffRequest(app, ownerId, workspaceId, command.host_id, command.generation, Date.now());
      project = true;
      break;
    case "end_session":
      requireOwner(workspace, command);
      if (workspace.active_session && !command.history.sessions.some((session) => session.id === workspace.active_session.session_id)) {
        invalid("ending a synced session requires its completed history record");
      }
      workspace.history = mergeHistories(workspace.history, command.history);
      workspace.active_session = null;
      workspace.owner_host_id = null;
      project = true;
      break;
    default:
      invalid("unknown command kind");
  }

  workspace.revision = Math.min(workspace.revision + 1, MAX_SAFE_INTEGER);
  if (command.kind === "claim" && workspace.active_session) {
    workspace.active_session.revision = workspace.revision;
  }
  workspace.receipts.push({
    operation_id: command.operation_id,
    fingerprint: fingerprint,
    revision: workspace.revision,
  });
  saveWorkspace(app, ownerId, workspace);
  if (project) projectHistory(app, ownerId, workspaceId, workspace.history);
  return publicWorkspace(workspace, false);
}

function validateWorkspaceId(value) {
  if (typeof value !== "string" || value.trim() === "" || value.length > 200 || /[\u0000-\u001f\u007f/\\]/.test(value)) {
    throw new BadRequestError("Invalid workspace ID");
  }
  return value;
}

function personalOwnerId(app) {
  const owners = app.findAllRecords("lbx_users");
  if (owners.length !== 1) {
    throw new ApiError(503, "LBX sync owner is unavailable; resolve the dedicated owner configuration");
  }
  return owners[0].get("id");
}

function handoffRequestRecord(app, ownerId, workspaceId) {
  const records = app.findAllRecords("lbx_handoff_requests", $dbx.hashExp({ owner: ownerId, workspace_id: workspaceId }));
  return records.length === 0 ? null : records[0];
}

function readHandoffRequest(record) {
  try {
    const request = {
      request_id: stringValue(record.getString("request_id"), "stored handoff request ID", false),
      requester_host_id: stringValue(record.getString("requester_host_id"), "stored requester host ID", false),
      owner_host_id: stringValue(record.getString("owner_host_id"), "stored owner host ID", false),
      generation: integerValue(record.get("generation"), "stored handoff generation", 0),
      expires_at: record.getString("expires_at"),
      stored_status: record.getString("status"),
    };
    if (!Number.isFinite(Date.parse(request.expires_at)) || !["pending", "acknowledged"].includes(request.stored_status)) {
      throw new Error("invalid stored handoff request");
    }
    return request;
  } catch (error) {
    throw new InternalServerError("Handoff request data is unavailable");
  }
}

function handoffRequestStatus(request, workspace, now) {
  if (request.stored_status === "acknowledged") return "acknowledged";
  if (Date.parse(request.expires_at) <= now
    || workspace.owner_host_id !== request.owner_host_id
    || workspace.generation !== request.generation) {
    return "expired";
  }
  return "pending";
}

function publicHandoffRequest(request, status) {
  return {
    request_id: request.request_id,
    requester_host_id: request.requester_host_id,
    owner_host_id: request.owner_host_id,
    generation: request.generation,
    status: status,
    expires_at: request.expires_at,
  };
}

function normalizeHandoffRequest(body) {
  objectValue(body, "handoff request");
  const request = {
    request_id: stringValue(body.request_id, "request_id", false),
    requester_host_id: stringValue(body.requester_host_id, "requester_host_id", false),
    owner_host_id: stringValue(body.owner_host_id, "owner_host_id", false),
    generation: integerValue(body.generation, "generation", 0),
  };
  if (request.requester_host_id === request.owner_host_id) conflict("a host cannot request handoff to itself");
  return request;
}

function parseHandoffRequestBody(event) {
  let body;
  try {
    body = JSON.parse(toString(event.request.body));
  } catch (error) {
    throw new BadRequestError("Invalid JSON request body");
  }
  return normalizeHandoffRequest(body);
}

function saveHandoffRequest(app, ownerId, workspaceId, request, expiresAt, record) {
  if (!record) record = new Record(app.findCollectionByNameOrId("lbx_handoff_requests"));
  record.set("owner", ownerId);
  record.set("workspace_id", workspaceId);
  record.set("request_id", request.request_id);
  record.set("requester_host_id", request.requester_host_id);
  record.set("owner_host_id", request.owner_host_id);
  record.set("generation", request.generation);
  record.set("expires_at", expiresAt);
  record.set("status", "pending");
  app.save(record);
  return {
    request_id: request.request_id,
    requester_host_id: request.requester_host_id,
    owner_host_id: request.owner_host_id,
    generation: request.generation,
    expires_at: expiresAt,
    stored_status: "pending",
  };
}

function acknowledgeHandoffRequest(app, ownerId, workspaceId, hostId, generation, now) {
  const record = handoffRequestRecord(app, ownerId, workspaceId);
  if (!record) return;
  const request = readHandoffRequest(record);
  if (request.stored_status === "pending"
    && request.owner_host_id === hostId
    && request.generation === generation
    && Date.parse(request.expires_at) > now) {
    record.set("status", "acknowledged");
    app.save(record);
  }
}

function queryGeneration(event) {
  const value = event.request.url.query().get("generation");
  if (typeof value !== "string" || !/^\d+$/.test(value)) invalid("generation must be an integer in range");
  const generation = Number(value);
  return integerValue(generation, "generation", 0);
}

function parseCommandBody(event) {
  let body;
  try {
    body = JSON.parse(toString(event.request.body));
  } catch (error) {
    throw new BadRequestError("Invalid JSON request body");
  }
  return normalizeCommand(body);
}

module.exports = {
  getWorkspace(event) {
    const workspaceId = validateWorkspaceId(event.request.pathValue("workspace_id"));
    const ownerId = personalOwnerId(event.app);
    return event.json(200, publicWorkspace(loadWorkspace(event.app, ownerId, workspaceId), false));
  },
  postCommand(event) {
    const workspaceId = validateWorkspaceId(event.request.pathValue("workspace_id"));
    const command = parseCommandBody(event);
    const fingerprint = $security.sha256(stableStringify(command));
    let reply;
    event.app.runInTransaction((txApp) => {
      const ownerId = personalOwnerId(txApp);
      reply = applyCommand(txApp, ownerId, workspaceId, command, fingerprint);
    });
    return event.json(200, reply);
  },
  postHandoffRequest(event) {
    const workspaceId = validateWorkspaceId(event.request.pathValue("workspace_id"));
    const request = parseHandoffRequestBody(event);
    let reply;
    event.app.runInTransaction((txApp) => {
      const ownerId = personalOwnerId(txApp);
      const storedRecord = handoffRequestRecord(txApp, ownerId, workspaceId);
      const workspace = loadWorkspace(txApp, ownerId, workspaceId);
      if (storedRecord) {
        const stored = readHandoffRequest(storedRecord);
        if (stored.request_id === request.request_id) {
          if (stored.requester_host_id !== request.requester_host_id
            || stored.owner_host_id !== request.owner_host_id
            || stored.generation !== request.generation) {
            conflict("handoff request ID was reused for different content");
          }
          reply = publicHandoffRequest(stored, handoffRequestStatus(stored, workspace, Date.now()));
          return;
        }
      }
      if (workspace.owner_host_id !== request.owner_host_id || workspace.generation !== request.generation) {
        conflict("handoff request targets a host that no longer controls the workspace");
      }
      if (storedRecord) {
        const stored = readHandoffRequest(storedRecord);
        if (handoffRequestStatus(stored, workspace, Date.now()) === "pending") {
          conflict("another handoff request is already pending");
        }
      }
      const expiresAt = new Date(Date.now() + HANDOFF_REQUEST_TTL_MS).toISOString();
      const saved = saveHandoffRequest(txApp, ownerId, workspaceId, request, expiresAt, storedRecord);
      reply = publicHandoffRequest(saved, "pending");
    });
    return event.json(200, reply);
  },
  getCurrentHandoffRequest(event) {
    const workspaceId = validateWorkspaceId(event.request.pathValue("workspace_id"));
    const ownerHostId = stringValue(event.request.url.query().get("owner_host_id"), "owner_host_id", false);
    const generation = queryGeneration(event);
    const ownerId = personalOwnerId(event.app);
    const workspace = loadWorkspace(event.app, ownerId, workspaceId);
    if (workspace.owner_host_id !== ownerHostId || workspace.generation !== generation) {
      return event.json(200, { request: null });
    }
    const record = handoffRequestRecord(event.app, ownerId, workspaceId);
    if (!record) return event.json(200, { request: null });
    const request = readHandoffRequest(record);
    if (request.owner_host_id !== ownerHostId || request.generation !== generation
      || handoffRequestStatus(request, workspace, Date.now()) !== "pending") {
      return event.json(200, { request: null });
    }
    return event.json(200, { request: publicHandoffRequest(request, "pending") });
  },
  getHandoffRequestStatus(event) {
    const workspaceId = validateWorkspaceId(event.request.pathValue("workspace_id"));
    const requestId = stringValue(event.request.pathValue("request_id"), "request_id", false);
    const ownerId = personalOwnerId(event.app);
    const record = handoffRequestRecord(event.app, ownerId, workspaceId);
    if (!record) return event.json(200, { request: null });
    const request = readHandoffRequest(record);
    if (request.request_id !== requestId) return event.json(200, { request: null });
    const workspace = loadWorkspace(event.app, ownerId, workspaceId);
    const status = handoffRequestStatus(request, workspace, Date.now());
    return event.json(200, { request: publicHandoffRequest(request, status) });
  },
};
