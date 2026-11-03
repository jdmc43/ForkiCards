# ForkiCards

<p align="center">
  <a href="https://github.com/bluelife8/ForkiCards">
    <img src="dist/ios-altstore/icon.png" width="160" alt="ForkiCards logo">
  </a>
</p>

<p align="center">
    A Free and Open Source Anki Fork with Dual iOS and Android Support
</p>

<p align="center">
  <a href="https://github.com/bluelife8/ForkiCards/actions/workflows/ci.yml"><img alt="Build status" src="https://img.shields.io/github/actions/workflow/status/bluelife8/ForkiCards/ci.yml?branch=main&style=flat-square&label=build"></a>
  <a href="LICENSE"><img alt="GNU AGPL 3.0 or later" src="https://img.shields.io/badge/license-AGPL--3.0--or--later-blue?style=flat-square"></a>
  <img alt="React Native" src="https://img.shields.io/badge/React_Native-20232A?style=flat-square&logo=react&logoColor=61DAFB">
  <img alt="Rust" src="https://img.shields.io/badge/Rust-000000?style=flat-square&logo=rust&logoColor=white">
</p>

<p align="center">
  <a href="https://github.com/bluelife8/ForkiCards"><strong>Source code</strong></a>
  ·
  <a href="https://github.com/bluelife8/ForkiCards/issues">Issue tracker</a>
</p>


ForkiCards is an [Android](https://www.android.com/) and [iOS](https://www.apple.com/ios/) flashcard app based on [Anki](https://apps.ankiweb.net/)'s [AGPL-3.0-licensed](LICENSE) [Rust core](https://github.com/bluelife8/anki). It provides the shared mobile interface with new [React Native](https://reactnative.dev/) code. Essentially, it is an Anki desktop fork for your phone.

ForkiCards was originally developed to serve as the mobile card review workhorse for [Kelma Immersion](https://kelma.tech/). As such, it supports both the [AnkiWeb](https://ankiweb.net/) and [KelmaSync](https://github.com/bluelife8/kelma-sync) sync server protocols. Due to licensing issues, ForkiCards is unlikely to be able to go on the [App Store](https://www.apple.com/app-store/), so [Kelma Review](https://github.com/bluelife8/kelma-review) was created in its place, which is a completely clean-room flashcard app with a new core, scheduler, and with no support for the AnkiWeb sync server protocol. [Sideloading instructions](https://kelma.tech/downloads) are available for supported builds, while [AltStore](https://altstore.io/) is the supported way to use this app on your iOS device.

ForkiCards is a conservative mobile app available for use with Kelma Immersion as it should provide the exact same behavior as Anki on your phone while supporting KelmaSync. Its desktop sibling is the [Kelma plugin for Anki Desktop](https://github.com/bluelife8/kelma-anki-plugin), which adds KelmaSync support to desktop Anki, allowing Kelma Immersion users to perform their reviews in their Anki client.

## Screenshots

<table>
  <tr>
    <td align="center"><img src="docs/screenshots/ios/decks.png" width="220" alt="ForkiCards deck list on iOS"><br><sub>Decks</sub></td>
    <td align="center"><img src="docs/screenshots/ios/reviewer.png" width="220" alt="ForkiCards reviewer on iOS"><br><sub>Reviewer</sub></td>
    <td align="center"><img src="docs/screenshots/ios/statistics.png" width="220" alt="ForkiCards statistics on iOS"><br><sub>Statistics</sub></td>
    <td align="center"><img src="docs/screenshots/ios/settings.png" width="220" alt="ForkiCards settings on iOS"><br><sub>Settings</sub></td>
  </tr>
</table>

## Highlights

- React Native app for Android and iOS.
- Shared Rust core in `rust/anki-core`, linked as a JNI library on Android and a static library on iOS.
- Real Anki collection behavior: deck tree, browser rows, reviewer, note editor, card options, stats, APKG import/export, and media playback all go through rslib-backed operations.
- KelmaSync v2 sync for notes, cards, decks, notetypes, media, tombstones, complete review history, and daily study counters.
- Scheduling source is user-selectable:
  - **Server FSRS** applies server-computed FSRS projections after sync.
  - **Local Anki** keeps this device's Anki/rslib schedule while still syncing content and review history.
- Blue ForkiCards app theme and blue star icon. The old gold palette remains available in code as a selectable color set.

## Architecture

TypeScript does not reimplement study behavior. The UI calls coarse JSON operations in `src/core/AnkiCore.ts`, which dispatch to `rust/anki-core` and Anki rslib.

| UI operation | Backend behavior |
| --- | --- |
| `openProfile` | Opens/creates the local Anki collection. |
| `deckTree` / `deckOverview` / `browseDeck` | Reads decks and browser rows from rslib. |
| `nextCard` | Pulls queued cards and renders question/answer through rslib. |
| `answerCard` | Answers with rslib scheduling states. |
| `syncCollection` | KelmaSync v2 manifest/batch sync. |
| `syncMedia` | Scoped concurrent media transfer. |
| `getSchedulingMode` / `setSchedulingMode` | Persists Server FSRS vs Local Anki preference in the collection config table. |

Both platforms build against the pinned Anki source in `vendor/anki`.

## Sync

ForkiCards points at the production KelmaSync v2 REST service by default:

```text
https://sync2.kelma.tech
```

Sync is checksum-driven and logical-card-id aware. It compares server and local manifests, transfers changed rows in batches, applies safe tombstones, shifts collection-relative day due values when server scheduling is enabled, uploads local review facts, and synchronizes referenced media. Tied conflicts and deletion-vs-local-edit cases require an explicit user choice.

Server FSRS scheduling is projection-based: the server derives compatibility card scheduling from immutable review history. Local Anki mode ignores projection-only card updates and preserves the local rslib schedule.

## Install

### Android

The default unsigned build uses application ID `com.forkicards.mobile`. The signed GitHub/Obtainium build uses `com.forkicards.mobile.direct`, so both variants can coexist.

For direct installation, download the architecture-appropriate APK from:

```text
https://github.com/bluelife8/ForkiCards/releases/latest
```

For Obtainium, add this repository URL:

```text
https://github.com/bluelife8/ForkiCards
```

### iOS

ForkiCards provides its own AltStore source and uses bundle ID `com.forkicards.mobile.dev`.

## Development

Requirements:

- Node.js 22.11+
- Rust via `rustup`
- Android Studio/JDK and Android SDK/NDK for Android builds
- Xcode and CocoaPods for iOS builds

```sh
git submodule update --init --recursive
npm install
npm run typecheck
npm test -- --runInBand
npm run rust:test
```

Run on Android:

```sh
npm run android:doctor
npm run android:device
```

Build APKs:

```sh
npm run android:apk:debug     # debug APK
npm run android:apk:release   # unsigned source release APK
npm run android:apk:direct    # signed direct APKs, maintainer only
```

Run on iOS (the script installs missing Ruby/Node dependencies, updates pods, and launches the simulator):

```sh
scripts/run-ios-simulator.sh
scripts/run-ios-simulator.sh "iPhone 16 Pro" # optional device name
scripts/run-ios-simulator.sh --list           # available simulators
```

Release procedures are documented in:

- [`docs/android-release.md`](./docs/android-release.md)
- [`docs/ios-release.md`](./docs/ios-release.md)

## Source baselines

- AnkiDroid UX reference: <https://github.com/ankidroid/Anki-Android>
- Pinned Anki/rslib fork: [`vendor/anki`](./vendor/anki) at the checked-in submodule commit

The pinned Anki submodule is compiled from source as part of native builds; no sibling checkout is needed at runtime.

## Licensing

ForkiCards is licensed under AGPL-3.0-or-later. Anki's Rust backend is AGPL-compatible; third-party components retain their original licenses. See [`COPYING`](./COPYING) and [`docs/THIRD_PARTY_NOTICES.md`](./docs/THIRD_PARTY_NOTICES.md).
