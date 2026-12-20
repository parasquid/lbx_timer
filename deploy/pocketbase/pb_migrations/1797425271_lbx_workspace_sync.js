migrate((app) => {
  function findCollection(name) {
    const collections = app.findAllCollections();
    for (const collection of collections) {
      if (collection.name === name) return collection;
    }
    return null;
  }

  function ensureCollection(config) {
    const existing = findCollection(config.name);
    if (existing) {
      if (existing.type !== config.type) {
        throw new Error("PocketBase collection has an incompatible type: " + config.name);
      }
      return existing;
    }
    const collection = new Collection(config);
    app.save(collection);
    return collection;
  }

  const lbxUsers = ensureCollection({
    type: "auth",
    name: "lbx_users",
    listRule: null,
    viewRule: null,
    createRule: null,
    updateRule: null,
    deleteRule: null,
    passwordAuth: { enabled: false, identityFields: ["email"] },
    otp: { enabled: false },
    mfa: { enabled: false },
    fields: [
      { type: "text", name: "name", required: false, max: 120, presentable: true },
    ],
  });

  // LBX clients use only the public /api/lbx routes. This dedicated collection
  // remains an internal owner namespace, with no public auth or record access.
  lbxUsers.listRule = null;
  lbxUsers.viewRule = null;
  lbxUsers.createRule = null;
  lbxUsers.updateRule = null;
  lbxUsers.deleteRule = null;
  app.save(lbxUsers);

  function ensureBase(name, fields, indexes) {
    return ensureCollection({
      type: "base",
      name,
      listRule: null,
      viewRule: null,
      createRule: null,
      updateRule: null,
      deleteRule: null,
      fields,
      indexes,
    });
  }

  const owner = {
    type: "relation",
    name: "owner",
    collectionId: lbxUsers.id,
    required: true,
    maxSelect: 1,
    cascadeDelete: true,
    presentable: true,
  };
  const workspaceId = {
    type: "text",
    name: "workspace_id",
    required: true,
    max: 200,
    presentable: true,
  };

  ensureBase(
    "lbx_workspaces",
    [
      owner,
      workspaceId,
      { type: "number", name: "revision", required: true },
      { type: "number", name: "generation" },
      { type: "text", name: "owner_host_id" },
      { type: "text", name: "active_session_json" },
      { type: "text", name: "history_json", required: true },
      { type: "text", name: "receipts_json", required: true },
    ],
    ["CREATE UNIQUE INDEX idx_lbx_workspaces_owner_workspace ON lbx_workspaces (owner, workspace_id)"]
  );

  ensureBase(
    "lbx_sessions",
    [
      owner, workspaceId,
      { type: "text", name: "session_id", required: true, presentable: true },
      { type: "text", name: "started_at", required: true },
      { type: "text", name: "ended_at", required: true },
      { type: "text", name: "end_reason", required: true },
      { type: "bool", name: "parallel" },
    ],
    ["CREATE UNIQUE INDEX idx_lbx_sessions_identity ON lbx_sessions (owner, workspace_id, session_id)"]
  );

  ensureBase(
    "lbx_timers",
    [
      owner, workspaceId,
      { type: "text", name: "timer_id", required: true, presentable: true },
      { type: "text", name: "session_id", required: true },
      { type: "number", name: "position", required: true },
      { type: "text", name: "series_id", required: true },
      { type: "text", name: "continues_task_id" },
      { type: "text", name: "name", presentable: true },
      { type: "text", name: "notes" },
      { type: "text", name: "state", required: true },
      { type: "text", name: "created_at", required: true },
      { type: "text", name: "updated_at", required: true },
      { type: "text", name: "completed_at" },
      { type: "number", name: "elapsed_ms" },
    ],
    ["CREATE UNIQUE INDEX idx_lbx_timers_identity ON lbx_timers (owner, workspace_id, timer_id)"]
  );

  ensureBase(
    "lbx_events",
    [
      owner, workspaceId,
      { type: "text", name: "event_id", required: true, presentable: true },
      { type: "text", name: "session_id", required: true },
      { type: "text", name: "timer_id", required: true },
      { type: "number", name: "session_position" },
      { type: "text", name: "kind", required: true },
      { type: "text", name: "occurred_at", required: true },
      { type: "number", name: "elapsed_ms" },
      { type: "text", name: "details" },
      { type: "text", name: "cause" },
      { type: "text", name: "related_timer_id" },
    ],
    ["CREATE UNIQUE INDEX idx_lbx_events_identity ON lbx_events (owner, workspace_id, event_id)"]
  );

  ensureBase(
    "lbx_verifications",
    [
      owner, workspaceId,
      { type: "text", name: "verification_id", required: true, presentable: true },
      { type: "text", name: "timer_id", required: true },
      { type: "text", name: "started_at", required: true },
      { type: "text", name: "ended_at" },
      { type: "number", name: "elapsed_start_ms" },
      { type: "number", name: "elapsed_end_ms" },
      { type: "text", name: "state", required: true },
      { type: "text", name: "reason" },
      { type: "text", name: "evidence" },
      { type: "text", name: "excluded_ranges_json", required: true },
      { type: "number", name: "excluded_ms" },
    ],
    ["CREATE UNIQUE INDEX idx_lbx_verifications_identity ON lbx_verifications (owner, workspace_id, verification_id)"]
  );

  function readBootstrapFile() {
    try {
      return JSON.parse(toString($os.readFile("/run/secrets/lbx-bootstrap.json")));
    } catch (error) {
      throw new Error("A protected bootstrap JSON file is required for initial PocketBase superuser setup");
    }
  }

  function accountCredentials(value, label, requireName) {
    if (!value || typeof value !== "object" || Array.isArray(value)) {
      throw new Error("Missing protected credentials for " + label);
    }
    const email = value.email;
    const password = value.password;
    const name = value.name === undefined ? "" : value.name;
    if (typeof email !== "string" || email.trim() === "" || email.length > 255 || /[\u0000-\u001f\u007f]/.test(email)) {
      throw new Error("Invalid protected email for " + label);
    }
    if (typeof password !== "string" || password.length < 12 || password.length > 256 || /[\u0000-\u001f\u007f]/.test(password)) {
      throw new Error("Invalid protected password for " + label);
    }
    if (requireName && (typeof name !== "string" || name.length > 120 || /[\u0000-\u001f\u007f]/.test(name))) {
      throw new Error("Invalid protected display name for " + label);
    }
    return { email: email, password: password, name: name };
  }

  const needsSuperuser = app.countRecords("_superusers") === 0;
  if (needsSuperuser) {
    const bootstrap = readBootstrapFile();
    const superuserCredentials = accountCredentials(bootstrap.superuser, "PocketBase superuser", false);
    const record = new Record(app.findCollectionByNameOrId("_superusers"));
    record.set("email", superuserCredentials.email);
    record.set("password", superuserCredentials.password);
    app.save(record);
    superuserCredentials.password = "";
  }

  const lbxOwners = app.findAllRecords("lbx_users");
  if (lbxOwners.length > 1) {
    throw new Error("LBX owner is ambiguous; resolve the dedicated lbx_users records before upgrading");
  }
  if (lbxOwners.length === 0) {
    // PocketBase's existing readable projections use a relation to this
    // internal record. A random inaccessible password means no LBX account
    // setup or client credential is required.
    const record = new Record(lbxUsers);
    record.set("email", "personal-owner@lbx.invalid");
    record.set("password", $security.randomString(48));
    record.set("name", "LBX personal workspace owner");
    record.set("emailVisibility", false);
    app.save(record);
  }
});
