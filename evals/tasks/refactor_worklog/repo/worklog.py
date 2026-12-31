import csv


def totals(lines):
    rows = csv.reader(lines)
    if next(rows, None) != ["project", "minutes"]:
        raise ValueError("missing header")
    result = {}
    for row in rows:
        if not row:
            continue
        project, minutes = (field.strip() for field in row)
        if not project or not minutes.isascii() or not minutes.isdecimal():
            raise ValueError("invalid worklog entry")
        result[project] = result.get(project, 0) + int(minutes)
    return result
