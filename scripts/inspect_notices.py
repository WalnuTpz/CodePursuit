"""Read package licenses, native notices and embedded credits from locked Cargo archives offline."""

import argparse
import hashlib
import io
import json
import os
from pathlib import Path
import re
import struct
import sys
import tarfile
import tomllib
import zlib


def crate(packages, name, version):
    matches = [p for p in packages if p["name"] == name]
    if len(matches) != 1 or matches[0]["version"] != version:
        raise ValueError(f"Review the upstream files again. Expected only {name} {version} in Cargo.lock.")
    entry = matches[0]
    if entry.get("source") != "registry+https://github.com/rust-lang/crates.io-index":
        raise ValueError(f"Expected a crates.io source for {name} {version}")
    prefix = f"{name}-{version}"
    cache = Path(os.environ.get("CARGO_HOME", Path.home() / ".cargo")) / "registry/cache"
    paths = sorted(cache.glob(f"*/{prefix}.crate"))
    if not paths:
        raise ValueError(f"Missing {prefix}.crate under {cache}")
    for path in paths:
        data = path.read_bytes()
        digest = hashlib.sha256(data).hexdigest()
        if digest == entry["checksum"]:
            break
    else:
        raise ValueError(f"SHA-256 mismatch for {prefix}.crate under {cache}. Expected {entry['checksum']}")

    with tarfile.open(fileobj=io.BytesIO(data), mode="r:gz") as archive:
        files = {
            member.name.removeprefix(prefix + "/"): archive.extractfile(member).read()
            for member in archive if member.isfile()
        }
    revision = json.loads(files[".cargo_vcs_info.json"])["git"]["sha1"]
    repository = tomllib.loads(files["Cargo.toml"].decode())["package"]["repository"]
    return f"{prefix}.crate  SHA-256 {digest}\n{repository}  {revision}", files


def onig_headers(files):
    # Keep distinct authors and years, grouping only byte-identical notices.
    groups = {}
    for path in sorted(files):
        if path.startswith("oniguruma/src/") and path.endswith((".c", ".h")):
            match = re.search(
                rb"/\*[-\s]*\* Copyright.*?\*/|/\* This is a public domain .*?\*/",
                files[path],
                re.S,
            )
            if match:
                groups.setdefault(match[0], []).append(path)
    for notice, paths in groups.items():
        yield "\n".join(paths) + "\n" + notice.decode()


def acknowledgements(data):
    # two-face src/acknowledgement/core_types.rs and syntect src/dumps.rs.
    # bincode 1 uses little-endian u64 lengths and u32 enum discriminants here.
    stream = io.BytesIO(zlib.decompress(data))

    def length():
        return struct.unpack("<Q", stream.read(8))[0]

    def string():
        size = length()
        raw = stream.read(size)
        if len(raw) != size:
            raise ValueError("Truncated two-face acknowledgement")
        return raw.decode()

    for group, expected in (("syntaxes", 66), ("themes", 12)):
        count = length()
        if count != expected:
            raise ValueError(f"Expected {expected} acknowledgements for {group}, found {count}")
        yield f"{group} ({count})"
        for _ in range(count):
            stream.read(4)  # LicenseType
            text = string()
            path = string()
            yield f"{path}\n{text}"
    if stream.read():
        raise ValueError("Unexpected data after two-face acknowledgements")


def inspect(packages):
    heading, sqlite = crate(packages, "libsqlite3-sys", "0.38.2")
    yield heading
    yield "LICENSE\n" + sqlite["LICENSE"].decode()
    header = sqlite["sqlite3/sqlite3.h"].decode()
    yield "sqlite3/sqlite3.h\n" + "\n".join(header.splitlines()[:10])
    for key in ("SQLITE_VERSION", "SQLITE_SOURCE_ID"):
        line = re.search(rf"^#define {key} .*", header, re.M)[0]
        if line.encode() not in sqlite["sqlite3/sqlite3.c"]:
            raise ValueError(f"sqlite3/sqlite3.c disagrees with sqlite3/sqlite3.h on {key}")
        yield line

    heading, onig = crate(packages, "onig_sys", "69.9.1")
    yield heading
    yield "LICENSE.md\n" + onig["LICENSE.md"].decode()
    header = onig["oniguruma/src/oniguruma.h"].decode()
    yield "oniguruma/src/oniguruma.h\n" + "\n".join(
        line for line in header.splitlines() if line.startswith("#define ONIGURUMA_VERSION_")
    )
    yield "oniguruma/COPYING\n" + onig["oniguruma/COPYING"].decode()
    yield from onig_headers(onig)

    heading, face = crate(packages, "two-face", "0.5.2+bat-0.26.1")
    yield heading
    for name in ("LICENSE-APACHE", "LICENSE-MIT"):
        yield name + "\n" + face[name].decode()
    # SyntaxSet starts with a Vec, LazyThemeSet with a BTreeMap.
    for name in ("syntaxes-onig-newlines.bin", "themes.bin", "acknowledgements_full.bin"):
        data = face[f"generated/{name}"]
        yield f"generated/{name}  SHA-256 {hashlib.sha256(data).hexdigest()}"
        if name != "acknowledgements_full.bin":
            yield f"{struct.unpack_from('<Q', data)[0]} entries"
    readme = face["README.md"].decode()
    yield "README.md\n" + readme[readme.index("### `bat`'s NOTICE"):]
    source = face["src/acknowledgement/core_types.rs"].decode()
    start = source.index("\n", source.index("const BAT_ACK:")) + 1
    yield "src/acknowledgement/core_types.rs (BAT_ACK)\n" + source[start:source.index('";', start)]
    yield "generated/acknowledgements_full.bin"
    yield from acknowledgements(face["generated/acknowledgements_full.bin"])


def render(packages):
    """Render only the three reviewed archives from the caller's lock file."""
    return ("\n\n".join(inspect(packages)) + "\n").encode()


if __name__ == "__main__":
    argparse.ArgumentParser(description=__doc__).parse_args()
    lock = Path(__file__).resolve().parents[1] / "Cargo.lock"
    try:
        output = render(tomllib.loads(lock.read_text(encoding="utf-8"))["package"])
    except (OSError, ValueError, KeyError, tarfile.TarError) as error:
        sys.exit(f"Cannot read upstream notices. {error}")
    if sys.stdout.buffer.write(output) != len(output):
        sys.exit("Incomplete notice output. Discard the partial result and check the destination.")
