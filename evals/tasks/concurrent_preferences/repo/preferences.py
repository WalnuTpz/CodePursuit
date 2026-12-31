def apply(store, edits):
    revision, values = store.read()
    for key, value in edits.items():
        if value is None:
            values.pop(key, None)
        else:
            values[key] = value
    store.write(revision, values)
    return True
