routerAdd(
  "GET",
  "/api/lbx/workspaces/{workspace_id}",
  (event) => require(`${__hooks}/lbx.js`).getWorkspace(event)
);

routerAdd(
  "POST",
  "/api/lbx/workspaces/{workspace_id}/commands",
  (event) => require(`${__hooks}/lbx.js`).postCommand(event),
  $apis.bodyLimit(8 * 1024 * 1024)
);

routerAdd(
  "POST",
  "/api/lbx/workspaces/{workspace_id}/handoff-requests",
  (event) => require(`${__hooks}/lbx.js`).postHandoffRequest(event),
  $apis.bodyLimit(4096)
);

routerAdd(
  "GET",
  "/api/lbx/workspaces/{workspace_id}/handoff-requests/current",
  (event) => require(`${__hooks}/lbx.js`).getCurrentHandoffRequest(event)
);

routerAdd(
  "GET",
  "/api/lbx/workspaces/{workspace_id}/handoff-requests/{request_id}",
  (event) => require(`${__hooks}/lbx.js`).getHandoffRequestStatus(event)
);
