migrate((app) => {
  const collections = app.findAllCollections();
  let ownerCollection = null;
  let requestsCollection = null;
  for (const collection of collections) {
    if (collection.name === "lbx_users") ownerCollection = collection;
    if (collection.name === "lbx_handoff_requests") requestsCollection = collection;
  }
  if (!ownerCollection || ownerCollection.type !== "auth") {
    throw new Error("The dedicated lbx_users owner collection is unavailable");
  }
  if (requestsCollection) {
    if (requestsCollection.type !== "base") {
      throw new Error("PocketBase collection has an incompatible type: lbx_handoff_requests");
    }
    return;
  }

  const owner = {
    type: "relation",
    name: "owner",
    collectionId: ownerCollection.id,
    required: true,
    maxSelect: 1,
    cascadeDelete: true,
    presentable: true,
  };
  const requests = new Collection({
    type: "base",
    name: "lbx_handoff_requests",
    listRule: null,
    viewRule: null,
    createRule: null,
    updateRule: null,
    deleteRule: null,
    fields: [
      owner,
      { type: "text", name: "workspace_id", required: true, max: 200 },
      { type: "text", name: "request_id", required: true, max: 256 },
      { type: "text", name: "requester_host_id", required: true, max: 256 },
      { type: "text", name: "owner_host_id", required: true, max: 256 },
      { type: "number", name: "generation", required: true },
      { type: "text", name: "expires_at", required: true, max: 40 },
      { type: "text", name: "status", required: true, max: 16 },
    ],
    indexes: [
      "CREATE UNIQUE INDEX idx_lbx_handoff_request_workspace ON lbx_handoff_requests (owner, workspace_id)",
    ],
  });
  app.save(requests);
});
