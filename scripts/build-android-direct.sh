#!/usr/bin/env bash
# Build signed, architecture-specific APKs for GitHub/Obtainium distribution.
# SPDX-License-Identifier: AGPL-3.0-or-later
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
ANDROID_DIR="$ROOT/android"
KEYCHAIN_SERVICE="com.forkicards.mobile.direct.signing"
DEFAULT_KEYSTORE="$HOME/Library/Application Support/ForkiCards/signing/forkicards-direct.p12"
EXPECTED_CERT_SHA256="f7cca2aaf28eb372e35fb797e0e7a481ff90137afbc9d37a54a04bf681430583"
ABIS="${FORKICARDS_DIRECT_ABIS:-armeabi-v7a,arm64-v8a,x86,x86_64}"
ARTIFACT_DIR="$ROOT/dist/android"

export FORKICARDS_DIRECT_KEYSTORE="${FORKICARDS_DIRECT_KEYSTORE:-$DEFAULT_KEYSTORE}"
# Keep the historical key alias: changing app/package names does not create a
# new signing identity, and existing direct builds must retain the same key.
export FORKICARDS_DIRECT_KEY_ALIAS="${FORKICARDS_DIRECT_KEY_ALIAS:-kelma-direct}"
if [[ -z "${FORKICARDS_DIRECT_STORE_PASSWORD:-}" ]] && [[ "$(uname -s)" == "Darwin" ]]; then
  FORKICARDS_DIRECT_STORE_PASSWORD="$(
    security find-generic-password -a "$USER" -s "$KEYCHAIN_SERVICE" -w
  )"
  export FORKICARDS_DIRECT_STORE_PASSWORD
fi
export FORKICARDS_DIRECT_KEY_PASSWORD="${FORKICARDS_DIRECT_KEY_PASSWORD:-${FORKICARDS_DIRECT_STORE_PASSWORD:-}}"
trap 'unset FORKICARDS_DIRECT_STORE_PASSWORD FORKICARDS_DIRECT_KEY_PASSWORD' EXIT

if [[ ! -f "$FORKICARDS_DIRECT_KEYSTORE" ]]; then
  echo "ForkiCards Direct keystore not found: $FORKICARDS_DIRECT_KEYSTORE" >&2
  exit 1
fi
if [[ -z "${FORKICARDS_DIRECT_STORE_PASSWORD:-}" ]]; then
  echo "Set FORKICARDS_DIRECT_STORE_PASSWORD or add it to macOS Keychain service $KEYCHAIN_SERVICE." >&2
  exit 1
fi

SDK="${ANDROID_HOME:-${ANDROID_SDK_ROOT:-$HOME/Library/Android/sdk}}"
APKSIGNER="${APKSIGNER:-$SDK/build-tools/36.0.0/apksigner}"
if [[ ! -x "$APKSIGNER" ]]; then
  echo "apksigner not found: $APKSIGNER" >&2
  exit 1
fi

rm -rf "$ANDROID_DIR/app/build/outputs/apk/release"
(
  cd "$ANDROID_DIR"
  ./gradlew --no-daemon assembleRelease \
    -PforkiCardsDirect=true \
    "-PreactNativeArchitectures=$ABIS"
)

VERSION="$(node -p "require('$ROOT/package.json').version")"
mkdir -p "$ARTIFACT_DIR"
rm -f "$ARTIFACT_DIR"/*.apk "$ARTIFACT_DIR"/*.sha256

shopt -s nullglob
outputs=("$ANDROID_DIR"/app/build/outputs/apk/release/app-*-release.apk)
if [[ ${#outputs[@]} -eq 0 ]]; then
  echo "No signed architecture APKs were produced." >&2
  exit 1
fi

for source_apk in "${outputs[@]}"; do
  output_name="$(basename "$source_apk")"
  abi="${output_name#app-}"
  abi="${abi%-release.apk}"
  destination="$ARTIFACT_DIR/ForkiCards-Direct-$VERSION-$abi.apk"
  cp "$source_apk" "$destination"

  signer_output="$($APKSIGNER verify --verbose --print-certs "$destination")"
  actual_cert="$(
    printf '%s\n' "$signer_output" |
      awk -F': ' '/Signer #1 certificate SHA-256 digest:/{print tolower($2); exit}'
  )"
  if [[ "$actual_cert" != "$EXPECTED_CERT_SHA256" ]]; then
    echo "Unexpected signing certificate for $destination: $actual_cert" >&2
    exit 1
  fi

  (
    cd "$ARTIFACT_DIR"
    shasum -a 256 "$(basename "$destination")" > "$(basename "$destination").sha256"
  )
  echo "Verified: $destination"
done
