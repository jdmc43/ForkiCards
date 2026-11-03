# iOS release process

ForkiCards is distributed as an unsigned IPA through its AltStore source.
AltStore signs it for each installer. Keep the bundle ID
`com.forkicards.mobile.dev` stable so upgrades preserve the existing collection.

## Release gates

```sh
npm run typecheck
npm run lint -- --quiet
npm test -- --runInBand
cargo test --manifest-path rust/anki-core/Cargo.toml
cargo test --manifest-path rust/anki-core/Cargo.toml \
  native_v2_fresh_pull_updates_scheduling_and_tombstones -- --ignored
```

The ignored test requires the isolated local v2 server on `localhost:8081`. It
creates a unique user and verifies fresh restore, existing-note updates,
collection-relative scheduling, media upload/download/replacement, outgoing
Mobile deletions, incoming tombstones, and deletion conflict approval.

## Build the device app

```sh
rm -rf /tmp/ForkiCardsReleaseDerived
cd ios
xcodebuild \
  -workspace ForkiCards.xcworkspace \
  -scheme ForkiCards \
  -configuration Release \
  -sdk iphoneos \
  -destination 'generic/platform=iOS' \
  -derivedDataPath /tmp/ForkiCardsReleaseDerived \
  CODE_SIGNING_ALLOWED=NO \
  build
```

Package `Build/Products/Release-iphoneos/ForkiCards.app` under a top-level
`Payload/` directory in `dist/ios-altstore/ForkiCards.ipa`. Update the version,
size, SHA-256, date, and release notes in `dist/ios-altstore/source.json`.
Preserve older IPA filenames referenced by historical version entries and keep
`developerName` set to `ForkiCards contributors`.

Attach the IPA to the matching GitHub release and update
`dist/ios-altstore/source.json` with the release URL and checksum.
