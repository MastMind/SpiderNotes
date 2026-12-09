#!/usr/bin/env bash
# 0.5.10 (P3): verify that every place that carries the app version agrees.
#
# The version is duplicated across the workspace manifest, the frontend
# package, the Tauri config, and every spidernotes-* entry in the lock file.
# A drift means a stale artifact (a crate or the Android APK built at the
# wrong version), so any mismatch is a hard error.
#
# When run in CI on a tag (GITHUB_REF_NAME set, "vX.Y.Z"), the versions are
# also required to match the tag name.
#
# Exit 0 when everything agrees, 1 (with a clear message) otherwise.
set -euo pipefail

cd "$(dirname "$0")/.."

# --- collect the versions -------------------------------------------------

# the version under [workspace.package] (NOT any other "version =" line)
workspace_version=$(awk '
  /^\[workspace\.package\]/{inp=1; next}
  /^\[/{inp=0}
  inp && /^version[[:space:]]*=/{
    line=$0
    sub(/^version[[:space:]]*=[[:space:]]*/, "", line)
    gsub(/"/, "", line)
    print line
    exit
  }
' Cargo.toml)

package_version=$(grep -m1 '"version"' app/package.json \
  | sed -E 's/.*"version"[[:space:]]*:[[:space:]]*"([^"]+)".*/\1/')

tauri_version=$(grep -m1 '"version"' app/src-tauri/tauri.conf.json \
  | sed -E 's/.*"version"[[:space:]]*:[[:space:]]*"([^"]+)".*/\1/')

# every spidernotes-* entry in the lock file (deduped, one per line)
mapfile -t lock_versions < <(
  grep -A1 '^name = "spidernotes-' Cargo.lock \
    | grep '^version = ' \
    | sed -E 's/^version = "([^"]+)".*/\1/' \
    | sort -u
)

# --- sanity: we must have actually extracted values -----------------------
fail=0
for v in "$workspace_version" "$package_version" "$tauri_version"; do
  if [ -z "$v" ]; then
    echo "::error::check-version: could not extract a version (got empty)" >&2
    fail=1
  fi
done
if [ "${#lock_versions[@]}" -eq 0 ]; then
  echo "::error::check-version: no spidernotes-* entries found in Cargo.lock" >&2
  fail=1
fi
if [ "$fail" -ne 0 ]; then
  exit 1
fi

# --- every version must agree ---------------------------------------------
reference="$workspace_version"
mismatch=0

check() {
  local label="$1" value="$2"
  if [ "$value" != "$reference" ]; then
    echo "::error::check-version: ${label} is ${value}, expected ${reference}" >&2
    mismatch=1
  else
    echo "  ${label}: ${value}"
  fi
}

echo "check-version: reference (workspace Cargo.toml) = ${reference}"
check "workspace Cargo.toml" "$workspace_version"
check "app/package.json" "$package_version"
check "app/src-tauri/tauri.conf.json" "$tauri_version"
for v in "${lock_versions[@]}"; do
  check "Cargo.lock (spidernotes-*)" "$v"
done

# --- on a tag, the version must equal the tag -----------------------------
if [ -n "${GITHUB_REF_NAME:-}" ] && [[ "$GITHUB_REF_NAME" == v* ]]; then
  tag_version="${GITHUB_REF_NAME#v}"
  if [ "$tag_version" != "$reference" ]; then
    echo "::error::check-version: tag is ${GITHUB_REF_NAME}, expected v${reference}" >&2
    mismatch=1
  else
    echo "  tag (${GITHUB_REF_NAME}): ${tag_version}"
  fi
fi

if [ "$mismatch" -ne 0 ]; then
  echo "::error::check-version: VERSION MISMATCH - update all locations to the same value (see above)." >&2
  exit 1
fi

echo "check-version: OK - all versions agree at ${reference}"
