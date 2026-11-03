#!/bin/bash
# Prepare and launch ForkiCards in an iOS Simulator.
# Usage:
#   scripts/run-ios-simulator.sh
#   scripts/run-ios-simulator.sh "iPhone 17 Pro"
#   scripts/run-ios-simulator.sh --list

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "${ROOT}"

if [[ "${1:-}" == "--list" ]]; then
  exec xcrun simctl list devices available
fi

if ! command -v xcodebuild >/dev/null 2>&1; then
  echo "Xcode is required. Install it and select it with xcode-select." >&2
  exit 1
fi

if [[ ! -d node_modules ]]; then
  npm install
fi

(
  cd ios
  if ! bundle check >/dev/null 2>&1; then
    bundle install
  fi
  bundle exec pod install
)

if [[ $# -gt 0 ]]; then
  exec npm run ios -- --simulator "$1"
fi

# React Native may otherwise prefer a connected physical iPhone, which requires
# a signing profile. Select a booted iPhone Simulator, or the first available
# iPhone Simulator when none is currently booted.
SIMULATOR_UDID="$(xcrun simctl list devices available --json | python3 -c '
import json, sys
devices = [
    device
    for runtime in json.load(sys.stdin).get("devices", {}).values()
    for device in runtime
    if device.get("isAvailable") and device.get("name", "").startswith("iPhone")
]
selected = next((device for device in devices if device.get("state") == "Booted"), None)
selected = selected or next(iter(devices), None)
print(selected.get("udid", "") if selected else "")
')"

if [[ -z "${SIMULATOR_UDID}" ]]; then
  echo "No available iPhone Simulator was found. Install an iOS runtime in Xcode." >&2
  exit 1
fi

exec npm run ios -- --udid "${SIMULATOR_UDID}"
