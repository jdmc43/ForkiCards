# TODO: synchronize KelmaSync schedule resets in ForkiCards

## Goal

Make ForkiCards' Reset/Forget Card operation round-trip through KelmaSync v2 and match Anki semantics:

- The card becomes New on every client.
- Existing review history remains immutable and synchronized.
- FSRS replay ignores reviews at or below the synchronized cutoff.
- A later review starts fresh scheduling after that cutoff.
- Reset state is independent from card structure, ordinary scheduling payloads, and suspension.

Read `docs/TODO_STUDY_STATE_SYNC.md` first because both features modify the same card reconciliation pipeline. Preserve and integrate its partial work rather than replacing it.

## Server contract

Card manifests and full card records expose:

```json
{
  "schedule_reset_through_review_id": 1735690200000,
  "schedule_reset_modified_at": "2026-07-14T11:00:00Z",
  "schedule_reset_client_modified_at": "2026-07-14T10:59:59Z"
}
```

Card PUT and batch-push records accept optional:

```json
{
  "schedule_reset_through_review_id": 1735690200000,
  "schedule_reset_client_modified_at": "2026-07-14T10:59:59Z"
}
```

The cutoff is monotonic. Omitting it preserves the current server value. Sending an older or equal cutoff cannot undo a newer reset.

Reviews at or below the cutoff remain on the server but do not participate in scheduling projection. If no later qualifying review exists, server scheduling is projected as New (`type=0`, `queue=0`, zero counts).

## Required ForkiCards behavior

### 1. Persist a per-logical-card reset baseline

Extend ForkiCards' `.kelma-v2-state.json` state with a map keyed by `<note_guid>:<ord>`:

```json
{
  "cardScheduleResets": {
    "note-guid:0": {
      "throughReviewId": 1735690200000,
      "modifiedAt": "2026-07-14T11:00:00Z"
    }
  }
}
```

Populate it from the final post-sync server manifest. Preserve it in every state-file rewrite, including pending-delete rewrites.

The baseline is necessary because an Anki card can have post-reset reviews and no longer look New, while the synchronized cutoff must still be retained.

### 2. Detect a local reset

For each local card, obtain the maximum qualifying review id for that card (`ease` 1 through 4). A card represents a new local reset when:

- Its Anki scheduling state is New (`type == 0` and `queue == 0`).
- Its maximum qualifying review id is greater than the saved reset baseline.

The effective local cutoff is the greater of:

- The saved baseline cutoff.
- The inferred cutoff from a currently New card.

Do not infer reset from buried or suspended queues.

### 3. Reconcile reset independently

During the card manifest pass, compare effective local and server cutoffs independently from:

- Card checksum/structure.
- Scheduling ownership mode (`local_anki` vs `server_fsrs`).
- `study_state` suspension.

Rules:

- Local cutoff greater than server cutoff: push the local reset.
- Server cutoff greater than local cutoff: pull and apply the server reset.
- Equal cutoff: no reset action.

A reset-only difference must still cause the full card record to be batch-pulled, but applying it must not accidentally overwrite independently newer structure or study state.

### 4. Push through the existing card batch pipeline

When local reset wins, include:

```json
{
  "schedule_reset_through_review_id": 1735690200000,
  "schedule_reset_client_modified_at": "<card modification time>"
}
```

Merge these fields with any simultaneous `study_state` or card-content upload. Do not let one independent card update overwrite another while constructing the batch payload.

### 5. Apply through rslib

Use ForkiCards' pinned rslib Schedule Cards as New/Forget operation rather than directly manufacturing queue fields. The operation should reset counts and restore an appropriate new-card position, while preserving revlog rows.

Apply in this order when a pulled card includes multiple components:

1. Structural changes.
2. Schedule reset, if selected.
3. Server scheduling, if selected, so post-reset projected reviews are restored.
4. Study state, so a simultaneously suspended reset card ends suspended.

After applying a KelmaSync pull, stamp USN/modification state consistently with the existing pull policy so it does not loop back as an unrelated local edit. If ForkiCards also publishes to AnkiWeb, explicitly mark the reset-applied card for that publication step.

### 6. Keep review IDs after the cutoff

When creating or assigning a new local review id after reset, ensure it is strictly greater than the maximum synchronized reset cutoff. An immediate review in the same millisecond must not receive an id equal to the cutoff, or the server will correctly filter it out.

### 7. Save authoritative post-sync state

After push/pull completion, refresh the server manifest and save each logical card's authoritative:

- `schedule_reset_through_review_id`
- `schedule_reset_modified_at`

Do not derive the saved baseline solely from current Anki queue state.

## Tests

Add deterministic Rust tests covering:

1. A reviewed card reset locally emits the maximum qualifying review id as its cutoff.
2. Existing revlog rows are retained.
3. A server-newer cutoff applies Schedule as New in both scheduling modes.
4. A local-newer cutoff is pushed independently from scheduling and suspension.
5. Equal cutoffs do not loop.
6. Post-reset reviewed cards retain their saved cutoff even though they are no longer New.
7. Suspended and buried cards are not mistaken for reset cards.
8. A reset plus suspension applies in the correct order and ends suspended.
9. The next local review id is strictly greater than the reset cutoff.
10. State-file loading remains backward compatible when `cardScheduleResets` is absent.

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

Then test a real round trip:

1. Review a card in ForkiCards.
2. Reset it in ForkiCards and sync.
3. Verify the server retains review rows but reports a positive reset cutoff and New scheduling.
4. Sync Kotlin and Anki; verify both become New.
5. Review it in another client and sync back; verify ForkiCards schedules only from the post-reset review.
