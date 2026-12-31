def apply(store, edits):
    revision, original = store.read()
    current = original
    for attempt in range(2):
        updated = current.copy()
        for key, value in edits.items():
            if value is None:
                updated.pop(key, None)
            else:
                updated[key] = value
        if store.write(revision, updated):
            return True
        if attempt == 0:
            revision, current = store.read()
            if any(original.get(key) != current.get(key) for key in edits):
                return False
    return False
