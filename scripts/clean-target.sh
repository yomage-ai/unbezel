#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd -P)"
cd "${REPO_ROOT}"

DAYS="${UNBEZEL_CLEAN_DAYS:-3}"
CLEAN_CROSS=0
CLEAN_ALL=0
DRY_RUN=0
TARGET_DIR="${CARGO_TARGET_DIR:-target}"

usage() {
  cat <<'EOF'
Usage: scripts/clean-target.sh [OPTIONS]

Prune stale Rust build caches under Cargo's target directory to prevent unbounded
growth (supports both Cargo 1.100+ build/<crate>/<hash> and classic deps/ layouts).

Options:
  --days N          Remove stale hash/incremental entries older than N days (default: 3)
  --cross           Also remove non-host cross-compilation targets (iOS/Android/Windows)
  --all             Run `cargo clean` on the entire target directory
  --target-dir DIR  Target directory to clean (default: $CARGO_TARGET_DIR or target)
  --dry-run, -n     Show what would be removed without deleting anything
  -h, --help        Show this help message
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --days)
      [[ $# -ge 2 ]] || { echo "error: --days requires a value" >&2; exit 1; }
      DAYS="$2"
      shift 2
      ;;
    --cross)
      CLEAN_CROSS=1
      shift
      ;;
    --all)
      CLEAN_ALL=1
      shift
      ;;
    --target-dir)
      [[ $# -ge 2 ]] || { echo "error: --target-dir requires a value" >&2; exit 1; }
      TARGET_DIR="$2"
      shift 2
      ;;
    --dry-run|-n)
      DRY_RUN=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "error: unknown option: $1" >&2
      usage >&2
      exit 1
      ;;
  esac
done

if ! [[ "${DAYS}" =~ ^[0-9]+$ ]]; then
  echo "error: --days must be a non-negative integer (got: ${DAYS})" >&2
  exit 1
fi

if [[ ! -d "${TARGET_DIR}" ]]; then
  echo "Target directory '${TARGET_DIR}' does not exist; nothing to clean."
  exit 0
fi

ABS_TARGET="$(cd "${TARGET_DIR}" && pwd -P)"
if [[ -z "${ABS_TARGET}" || "${ABS_TARGET}" == "/" || "${ABS_TARGET}" == "${HOME}" || "${ABS_TARGET}" == "${REPO_ROOT}" ]]; then
  echo "error: refusing to clean unsafe path '${ABS_TARGET}'" >&2
  exit 1
fi

if [[ ! -f "${ABS_TARGET}/CACHEDIR.TAG" && ! -d "${ABS_TARGET}/debug" && ! -d "${ABS_TARGET}/release" ]]; then
  echo "error: '${ABS_TARGET}' does not look like a Cargo target directory (missing CACHEDIR.TAG/debug/release)" >&2
  exit 1
fi

dir_size_kb() {
  if [[ -d "$1" ]]; then
    du -sk "$1" 2>/dev/null | awk '{print $1}'
  else
    echo 0
  fi
}

fmt_kb() {
  awk -v kb="$1" 'BEGIN {
    if (kb >= 1048576) printf "%.2f GiB", kb / 1048576;
    else if (kb >= 1024) printf "%.1f MiB", kb / 1024;
    else printf "%d KiB", kb;
  }'
}

remove_path() {
  local p="$1"
  if [[ "${DRY_RUN}" == "1" ]]; then
    echo "  [dry-run] rm -rf ${p}"
  else
    rm -rf "${p}"
  fi
}

BEFORE_KB="$(dir_size_kb "${ABS_TARGET}")"
echo "Target directory: ${ABS_TARGET} ($(fmt_kb "${BEFORE_KB}"))"

if [[ "${CLEAN_ALL}" == "1" ]]; then
  if [[ "${DRY_RUN}" == "1" ]]; then
    cargo clean --target-dir "${ABS_TARGET}" --dry-run
  else
    cargo clean --target-dir "${ABS_TARGET}"
  fi
  AFTER_KB="$(dir_size_kb "${ABS_TARGET}")"
  SAVED_KB=$(( BEFORE_KB > AFTER_KB ? BEFORE_KB - AFTER_KB : 0 ))
  echo "Done. Size: $(fmt_kb "${BEFORE_KB}") -> $(fmt_kb "${AFTER_KB}") (reclaimed $(fmt_kb "${SAVED_KB}"))."
  exit 0
fi

REMOVED_COUNT=0

prune_profile_dir() {
  local pdir="$1"
  [[ -d "${pdir}" ]] || return 0

  if [[ -d "${pdir}/deps" ]]; then
    # Classic Cargo layout: <profile>/deps, <profile>/.fingerprint, <profile>/build/<crate>-<hash>
    while IFS= read -r -d '' entry; do
      remove_path "${entry}"
      REMOVED_COUNT=$(( REMOVED_COUNT + 1 ))
    done < <(find "${pdir}/deps" -mindepth 1 -maxdepth 1 -mtime "+${DAYS}" -print0 2>/dev/null)

    if [[ -d "${pdir}/.fingerprint" ]]; then
      while IFS= read -r -d '' entry; do
        remove_path "${entry}"
        REMOVED_COUNT=$(( REMOVED_COUNT + 1 ))
      done < <(find "${pdir}/.fingerprint" -mindepth 1 -maxdepth 1 -type d -mtime "+${DAYS}" -print0 2>/dev/null)
    fi

    if [[ -d "${pdir}/build" ]]; then
      while IFS= read -r -d '' entry; do
        remove_path "${entry}"
        REMOVED_COUNT=$(( REMOVED_COUNT + 1 ))
      done < <(find "${pdir}/build" -mindepth 1 -maxdepth 1 -type d -mtime "+${DAYS}" -print0 2>/dev/null)
    fi
  elif [[ -d "${pdir}/build" ]]; then
    # Cargo 1.100+ unified per-crate build layout: <profile>/build/<crate>/<16-hex-hash>
    while IFS= read -r -d '' entry; do
      local base
      base="$(basename "${entry}")"
      if [[ "${base}" =~ ^[0-9a-f]{16}$ ]]; then
        remove_path "${entry}"
        REMOVED_COUNT=$(( REMOVED_COUNT + 1 ))
      fi
    done < <(find "${pdir}/build" -mindepth 2 -maxdepth 2 -type d -mtime "+${DAYS}" -print0 2>/dev/null)

    if [[ "${DRY_RUN}" == "0" ]]; then
      find "${pdir}/build" -mindepth 1 -maxdepth 1 -type d -empty -delete 2>/dev/null || true
    fi
  fi

  # Incremental compilation caches (shared across layouts): <profile>/incremental/<crate-hash>
  if [[ -d "${pdir}/incremental" ]]; then
    while IFS= read -r -d '' entry; do
      remove_path "${entry}"
      REMOVED_COUNT=$(( REMOVED_COUNT + 1 ))
    done < <(find "${pdir}/incremental" -mindepth 1 -maxdepth 1 -type d -mtime "+${DAYS}" -print0 2>/dev/null)
  fi
}

if [[ "${CLEAN_CROSS}" == "1" ]]; then
  HOST_TRIPLE="$(rustc -vV 2>/dev/null | awk '/^host:/{print $2}' || true)"
  echo "Cleaning non-host cross-compilation targets (host: ${HOST_TRIPLE:-unknown})..."
  for triple in \
    aarch64-apple-ios \
    aarch64-apple-ios-sim \
    aarch64-linux-android \
    x86_64-linux-android \
    x86_64-pc-windows-gnu \
    x86_64-pc-windows-msvc \
    aarch64-apple-darwin \
    x86_64-apple-darwin \
    x86_64-unknown-linux-gnu \
    aarch64-unknown-linux-gnu; do
    if [[ -n "${HOST_TRIPLE}" && "${triple}" == "${HOST_TRIPLE}" ]]; then
      continue
    fi
    if [[ -d "${ABS_TARGET}/${triple}" ]]; then
      echo "  Removing cross target: ${triple}"
      remove_path "${ABS_TARGET}/${triple}"
      REMOVED_COUNT=$(( REMOVED_COUNT + 1 ))
    fi
  done
  if [[ -d "${ABS_TARGET}/ios-release" ]]; then
    echo "  Removing ios-release profile directory"
    remove_path "${ABS_TARGET}/ios-release"
    REMOVED_COUNT=$(( REMOVED_COUNT + 1 ))
  fi
fi

echo "Pruning stale build & incremental entries older than ${DAYS} day(s)..."
for prof in debug release ios-release; do
  prune_profile_dir "${ABS_TARGET}/${prof}"
done

# Also prune stale entries inside any remaining <triple>/<profile> directories.
for subdir in "${ABS_TARGET}"/*-*-*; do
  [[ -d "${subdir}" ]] || continue
  for prof in debug release ios-release; do
    prune_profile_dir "${subdir}/${prof}"
  done
done

# Remove stale temporary test directories created under target/.
while IFS= read -r -d '' tmpdir; do
  remove_path "${tmpdir}"
  REMOVED_COUNT=$(( REMOVED_COUNT + 1 ))
done < <(find "${ABS_TARGET}" -mindepth 1 -maxdepth 1 -type d \( -name 'relay-library-check.*' -o -name 'relay-capacity.*' \) -mtime "+${DAYS}" -print0 2>/dev/null)

if [[ "${DRY_RUN}" == "1" ]]; then
  echo "Dry-run complete: ${REMOVED_COUNT} item(s) matched."
else
  AFTER_KB="$(dir_size_kb "${ABS_TARGET}")"
  SAVED_KB=$(( BEFORE_KB > AFTER_KB ? BEFORE_KB - AFTER_KB : 0 ))
  echo "Done: removed ${REMOVED_COUNT} stale item(s). Size: $(fmt_kb "${BEFORE_KB}") -> $(fmt_kb "${AFTER_KB}") (reclaimed $(fmt_kb "${SAVED_KB}"))."
fi
