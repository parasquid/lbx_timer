migrate((app) => {
  const fieldLimits = {
    lbx_workspaces: {
      active_session_json: 8 * 1024 * 1024,
      history_json: 8 * 1024 * 1024,
      receipts_json: 8 * 1024 * 1024,
    },
    lbx_timers: {
      name: 65536,
      notes: 65536,
    },
    lbx_events: {
      details: 65536,
    },
    lbx_verifications: {
      reason: 65536,
      evidence: 65536,
    },
  };

  for (const collectionName of Object.keys(fieldLimits)) {
    const collection = app.findCollectionByNameOrId(collectionName);
    if (!collection || collection.type !== "base") {
      throw new Error("Required LBX text collection is unavailable: " + collectionName);
    }

    for (const fieldName of Object.keys(fieldLimits[collectionName])) {
      const field = collection.fields.getByName(fieldName);
      if (!field || field.type() !== "text") {
        throw new Error("Required LBX text field is unavailable: " + collectionName + "." + fieldName);
      }
      if (field.max < fieldLimits[collectionName][fieldName]) {
        field.max = fieldLimits[collectionName][fieldName];
      }
    }

    app.save(collection);
  }
});
