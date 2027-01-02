#!/usr/bin/env bash
set -euo pipefail

version=$1
commit=$2
shift 2

for name in "$@"; do
  image="docker.io/franshub/$name:$version"
  if ! out=$(docker buildx imagetools inspect "$image" --format '{{json .Image}}' 2>&1); then
    if grep -qi 'not found' <<< "$out"; then
      continue
    fi
    echo "::error::reading $image failed: $out"
    exit 1
  fi
  if ! grep -qF "\"org.opencontainers.image.revision\":\"$commit\"" <<< "$(tr -d ' \n' <<< "$out")"; then
    echo "::error::$image is already published from another commit; release a new version"
    exit 1
  fi
  echo "$image was published from this commit; continuing the release"
done
