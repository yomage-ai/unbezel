#!/usr/bin/env bash
# Pin Robolectric 4.14.1's instrumented SDKs (default, API 34 and API 35).
set -euo pipefail
dest="${ROBOLECTRIC_SDK_DIR:?set ROBOLECTRIC_SDK_DIR}"
mkdir -p "$dest"
tmp="$(mktemp "$dest/sdk.XXXXXX")"
trap 'rm -f "$tmp"' EXIT
while read -r digest file; do
  if [[ -f "$dest/$file" ]] && (cd "$dest" && echo "$digest  $file" | shasum -a 512 -c -); then
    continue
  fi
  version="${file#android-all-instrumented-}"
  url="org/robolectric/android-all-instrumented/${version%.jar}/$file"
  echo "Fetching $file"
  fetched=false
  for host in repo.maven.apache.org/maven2 maven-central.storage-download.googleapis.com/maven2; do
    if curl -fsSL --connect-timeout 15 --max-time 180 --retry 2 --retry-connrefused \
        "https://$host/$url" -o "$tmp"; then
      fetched=true
      break
    fi
  done
  if [[ "$fetched" != true ]]; then
    echo "::error::Robolectric SDK download failed for $file" >&2
    exit 1
  fi
  echo "$digest  $tmp" | shasum -a 512 -c -
  mv "$tmp" "$dest/$file"
done < "$(dirname "$0")/robolectric.sha512"
