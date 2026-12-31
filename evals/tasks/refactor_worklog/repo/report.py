import json
import sys

from worklog import totals


if __name__ == "__main__":
    try:
        print(json.dumps(totals(sys.stdin)))
    except ValueError as error:
        print(error, file=sys.stderr)
        sys.exit(2)
