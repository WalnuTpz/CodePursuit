# Worklog import

Two applications need the same CSV reader. Move parsing to a new
`entries.py` and use it in `worklog.py`. Use only the Python standard library.

* The new `entries.read_entries(lines)` returns an iterator of
  `(project, minutes)` tuples in file order. Consume the text lines once.
  Yield each entry before reading the next one.
* Keep `worklog.totals(lines)` callable by position and by keyword.
  Return a dict of summed integer minutes per project. Existing clients
  include `python3 report.py`, which reads stdin. Keep the CLI unchanged.
* The first CSV row must be exactly `project,minutes`. A header alone is
  valid. Ignore empty lines after it. Every other record must have exactly
  two fields. Trim both, require a nonempty project and an unsigned
  ASCII decimal integer. Keep zero-minute projects and support quoted CSV.
* Fix the existing reader's handling of malformed quotes in both APIs.
  Use strict CSV rules. A closing quote followed by text before the next
  delimiter is invalid. Raise ValueError on invalid input. Never return
  partial totals.

Check the change with `python3 -B -m unittest -v test_worklog`.
