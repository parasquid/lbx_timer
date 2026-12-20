migrate((app) => {
  const ownersCollection = app.findCollectionByNameOrId("lbx_users");
  if (!ownersCollection || ownersCollection.type !== "auth") {
    throw new Error("The dedicated lbx_users owner collection is unavailable");
  }

  // Public clients call only the LBX command routes. Keep PocketBase auth
  // disabled for this internal collection and leave its record rules closed.
  ownersCollection.passwordAuth.enabled = false;
  ownersCollection.listRule = null;
  ownersCollection.viewRule = null;
  ownersCollection.createRule = null;
  ownersCollection.updateRule = null;
  ownersCollection.deleteRule = null;
  app.save(ownersCollection);

  const owners = app.findAllRecords("lbx_users");
  if (owners.length > 1) {
    throw new Error("LBX owner is ambiguous; resolve the dedicated lbx_users records before upgrading");
  }
  if (owners.length === 0) {
    const record = new Record(ownersCollection);
    record.set("email", "personal-owner@lbx.invalid");
    record.set("password", $security.randomString(48));
    record.set("name", "LBX personal workspace owner");
    record.set("emailVisibility", false);
    app.save(record);
  }
});
