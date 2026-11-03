# TODO: KelmaSync v2 card study-state support

## Goal

Update ForkiCards to synchronize KelmaSync v2's independent card study state:

- Kelma `active` ↔ normal Anki card
- Kelma `suspended` ↔ Anki `queue == -1`
- Do not treat buried queues `-2` or `-3` as suspension
- Scheduling projections must not overwrite suspension

## Repository and architecture

ForkiCards is an AGPL React Native app backed by Anki's Rust `rslib`. KelmaSync logic is primarily in:

```text
rust/anki-core/src/session.rs
```

The existing rslib-backed card actions `suspend_card()` and `unsuspend_card()` show the APIs to use when applying synchronized state.

## Partial work already present

The working tree contains an incomplete edit to:

```text
rust/anki-core/src/session.rs
```

### Local card state

`LocalV2Card` now has:

```rust
study_state: String
```

### Persisted state baseline

`V2SyncState` now has:

```rust
study_states: HashMap<String, (String, String)>
```

The key is the logical card identity `<note_guid>:<ord>`. The tuple stores `(study_state, server_modified_timestamp)`.

This baseline is necessary because an ordinary Anki review modifies the card's `mod` timestamp even when suspension did not change. Without it, a review could be misinterpreted as a newer unsuspension.

### State-file changes

`load_v2_sync_state()` reads:

```json
{
  "cardStudyStates": {
    "note-guid:0": {
      "state": "suspended",
      "modifiedAt": "2026-07-14T11:00:00Z"
    }
  }
}
```

`save_v2_sync_state()` and `save_existing_v2_sync_state()` write state-file version 2 and preserve these snapshots. The final server manifest's `study_state_modified_at` is authoritative, with `modified_at` as a compatibility fallback.

## Current incomplete state

The code has not been compiled since the partial edit. Expected compile errors include:

1. `v2_card_study_state()` is referenced but not defined.
2. The existing `LocalV2Card` constructor does not initialize `study_state`.

Do not commit the current patch as complete.

## Remaining implementation

### 1. Add state conversion helpers

Add helpers equivalent to:

```rust
fn v2_card_study_state(card: &Value) -> &'static str {
    if card.get("study_state").and_then(Value::as_str) == Some("suspended") {
        "suspended"
    } else {
        "active"
    }
}

fn local_card_study_state(queue: i64) -> &'static str {
    if queue == -1 {
        "suspended"
    } else {
        "active"
    }
}
```

Only `queue == -1` represents durable suspension.

### 2. Include queue in the local card scan

The local-card query near the beginning of `v2_sync_collection()` currently selects:

```sql
n.guid, c.ord, d.name, c.mod, c.usn
```

Add `c.queue`, then initialize `LocalV2Card.study_state` using `local_card_study_state(queue)`.

### 3. Reconcile content and study state independently

The manifest loop currently decides whether to pull an entire card from structural/scheduling differences. Replace this with independent decisions, for example:

```rust
server_card_content_keys: HashSet<String>
server_card_study_state_keys: HashSet<String>
```

Pull the full card record when either component needs applying, but only apply each selected component.

For study-state comparison:

- Compare local state with server `study_state`.
- If local state matches its persisted baseline, use the baseline timestamp instead of `c.mod`.
- If local state differs from the baseline, treat it as a local suspend/unsuspend action and use the card's current modification timestamp.
- Compare against server `study_state_modified_at`, the trusted server receipt timestamp.
- Respect the existing `conflictPolicy` for ambiguous concurrent state edits.
- If local state has not changed from its baseline, a differing server state should be pulled without letting an unrelated local review timestamp override it.

For a card absent locally, select both its content and study state for application.

### 4. Apply content and study state independently

In the pulled-card loop:

- Apply deck/scheduling only for keys selected for content.
- Apply study state only for keys selected for study state.
- In server-FSRS mode, apply scheduling first and study state afterward.

Use rslib APIs already used by `suspend_card()` and `unsuspend_card()`:

```rust
col.bury_or_suspend_cards(
    &[CardId(cid)],
    anki_proto::scheduler::bury_or_suspend_cards_request::Mode::Suspend,
)?;
```

Before unsuspending, query the current queue and call:

```rust
col.unbury_or_unsuspend_cards(&[CardId(cid)])?;
```

only when the current queue is exactly `-1`. Never call it for `-2` or `-3`, because that would unbury cards.

Be deliberate about `mod` and `usn` after rslib operations:

- A remote state application must not become a fresh local state action.
- A state-only pull should preserve unrelated pending local content/scheduling when possible.
- The state baseline should be updated from the final server manifest.

### 5. Add study state to outgoing card payloads

Card payloads currently contain scheduling but no study state. Add optional fields:

```json
{
  "study_state": "active" | "suspended",
  "study_state_client_modified_at": "<card mod timestamp>"
}
```

Include them only when:

- No baseline exists for the logical card, or
- Current local state differs from the baseline

Do not send `active` on every ordinary review. That would continually modify server state timestamps and could undo suspension from another client.

The current pending-card query only selects `c.usn = -1`. Ensure cards are considered when either:

```text
c.usn == -1
OR current study state differs from its baseline
```

This catches suspend/unsuspend changes imported through another Anki-compatible path even if their USN is not `-1`.

### 6. Complete synchronization accounting

- State-only pulls must count as applied changes.
- State-only pushes may use the existing card batch pipeline.
- Fetch the final server manifest after a state push so the state file records authoritative `study_state_modified_at` values.
- Preserve compatibility with older manifests by defaulting missing or invalid state to `active`.

## Required tests

Add deterministic Rust tests for:

- `queue == -1` maps to `suspended`.
- `queue == -2` and `queue == -3` map to `active`.
- `cardStudyStates` persists and reloads correctly.
- An ordinary review does not emit a state update when state matches its baseline.
- Local suspension emits `study_state: suspended`.
- Local unsuspension emits `study_state: active`.
- Remote suspension applies in `local_anki` mode even though scheduling is ignored.
- Remote unsuspension only affects `queue == -1`.
- Server-FSRS scheduling application cannot overwrite suspension.
- State timestamps are reconciled independently from card content/scheduling timestamps.

Use focused helper tests where full network integration is impractical. Do not copy implementation code from other repositories.

## Validation

Run:

```bash
cd /Users/voss/projects/ForkiCards
cargo fmt --manifest-path rust/anki-core/Cargo.toml
cargo test --manifest-path rust/anki-core/Cargo.toml
npm run typecheck
npm test -- --runInBand
git diff --check
```

If practical, also perform a live round trip:

1. Suspend in ForkiCards and sync.
2. Confirm KelmaSync reports `study_state: suspended`.
3. Confirm the Kotlin client and Anki plugin receive suspension.
4. Unsuspend in another client and sync back to ForkiCards.
5. Confirm buried cards remain buried and are never mapped to suspension.
6. Run an FSRS projection and verify the card remains suspended.

## KelmaSync v2 contract

Server card manifests and records now expose:

```json
{
  "study_state": "active",
  "study_state_modified_at": "...",
  "study_state_client_modified_at": "..."
}
```

Card PUT and batch-push payloads accept optional:

```json
{
  "study_state": "suspended",
  "study_state_client_modified_at": "..."
}
```

Omitting these fields preserves the server's existing state, so old ForkiCards builds remain structurally compatible but cannot synchronize suspension. Server scheduling projections never modify `study_state`.
