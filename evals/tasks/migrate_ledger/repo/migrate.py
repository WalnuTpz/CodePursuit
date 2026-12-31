import sys


def migrate(path, direction):
    raise NotImplementedError("ledger migrations are not implemented")


if __name__ == "__main__":
    migrate(*sys.argv[1:])
