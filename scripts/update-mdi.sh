#!/bin/sh
# Regenerates assets/mdi/mdi.tsv.gz from the @mdi/svg npm package.
# Usage: scripts/update-mdi.sh [version]   (default: latest)
set -eu
version="${1:-latest}"
root="$(cd "$(dirname "$0")/.." && pwd)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

meta="$(curl -fsSL "https://registry.npmjs.org/@mdi/svg/$version")"
tarball="$(printf '%s' "$meta" | python3 -I -c 'import json,sys; print(json.load(sys.stdin)["dist"]["tarball"])')"
curl -fsSL -o "$work/svg.tgz" "$tarball"
tar -xzf "$work/svg.tgz" -C "$work"

python3 -I - "$work/package/svg" "$work/mdi.tsv" <<'PY'
import os, re, sys
src, out = sys.argv[1], sys.argv[2]
path_re = re.compile(r'<path d="([0-9A-Za-z.,\- ]+)"\s*/>')
n = skipped = 0
with open(out, "w") as f:
    for name in sorted(os.listdir(src)):
        if not name.endswith(".svg"):
            continue
        svg = open(os.path.join(src, name)).read()
        paths = path_re.findall(svg)
        # rustydeck only stores single-path icons on the standard 24x24 grid.
        if 'viewBox="0 0 24 24"' not in svg or len(paths) != 1:
            skipped += 1
            continue
        f.write(f"{name[:-4]}\t{paths[0]}\n")
        n += 1
print(f"{n} icons, {skipped} skipped", file=sys.stderr)
PY

gzip -9 -n -c "$work/mdi.tsv" > "$root/assets/mdi/mdi.tsv.gz"
cp "$work/package/LICENSE" "$root/assets/mdi/LICENSE"
printf 'Updated to @mdi/svg %s\n' "$(printf '%s' "$meta" | python3 -I -c 'import json,sys; print(json.load(sys.stdin)["version"])')"
