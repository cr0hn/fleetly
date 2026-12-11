#!/usr/bin/env bash
# Create a clean export of the working tree (fresh one-commit history) for the public repository,
# then run leak checks on it. It never pushes; it prints where the export is.
#
# Usage: scripts/export-public.sh [output-dir]   (default: a new directory under $TMPDIR)
# Exit code 1 when a leak check fails.
set -euo pipefail

SRC=$(cd "$(dirname "$0")/.." && pwd)
OUT=${1:-$(mktemp -d "${TMPDIR:-/tmp}/fleetly-export.XXXXXX")}
[ -z "$(ls -A "$OUT" 2>/dev/null)" ] || { echo "output dir $OUT is not empty" >&2; exit 2; }
mkdir -p "$OUT"

# Paths that must never be public (prefix match on repo-relative paths).
DENY='^(vault/|CLAUDE\.md$|AGENTS\.md$|\.claude/|docs/research/|probes/real/|probes/exchange/|assets/logo-options/|dist/|target/)'

cd "$SRC"
# Tracked and untracked-but-not-ignored files, as they are on disk now (deleted ones skipped).
git ls-files -co --exclude-standard | grep -Ev "$DENY" | grep -v 'node_modules/' | while IFS= read -r f; do
  [ -f "$f" ] && echo "$f"
done | tar -cf - -T - | tar -xf - -C "$OUT"

FAIL=0
bad() { echo "LEAK: $*"; FAIL=1; }
cd "$OUT"

# Text files only for content checks; this script itself contains the patterns it searches for.
SELF=scripts/export-public.sh
FILES=$(grep -rIl '' . --exclude-dir=.git | sed 's|^\./||' | grep -vx "$SELF" || true)

check() { # label, extended regex
  local hits
  hits=$(printf '%s\n' "$FILES" | xargs grep -nE "$2" 2>/dev/null | head -20 || true)
  [ -z "$hits" ] || { bad "$1"; echo "$hits" | sed 's/^/    /'; }
}
check "absolute home paths"   '/Users/|/home/[a-z]+/'
check "scratchpad references" 'scratchpad'
check "co-author trailers"    'Co-Authored-By|Claude-Session'
EMAILS=$(printf '%s\n' "$FILES" | xargs grep -noE '[A-Za-z0-9._%+-]+@[A-Za-z0-9][A-Za-z0-9-]*\.[A-Za-z]{2,}' 2>/dev/null \
  | grep -Ev '@(example\.(com|org)|users\.noreply\.github\.com)$|:me@danielalfocea\.com$' | head -20 || true)
[ -z "$EMAILS" ] || { bad "email addresses (not example.*)"; echo "$EMAILS" | sed 's/^/    /'; }

EMOJI=$(printf '%s\n' "$FILES" | xargs python3 -I -c '
import re,sys
rx=re.compile("[\U0001F300-\U0001FAFF☀-➿⭐⭕✅❌️]")
for p in sys.argv[1:]:
    for i,l in enumerate(open(p,errors="ignore"),1):
        if rx.search(l): print(p+":"+str(i))
' 2>/dev/null | head -20 || true)
[ -z "$EMOJI" ] || { bad "emojis"; echo "$EMOJI" | sed 's/^/    /'; }

LINKS=$(printf '%s\n' "$FILES" | grep '\.md$' | xargs python3 -I -c '
import os,re,sys
for p in sys.argv[1:]:
    for m in re.finditer(r"\]\(([^)#\s:]+)(?:#[^)]*)?\)", open(p,errors="ignore").read()):
        if not os.path.exists(os.path.join(os.path.dirname(p), m.group(1))): print(p+": "+m.group(1))
' 2>/dev/null | head -20 || true)
[ -z "$LINKS" ] || { bad "broken relative links"; echo "$LINKS" | sed 's/^/    /'; }

BIG=$(find . -path ./.git -prune -o -type f -size +5M -print)
[ -z "$BIG" ] || bad "files larger than 5 MB: $BIG"

if command -v gitleaks >/dev/null; then
  gitleaks dir . --no-banner --redact >/dev/null 2>&1 || bad "gitleaks reported findings (run: gitleaks dir $OUT)"
else
  echo "note: gitleaks not installed, secret scan skipped"
fi

# Fresh history: one commit, local only.
git init -q -b main
git add -A
git -c user.name="${EXPORT_GIT_NAME:-fleetly}" -c user.email="${EXPORT_GIT_EMAIL:-noreply@users.noreply.github.com}" \
  commit -q -m "Initial commit"

echo "Export: $OUT ($(git ls-files | wc -l | tr -d ' ') files, 1 commit, not pushed)"
[ $FAIL = 0 ] && echo "Leak checks: PASS" || { echo "Leak checks: FAIL"; exit 1; }
echo "To publish (owner only): cd $OUT && git remote add origin git@github.com:cr0hn/fleetly.git && git push -u origin main"
