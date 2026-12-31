import sys

from . import evaluate


def main():
    if len(sys.argv) != 2:
        print("usage: python3 -m safe_calc EXPRESSION", file=sys.stderr)
        return 2
    try:
        result = evaluate(sys.argv[1])
    except ValueError as error:
        print(f"error: {error}", file=sys.stderr)
        return 1
    print(result)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
