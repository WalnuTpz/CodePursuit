from entries import read_entries


def totals(lines):
    result = {}
    for project, minutes in read_entries(lines):
        result[project] = result.get(project, 0) + minutes
    return result
