#!/usr/bin/env bash
#
# Run SQLite's speedtest1 benchmark (`--testset main`) against both the real
# SQLite (C, built from the 3.55.0 amalgamation) and graphitesql's port
# (`examples/speedtest1.rs`), then print a side-by-side table of per-test wall
# times with graphitesql/sqlite ratios (< 1.00 means graphitesql is faster).
#
# Usage:  scripts/speedtest-compare.sh [--size N] [--memdb] [--journal M] [--verify] [--skip N,..]
#
# `--journal M` runs both with `PRAGMA journal_mode=M` (e.g. `--journal wal`).
# `--skip` leaves the listed tests out of the graphitesql run only (shown as
# `skip`); use it for tests that are still too slow to wait for.
#
# Nothing SQLite-derived is committed: the amalgamation is downloaded (and
# SHA3-256-verified) into a cache directory outside the repo, and
# `speedtest1.c` is taken from the git-ignored reference tree
# (`reference/fetch.sh`). Override locations with:
#   GRAPHITESQL_ORACLE_CACHE  cache dir   (default ~/.cache/graphitesql-oracle)
#   SPEEDTEST1_C              path to speedtest1.c
#   CC / CFLAGS               C compiler and flags (default cc, -O2)
#
set -euo pipefail

SIZE=100
EXTRA=()
RSKIP=()
while [ $# -gt 0 ]; do
  case "$1" in
    --size) SIZE="$2"; shift 2 ;;
    --memdb|--verify) EXTRA+=("$1"); shift ;;
    --journal) EXTRA+=(--journal "$2"); shift 2 ;;
    --skip) RSKIP=(--skip "$2"); shift 2 ;;
    -h|--help) sed -n '2,20p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    *) echo "unknown option: $1" >&2; exit 2 ;;
  esac
done

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
CACHE="${GRAPHITESQL_ORACLE_CACHE:-$HOME/.cache/graphitesql-oracle}"
VER=3550000
YEAR=2026
ZIP="sqlite-amalgamation-${VER}.zip"
SHA3="d1ae05ff834bde94ce8d795034d3727ea12fae09711b96703539ba580b824214"
AMALG="${CACHE}/sqlite-amalgamation-${VER}"
BIN="${CACHE}/speedtest1-${VER}"

sha3() {
  if command -v openssl >/dev/null 2>&1; then
    openssl dgst -sha3-256 "$1" | awk '{print $NF}'
  else
    python3 -I -c "import hashlib,sys;print(hashlib.sha3_256(open(sys.argv[1],'rb').read()).hexdigest())" "$1"
  fi
}

# --- locate speedtest1.c (reference tree of this checkout, or of the main
# checkout when running from a git worktree) ---
if [ -z "${SPEEDTEST1_C:-}" ]; then
  common="$(git -C "$ROOT" rev-parse --path-format=absolute --git-common-dir 2>/dev/null || true)"
  for cand in "${ROOT}/reference/sqlite-src-${VER}/test/speedtest1.c" \
              "${common%/.git}/reference/sqlite-src-${VER}/test/speedtest1.c"; do
    if [ -f "$cand" ]; then SPEEDTEST1_C="$cand"; break; fi
  done
fi
if [ -z "${SPEEDTEST1_C:-}" ] || [ ! -f "$SPEEDTEST1_C" ]; then
  echo "speedtest1.c not found: run reference/fetch.sh or set SPEEDTEST1_C" >&2
  exit 1
fi

# --- fetch + verify the amalgamation, build the C speedtest1 (cached) ---
mkdir -p "$CACHE"
if [ ! -f "${AMALG}/sqlite3.c" ]; then
  dl="$(mktemp -d "${CACHE}/dl.XXXXXX")"
  echo "Downloading ${ZIP} ..." >&2
  curl -fsSL --proto '=https' -o "${dl}/${ZIP}" "https://www.sqlite.org/${YEAR}/${ZIP}"
  got="$(sha3 "${dl}/${ZIP}")"
  if [ "$got" != "$SHA3" ]; then
    echo "SHA3-256 mismatch for ${ZIP}: got ${got}" >&2
    rm -rf "$dl"
    exit 1
  fi
  unzip -q -o "${dl}/${ZIP}" -d "$CACHE"
  rm -rf "$dl"
fi
if [ ! -x "$BIN" ] || [ "$SPEEDTEST1_C" -nt "$BIN" ]; then
  echo "Building C speedtest1 ..." >&2
  # shellcheck disable=SC2086
  "${CC:-cc}" ${CFLAGS:--O2} -DSQLITE_OS_KV_OPTIONAL -I"$AMALG" -o "$BIN" \
    "$SPEEDTEST1_C" "${AMALG}/sqlite3.c" -lpthread -lm
fi

# --- build the Rust port ---
echo "Building graphitesql speedtest1 example ..." >&2
(cd "$ROOT" && cargo build --quiet --release --example speedtest1)
TARGET_DIR="${CARGO_TARGET_DIR:-${ROOT}/target}"
RBIN="${TARGET_DIR}/release/examples/speedtest1"

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
echo "Running sqlite3 speedtest1 --size ${SIZE} ..." >&2
"$BIN" --testset main --size "$SIZE" ${EXTRA[@]+"${EXTRA[@]}"} "${work}/c.db" > "${work}/c.out"
echo "Running graphitesql speedtest1 --size ${SIZE} ..." >&2
"$RBIN" --size "$SIZE" ${EXTRA[@]+"${EXTRA[@]}"} ${RSKIP[@]+"${RSKIP[@]}"} "${work}/r.db" > "${work}/r.out"

# --- side-by-side table ---
awk '
  function secs(line,   f, a, n) { f = line; sub(/s$/, "", f); n = split(f, a, " "); return a[n] + 0 }
  FNR == 1 { file++ }
  /^ *[0-9]+ - / {
    num = $1; t = secs($0)
    if (file == 1) {
      order[++cnt] = num; c[num] = t; name = $0
      sub(/^ *[0-9]+ - /, "", name); sub(/\.\.\.+.*$/, "", name); title[num] = name
    } else if ($NF == "skipped") skipped[num] = 1
    else r[num] = t
  }
  /TOTAL/ { if (file == 1) ctot = secs($0); else rtot = secs($0) }
  /^Verification Hash/ { if (file == 1) ch = $3 " " $4; else rh = $3 " " $4 }
  END {
    printf "%4s  %-48s %10s %12s %8s\n", "test", "description", "sqlite(s)", "graphite(s)", "ratio"
    for (i = 1; i <= cnt; i++) {
      k = order[i]
      if (k in skipped) {
        printf "%4s  %-48.48s %10.3f %12s %8s\n", k, title[k], c[k], "skip", "-"
        continue
      }
      if (c[k] > 0) ratio = sprintf("%8.2f", r[k] / c[k])
      else ratio = (r[k] > 0) ? "     inf" : "       -"
      printf "%4s  %-48.48s %10.3f %12.3f %s\n", k, title[k], c[k], r[k], ratio
    }
    printf "      %-48s %10.3f %12.3f %8.2f\n", "TOTAL", ctot, rtot, (ctot > 0 ? rtot / ctot : 0)
    if (ch != "") {
      printf "\nverify hash  sqlite:      %s\n             graphitesql: %s %s\n", ch, rh, (ch == rh ? "(match)" : "(MISMATCH)")
    }
  }
' "${work}/c.out" "${work}/r.out"
