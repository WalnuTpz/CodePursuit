import csv


def read_entries(lines):
    rows = csv.reader(lines, strict=True)
    try:
        if next(rows, None) != ["project", "minutes"]:
            raise ValueError("missing header")
        for row in rows:
            if not row:
                continue
            project, minutes = (field.strip() for field in row)
            if not project or not minutes.isascii() or not minutes.isdecimal():
                raise ValueError("invalid worklog entry")
            yield project, int(minutes)
    except csv.Error as error:
        raise ValueError(f"invalid CSV on line {rows.line_num}") from error
