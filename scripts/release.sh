#!/usr/bin/env bash
# Build release archives for the supported targets into dist/ and print the publishing commands.
# Nothing is uploaded or pushed unless --publish is given (then `gh release create` runs).
#
# Usage: scripts/release.sh [--publish] [--targets "t1 t2"]
# Needs: cargo, rustup targets, and cargo-zigbuild + zig for the targets other than the host.
set -euo pipefail

cd "$(dirname "$0")/.."
PUBLISH=0
TARGETS="aarch64-apple-darwin x86_64-apple-darwin x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu"
while [ $# -gt 0 ]; do
  case "$1" in
    --publish) PUBLISH=1 ;;
    --targets) shift; TARGETS="$1" ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
  shift
done

VERSION=$(cargo metadata --no-deps --format-version 1 | python3 -c 'import json,sys; print(json.load(sys.stdin)["packages"][0]["version"])')
HOST=$(rustc -vV | sed -n 's/^host: //p')
DIST=dist
mkdir -p "$DIST"
SKIPPED=""

sha() { shasum -a 256 "$1" | cut -d' ' -f1; }

for T in $TARGETS; do
  if [ "$T" = "$HOST" ]; then
    CMD=(cargo build --release --locked --target "$T")
  elif command -v cargo-zigbuild >/dev/null && command -v zig >/dev/null; then
    # glibc 2.17 floor so the Linux binaries run on old distributions.
    case "$T" in *-linux-gnu) ZT="$T.2.17" ;; *) ZT="$T" ;; esac
    CMD=(cargo zigbuild --release --locked --target "$ZT")
  else
    echo "SKIP $T: needs cargo-zigbuild and zig (cargo install cargo-zigbuild; brew install zig)" >&2
    SKIPPED="$SKIPPED $T"; continue
  fi
  rustup target list --installed | grep -qx "$T" || { echo "SKIP $T: run 'rustup target add $T'" >&2; SKIPPED="$SKIPPED $T"; continue; }
  echo "==> $T"
  "${CMD[@]}"
  NAME="fleetly-$VERSION-$T"
  STAGE="$DIST/$NAME"
  rm -rf "$STAGE"; mkdir -p "$STAGE"
  cp "target/$T/release/fleetly" LICENSE-MIT LICENSE-APACHE NOTICE "$STAGE/"
  [ -f README.md ] && cp README.md "$STAGE/"
  tar -C "$DIST" -czf "$DIST/$NAME.tar.gz" "$NAME"
  rm -rf "$STAGE"
  (cd "$DIST" && shasum -a 256 "$NAME.tar.gz" > "$NAME.tar.gz.sha256")
done

# Fill the Homebrew formula; targets that were not built keep a visible placeholder.
FORMULA="$DIST/fleetly.rb"
cp packaging/homebrew/fleetly.rb "$FORMULA"
sed -i.bak "s/@VERSION@/$VERSION/g" "$FORMULA"
for T in aarch64-apple-darwin x86_64-apple-darwin aarch64-unknown-linux-gnu x86_64-unknown-linux-gnu; do
  KEY="@SHA_$(echo "$T" | tr 'a-z-' 'A-Z_')@"
  F="$DIST/fleetly-$VERSION-$T.tar.gz"
  [ -f "$F" ] && sed -i.bak "s/$KEY/$(sha "$F")/" "$FORMULA"
done
rm -f "$FORMULA.bak"

ASSETS=$(ls "$DIST"/fleetly-"$VERSION"-*.tar.gz "$DIST"/fleetly-"$VERSION"-*.sha256 2>/dev/null | tr '\n' ' ')
[ -n "$SKIPPED" ] && echo "Skipped targets:$SKIPPED"
grep -n '@SHA_' "$FORMULA" && echo "WARNING: formula still has placeholders (missing targets)"

PUB="gh release create v$VERSION $ASSETS --repo cr0hn/fleetly --title v$VERSION --generate-notes"
IMAGE=ghcr.io/cr0hn/fleetly
CTX="$DIST/docker"
# The image reuses the release binaries; compiling rustc under qemu segfaults.
docker_ctx() {
  rm -rf "$CTX"
  for A in amd64:x86_64 arm64:aarch64; do
    mkdir -p "$CTX/${A%%:*}"
    tar -xzf "$DIST/fleetly-$VERSION-${A#*:}-unknown-linux-gnu.tar.gz" -C "$CTX/${A%%:*}" --strip-components=1 \
      "fleetly-$VERSION-${A#*:}-unknown-linux-gnu/fleetly"
  done
}
# A docker-container builder is needed for multi-platform; created on demand and removed after.
DOCKER=(docker buildx build --builder fleetly-release --platform linux/amd64,linux/arm64
  -f packaging/docker/Dockerfile.release -t "$IMAGE:$VERSION" -t "$IMAGE:latest" --push "$CTX")

# Logged in to ghcr.io? Look in the docker config, through the credential helper if one is set.
ghcr_logged_in() {
  local cfg="${DOCKER_CONFIG:-$HOME/.docker}/config.json" helper
  [ -f "$cfg" ] || return 1
  python3 - "$cfg" <<'PY' && return 0
import json, sys
c = json.load(open(sys.argv[1]))
sys.exit(0 if "ghcr.io" in c.get("auths", {}) or "ghcr.io" in c.get("credHelpers", {}) else 1)
PY
  helper=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1])).get("credsStore",""))' "$cfg")
  [ -n "$helper" ] && command -v "docker-credential-$helper" >/dev/null \
    && "docker-credential-$helper" list 2>/dev/null | grep -q 'ghcr\.io'
}

if [ "$PUBLISH" = 1 ]; then
  # Refuse to publish anything incomplete: every platform archive and checksum, a filled formula.
  for T in aarch64-apple-darwin x86_64-apple-darwin aarch64-unknown-linux-gnu x86_64-unknown-linux-gnu; do
    for F in "$DIST/fleetly-$VERSION-$T.tar.gz" "$DIST/fleetly-$VERSION-$T.tar.gz.sha256"; do
      [ -f "$F" ] || { echo "ABORT: missing $F; --publish needs every platform" >&2; exit 1; }
    done
  done
  if grep -q '@SHA_' "$FORMULA"; then
    echo "ABORT: $FORMULA still has @SHA_ placeholders" >&2; exit 1
  fi
  command -v docker >/dev/null && docker buildx version >/dev/null 2>&1 \
    || { echo "ABORT: docker with buildx is needed for the $IMAGE image" >&2; exit 1; }
  ghcr_logged_in || { echo "ABORT: not logged in to ghcr.io (docker login ghcr.io -u <user> with a token that has write:packages)" >&2; exit 1; }
  echo "==> $PUB"; $PUB
  docker_ctx
  docker buildx inspect fleetly-release >/dev/null 2>&1 || docker buildx create --name fleetly-release --driver docker-container >/dev/null
  rc=0; echo "==> ${DOCKER[*]}"; "${DOCKER[@]}" || rc=$?
  docker buildx rm fleetly-release >/dev/null 2>&1 || true
  exit $rc
else
  cat <<MSG

Built in $DIST/ (nothing uploaded). To publish (also pushes the $IMAGE image; needs docker login ghcr.io):
  scripts/release.sh --publish
or by hand:
  $PUB
  ${DOCKER[*]}
  cp $FORMULA <homebrew-tap checkout>/Formula/fleetly.rb   # then commit and push the tap
MSG
fi
