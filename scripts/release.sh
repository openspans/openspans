#!/usr/bin/env bash
# What the release workflows run (docs/release.md), each step runnable by hand:
#
#   scripts/release.sh versions <version>            every version source says <version>, and the
#                                                    CHANGELOG has a non-empty section for it
#   scripts/release.sh next <version> <patch|minor|major|none>   the version after <version>
#   scripts/release.sh set-version <version> [date]  every version source and the one-click deploys'
#                                                    image set to <version>, and the CHANGELOG's
#                                                    [Unreleased] section becomes <version>'s under a
#                                                    new empty one (cut-release.yml)
#   scripts/release.sh notes <version>               the release's notes: CHANGELOG's section
#   scripts/release.sh test                          its own check, on a scratch copy of the tree
#
# Ported from leader0's scripts/release.sh.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
die() { echo "release.sh: $*" >&2; exit 1; }

# The workspace crates whose version the lockfiles carry (the fuzz crate keeps its own 0.0.0).
CRATES="openspans openspans-core openspans-otlp"

# The files that pin the released image: the one-click deploys, the README's quick start, the
# Kubernetes manifest and the docs site's install commands (set-version moves them). They pull through Scarf Gateway (get.openspans.com),
# which redirects to ghcr.io/openspans/openspans, where release.yml publishes.
PINNED="render.yaml deploy/cloudrun/app.json README.md deploy/k8s/deployment.yaml deploy/compose/demo/docker-compose.yml examples/vs-collector/docker-compose.yml site/src/content/docs/docs/install.md site/src/content/docs/docs/quickstart.md"

# Each version source, one line each: `<file>: <version>`.
manifests() {
  python3 - "$root" "$CRATES" <<'EOF'
import pathlib, re, sys, tomllib
root, crates = pathlib.Path(sys.argv[1]), sys.argv[2].split()
def toml(p): return tomllib.loads((root / p).read_text())
print(f"Cargo.toml: {toml('Cargo.toml')['workspace']['package']['version']}")
for l in ("Cargo.lock", "fuzz/Cargo.lock"):
    if (root / l).exists():
        for pkg in toml(l)["package"]:
            if pkg["name"] in crates and "source" not in pkg:
                print(f"{l} {pkg['name']}: {pkg['version']}")
chart = (root / "deploy/helm/openspans/Chart.yaml").read_text()
for key in ("version", "appVersion"):
    m = re.search(r'^' + key + r': *"?([^"\s]+)', chart, re.M)
    print(f"Chart.yaml {key}: {m.group(1) if m else 'missing'}")
EOF
}

section() { awk -v v="$1" '$0 ~ "^## \\[" v "\\]" { on = 1; next } /^## / { on = 0 } on' "$root/CHANGELOG.md"; }

versions() {
  local want=$1 bad=0
  [[ $want =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "not a version: $want"
  while IFS= read -r l; do
    if [ "${l##*: }" = "$want" ]; then echo "ok   $l"; else echo "BAD  $l (want $want)"; bad=1; fi
  done < <(manifests)
  section "$want" | grep -q '[^[:space:]]' || { echo "BAD  CHANGELOG.md has no '## [$want]' section, or it is empty"; bad=1; }
  [ $bad = 0 ] || die "versions differ from $want"
}

notes() {
  local n; n=$(section "$1")
  grep -q '[^[:space:]]' <<< "$n" || die "CHANGELOG.md has no '## [$1]' section, or it is empty"
  printf '%s\n' "$n" | sed -e '/./,$!d'
}

# The version after <version>: patch, minor or major as semver counts, or none (itself).
next() {
  local v=$1 bump=$2
  [[ $v =~ ^([0-9]+)\.([0-9]+)\.([0-9]+)$ ]] || die "not a version: $v"
  local x=${BASH_REMATCH[1]} y=${BASH_REMATCH[2]} z=${BASH_REMATCH[3]}
  case $bump in
    none) echo "$x.$y.$z" ;;
    patch) echo "$x.$y.$((z + 1))" ;;
    minor) echo "$x.$((y + 1)).0" ;;
    major) echo "$((x + 1)).0.0" ;;
    *) die "not a bump (patch, minor, major or none): $bump" ;;
  esac
}

# Text edits only (no cargo): the workspace version, the lockfiles' workspace crates, the chart's
# version and appVersion, the image the one-click deploys pin, and the CHANGELOG ([Unreleased],
# which must say something, becomes <version>'s, dated, under a new empty [Unreleased]).
set_version() {
  local new=$1 date=${2:-$(date -u +%F)}
  [[ $new =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "not a version: $new"
  python3 - "$root" "$new" "$date" "$CRATES" "$PINNED" <<'EOF'
import pathlib, re, sys, tomllib
root, new, date, crates = pathlib.Path(sys.argv[1]), sys.argv[2], sys.argv[3], sys.argv[4].split()
pinned = sys.argv[5].split()
old = tomllib.loads((root / "Cargo.toml").read_text())["workspace"]["package"]["version"]
if new == old:
    sys.exit(f"release.sh: the workspace is at {new} already")
q = re.escape(old)
def edit(path, fn, required=True):
    f = root / path
    if not f.exists():
        if required:
            sys.exit(f"release.sh: no {path}")
        return
    a = f.read_text()
    b = fn(a)
    if b == a:
        sys.exit(f"release.sh: {path}: nothing at {old} to set to {new}")
    f.write_text(b)
def once(pattern, repl, flags=0):
    return lambda t: re.sub(pattern, repl, t, count=1, flags=flags)
edit("Cargo.toml", once(r'(\[workspace\.package\][^\[]*?\nversion = ")' + q + '"', r'\g<1>' + new + '"'))
def lock(t):
    blocks = t.split("\n[[package]]\n")
    for i, b in enumerate(blocks):
        m = re.search(r'^name = "([\w-]+)"$', b, re.M)
        if m and m.group(1) in crates and not re.search(r'^source = ', b, re.M):
            blocks[i] = re.sub(r'^version = "' + q + '"$', 'version = "' + new + '"', b, count=1, flags=re.M)
    return "\n[[package]]\n".join(blocks)
edit("Cargo.lock", lock)
edit("fuzz/Cargo.lock", lock, required=False)
edit("deploy/helm/openspans/Chart.yaml", lambda t: once(r'^appVersion: *"?' + q + '"?$', 'appVersion: "' + new + '"', re.M)(
    once(r'^version: *"?' + q + '"?$', 'version: ' + new, re.M)(t)))
# (the one-click deploys pin whatever release came first with what they need, so they are set from
# any version, and are not a version source `versions` checks)
pin = re.compile(r'((?:get\.openspans\.com|ghcr\.io)/openspans/openspans:)[0-9]+\.[0-9]+\.[0-9]+')
for path in pinned:
    f = root / path
    if not pin.search(f.read_text()):
        sys.exit(f"release.sh: {path}: no pinned image to set to {new}")
    f.write_text(pin.sub(r'\g<1>' + new, f.read_text()))
def changelog(t):
    m = re.search(r'^## \[Unreleased\][^\n]*\n(.*?)(?=^## |\Z)', t, re.M | re.S)
    if not m or not m.group(1).strip():
        sys.exit("release.sh: CHANGELOG.md's [Unreleased] section is missing or empty: say what the release changes")
    return t[:m.start()] + f"## [Unreleased]\n\n## [{new}] - {date}\n" + m.group(1) + t[m.end():]
edit("CHANGELOG.md", changelog)
print(f"{old} -> {new}")
EOF
}

VERSIONED="Cargo.toml Cargo.lock fuzz/Cargo.lock deploy/helm/openspans/Chart.yaml CHANGELOG.md $PINNED"

# `next` counts as semver does, and `set-version` on a scratch copy of this tree moves every version
# source, and only those, so that `versions` then passes for the new version and fails for the old.
self_test() {
  local t; t=$(mktemp -d)
  trap 'rm -rf "$t"' RETURN
  expect() { [ "$2" = "$3" ] || die "self-test: $1: got '$2', want '$3'"; }
  expect "next 0.9.0 patch" "$(next 0.9.0 patch)" 0.9.1
  expect "next 0.9.3 minor" "$(next 0.9.3 minor)" 0.10.0
  expect "next 0.9.3 major" "$(next 0.9.3 major)" 1.0.0
  expect "next 1.2.3 none" "$(next 1.2.3 none)" 1.2.3
  ! (next 1.2 patch) 2> /dev/null || die "self-test: next took a version that is not X.Y.Z"
  ! (next 1.2.3 huge) 2> /dev/null || die "self-test: next took a bump that is not patch, minor, major or none"
  local old new
  old=$(python3 -c 'import tomllib,sys; print(tomllib.load(open(sys.argv[1],"rb"))["workspace"]["package"]["version"])' "$root/Cargo.toml")
  new=$(next "$old" patch)
  mkdir -p "$t/scripts"
  cp "$root/scripts/release.sh" "$t/scripts/"
  for f in $VERSIONED; do
    [ -f "$root/$f" ] || continue
    mkdir -p "$t/$(dirname "$f")"; cp "$root/$f" "$t/$f"
  done
  # (main's CHANGELOG may have an empty [Unreleased]: the copy says what it changes)
  python3 - "$t/CHANGELOG.md" <<'EOF'
import pathlib, re, sys
p = pathlib.Path(sys.argv[1]); t = p.read_text()
if not re.search(r'^## \[Unreleased\]', t, re.M):
    t = re.sub(r'^(## \[)', '## [Unreleased]\n\n' + r'\1', t, count=1, flags=re.M)
t = re.sub(r'^(## \[Unreleased\][^\n]*\n)', r'\1\n- self-test change.\n\n', t, count=1, flags=re.M)
p.write_text(t)
EOF
  "$t/scripts/release.sh" versions "$old" > /dev/null || die "self-test: the copy is not at $old"
  "$t/scripts/release.sh" set-version "$new" 2026-01-02 > /dev/null
  "$t/scripts/release.sh" versions "$new" > /dev/null || die "self-test: after set-version, a source is not at $new"
  ! "$t/scripts/release.sh" versions "$old" > /dev/null 2>&1 || die "self-test: after set-version, versions still passes for $old"
  grep -q "^## \[$new\] - 2026-01-02$" "$t/CHANGELOG.md" || die "self-test: no CHANGELOG heading for $new"
  local f
  for f in $PINNED; do
    [ "$(grep -o 'get.openspans.com/openspans/openspans:[0-9.]*' "$t/$f" | sort -u)" = "get.openspans.com/openspans/openspans:$new" ] || die "self-test: $f does not pin $new"
  done
  grep -q "^## \[Unreleased\]$" "$t/CHANGELOG.md" || die "self-test: no new Unreleased section"
  "$t/scripts/release.sh" notes "$new" | grep -q "self-test change" || die "self-test: the notes for $new are not its section"
  [ -z "$(sed -n '/^## \[Unreleased\]/,/^## \[/p' "$t/CHANGELOG.md" | sed '1d;$d' | tr -d '[:space:]')" ] || die "self-test: the new Unreleased is not empty"
  ! ("$t/scripts/release.sh" set-version "$(next "$new" patch)" > /dev/null 2>&1) || die "self-test: set-version went on with an empty Unreleased"
  ! ("$t/scripts/release.sh" set-version "$new" > /dev/null 2>&1) || die "self-test: set-version to the version it is at went on"
  echo "release.sh: self-test passed ($old -> $new)"
}

cmd=${1:-}; shift || true
case $cmd in
  versions) versions "$@" ;;
  next) next "$@" ;;
  set-version) set_version "$@" ;;
  notes) notes "$@" ;;
  test) self_test ;;
  *) sed -n '2,13p' "$0" >&2; exit 64 ;;
esac
