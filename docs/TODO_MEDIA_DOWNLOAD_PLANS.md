# TODO: fast, resumable KelmaSync media download plans

## Goal

Update ForkiCards' KelmaSync v2 media downloader to use the production mass-TAR and bulk-plan APIs:

- For mass pulls, prepare authenticated TAR batches containing at most 128 MiB and 10,000 files through KelmaSync.
- Keep loose media objects canonical; temporary TARs live only on KelmaSync disk, are deleted when a claimed GET completes or disconnects, and expire if never opened.
- Resolve ordinary/non-mass downloads in plans of up to 500 filenames.
- Download all ordinary files through authenticated KelmaSync proxy URLs.
- Never expose R2 URLs or credentials to the client.
- Keep exactly 64 ordinary KelmaSync downloads active when work is available.
- Stream response chunks and show transferred GiB / total GiB progress.
- Verify every response size before publishing it.
- Preserve atomic file installation, retry transient failures, and resume interrupted syncs.
- Keep multi-gigabyte pulls out of process memory and load review media from disk only when needed.
- Retain compatibility with older/self-hosted servers through the existing authenticated endpoint.

The server endpoints, proxy-only media plans, and disconnect-safe prepared-TAR pipeline are deployed in KelmaSync v2 revision `94cea1dfa44d7198a1ae386a9b00ce6244c31559`.

## Existing ForkiCards implementation

Media sync is implemented in:

```text
rust/anki-core/src/session.rs
```

The main function is:

```rust
v2_sync_media_downloads(...)
```

It already provides:

- Background execution through `sync_media_start()` and `sync_media_poll()`.
- An always-refilled Tokio `JoinSet` download pool.
- Three download attempts.
- Atomic installation through `install_v2_media_file()` and `.forki-download` temporary files.
- Per-file progress counters.
- A `downloaded_media` modified-time baseline in `.kelma-v2-state.json`.

Do not replace those properties. Adapt the download half of the function and preserve uploads.

## Server contract

### Prepared mass-download TAR pipeline

```http
POST /v2/media/prepare-tar
Authorization: Bearer <KelmaSync token>
Content-Type: application/json

{
  "filenames": ["one.mp3", "image.png"]
}
```

The request contains 1–10,000 unique account-owned filenames and at most 128 MiB of manifest payload. The response identifies a temporary account-scoped, one-shot job. Download it with `GET /v2/media/prepared-tar/{job_id}`, then acknowledge verified installation with best-effort `DELETE /v2/media/prepared-tar/{job_id}`. KelmaSync atomically claims the job when GET starts and deletes the TAR when that response completes or the connection disconnects, so a second GET for the same job returns 404. A successful GET is an uncompressed POSIX TAR with:

```text
Content-Type: application/x-tar
X-Kelma-Media-Files: <count>
X-Kelma-Media-Bytes: <payload bytes>
```

TAR entry names are zero-based decimal indexes into the request array, not media filenames. Validate both headers, every TAR checksum, index uniqueness/range, regular-file type, exact manifest size, both terminal zero blocks, and complete request coverage. Stage each verified entry immediately so a truncated stream can resume without retransferring completed files on the next attempt. If the preparation endpoint returns 404/405, use the plan path below. Other errors must follow the retry rules.

Use this path only when at least 1,000 files are required, or when at least 128 files total at least 128 MiB. Partition batches at 128 MiB and 10,000 files. Prepare up to five jobs concurrently and begin downloading whichever job becomes ready first, but keep exactly one TAR GET active. Do not await request order, the first batch, all five preparations, or the entire preparation queue before starting that GET. KelmaSync claims and deletes a TAR when its GET completes or disconnects; send DELETE after verification only as a best-effort acknowledgement. On cancellation, best-effort DELETE every prepared job that was never opened; process death is covered by the 10-minute unopened-job expiry. Ordinary incremental sync must continue using authenticated per-file KelmaSync downloads with fixed concurrency 64.

### Plan request

```http
POST /v2/media/download-plan
Authorization: Bearer <KelmaSync token>
Content-Type: application/json

{
  "filenames": ["one.mp3", "image.png"]
}
```

A request must contain 1–500 filenames. The server deduplicates names while preserving first-request order.

### Response

```json
{
  "files": [
    {
      "filename": "one.mp3",
      "url": "/v2/media/one.mp3",
      "size_bytes": 12345,
      "requires_auth": true
    }
  ],
  "missing": ["image.png"]
}
```

Production and self-hosted plans now return relative KelmaSync URLs such as `/v2/media/one.mp3` with `requires_auth: true`. R2 locations and credentials remain server-side.

## Required implementation

### 0. Add the mass-download TAR path

Before requesting individual download plans, detect a mass pull using the thresholds above. Launch up to five authenticated preparation requests and feed successful responses into a completion-order queue/channel. The consumer must take the first completed preparation immediately—even if it belongs to a later partition—and start its GET while other preparations continue. Never collect results into request order and never wait for all preparations. Keep strictly one active GET.

Stream each GET incrementally from the socket; do not call `Response::bytes()`, `bytes().await`, or any equivalent whole-body buffering API. Do not retain completed payloads in a `Vec`, map, session snapshot, or collection model: a multi-gigabyte pull must keep only filename/version/size metadata in memory and remain bounded to one media entry plus parser buffers. Use the pinned reqwest version's `bytes_stream()`/`chunk()` support (or an equivalent streaming reader), parse TAR blocks as chunks arrive, update in-flight byte progress during entry bodies, atomically install each size-verified file, and checkpoint it in the staging journal. The activity state must switch to an explicit `downloading 1` state as soon as GET begins; it must not remain at `0 B` while the HTTP body is being buffered.

After verification, send best-effort DELETE and continue. Because a claimed job is one-shot and server-deleted after GET completion or disconnect, a truncated/interrupted GET must not retry the same job ID. Preserve already journaled entries, prepare a replacement job containing only still-missing entries, and resume from that new job. Best-effort DELETE prepared-but-unopened jobs during normal cancellation. Temporary TARs expire unopened after 10 minutes and are never stored in R2. Use long bounded preparation and download timeouts.

Do not use TAR for uploads, deletions, individual downloads, or ordinary incremental sync. Existing loose-object behavior remains authoritative.

### 1. Add strict plan DTOs

Add narrowly scoped Serde request/response structs near the v2 media code:

```rust
struct V2MediaDownloadPlanRequest {
    filenames: Vec<String>,
}

struct V2MediaDownloadPlanResponse {
    files: Vec<V2MediaDownloadPlanItem>,
    missing: Vec<String>,
}

struct V2MediaDownloadPlanItem {
    filename: String,
    url: String,
    size_bytes: u64,
    requires_auth: bool,
}
```

Reject a malformed plan before downloading anything. For each requested batch:

- Every requested filename must appear exactly once across `files + missing`.
- Reject duplicate, extra, omitted, blank, or negative/overflowing values.
- Reject blank URLs.
- Preserve the manifest's authoritative `modified_at` separately from the plan item.

### 2. Request plans in 500-file batches

Split only the required download list into batches of at most 500. Request each plan immediately before downloading that batch so its URLs do not expire while waiting behind thousands of earlier files.

The plan request itself always uses the KelmaSync bearer token.

If the endpoint returns `404 Not Found` or `405 Method Not Allowed`, mark plans unsupported for the rest of that media-sync run and use the current per-file authenticated URLs. Other plan errors must fail the run rather than silently weakening validation.

### 3. Enforce bearer-token isolation

This rule is security-critical:

- Require `requires_auth == true`.
- Resolve only relative URLs against the configured KelmaSync endpoint and attach the bearer token.
- Reject absolute, cross-origin, credential-bearing, fragmented, or unsupported URLs.
- Never accept or log R2 URLs or temporary credentials.

### 4. Use exactly 64 ordinary KelmaSync workers

ForkiCards currently keeps 50 media requests active. Change ordinary incremental downloads to a fixed pool of 64 authenticated KelmaSync requests; upload behavior can remain unchanged.

Keep the existing continuously refilled `JoinSet` pattern rather than processing fixed groups. There should be no wait for the slowest file before assigning more work to idle workers. The 500 value is metadata-plan size, not transfer concurrency.

Mass TAR preparation uses up to five concurrent jobs. TAR downloads themselves are strictly sequential and start from preparation-completion order. Honor `Retry-After` for preparation pressure and report prepared/total, downloaded/total, and `downloading 1` while a TAR GET is active in aggregate progress logs.

### 5. Report byte progress while streaming

Every media manifest entry now includes `size_bytes`. Sum required media sizes before starting downloads and expose live aggregate progress as:

```text
Downloading media · 1.42 GiB / 4.87 GiB · 3,200 / 16,504 files
```

Update transferred bytes from streamed response chunks, not only after a complete file. Throttle UI/persistence updates (for example, every 8 MiB or 500 ms) so progress reporting does not become the bottleneck. Include bytes currently in flight without double-counting retries; reset a failed attempt's in-flight contribution before retrying. The completed value must finish exactly at the manifest total.

### 6. Verify and atomically publish each file

For a successful response:

1. Read/stream the response with the existing per-file size ceiling.
2. Verify the received byte count equals `size_bytes`.
3. Only then call `install_v2_media_file()`.
4. Keep the existing temporary-file + atomic rename behavior.
5. Record the manifest `modified_at` baseline only after the rename succeeds.

A size mismatch must never publish the target file.

Stream response chunks directly into the temporary file instead of building one large `Bytes` allocation. Enforce both the planned size and the existing 100 MiB media ceiling while streaming. Keep the final rename atomic and delete temporary files on every error/cancellation path.

After installation, retain only filename, manifest version, and expected size in sync/session state. Never accumulate completed `Bytes`, `Vec<u8>`, TAR entry payloads, or whole-file results in a collection-wide map or return value. Drop entry buffers before parsing the next entry. Review rendering and audio playback must resolve the current card's referenced filename from the installed media directory on demand; do not render metadata-only placeholders as empty image/audio payloads, and do not hydrate the entire collection to display one card.

### 7. Retry only retryable failures

Retain three attempts with bounded exponential backoff and deterministic jitter. Retry:

- Network/connectivity failures.
- HTTP 408.
- HTTP 429, honoring `Retry-After` when valid.
- HTTP 5xx.
- Truncated bodies or size mismatches. For a claimed TAR, retry by preparing a new job for entries not already durably staged; never retry the consumed job ID.

Fail immediately for other 4xx responses. An authenticated KelmaSync 401/403 is an authentication failure and must never trigger a cross-origin fallback.

### 8. Make interrupted batches resumable

The current code saves `downloaded_media` only after the whole download phase. That can retransmit successfully installed files after a later file fails, and the legacy `None => assume current` branch cannot safely distinguish a staged download from an unrelated pre-existing file.

Persist an atomic staging journal outside the Anki media folder, keyed by filename with:

```text
manifest modified_at
expected size_bytes
```

Required behavior:

- Write/update the journal only after a size-verified atomic rename succeeds.
- On restart, reuse an installed file only when its journal version and file size match the current manifest/plan.
- Remove stale journal entries/files when the manifest version or planned size differs.
- Merge successful entries into `.kelma-v2-state.json` and clear their staging records after the media baseline is durably saved.
- Do not place journal files in `collection.media`; Anki must never treat them as user media.
- Publish journal changes atomically through write-temp + rename.
- Reconstruct resume state from metadata and files on disk without reading every payload into memory.

At minimum, durably checkpoint after each 500-file plan. Per-file journal updates are preferred if they are coalesced so thousands of tiny state rewrites do not become the bottleneck.

### 9. Preserve progress and deletion behavior

- Keep `checked` monotonic across cached, missing, downloaded, and failed-plan entries.
- Increment `downloaded_files` only after verified atomic installation.
- Preserve current upload and deletion counters.
- Keep the UI responsive through the existing background worker/polling API.
- Do not put filenames, signed URLs, or tokens in user-visible error logs; aggregate errors where possible.

## Required tests

Add deterministic Rust tests covering:

1. A 1,000-file mass pull uses authenticated TAR rather than individual plans, validates index/size/checksum/completeness, and installs every entry.
2. TAR partitioning never exceeds 128 MiB or 10,000 files; up to five jobs prepare concurrently while GET downloads remain sequential and begin before all preparations finish.
3. GET completion or interruption deletes the claimed server TAR, unopened jobs expire, and preparation 404/405 falls back to ordinary KelmaSync downloads.
4. 501 ordinary required files produce plan requests of 500 and 1.
5. Ordinary downloads keep at most 64 authenticated KelmaSync requests active.
6. Make an earlier partition prepare slowly and a later partition prepare quickly; assert the later first-ready job starts streaming before the slow preparation and before all five preparations finish, while only one GET is active.
7. Plan, TAR, and ordinary file requests carry the bearer token only to KelmaSync.
8. Absolute or direct R2 plan URLs are rejected.
9. A `404`/`405` plan response uses the legacy per-file endpoint.
10. Duplicate, extra, omitted, blank, or malformed plan items are rejected.
11. A size mismatch retries and never replaces the existing target file.
12. A valid response is installed atomically and records the correct manifest version.
13. A staged completed file is reused after simulated interruption without another GET.
14. A changed manifest version invalidates stale staging and redownloads.
15. A 429/5xx/network failure retries; a non-expiry 4xx fails immediately.
16. A KelmaSync 401/403 fails without any direct-storage fallback.
17. A deliberately slow/chunked TAR response changes progress from `0 B` and reports `downloading 1` before the response completes; progress includes streamed transferred GiB / total GiB, is throttled, and reports only published files as downloaded. A synthetic multi-gigabyte manifest test proves completed payloads are not retained and memory is bounded to one entry plus parser buffers.
18. Client logs report transport, transferred/total GiB, TAR batch progress, and current TAR concurrency without filenames.
19. URLs, credentials, and request query strings do not appear in errors or logs.
20. After a large pull, sync/session/collection state contains metadata only; opening a card loads only its referenced image/audio from disk, renders it correctly, and does not hydrate unrelated media.

Use a local mock HTTP server. Do not depend on production R2 or copy implementation code from other repositories.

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

Then perform a real acceptance run with an account containing thousands of media files:

1. Confirm a large initial pull uses ≤128 MiB authenticated prepared-TAR jobs and ordinary incremental sync still uses plans of no more than 500 names.
2. Confirm no TAR archive is stored in R2 and ordinary downloads use 64 authenticated KelmaSync proxy requests rather than direct R2.
3. Confirm from request timestamps that the first prepared job's GET begins immediately, before later preparations complete; verify bytes increase while that GET is still open.
4. Interrupt the app after several hundred TAR entries and verify the claimed TAR is removed server-side while prepared-but-unopened jobs are explicitly deleted or expire within 10 minutes.
5. Restart sync and verify completed files are not transferred again and a new job contains only missing entries.
6. Replace one server media object under the same filename and verify it is redownloaded.
7. Confirm review loads the current card's downloaded image/audio files from disk, displays/plays them correctly, and does not retain unrelated collection media in memory while sync progress remains responsive.
