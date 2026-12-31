# Preferences that sometimes disappear

Two editors can open the same account. Saving a preference sometimes reports
success but loses the edit. Fix apply(store, edits) in preferences.py using
only the public store methods and the Python standard library.

* store.read() returns (revision, values), a snapshot of string preferences.
* store.write(revision, values) replaces all values atomically and returns
  True only if the revision is still current. False means nothing was saved.
* edits maps keys to strings, or to None to remove a key. Apply all edits
  together. Do not change the caller's edits.
* If a write loses a race, read again. If any edited key changed, return
  False so the caller can ask the user. Otherwise merge onto the new snapshot
  and try once more. A second conflict returns False. Never replay a write
  after an exception. Propagate storage errors to the caller.
* Return True only when the edit was saved. A save must not undo an unrelated
  update or bring back a key someone else removed.

Only change preferences.py. Run python3 -B -m unittest -v test_preferences.
