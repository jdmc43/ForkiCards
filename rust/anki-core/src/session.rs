// ForkiCards collection session: review, scheduling, and sync driven entirely by
// Anki's rslib. No study state is reimplemented here — every operation is a
// thin translation between JSON (for the platform layer) and rslib's public
// `Collection` API.
//
// SPDX-License-Identifier: AGPL-3.0-or-later

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, SystemTime};

use anki::browser_table::Column;
use anki::card::CardId;
use anki::collection::{Collection, CollectionBuilder};
use anki::decks::{Deck, DeckId, DeckKind, NativeDeckName};
use anki::import_export::package::ExportAnkiPackageOptions;
use anki::notetype::NotetypeId;
use anki::prelude::{AnkiError, BoolKey, NoteId, OrInvalid, OrNotFound};
use anki::progress::{Progress, ProgressState};
use anki::scheduler::answering::{CardAnswer, Rating};
use anki::scheduler::states::SchedulingStates;
use anki::search::{
    parse_search, JoinSearches, Node, SearchBuilder, SearchNode, SortMode, StateKind,
};
use anki::services::{
    CardsService, DecksService, NotesService, NotetypesService, SearchService, TagsService,
};
use anki::sync::login::SyncAuth;
use anki::timestamp::{TimestampMillis, TimestampSecs};
use anki::types::Usn;
use anki_proto::decks::DeckTreeNode;
use anki_proto::generic::StringList;
use rusqlite::params;
use rusqlite::OptionalExtension;
use serde_json::{json, Value};

/// A long-lived handle owning one open collection. The platform layer keeps a
/// single session per profile and serializes calls; rslib itself guards the
/// SQLite connection, but we add a `Mutex` so the FFI surface is `Send`/`Sync`.
pub struct AnkiSession {
    inner: Mutex<SessionState>,
    /// Live progress cell of an in-flight background media sync (see
    /// `sync_media_start`). Read by `sync_media_poll` without the `inner` lock,
    /// so progress can be polled while the sync runs on its own thread.
    media_progress: Mutex<Option<Arc<Mutex<V2MediaProgress>>>>,
    /// Standard Anki media sync reports through rslib's shared progress cell.
    anki_media_progress: Mutex<Option<Arc<Mutex<ProgressState>>>>,
    /// Set by the media-sync worker thread when it finishes: `Ok(totals)` or
    /// `Err(message)`. `None` inside means still running.
    media_done: Mutex<Option<Arc<Mutex<Option<Result<Value, String>>>>>>,
    /// Live progress cell of an in-flight background full collection sync
    /// (`full_sync_start`) — carries `FullSyncProgress` byte counts.
    full_progress: Mutex<Option<Arc<Mutex<ProgressState>>>>,
    /// Result of the full-sync worker thread (the collection is consumed during
    /// a full sync, so `full_sync_poll` reopens it once this is set).
    full_done: Mutex<Option<Arc<Mutex<Option<Result<Value, String>>>>>>,
}

struct SessionState {
    /// `None` while a full sync swaps the collection out.
    col: Option<Collection>,
    collection_path: String,
    media_folder_path: String,
    media_db_path: String,
}

#[derive(Default)]
pub(crate) struct V2MediaProgress {
    pub(crate) checked: usize,
    pub(crate) downloaded_files: usize,
    pub(crate) uploaded_files: usize,
    pub(crate) transferred_bytes: u64,
    pub(crate) total_bytes: u64,
    pub(crate) total_files: usize,
    pub(crate) transport: String,
    pub(crate) active_downloads: usize,
    pub(crate) peak_active_downloads: usize,
    pub(crate) prepared_batches: usize,
    pub(crate) total_batches: usize,
}

/// Build the reqwest client rslib expects for sync. It must be the same
/// `reqwest` version rslib links against (see Cargo.toml pinning note).
pub(crate) fn forki_client_label() -> String {
    format!(
        "forkicards:{}:anki{}",
        env!("CARGO_PKG_VERSION"),
        crate::ANKI_VERSION
    )
}

fn web_client() -> reqwest::Client {
    use std::net::{IpAddr, Ipv4Addr};
    use std::sync::OnceLock;
    use std::time::Duration;

    // One shared client keeps Cloudflare TLS connections pooled across the many
    // 3,000-row/media requests in a sync. Constructing a fresh client for every
    // request caused avoidable handshakes and intermittent connection drops on
    // iOS networks. reqwest::Client clones are cheap shared handles.
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                // Force IPv4. iOS's URLSession (what Safari uses) does Happy
                // Eyeballs, but reqwest/hyper can otherwise wait on a broken
                // IPv6 carrier route without falling back promptly.
                .local_address(IpAddr::V4(Ipv4Addr::UNSPECIFIED))
                .connect_timeout(Duration::from_secs(30))
                .read_timeout(Duration::from_secs(120))
                .tcp_keepalive(Duration::from_secs(30))
                .pool_idle_timeout(Duration::from_secs(90))
                .pool_max_idle_per_host(100)
                .build()
                .expect("failed to build sync HTTP client")
        })
        .clone()
}

/// Run a future to completion on a throwaway current-thread runtime. rslib's
/// sync code blocks the caller, matching how the desktop/AnkiDroid backends
/// invoke it from a worker thread.
pub(crate) fn block_on<F: std::future::Future>(fut: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("failed to build tokio runtime")
        .block_on(fut)
}

impl AnkiSession {
    /// Open or create a collection. `request` is `{collectionPath,
    /// mediaFolderPath, mediaDbPath, timeZone?}`.
    pub fn open(request: &Value) -> Result<Box<AnkiSession>, String> {
        let collection_path = str_field(request, "collectionPath")?;
        let media_folder_path = str_field(request, "mediaFolderPath")?;
        let media_db_path = str_field(request, "mediaDbPath")?;

        // rslib's day-rollover math (what counts as "today", and the seed for
        // new/review queue shuffling) runs on `chrono::Local`, which reads
        // `TZ`/the OS timezone database — not reliably correct inside an
        // embedded mobile Rust runtime. Without this, the app can silently
        // compute a different "today" than Anki Desktop/AnkiMobile for the
        // same collection, producing a different due-card order. The
        // platform layer resolves the device's real IANA timezone and passes
        // it here; setting `TZ` before anything touches the scheduler makes
        // `chrono::Local` agree with it.
        if let Some(time_zone) = request.get("timeZone").and_then(Value::as_str) {
            if !time_zone.is_empty() {
                // SAFETY: called once, synchronously, before the collection
                // (and any other thread that might read the environment) exists.
                unsafe {
                    std::env::set_var("TZ", time_zone);
                }
            }
        }

        let col = build_collection(&collection_path, &media_folder_path, &media_db_path)?;

        Ok(Box::new(AnkiSession {
            inner: Mutex::new(SessionState {
                col: Some(col),
                collection_path,
                media_folder_path,
                media_db_path,
            }),
            media_progress: Mutex::new(None),
            anki_media_progress: Mutex::new(None),
            media_done: Mutex::new(None),
            full_progress: Mutex::new(None),
            full_done: Mutex::new(None),
        }))
    }

    fn with_col<T>(
        &self,
        f: impl FnOnce(&mut Collection) -> Result<T, AnkiError>,
    ) -> Result<T, String> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| "session poisoned".to_string())?;
        let col = guard
            .col
            .as_mut()
            .ok_or_else(|| "collection is not open".to_string())?;
        f(col).map_err(|e| format!("{e:?}"))
    }

    /// Variant for sync helpers that need to preserve actionable protocol
    /// errors (for example deletion/conflict confirmation markers) instead of
    /// wrapping them in AnkiError.
    fn with_col_result<T>(
        &self,
        f: impl FnOnce(&mut Collection) -> Result<T, String>,
    ) -> Result<T, String> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| "session poisoned".to_string())?;
        let col = guard
            .col
            .as_mut()
            .ok_or_else(|| "collection is not open".to_string())?;
        f(col)
    }

    /// Full deck tree with today's study counts, as nested JSON.
    pub fn deck_tree(&self) -> Result<Value, String> {
        let node =
            self.with_col(|col| col.deck_tree(Some(anki::timestamp::TimestampSecs::now())))?;
        Ok(deck_node_to_json(&node))
    }

    /// Absolute path of the collection's media folder, so the platform layer
    /// can resolve `[sound:resource]` tags to on-disk files for playback.
    pub fn media_dir(&self) -> Result<Value, String> {
        let guard = self
            .inner
            .lock()
            .map_err(|_| "session poisoned".to_string())?;
        Ok(json!({ "dir": guard.media_folder_path }))
    }

    /// Write the reviewer's rendered card HTML to a scratch file next to (a
    /// sibling of) the media folder, so the platform layer can load it via
    /// `source.uri` instead of `source.html`. On iOS, `loadHTMLString:baseURL:`
    /// (used for `source.html`) never grants the WKWebView's sandboxed
    /// WebContent process read access to local `file://` subresources — only
    /// `loadFileURL:allowingReadAccessToURL:` (the `source.uri` path) does,
    /// which is why card images were never loading. `request` is `{html}`.
    /// Returns `{uri, allowedRoot}` (both `file://` URLs); `allowedRoot` covers
    /// both this scratch file and the media folder, since WebKit requires the
    /// granted root to be an ancestor of the file actually being loaded.
    pub fn write_card_html(&self, request: &Value) -> Result<Value, String> {
        let html = str_field(request, "html")?;
        let guard = self
            .inner
            .lock()
            .map_err(|_| "session poisoned".to_string())?;
        let media_path = std::path::Path::new(&guard.media_folder_path);
        let profile_dir = media_path
            .parent()
            .ok_or_else(|| "media folder has no parent directory".to_string())?;

        // A fresh filename per render: WKWebView can otherwise keep serving a
        // cached copy of a `file://` URL it already loaded even after the
        // underlying file changes on disk.
        let scratch_path =
            profile_dir.join(format!("forki_card_{}.html", TimestampMillis::now().0));
        std::fs::write(&scratch_path, html.as_bytes())
            .map_err(|e| format!("writing scratch card html: {e}"))?;

        // Best-effort cleanup of previous scratch renders.
        if let Ok(entries) = std::fs::read_dir(profile_dir) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if name.starts_with("forki_card_") && entry.path() != scratch_path {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
        }

        Ok(json!({
            "uri": format!("file://{}", scratch_path.to_string_lossy()),
            "allowedRoot": format!("file://{}/", profile_dir.to_string_lossy()),
        }))
    }

    /// Set the deck that subsequent review pulls cards from. rslib's notion of
    /// the "current deck" drives the queue builder, and descendants are pulled
    /// in automatically, mirroring how AnkiDroid starts a review from a tapped
    /// deck. `request` is `{deckId}`.
    pub fn set_current_deck(&self, request: &Value) -> Result<Value, String> {
        let deck_id = DeckId(i64_field(request, "deckId")?);
        self.with_col(|col| col.set_current_deck(deck_id))?;
        Ok(json!({ "selected": true, "deckId": deck_id.0 }))
    }

    /// The next due card (rendered) plus remaining counts. Returns
    /// `{counts:{new,learning,review}, card: null | {...}}`.
    pub fn next_card(&self) -> Result<Value, String> {
        self.with_col(|col| {
            let queued = col.get_queued_cards(1, false)?;
            let counts = json!({
                "new": queued.new_count,
                "learning": queued.learning_count,
                "review": queued.review_count,
            });

            let Some(first) = queued.cards.first() else {
                return Ok(json!({ "counts": counts, "card": Value::Null }));
            };

            let card_id = first.card.id();
            let rendered = col.render_existing_card(card_id, false, false)?;

            // get_queued_cards() has already loaded the deck context and
            // computed all scheduling states for this card. Reusing them avoids
            // repeating those database/scheduler operations on every review.
            let deck_name = first.context.deck_name.clone();
            let intervals = col.describe_next_states(&first.states)?;

            Ok(json!({
                "counts": counts,
                "card": {
                    "cardId": card_id.0,
                    "deckName": deck_name,
                    "question": rendered.question().into_owned(),
                    "answer": rendered.answer().into_owned(),
                    "css": rendered.css,
                    "intervals": intervals,
                },
            }))
        })
    }

    /// Answer the current card. `request` is `{cardId, rating(0..3),
    /// millisecondsTaken}`. The scheduling states are recomputed by rslib so
    /// the platform layer never has to understand FSRS/SM2.
    pub fn answer_card(&self, request: &Value) -> Result<Value, String> {
        let card_id = CardId(i64_field(request, "cardId")?);
        let rating = rating_from_u64(u64_field(request, "rating")?)?;
        let ms = request
            .get("millisecondsTaken")
            .and_then(Value::as_u64)
            .unwrap_or(0) as u32;
        let reset_baselines = {
            let collection_path = self
                .inner
                .lock()
                .map_err(|_| "session poisoned".to_string())?
                .collection_path
                .clone();
            load_v2_sync_state(&collection_path).schedule_resets
        };

        self.with_col(|col| {
            let states: SchedulingStates = col.get_scheduling_states(card_id)?;
            let new_state = match rating {
                Rating::Again => states.again,
                Rating::Hard => states.hard,
                Rating::Good => states.good,
                Rating::Easy => states.easy,
            };
            let logical_key: Option<String> = col
                .storage
                .db()
                .query_row(
                    "SELECT n.guid || ':' || c.ord FROM cards c JOIN notes n ON n.id=c.nid WHERE c.id=?",
                    [card_id.0],
                    |row| row.get(0),
                )
                .optional()?;
            let reset_cutoff = logical_key
                .as_ref()
                .and_then(|key| reset_baselines.get(key))
                .map(|(cutoff, _)| *cutoff)
                .unwrap_or(0);
            let answered_at = review_timestamp_after_reset(TimestampMillis::now().0, reset_cutoff);
            let mut answer = CardAnswer {
                card_id,
                current_state: states.current,
                new_state,
                rating,
                answered_at: TimestampMillis(answered_at),
                milliseconds_taken: ms,
                custom_data: None,
                from_queue: true,
            };
            col.answer_card(&mut answer)?;
            Ok(())
        })?;

        Ok(json!({ "answered": true }))
    }

    /// Record an answer and return the next rendered card in one platform
    /// operation. Keeping this hot path inside the native session avoids a
    /// second bridge round-trip between every pair of review cards.
    pub fn answer_and_next(&self, request: &Value) -> Result<Value, String> {
        self.answer_card(request)?;
        self.next_card()
    }

    /// Whether there's a change to undo (an answered card, or a suspend/bury/
    /// flag/delete from the card menu) and roughly what it was, so the
    /// reviewer can show/hide its "Undo" control the way the desktop client's
    /// Ctrl+Z tooltip does. `operation` is the `Debug` name of rslib's
    /// internal `Op` (e.g. `"AnswerCard"`), not a localized string.
    pub fn undo_status(&self) -> Result<Value, String> {
        self.with_col(|col| {
            let status = col.undo_status();
            Ok(json!({
                "canUndo": status.undo.is_some(),
                "operation": status.undo.map(|op| format!("{op:?}")),
            }))
        })
    }

    /// Undo the last change, exactly like Ctrl+Z on the desktop client — this
    /// reuses rslib's single global undo stack, so undoing after answering a
    /// card re-queues it (the reviewer reloads `nextCard` afterwards to show
    /// it again), while undoing after a suspend/bury/flag/delete reverts that
    /// instead. Returns `{undone: false}` rather than an error when the stack
    /// is empty, since callers may call this opportunistically.
    pub fn undo(&self) -> Result<Value, String> {
        self.with_col(|col| {
            if col.can_undo().is_none() {
                return Ok(json!({ "undone": false, "operation": Value::Null }));
            }
            let output = col.undo()?;
            Ok(json!({
                "undone": true,
                "operation": format!("{:?}", output.output.undone_op),
            }))
        })
    }

    /// Collection statistics for the Stats screen: today's study message plus a
    /// card-count breakdown (computed via searches, like AnkiDroid's card stats).
    pub fn stats(&self) -> Result<Value, String> {
        self.with_col(|col| {
            let studied = col.studied_today().unwrap_or_default();
            let count = |c: &mut anki::collection::Collection, query: &str| -> i64 {
                c.search_cards(query, anki::search::SortMode::NoOrder)
                    .map(|cards| cards.len() as i64)
                    .unwrap_or(0)
            };
            Ok(json!({
                "studiedToday": studied,
                "counts": {
                    "total": count(col, "deck:*"),
                    "new": count(col, "is:new"),
                    "learning": count(col, "is:learn"),
                    "young": count(col, "is:review -prop:ivl>=21"),
                    "mature": count(col, "prop:ivl>=21"),
                    "suspended": count(col, "is:suspended"),
                },
            }))
        })
    }

    /// Full per-deck statistics, scoped to a deck (and its subdecks) via the
    /// same rslib graph engine AnkiDroid/desktop use. `request` is
    /// `{deckId, days}` where `days` bounds the revlog window (0 = all time).
    /// Returns every graph in `GraphsResponse` serialized to JSON.
    pub fn deck_stats(&self, request: &Value) -> Result<Value, String> {
        use anki::services::StatsService;
        use anki_proto::stats::GraphsRequest;

        let deck_id = DeckId(i64_field(request, "deckId")?);
        let days = request.get("days").and_then(Value::as_u64).unwrap_or(365) as u32;

        self.with_col(|col| {
            let deck = col.get_deck(deck_id)?.or_not_found(deck_id)?;
            let name = deck.name.human_name();
            // `deck:"Name"` matches the deck and all of its subdecks, exactly how
            // AnkiDroid scopes per-deck statistics.
            let search = format!("deck:\"{}\"", name.replace('"', "\\\""));
            let g = col.graphs(GraphsRequest { search, days })?;
            Ok(graphs_to_json(&name, days, &g))
        })
    }

    /// Deck inspector: the per-deck overview AnkiDroid shows in its
    /// StudyOptionsFragment — the deck's name and description, today's due
    /// counts (new / learning / review, including subdecks, after limits), the
    /// total number of cards in the deck, and how many of those are still new.
    /// `request` is `{deckId}`.
    pub fn deck_overview(&self, request: &Value) -> Result<Value, String> {
        let deck_id = DeckId(i64_field(request, "deckId")?);
        self.with_col(|col| {
            let deck = col.get_deck(deck_id)?.or_not_found(deck_id)?;
            let name = deck.name.human_name();
            let filtered = matches!(deck.kind, DeckKind::Filtered(_));
            let description = match &deck.kind {
                DeckKind::Normal(normal) => normal.description.clone(),
                DeckKind::Filtered(_) => String::new(),
            };

            // Today's due counts come from the deck tree node (with children,
            // after per-deck limits), exactly like the DeckPicker numbers.
            let tree = col.deck_tree(Some(TimestampSecs::now()))?;
            let node = find_deck_node(&tree, deck_id);
            let (today_new, today_learn, today_review, total_cards) = match node {
                Some(n) => (
                    n.new_count,
                    n.learn_count,
                    n.review_count,
                    n.total_including_children,
                ),
                None => (0, 0, 0, 0),
            };

            // Total new cards across this deck and its subdecks.
            let new_search =
                SearchBuilder::from(SearchNode::from_deck_id(deck_id, true)).and(StateKind::New);
            let total_new = col.search_cards(new_search, SortMode::NoOrder)?.len() as i64;

            Ok(json!({
                "deckId": deck_id.0,
                "name": name,
                "description": description,
                "filtered": filtered,
                "todayNew": today_new,
                "todayLearn": today_learn,
                "todayReview": today_review,
                "totalNew": total_new,
                "totalCards": total_cards,
            }))
        })
    }

    /// Browse the cards in a deck (and its subdecks), the rslib equivalent of
    /// opening the Card Browser scoped to one deck. Cards are sorted by due
    /// date and paged, and each row carries a fast note-field preview and the
    /// same cells the desktop browser shows (due, interval, reps, lapses) plus a
    /// state color so the UI can flag suspended / buried / marked cards.
    /// `request` is `{deckId, query?, limit?, offset?}`.
    pub fn browse_deck(&self, request: &Value) -> Result<Value, String> {
        let deck_id = DeckId(i64_field(request, "deckId")?);
        let query = request.get("query").and_then(Value::as_str).unwrap_or("");
        let limit = request.get("limit").and_then(Value::as_u64).unwrap_or(50) as usize;
        let offset = request.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;

        self.with_col(|col| {
            let mut search = SearchBuilder::from(SearchNode::from_deck_id(deck_id, true));
            if !query.is_empty() {
                // Parse the user's free-text query and AND it with the deck
                // filter, mirroring how the desktop browser narrows a saved
                // search.
                let nodes = parse_search(query)?;
                // parse_search() already includes explicit and implicit boolean
                // nodes. Re-joining those nodes with SearchBuilder::all() adds
                // extra AND tokens and can generate invalid SQL like
                // `... and and and ...` for queries such as "take ca".
                search = search.and(SearchBuilder::from_root(Node::Group(nodes)));
            }

            // Sort by due so the list reads like the queue: newest-position
            // cards first, then learning, then review by due date.
            let ids = col.search_cards(
                search,
                SortMode::Builtin {
                    column: Column::Due,
                    reverse: false,
                },
            )?;
            let total = ids.len() as i64;
            let page: Vec<i64> = ids
                .into_iter()
                .skip(offset)
                .take(limit)
                .map(|c| c.0)
                .collect();

            // Use the note's sort field as the list preview instead of the
            // rendered Question column. Rendering 50 full card templates just
            // to show a one-line browser preview is needlessly expensive; the
            // actual template-rendered question remains available after the
            // user opens a card. Keep this fixed order for indexing below.
            col.set_active_browser_columns(StringList {
                vals: vec![
                    "noteFld".to_string(),
                    "cardDue".to_string(),
                    "cardIvl".to_string(),
                    "cardReps".to_string(),
                    "cardLapses".to_string(),
                ],
            })?;

            // browser_row_for_id() interprets its ID according to Anki's
            // synchronized desktop BrowserTableShowNotesMode preference. This
            // screen always searches and opens cards, so note mode would make
            // valid card IDs fail with the opaque `Deleted` error. Temporarily
            // force card mode, then restore the user's preference unchanged.
            let notes_mode = col.get_config_bool(BoolKey::BrowserTableShowNotesMode);
            if notes_mode {
                col.set_config_bool(BoolKey::BrowserTableShowNotesMode, false, false)?;
            }
            let cards_result: Result<Vec<Value>, AnkiError> = (|| {
                let mut cards = Vec::with_capacity(page.len());
                for id in page {
                    let row = col.browser_row_for_id(id)?;
                    let cells: Vec<String> = row.cells.iter().map(|c| c.text.clone()).collect();
                    cards.push(json!({
                        "cardId": id,
                        "question": cells.first().cloned().unwrap_or_default(),
                        "due": cells.get(1).cloned().unwrap_or_default(),
                        "interval": cells.get(2).cloned().unwrap_or_default(),
                        "reps": cells.get(3).cloned().unwrap_or_default(),
                        "lapses": cells.get(4).cloned().unwrap_or_default(),
                        "color": row.color as i32,
                    }));
                }
                Ok(cards)
            })();
            let restore_result = if notes_mode {
                col.set_config_bool(BoolKey::BrowserTableShowNotesMode, true, false)
                    .map(|_| ())
            } else {
                Ok(())
            };
            let cards = match (cards_result, restore_result) {
                (Err(error), _) => return Err(error),
                (Ok(_), Err(error)) => return Err(error),
                (Ok(cards), Ok(())) => cards,
            };

            Ok(json!({
                "deckId": deck_id.0,
                "total": total,
                "offset": offset,
                "limit": limit,
                "cards": cards,
            }))
        })
    }

    /// Render a single card's front and back faithfully (the note type's own
    /// CSS, so cloze/blur/colours all work), the way the reviewer and the
    /// desktop "card info" view do. `request` is `{cardId}`.
    pub fn card_detail(&self, request: &Value) -> Result<Value, String> {
        let card_id = CardId(i64_field(request, "cardId")?);
        self.with_col(|col| {
            // partial_render=false so the question/answer come back as a single
            // fully-rendered HTML string each, exactly like the reviewer gets.
            let rendered = col.render_existing_card(card_id, false, false)?;

            // Surface the card's scheduling + flag state and the note's mark
            // state so the card detail screen can show the right options
            // (Suspend vs Unsuspend, Mark vs Unmark, current flag/deck).
            let card = col.get_card(anki_proto::cards::CardId { cid: card_id.0 })?;
            let note_id = card.note_id;
            let note = col.get_note(anki_proto::notes::NoteId { nid: note_id })?;
            let marked = note.tags.iter().any(|t| t == "marked");

            Ok(json!({
                "cardId": card_id.0,
                "question": rendered.question().into_owned(),
                "answer": rendered.answer().into_owned(),
                "css": rendered.css,
                "noteId": note_id,
                "deckId": card.deck_id,
                "queue": card.queue,
                "flags": card.flags,
                "marked": marked,
            }))
        })
    }

    // --- Card actions (browser-style: suspend / bury / flag / deck / delete /
    //     mark) ---------------------------------------------------------------
    // All driven by rslib's own transactional ops so undo, USN stamping, and
    // sync bookkeeping are identical to the desktop/AnkiDroid browser.

    /// Suspend a single card. `request` is `{cardId}`.
    pub fn suspend_card(&self, request: &Value) -> Result<Value, String> {
        let card_id = CardId(i64_field(request, "cardId")?);
        self.with_col(|col| {
            let out = col.bury_or_suspend_cards(
                &[card_id],
                anki_proto::scheduler::bury_or_suspend_cards_request::Mode::Suspend,
            )?;
            Ok(json!({ "count": out.output }))
        })
    }

    /// Unsuspend (or unbury) a single card. `request` is `{cardId}`.
    pub fn unsuspend_card(&self, request: &Value) -> Result<Value, String> {
        let card_id = CardId(i64_field(request, "cardId")?);
        self.with_col(|col| {
            col.unbury_or_unsuspend_cards(&[card_id])?;
            Ok(json!({ "restored": true }))
        })
    }

    /// User-bury a single card (hide it from reviews until manually unburied or
    /// the next day rollover). `request` is `{cardId}`.
    pub fn bury_card(&self, request: &Value) -> Result<Value, String> {
        let card_id = CardId(i64_field(request, "cardId")?);
        self.with_col(|col| {
            let out = col.bury_or_suspend_cards(
                &[card_id],
                anki_proto::scheduler::bury_or_suspend_cards_request::Mode::BuryUser,
            )?;
            Ok(json!({ "count": out.output }))
        })
    }

    /// Forget prior scheduling and place the card back in New while retaining
    /// immutable review history. `request` is `{cardId}`.
    pub fn reset_card(&self, request: &Value) -> Result<Value, String> {
        let card_id = CardId(i64_field(request, "cardId")?);
        self.with_col(|col| {
            col.reschedule_cards_as_new(
                &[card_id],
                true,
                true,
                true,
                Some(anki::scheduler::new::ScheduleAsNewContext::Browser),
            )?;
            Ok(json!({ "reset": true }))
        })
    }

    /// Set the flag (0-7) on a single card. `request` is `{cardId, flag}`.
    pub fn set_card_flag(&self, request: &Value) -> Result<Value, String> {
        let card_id = CardId(i64_field(request, "cardId")?);
        let flag = u64_field(request, "flag")? as u32;
        self.with_col(|col| {
            col.set_card_flag(&[card_id], flag)?;
            Ok(json!({ "flag": flag }))
        })
    }

    /// Move a single card to another deck. `request` is `{cardId, deckId}`.
    pub fn set_card_deck(&self, request: &Value) -> Result<Value, String> {
        let card_id = CardId(i64_field(request, "cardId")?);
        let deck_id = DeckId(i64_field(request, "deckId")?);
        self.with_col(|col| {
            col.set_deck(&[card_id], deck_id)?;
            Ok(json!({ "deckId": deck_id.0 }))
        })
    }

    /// Delete a card (and its note if no other cards reference it). `request`
    /// is `{cardId}`.
    pub fn delete_card(&self, request: &Value) -> Result<Value, String> {
        let card_id = i64_field(request, "cardId")?;
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| "session poisoned".to_string())?;
        let collection_path = guard.collection_path.clone();
        let col = guard
            .col
            .as_mut()
            .ok_or_else(|| "collection is not open".to_string())?;
        let row: Option<(String, i64, i64, i64)> = col
            .storage
            .db()
            .query_row(
                "SELECT n.guid, c.ord, c.nid, c.usn FROM cards c JOIN notes n ON n.id=c.nid WHERE c.id=?",
                [card_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()
            .map_err(|e| format!("inspect card before deletion: {e}"))?;
        let Some((guid, ord, nid, usn)) = row else {
            return Ok(json!({ "count": 0 }));
        };
        let cards_on_note: i64 = col
            .storage
            .db()
            .query_row("SELECT count(*) FROM cards WHERE nid=?", [nid], |r| {
                r.get(0)
            })
            .unwrap_or(1);
        let mut state = load_v2_sync_state(&collection_path);
        let canonical_id = state.cards.iter().find_map(|(canonical, logical)| {
            (logical.0 == guid && logical.1 == ord)
                .then(|| canonical.parse::<i64>().ok())
                .flatten()
        });
        if usn != -1 && canonical_id.is_none() {
            return Err(
                "Sync once before deleting this server card, so its canonical identity is known."
                    .to_string(),
            );
        }

        // Persist the outgoing tombstone before changing SQLite. If the app is
        // killed between these writes, the next sync still converges safely.
        if let Some(canonical_id) = canonical_id {
            state.pending_cards.insert(canonical_id);
            if cards_on_note == 1 && state.notes.contains(&guid) {
                state.pending_notes.insert(guid.clone());
            }
            save_existing_v2_sync_state(&collection_path, &state)?;
        }
        let out = col
            .remove_cards(anki_proto::cards::RemoveCardsRequest {
                card_ids: vec![card_id],
            })
            .map_err(|e| format!("delete card: {e:?}"))?;
        Ok(json!({ "count": out.count }))
    }

    /// Toggle the "marked" tag on the card's note. `request` is `{cardId}`.
    /// Returns `{marked: bool}` for the new state.
    pub fn toggle_card_mark(&self, request: &Value) -> Result<Value, String> {
        let card_id = i64_field(request, "cardId")?;
        self.with_col(|col| {
            let card = col.get_card(anki_proto::cards::CardId { cid: card_id })?;
            let note_id = card.note_id;
            let note = col.get_note(anki_proto::notes::NoteId { nid: note_id })?;
            let marked = note.tags.iter().any(|t| t == "marked");
            if marked {
                let _ = col.remove_note_tags(anki_proto::tags::NoteIdsAndTagsRequest {
                    note_ids: vec![note_id],
                    tags: "marked".to_owned(),
                })?;
            } else {
                let _ = col.add_note_tags(anki_proto::tags::NoteIdsAndTagsRequest {
                    note_ids: vec![note_id],
                    tags: "marked".to_owned(),
                })?;
            }
            Ok(json!({ "marked": !marked }))
        })
    }

    // --- Note editing --------------------------------------------------------

    /// Fetch a card's note for editing: the note id, notetype id/name, the
    /// field names (from the notetype) paired with the note's current field
    /// values, and the tags. `request` is `{cardId}`.
    pub fn get_note_edit(&self, request: &Value) -> Result<Value, String> {
        let card_id = i64_field(request, "cardId")?;
        self.with_col(|col| {
            let card = col.get_card(anki_proto::cards::CardId { cid: card_id })?;
            let note_id = card.note_id;
            let note = col.get_note(anki_proto::notes::NoteId { nid: note_id })?;
            let nt = col
                .get_notetype(NotetypeId(note.notetype_id))?
                .or_invalid("note type")?;
            let field_names: Vec<String> = nt.fields.iter().map(|f| f.name.clone()).collect();
            let values: Vec<String> = note.fields.clone();
            // Pad/truncate to the notetype's field count so the editor always
            // has one value per field even if the note is stale.
            let fields = field_names
                .iter()
                .enumerate()
                .map(|(i, name)| {
                    json!({
                        "name": name,
                        "value": values.get(i).cloned().unwrap_or_default(),
                    })
                })
                .collect::<Vec<_>>();
            Ok(json!({
                "noteId": note_id,
                "notetypeId": nt.id.0,
                "notetypeName": nt.name,
                "fields": fields,
                "tags": note.tags,
            }))
        })
    }

    /// Save an edited note. `request` is `{noteId, notetypeId, fields: [str],
    /// tags: [str]}`. Builds a proto `Note` and calls rslib's `update_notes`,
    /// which re-renders templates, regenerates cards, normalizes text, and
    /// stamps USN/mod exactly like the desktop editor.
    pub fn update_note(&self, request: &Value) -> Result<Value, String> {
        let note_id = i64_field(request, "noteId")?;
        let notetype_id = i64_field(request, "notetypeId")?;
        let fields = request
            .get("fields")
            .and_then(Value::as_array)
            .ok_or_else(|| "missing 'fields' array".to_string())?
            .iter()
            .map(|v| v.as_str().unwrap_or("").to_owned())
            .collect::<Vec<_>>();
        let tags = request
            .get("tags")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .map(|v| v.as_str().unwrap_or("").to_owned())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        self.with_col(|col| {
            let current = col.get_note(anki_proto::notes::NoteId { nid: note_id })?;
            let _ = col.update_notes(anki_proto::notes::UpdateNotesRequest {
                notes: vec![anki_proto::notes::Note {
                    id: note_id,
                    guid: current.guid,
                    notetype_id,
                    mtime_secs: 0,
                    usn: 0,
                    tags,
                    fields,
                }],
                skip_undo_entry: false,
            })?;
            Ok(json!({ "saved": true }))
        })
    }

    // --- Add / notetypes ------------------------------------------------------

    /// List every notetype in the collection, with field names (in order) and a
    /// use count, so the Add screen can offer a notetype picker and lay out one
    /// field editor per notetype field — exactly like AnkiDroid's Add screen.
    pub fn notetypes(&self) -> Result<Value, String> {
        self.with_col(|col| {
            let nts = col.get_all_notetypes()?;
            let list: Vec<Value> = nts
                .iter()
                .map(|nt| {
                    json!({
                        "id": nt.id.0,
                        "name": nt.name,
                        "fields": nt.fields.iter().map(|f| f.name.clone()).collect::<Vec<_>>(),
                        "useCount": 0,
                    })
                })
                .collect();
            Ok(json!({ "notetypes": list }))
        })
    }

    /// Create a new note (and its generated cards) in the given deck, the
    /// rslib equivalent of AnkiDroid's Add. Builds a blank note from the
    /// notetype, fills the fields in order, sets the tags, and calls
    /// `Collection::add_note`, which re-renders templates, generates cards,
    /// normalizes text, and stamps USN/mod exactly like the desktop editor.
    /// `request` is `{notetypeId, deckId, fields: [str], tags: [str]}`. Returns
    /// `{noteId}`.
    pub fn add_note(&self, request: &Value) -> Result<Value, String> {
        let notetype_id = NotetypeId(i64_field(request, "notetypeId")?);
        let deck_id = DeckId(i64_field(request, "deckId")?);
        let fields = request
            .get("fields")
            .and_then(Value::as_array)
            .ok_or_else(|| "missing 'fields' array".to_string())?
            .iter()
            .map(|v| v.as_str().unwrap_or("").to_owned())
            .collect::<Vec<_>>();
        let tags = request
            .get("tags")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .map(|v| v.as_str().unwrap_or("").to_owned())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        self.with_col(|col| {
            let nt = col.get_notetype(notetype_id)?.or_invalid("note type")?;
            let mut note = nt.new_note();
            for (idx, value) in fields.iter().enumerate() {
                // `set_field` errors on out-of-range indices; pad defensively
                // so a mismatched field count can't abort the whole add.
                if idx < note.fields().len() {
                    note.set_field(idx, value.clone())?;
                }
            }
            note.tags = tags;
            let out = col.add_note(&mut note, deck_id)?;
            Ok(json!({ "noteId": note.id.0, "cards": out.output }))
        })
    }

    /// Check a note's fields before adding — the same check Anki's Add screen
    /// runs via `Collection::note_fields_check`. Returns `{state}` where state
    /// is: 0=normal, 1=empty first field, 2=duplicate first field, 3=missing
    /// cloze, 4=notetype not cloze, 5=field not cloze. The UI uses this to
    /// warn the user before creating a duplicate note (the cause of the 1-card
    /// sync divergence when the same content exists on the server with a
    /// different GUID). `request` is `{notetypeId, fields: [str]}`.
    pub fn check_note_fields(&self, request: &Value) -> Result<Value, String> {
        let notetype_id = NotetypeId(i64_field(request, "notetypeId")?);
        let fields = request
            .get("fields")
            .and_then(Value::as_array)
            .ok_or_else(|| "missing 'fields' array".to_string())?
            .iter()
            .map(|v| v.as_str().unwrap_or("").to_owned())
            .collect::<Vec<_>>();
        self.with_col(|col| {
            let nt = col.get_notetype(notetype_id)?.or_invalid("note type")?;
            let mut note = nt.new_note();
            for (idx, value) in fields.iter().enumerate() {
                if idx < note.fields().len() {
                    note.set_field(idx, value.clone())?;
                }
            }
            let state = col.note_fields_check(&note)?;
            Ok(json!({ "state": state as i32 }))
        })
    }

    // --- Export --------------------------------------------------------------

    /// Export a deck (and its subdecks) to an `.apkg` package, like AnkiDroid's
    /// Export. Writes the file into the OS temp dir and returns its absolute
    /// path plus the note count, so the platform layer can hand it to a share
    /// sheet. `request` is `{deckId, deckName, withScheduling, withMedia,
    /// withDeckConfigs}`.
    pub fn export_deck(&self, request: &Value) -> Result<Value, String> {
        let deck_id = DeckId(i64_field(request, "deckId")?);
        let deck_name = request
            .get("deckName")
            .and_then(Value::as_str)
            .unwrap_or("export");
        let with_scheduling = request
            .get("withScheduling")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let with_media = request
            .get("withMedia")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let with_deck_configs = request
            .get("withDeckConfigs")
            .and_then(Value::as_bool)
            .unwrap_or(true);

        self.with_col(|col| {
            let options = ExportAnkiPackageOptions {
                with_scheduling,
                with_deck_configs,
                with_media,
                legacy: false,
            };
            let search = SearchNode::from_deck_id(deck_id, true);
            let path = export_path_for(deck_name);
            let notes = col.export_apkg(&path, options, search, None)?;
            Ok(json!({ "path": path, "notes": notes }))
        })
    }

    /// Import an `.apkg` package into the collection, like AnkiDroid's Import.
    /// `request` is `{packagePath, mergeNotetypes?, withScheduling?,
    /// withDeckConfigs?}`. rslib's `import_apkg` handles the full zip extract,
    /// note/notetype merge, deck creation, media restore, and USN stamping
    /// exactly like the desktop importer. Returns a one-line summary of what
    /// landed: added / updated / duplicates / conflicts / foundNotes.
    pub fn import_apkg(&self, request: &Value) -> Result<Value, String> {
        let package_path = str_field(request, "packagePath")?;
        let merge_notetypes = request
            .get("mergeNotetypes")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let with_scheduling = request
            .get("withScheduling")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let with_deck_configs = request
            .get("withDeckConfigs")
            .and_then(Value::as_bool)
            .unwrap_or(true);

        self.with_col(|col| {
            let options = anki_proto::import_export::ImportAnkiPackageOptions {
                merge_notetypes,
                with_scheduling,
                with_deck_configs,
                ..Default::default()
            };
            let out = col.import_apkg(&package_path, options)?;
            let log = out.output;
            Ok(json!({
                "added": log.new.len(),
                "updated": log.updated.len(),
                "duplicates": log.duplicate.len(),
                "conflicts": log.conflicting.len(),
                "foundNotes": log.found_notes,
            }))
        })
    }

    // --- Sync state -----------------------------------------------------------

    /// Per-deck pending-sync counts, mirroring the ForkiCards plugin's deck badges:
    /// `added` = cards created (id newer) since the last sync, `changed` =
    /// older cards whose mod is newer than the last sync. The last-sync stamp
    /// is rslib's own `col.ls`, and the collection-wide "has changes" comes
    /// from rslib's `sync_status_offline`, so this never desyncs from the real
    /// sync machinery. `decks` lists each deck's *own* cards (not rolled up
    /// into parents), matching the plugin's per-row badge semantics.
    pub fn pending_changes(&self) -> Result<Value, String> {
        self.with_col(|col| {
            // rslib's authoritative collection-wide signal.
            let has_changes = !matches!(
                col.sync_status_offline()?,
                anki_proto::sync::sync_status_response::Required::NoChanges
            );

            let db = col.storage.db();
            let last_ms: i64 = db
                .query_row("select ls from col", [], |row| row.get(0))
                .unwrap_or(0);

            // Only count cards pending UPLOAD — i.e. locally modified since the
            // last sync, which Anki marks with `usn = -1`. Cards DOWNLOADED from
            // the server arrive with the server's usn (>= 0), so they're excluded
            // here (they're already in KelmaSync). The earlier heuristic keyed off
            // creation/mod time vs. the last-sync stamp, which wrongly flagged
            // freshly downloaded cards (created on another device after this
            // device's previous sync) as pending.

            // added: locally-created cards not yet uploaded (card id is creation ms)
            let mut added: std::collections::HashMap<i64, i64> = std::collections::HashMap::new();
            {
                let mut stmt = db.prepare(
                    "select did, count(*) from cards where usn = -1 and id > ? group by did",
                )?;
                let rows = stmt.query_map(params![last_ms], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
                })?;
                for r in rows {
                    if let Ok((did, cnt)) = r {
                        added.insert(did, cnt);
                    }
                }
            }

            // changed: pre-existing cards edited/reviewed locally, not yet uploaded
            let mut changed: std::collections::HashMap<i64, i64> = std::collections::HashMap::new();
            {
                let mut stmt = db.prepare(
                    "select did, count(*) from cards where usn = -1 and id <= ? group by did",
                )?;
                let rows = stmt.query_map(params![last_ms], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
                })?;
                for r in rows {
                    if let Ok((did, cnt)) = r {
                        changed.insert(did, cnt);
                    }
                }
            }

            // Emit one entry per deck id that has any pending cards (own cards
            // only — the plugin deliberately does not roll children into parents
            // so each row's badge reflects just that deck).
            let mut decks: Vec<Value> = Vec::new();
            let dids: std::collections::BTreeSet<i64> =
                added.keys().chain(changed.keys()).copied().collect();
            for did in dids {
                let a = added.get(&did).copied().unwrap_or(0);
                let c = changed.get(&did).copied().unwrap_or(0);
                if a == 0 && c == 0 {
                    continue;
                }
                decks.push(json!({ "deckId": did, "added": a, "changed": c }));
            }

            Ok(json!({
                "hasChanges": has_changes,
                "lastSyncMs": last_ms,
                "decks": decks,
            }))
        })
    }

    /// Persist sync credentials in a device-local sidecar, not Anki's `config`
    /// table. Standard Anki sync transmits all config entries, which would leak
    /// host keys and let another device overwrite this device's server choice.
    /// The legacy config entry is migrated once and then removed.
    pub fn get_sync_auth(&self) -> Result<Value, String> {
        let collection_path = self
            .inner
            .lock()
            .map_err(|_| "session poisoned".to_string())?
            .collection_path
            .clone();
        if let Ok(bytes) = std::fs::read(sync_auth_path(&collection_path)) {
            return Ok(serde_json::from_slice(&bytes).unwrap_or(Value::Null));
        }

        let legacy = self.with_col(|col| {
            let row: Option<Vec<u8>> = col
                .storage
                .db()
                .query_row(
                    "select val from config where key = 'kelmaSyncAuth'",
                    [],
                    |row| row.get(0),
                )
                .ok();
            col.storage
                .db()
                .execute("delete from config where key = 'kelmaSyncAuth'", [])?;
            Ok(row
                .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                .unwrap_or(Value::Null))
        })?;
        if !legacy.is_null() {
            save_sync_auth_file(&collection_path, &legacy)?;
        }
        Ok(legacy)
    }

    pub fn set_sync_auth(&self, request: &Value) -> Result<Value, String> {
        let mut value = json!({
            "hkey": str_field(request, "hkey")?,
            "endpoint": str_field(request, "endpoint")?,
            "protocol": sync_protocol(request),
        });
        if let Some(profile_id) = request.get("profileId").and_then(Value::as_str) {
            value["profileId"] = json!(profile_id);
        }
        if let Some(account_name) = request.get("accountName").and_then(Value::as_str) {
            value["accountName"] = json!(account_name);
        }
        let collection_path = self
            .inner
            .lock()
            .map_err(|_| "session poisoned".to_string())?
            .collection_path
            .clone();
        save_sync_auth_file(&collection_path, &value)?;
        self.with_col(|col| {
            col.storage
                .db()
                .execute("delete from config where key = 'kelmaSyncAuth'", [])?;
            Ok(())
        })?;
        Ok(json!({ "stored": true }))
    }

    pub fn clear_sync_auth(&self) -> Result<Value, String> {
        let collection_path = self
            .inner
            .lock()
            .map_err(|_| "session poisoned".to_string())?
            .collection_path
            .clone();
        match std::fs::remove_file(sync_auth_path(&collection_path)) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("remove sync credentials: {error}")),
        }
        self.with_col(|col| {
            col.storage
                .db()
                .execute("delete from config where key = 'kelmaSyncAuth'", [])?;
            Ok(())
        })?;
        Ok(json!({ "cleared": true }))
    }

    pub fn get_sync_profile_identity(&self) -> Result<Value, String> {
        let collection_path = self
            .inner
            .lock()
            .map_err(|_| "session poisoned".to_string())?
            .collection_path
            .clone();
        match std::fs::read(sync_profile_identity_path(&collection_path)) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes).unwrap_or(Value::Null)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Value::Null),
            Err(error) => Err(format!("read sync profile identity: {error}")),
        }
    }

    pub fn set_sync_profile_identity(&self, request: &Value) -> Result<Value, String> {
        let value = json!({ "serverKey": str_field(request, "serverKey")? });
        let collection_path = self
            .inner
            .lock()
            .map_err(|_| "session poisoned".to_string())?
            .collection_path
            .clone();
        save_json_sidecar(
            &sync_profile_identity_path(&collection_path),
            &value,
            "sync profile identity",
        )?;
        Ok(value)
    }

    pub fn get_sync_profile_registry(&self) -> Result<Value, String> {
        let collection_path = self
            .inner
            .lock()
            .map_err(|_| "session poisoned".to_string())?
            .collection_path
            .clone();
        match std::fs::read(sync_profile_registry_path(&collection_path)) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes).unwrap_or_else(|_| json!({}))),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(json!({})),
            Err(error) => Err(format!("read sync profile registry: {error}")),
        }
    }

    pub fn set_sync_profile_registry(&self, request: &Value) -> Result<Value, String> {
        let collection_path = self
            .inner
            .lock()
            .map_err(|_| "session poisoned".to_string())?
            .collection_path
            .clone();
        save_json_sidecar(
            &sync_profile_registry_path(&collection_path),
            request,
            "sync profile registry",
        )?;
        Ok(json!({ "stored": true }))
    }

    pub fn get_scheduling_mode(&self) -> Result<Value, String> {
        self.with_col(|col| {
            let row: Option<Vec<u8>> = col
                .storage
                .db()
                .query_row(
                    "select val from config where key = 'forkiCardsSchedulingMode'",
                    [],
                    |row| row.get(0),
                )
                .ok();
            let mode = row
                .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                .and_then(|v| v.as_str().map(str::to_string))
                .unwrap_or_else(|| "server_fsrs".to_string());
            Ok(json!({ "mode": if mode == "local_anki" { "local_anki" } else { "server_fsrs" } }))
        })
    }

    pub fn set_scheduling_mode(&self, request: &Value) -> Result<Value, String> {
        let requested = request
            .get("mode")
            .and_then(Value::as_str)
            .unwrap_or("server_fsrs");
        let mode = if requested == "local_anki" {
            "local_anki"
        } else {
            "server_fsrs"
        };
        self.with_col(|col| {
            let val = serde_json::to_vec(&json!(mode))?;
            col.storage.db().execute(
                "insert or replace into config (key, usn, mtime_secs, val) \
                 values ('forkiCardsSchedulingMode', 0, ?, ?)",
                params![TimestampSecs::now().0, val],
            )?;
            Ok(json!({ "mode": mode }))
        })
    }

    /// Local collection manifest in the normalized shape used by the compare
    /// view. The server side adapts KelmaSync v2's resource manifest into this
    /// same shape; no legacy Anki-wire inspect endpoint is involved.
    pub fn local_manifest(&self) -> Result<Value, String> {
        use sha2::{Digest, Sha256};
        use std::collections::HashMap;

        // Clone the media.db path so we can query it outside `with_col` (which
        // borrows the collection). The media.db is a separate SQLite file.
        let media_db_path = {
            let guard = self
                .inner
                .lock()
                .map_err(|_| "session poisoned".to_string())?;
            guard.media_db_path.clone()
        };

        // Collection queries run inside `with_col` so rusqlite::Error converts
        // to AnkiError (rslib implements From<rusqlite::Error>) and then to
        // String values are normalized before comparison.
        let mut manifest = self.with_col(|col| {
            let db = col.storage.db();

            // Collection-level meta.
            let (mod_, scm, usn, ver): (i64, i64, i64, i64) = db
                .query_row("SELECT mod, scm, usn, ver FROM col", [], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                })
                .unwrap_or((0, 0, 0, 0));

            let mut deck_names: HashMap<i64, String> = HashMap::new();
            // Schema 15+ stores decks in a normalized table. Fall back to the
            // legacy col.decks JSON for old collections.
            if let Ok(mut stmt) = db.prepare("SELECT id, name FROM decks") {
                let rows =
                    stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
                for row in rows {
                    let (id, name) = row?;
                    deck_names.insert(id, name);
                }
            } else {
                let decks_json: String = db
                    .query_row("SELECT decks FROM col", [], |r| r.get(0))
                    .unwrap_or_default();
                let deck_map: HashMap<String, Value> =
                    serde_json::from_str(&decks_json).unwrap_or_default();
                for (_key, val) in &deck_map {
                    if let (Some(id), Some(name)) = (
                        val.get("id").and_then(|v| v.as_i64()),
                        val.get("name").and_then(|v| v.as_str()),
                    ) {
                        deck_names.insert(id, name.to_string());
                    }
                }
            }

            // Per-deck card counts.
            let mut card_counts: HashMap<i64, i64> = HashMap::new();
            {
                let mut stmt = db.prepare("SELECT did, COUNT(*) FROM cards GROUP BY did")?;
                let rows =
                    stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?;
                for row in rows {
                    let (did, cnt) = row?;
                    card_counts.insert(did, cnt);
                }
            }

            // DISTINCT collapses multiple card templates for one note in a
            // deck, while retaining notes whose cards span multiple decks.
            let mut deck_hashes: HashMap<i64, Sha256> = HashMap::new();
            let mut deck_note_counts: HashMap<i64, i64> = HashMap::new();
            let mut deck_mods: HashMap<i64, i64> = HashMap::new();
            // Per-note deck membership + card counts, keyed by nid so
            // duplicate/empty GUID notes don't collapse into one entry.
            let mut note_decks: HashMap<i64, Vec<i64>> = HashMap::new();
            let mut note_cards: HashMap<i64, HashMap<i64, i64>> = HashMap::new();
            {
                let mut stmt = db.prepare(
                    "SELECT DISTINCT c.did, n.guid, n.mod, n.id, n.flds \
                     FROM cards c JOIN notes n ON c.nid = n.id \
                     ORDER BY c.did, n.guid, n.id",
                )?;
                let rows = stmt.query_map([], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, String>(4)?,
                    ))
                })?;
                for row in rows {
                    let (did, guid, nmod, nid, flds) = row?;
                    note_decks.entry(nid).or_default().push(did);
                    *deck_note_counts.entry(did).or_default() += 1;
                    deck_mods
                        .entry(did)
                        .and_modify(|current| *current = (*current).max(nmod))
                        .or_insert(nmod);
                    let hasher = deck_hashes.entry(did).or_default();
                    hasher.update(guid.as_bytes());
                    hasher.update(b"\x1f");
                    hasher.update(nmod.to_le_bytes());
                    hasher.update(b"\x1f");
                    hasher.update(flds.as_bytes());
                    hasher.update(b"\x1e");
                }
            }
            {
                let mut stmt = db.prepare(
                    "SELECT n.id, c.did, COUNT(*) \
                     FROM cards c JOIN notes n ON c.nid = n.id \
                     GROUP BY n.id, c.did",
                )?;
                let rows = stmt.query_map([], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                    ))
                })?;
                for row in rows {
                    let (nid, did, cnt) = row?;
                    note_cards.entry(nid).or_default().insert(did, cnt);
                }
            }

            // Build the deck list, sorted by name.
            let mut decks: Vec<Value> = deck_names
                .iter()
                .map(|(id, name)| {
                    let cards = card_counts.get(id).copied().unwrap_or(0);
                    let notes = deck_note_counts.get(id).copied().unwrap_or(0);
                    let max_mod = deck_mods.get(id).copied().unwrap_or(0);
                    let hash = deck_hashes
                        .get(id)
                        .map(|h| {
                            let h = h.clone();
                            let result = h.finalize();
                            let mut hex = String::with_capacity(result.len() * 2);
                            for b in result {
                                hex.push_str(&format!("{b:02x}"));
                            }
                            format!("sha256:{hex}")
                        })
                        .unwrap_or_else(|| {
                            let result = Sha256::digest([]);
                            let mut hex = String::with_capacity(result.len() * 2);
                            for b in result {
                                hex.push_str(&format!("{b:02x}"));
                            }
                            format!("sha256:{hex}")
                        });
                    json!({
                        "id": id,
                        "name": name,
                        "cards": cards,
                        "notes": notes,
                        "mod": max_mod,
                        "hash": hash,
                    })
                })
                .collect();
            decks.sort_by(|a, b| {
                a["name"]
                    .as_str()
                    .unwrap_or("")
                    .to_lowercase()
                    .cmp(&b["name"].as_str().unwrap_or("").to_lowercase())
            });

            // Full notes list (the drill-in diff data).
            let mut notes: Vec<Value> = Vec::new();
            {
                let mut stmt =
                    db.prepare("SELECT id, guid, mid, mod, flds, tags FROM notes ORDER BY guid")?;
                let rows = stmt.query_map([], |r| {
                    let nid: i64 = r.get(0)?;
                    let guid: String = r.get(1)?;
                    let flds: String = r.get(4)?;
                    let tags: String = r.get(5)?;
                    let decks = note_decks.remove(&nid).unwrap_or_default();
                    let card_map = note_cards.remove(&nid).unwrap_or_default();
                    let cards_per_deck: Vec<i64> = decks
                        .iter()
                        .map(|did| card_map.get(did).copied().unwrap_or(0))
                        .collect();
                    let fields = flds.split('\u{1f}').map(str::to_string).collect::<Vec<_>>();
                    let tags = tags
                        .split_whitespace()
                        .map(str::to_string)
                        .collect::<Vec<_>>();
                    Ok(json!({
                        "guid": guid,
                        "nid": nid,
                        "mid": r.get::<_, i64>(2)?,
                        "mod": r.get::<_, i64>(3)?,
                        "decks": decks,
                        "cards_per_deck": cards_per_deck,
                        "hash": v2_note_checksum(&fields, &tags),
                        "preview": note_preview(&flds),
                    }))
                })?;
                for row in rows {
                    notes.push(row?);
                }
            }

            let ts = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);

            Ok(json!({
                "ts": ts,
                "mod": mod_,
                "scm": scm,
                "usn": usn,
                "schema": ver,
                "decks": decks,
                "notes": notes,
            }))
        })?;

        // Media.db summary (may not exist on a fresh install).
        manifest["media"] = media_manifest_from_path(&media_db_path);

        Ok(manifest)
    }

    /// Fetch and adapt the KelmaSync v2 manifest for the visible compare view.
    /// No legacy Anki-wire inspect endpoint is involved.
    pub fn server_manifest(&self, request: &Value) -> Result<Value, String> {
        let token = str_field(request, "hkey")?;
        let endpoint = str_field(request, "endpoint")?;
        let manifest = v2_json("GET", &endpoint, "/v2/sync/manifest", Some(&token), None)?;
        Ok(v2_manifest_for_compare(&manifest))
    }

    /// Full field/card content for one *local* note, by nid (preferred) or
    /// guid. Mirrors the server's `NoteDetail` shape for the compare drill-in.
    /// `request` is `{nid?, guid?}`.
    pub fn local_note_detail(&self, request: &Value) -> Result<Value, String> {
        let nid = request.get("nid").and_then(Value::as_i64).unwrap_or(0);
        let guid = request.get("guid").and_then(Value::as_str).unwrap_or("");
        self.with_col(|col| {
            let db = col.storage.db();
            let row: Option<(i64, String, i64, i64, String, String)> = if nid != 0 {
                db.query_row(
                    "SELECT id, guid, mid, mod, flds, tags FROM notes WHERE id = ?",
                    [nid],
                    |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            r.get(5)?,
                        ))
                    },
                )
                .optional()?
            } else {
                db.query_row(
                    "SELECT id, guid, mid, mod, flds, tags FROM notes WHERE guid = ?",
                    [guid],
                    |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            r.get(5)?,
                        ))
                    },
                )
                .optional()?
            };
            let Some((nid_, guid_, mid, mod_, flds, tags)) = row else {
                return Ok(Value::Null);
            };
            let mut cards: Vec<Value> = Vec::new();
            {
                let mut stmt =
                    db.prepare("SELECT ord, did FROM cards WHERE nid = ? ORDER BY ord")?;
                let rows = stmt.query_map([nid_], |r| {
                    Ok(json!({ "ord": r.get::<_, i64>(0)?, "did": r.get::<_, i64>(1)? }))
                })?;
                for row in rows {
                    cards.push(row?);
                }
            }
            Ok(json!({
                "guid": guid_, "nid": nid_, "mid": mid, "mod": mod_,
                "flds": flds, "tags": tags, "cards": cards,
            }))
        })
    }

    /// Fetch one note's full content through KelmaSync v2. `request` is
    /// `{hkey, endpoint, guid}`; v2 resources are GUID-addressed.
    pub fn server_note_detail(&self, request: &Value) -> Result<Value, String> {
        let token = str_field(request, "hkey")?;
        let endpoint = str_field(request, "endpoint")?;
        let guid = request.get("guid").and_then(Value::as_str).unwrap_or("");
        if guid.is_empty() {
            return Ok(Value::Null);
        }
        let path = format!("/v2/notes/{}", urlencode(guid));
        let note = match v2_json("GET", &endpoint, &path, Some(&token), None) {
            Ok(note) => note,
            Err(error) if error.contains("404") => return Ok(Value::Null),
            Err(error) => return Err(error),
        };
        let fields = note
            .get("fields")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join("\u{1f}");
        let tags = note
            .get("tags")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(" ");
        let modified = v2_server_modified_secs(&note, None);
        Ok(json!({
            "guid": guid,
            "nid": request.get("nid").and_then(Value::as_i64).unwrap_or(0),
            "mid": note.get("notetype_id").and_then(Value::as_i64).unwrap_or(0),
            "mod": modified,
            "flds": fields,
            "tags": tags,
            "cards": [],
        }))
    }

    /// Force a local note onto its KelmaSync v2 GUID resource.
    pub fn write_server_note(&self, request: &Value) -> Result<Value, String> {
        let token = str_field(request, "hkey")?;
        let endpoint = str_field(request, "endpoint")?;
        let note = request.get("note").ok_or("missing 'note'")?;
        let guid = note.get("guid").and_then(Value::as_str).unwrap_or("");
        if guid.is_empty() {
            return Err("cannot push a note with an empty GUID".into());
        }
        let fields = note
            .get("flds")
            .and_then(Value::as_str)
            .unwrap_or("")
            .split('\u{1f}')
            .map(str::to_string)
            .collect::<Vec<_>>();
        let tags = note
            .get("tags")
            .and_then(Value::as_str)
            .unwrap_or("")
            .split_whitespace()
            .map(str::to_string)
            .collect::<Vec<_>>();
        let modified = note
            .get("mod")
            .and_then(Value::as_i64)
            .unwrap_or_else(|| TimestampSecs::now().0);
        let body = json!({
            "notetype_id": note.get("mid").and_then(Value::as_i64).unwrap_or(0),
            "fields": fields,
            "tags": tags,
            "client_modified_at": rfc3339_from_secs(modified),
            "base_checksum": "",
        });
        let url = format!(
            "{}/v2/notes/{}",
            endpoint.trim_end_matches('/'),
            urlencode(guid)
        );
        block_on(async {
            let response = web_client()
                .put(url)
                .bearer_auth(&token)
                .header("user-agent", forki_client_label())
                .header("force-override", "true")
                .json(&body)
                .send()
                .await
                .map_err(|error| format!("v2 force note: {error}"))?;
            let status = response.status();
            let text = response
                .text()
                .await
                .map_err(|error| format!("v2 force note response: {error}"))?;
            if !status.is_success() {
                return Err(format!("v2 force note failed ({status}): {text}"));
            }
            Ok(())
        })?;
        Ok(json!({
            "action": "updated",
            "nid": note.get("nid").and_then(Value::as_i64).unwrap_or(0),
            "usn": 0,
            "cards_added": [],
            "cards_deleted": [],
        }))
    }

    /// Update a local note to match a server note ("accept server"). `request`
    /// is `{nid, server}` where `server` is a NoteDetail shape. Uses rslib's
    /// `update_notes`, which regenerates cards. Returns `{saved:true}`.
    pub fn accept_server_note(&self, request: &Value) -> Result<Value, String> {
        let nid = i64_field(request, "nid")?;
        let server = request.get("server").ok_or("missing 'server'")?;
        let flds = server
            .get("flds")
            .and_then(Value::as_str)
            .unwrap_or("")
            .split('\u{1f}')
            .map(|s| s.to_owned())
            .collect::<Vec<_>>();
        let tags = server
            .get("tags")
            .and_then(Value::as_str)
            .unwrap_or("")
            .split_whitespace()
            .map(|s| s.to_owned())
            .collect::<Vec<_>>();
        let mid = server.get("mid").and_then(Value::as_i64).unwrap_or(0);
        self.with_col(|col| {
            let current = col.get_note(anki_proto::notes::NoteId { nid })?;
            let _ = col.update_notes(anki_proto::notes::UpdateNotesRequest {
                notes: vec![anki_proto::notes::Note {
                    id: nid,
                    guid: current.guid,
                    notetype_id: mid,
                    mtime_secs: 0,
                    usn: 0,
                    tags,
                    fields: flds,
                }],
                skip_undo_entry: false,
            })?;
            Ok(json!({ "saved": true }))
        })
    }

    /// Assign a unique GUID to a local note that lacks one (fixes empty-GUID
    /// duplicate ambiguity). `request` is `{nid}`. Returns `{guid}`.
    pub fn generate_note_guid(&self, request: &Value) -> Result<Value, String> {
        let nid = i64_field(request, "nid")?;
        self.with_col(|col| {
            let new_guid = gen_guid();
            col.storage
                .db()
                .execute("UPDATE notes SET guid = ? WHERE id = ?", (&new_guid, nid))?;
            Ok(json!({ "guid": new_guid }))
        })
    }

    /// Exchange username/password for either a KelmaSync v2 bearer token or
    /// an Anki-compatible host key. The persisted `protocol` selects all later
    /// collection/media operations; missing protocol defaults to Kelma v2.
    pub fn sync_login(&self, request: &Value) -> Result<Value, String> {
        let username = str_field(request, "username")?;
        let password = str_field(request, "password")?;
        let endpoint = str_field(request, "endpoint")?;
        let protocol = sync_protocol(request);
        let hkey = if protocol == "ankiweb" {
            block_on(anki::sync::login::sync_login(
                username,
                password,
                Some(endpoint.clone()),
                web_client(),
            ))
            .map_err(|e| format!("Anki-compatible sync login: {e:?}"))?
            .hkey
        } else {
            let resp = v2_json(
                "POST",
                &endpoint,
                "/v2/auth/login",
                None,
                Some(json!({
                    "username": username,
                    "password": password,
                    "client_label": forki_client_label(),
                })),
            )?;
            resp.get("token")
                .and_then(Value::as_str)
                .ok_or_else(|| "v2 login response missing token".to_string())?
                .to_string()
        };
        Ok(json!({ "hkey": hkey, "endpoint": endpoint, "protocol": protocol }))
    }

    /// Run a complete KelmaSync v2 content sync:
    /// - compares and pulls new/updated decks, notetypes, notes, and cards;
    /// - applies cards by logical identity `(note_guid, ord)` with crt-aware due;
    /// - uploads mobile-authored metadata, notes, reviews, and deletions;
    /// - applies scoped tombstones and requires explicit choices for ties or
    ///   deletion-vs-local-edit conflicts.
    pub fn sync_collection(&self, request: &Value) -> Result<Value, String> {
        let token = str_field(request, "hkey")?;
        let endpoint = str_field(request, "endpoint")?;
        let allow_deletions = request
            .get("allowDeletions")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let conflict_policy = request
            .get("conflictPolicy")
            .and_then(Value::as_str)
            .unwrap_or("");
        if sync_protocol(request) == "ankiweb" {
            return self.anki_sync_collection(request);
        }
        let scheduling_mode = request
            .get("schedulingMode")
            .and_then(Value::as_str)
            .unwrap_or("server_fsrs");
        let outcome = self.v2_sync_collection(
            &endpoint,
            &token,
            allow_deletions,
            conflict_policy,
            scheduling_mode,
            true,
        )?;
        Ok(json!({
            "required": if outcome.changed { "normalSyncRequired" } else { "noChanges" },
            "uploadOk": false,
            "downloadOk": false,
            "serverMessage": outcome.message,
            "newEndpoint": Value::Null,
        }))
    }

    fn anki_sync_collection(&self, request: &Value) -> Result<Value, String> {
        use anki::sync::collection::normal::SyncActionRequired;

        let auth = sync_auth_from(request)?;
        let output = self.with_col_result(|col| {
            block_on(col.normal_sync(auth, web_client()))
                .map_err(|e| format!("Anki-compatible collection sync: {e:?}"))
        })?;
        let (required, upload_ok, download_ok) = match output.required {
            SyncActionRequired::NoChanges => ("noChanges", false, false),
            SyncActionRequired::NormalSyncRequired => ("normalSyncRequired", false, false),
            SyncActionRequired::FullSyncRequired {
                upload_ok,
                download_ok,
            } => ("fullSyncRequired", upload_ok, download_ok),
        };
        Ok(json!({
            "required": required,
            "uploadOk": upload_ok,
            "downloadOk": download_ok,
            "serverMessage": output.server_message,
            "newEndpoint": output.new_endpoint,
        }))
    }

    fn v2_sync_collection(
        &self,
        endpoint: &str,
        token: &str,
        allow_deletions: bool,
        conflict_policy: &str,
        scheduling_mode: &str,
        refresh_projections: bool,
    ) -> Result<V2SyncOutcome, String> {
        let use_server_scheduling = scheduling_mode != "local_anki";
        let (collection_path, media_folder_path) = {
            let guard = self
                .inner
                .lock()
                .map_err(|_| "session poisoned".to_string())?;
            (
                guard.collection_path.clone(),
                guard.media_folder_path.clone(),
            )
        };
        let mut previous_state = load_v2_sync_state(&collection_path);
        // Account policy/profile resources are intentionally outside the
        // collection manifest. Retain their current versions with the same
        // account-scoped state so upgraded ForkiCards builds do not silently
        // operate on an obsolete FSRS or civil-day definition.
        previous_state.scheduler_profile = optional_v2_json(
            endpoint,
            "/v2/scheduler-profile",
            token,
            previous_state.scheduler_profile,
        )?;
        previous_state.study_day_policy =
            sync_v2_study_day_policy(endpoint, token, previous_state.study_day_policy)?;
        if let Some(policy) = &previous_state.study_day_policy {
            let timezone = policy
                .get("timezone_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let rollover = policy
                .get("day_start_hour")
                .and_then(Value::as_u64)
                .filter(|hour| *hour <= 23)
                .unwrap_or(4) as u32;
            if !timezone.is_empty() {
                // SAFETY: collection sync is serialized by the native session;
                // no scheduler work runs concurrently with this operation.
                unsafe { std::env::set_var("TZ", timezone) };
            }
            self.with_col(|col| {
                let mut preferences = col.get_preferences()?;
                if let Some(scheduling) = preferences.scheduling.as_mut() {
                    if scheduling.rollover != rollover {
                        scheduling.rollover = rollover;
                        col.set_preferences(preferences)?;
                    }
                }
                Ok(())
            })?;
        }
        let pushed_deletions =
            push_v2_pending_deletes(endpoint, token, &collection_path, &mut previous_state)?;
        let manifest = if let Some(cursor) = previous_state.server_time.clone() {
            let path = format!("/v2/sync/manifest?since={}", urlencode(&cursor));
            let incremental = v2_json("GET", endpoint, &path, Some(token), None)?;
            let no_server_changes = !v2_manifest_contains_changes(&incremental);
            let no_local_changes = no_server_changes
                && pushed_deletions == 0
                && !self.with_col_result(v2_has_local_sync_work)?;
            if no_local_changes {
                previous_state.server_time = incremental
                    .get("server_time")
                    .and_then(Value::as_str)
                    .filter(|value| rfc3339_to_secs(value).is_some())
                    .map(str::to_string)
                    .or(Some(cursor));
                save_existing_v2_sync_state(&collection_path, &previous_state)?;
                return Ok(V2SyncOutcome {
                    changed: false,
                    message: "v2 sync: no local or server collection changes".to_string(),
                });
            }
            // The current reconciliation code needs the full server baseline
            // when either side changed. No-change syncs—the overwhelmingly
            // common path—stay cursor-based and avoid the multi-megabyte full
            // manifest and complete SQLite scans.
            v2_json("GET", endpoint, "/v2/sync/manifest", Some(token), None)?
        } else {
            v2_json("GET", endpoint, "/v2/sync/manifest", Some(token), None)?
        };
        let review_sync_supported = manifest.get("reviews").is_some();
        // KelmaSync's authenticated UTC clock is authoritative for newest-wins.
        // Device/collection clocks can be wrong (or legacy records may have
        // been interpreted in local time), so they must not outrank a valid
        // upstream record merely by being implausibly far in the future.
        let server_utc_now = manifest
            .get("server_time")
            .and_then(Value::as_str)
            .and_then(rfc3339_to_secs);
        let deleted = self.with_col_result(|col| {
            apply_v2_tombstones(
                col,
                &manifest,
                &previous_state,
                &media_folder_path,
                allow_deletions,
            )
        })?;

        // Build local canonical note/card hashes in two SQL scans. Existing
        // resources are compared too: mobile must pull server edits, not only
        // resources missing from a fresh collection.
        let (
            local_notes,
            local_cards,
            local_notetypes,
            local_decks,
            local_reviews,
            local_study_days,
        ) = self.with_col_result(|col| {
            let notes = {
                let db = col.storage.db();
                let mut notes = HashMap::new();
                let mut stmt = db
                    .prepare("SELECT guid, mod, usn, flds, tags FROM notes WHERE guid <> ''")
                    .map_err(|e| format!("prepare local notes: {e}"))?;
                let rows = stmt
                    .query_map([], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, i64>(1)?,
                            row.get::<_, i64>(2)?,
                            row.get::<_, String>(3)?,
                            row.get::<_, String>(4)?,
                        ))
                    })
                    .map_err(|e| format!("query local notes: {e}"))?;
                for (guid, modified, usn, fields, tags) in rows.filter_map(Result::ok) {
                    let fields = fields
                        .split('\u{1f}')
                        .map(str::to_string)
                        .collect::<Vec<_>>();
                    let tags = tags
                        .split_whitespace()
                        .map(str::to_string)
                        .collect::<Vec<_>>();
                    notes.insert(
                        guid,
                        LocalV2Note {
                            checksum: v2_note_checksum(&fields, &tags),
                            modified: rfc3339_from_secs(modified),
                            usn,
                        },
                    );
                }
                notes
            };

            let cards = {
                let db = col.storage.db();
                let mut cards = HashMap::new();
                let mut stmt = db
                    .prepare(
                        "SELECT n.guid, c.ord, d.name, c.mod, c.usn, c.type, c.queue, \
                                coalesce((SELECT max(r.id) FROM revlog r WHERE r.cid=c.id AND r.ease BETWEEN 1 AND 4), 0) \
                         FROM cards c JOIN notes n ON n.id=c.nid JOIN decks d ON d.id=c.did \
                         WHERE n.guid <> ''",
                    )
                    .map_err(|e| format!("prepare local cards: {e}"))?;
                let rows = stmt
                    .query_map([], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, i64>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, i64>(3)?,
                            row.get::<_, i64>(4)?,
                            row.get::<_, i64>(5)?,
                            row.get::<_, i64>(6)?,
                            row.get::<_, i64>(7)?,
                        ))
                    })
                    .map_err(|e| format!("query local cards: {e}"))?;
                for (guid, ord, deck, modified, usn, card_type, queue, max_review_id) in
                    rows.filter_map(Result::ok)
                {
                    cards.insert(
                        format!("{guid}:{ord}"),
                        LocalV2Card {
                            checksum: v2_card_checksum(&guid, &deck, ord),
                            modified: rfc3339_from_secs(modified),
                            usn,
                            study_state: local_card_study_state(queue).to_string(),
                            card_type,
                            queue,
                            max_qualifying_review_id: max_review_id,
                        },
                    );
                }
                cards
            };
            let notetypes = local_v2_notetype_checksums(col)?;
            let decks = local_v2_deck_checksums(col)?;
            let reviews = if review_sync_supported {
                local_v2_reviews(col)?
            } else {
                HashMap::new()
            };
            let study_days = if review_sync_supported {
                local_v2_study_days(col)?
            } else {
                Vec::new()
            };
            Ok((notes, cards, notetypes, decks, reviews, study_days))
        })?;

        let server_notes = manifest
            .get("notes")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let server_note_checksums = server_notes
            .iter()
            .filter_map(|note| {
                Some((
                    note.get("guid")?.as_str()?.to_string(),
                    note.get("checksum")?.as_str()?.to_string(),
                ))
            })
            .collect::<HashMap<_, _>>();
        let server_note_guids = server_notes
            .iter()
            .filter_map(|note| note.get("guid").and_then(Value::as_str))
            .filter(|guid| {
                let server_checksum = server_note_checksums
                    .get(*guid)
                    .map(String::as_str)
                    .unwrap_or("");
                local_notes
                    .get(*guid)
                    .map(|local| local.checksum.as_str() != server_checksum)
                    .unwrap_or(true)
            })
            .map(str::to_string)
            .collect::<Vec<_>>();

        let mut content_conflicts = Vec::new();
        let mut server_card_ids = Vec::new();
        let mut server_card_content_keys = HashSet::new();
        let mut server_card_schedule_reset_keys = HashSet::new();
        let mut local_card_schedule_reset_push_keys = HashSet::new();
        let mut server_card_study_state_keys = HashSet::new();
        let mut server_card_due_date_keys = HashSet::new();
        for card in manifest
            .get("cards")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
        {
            let guid = card.get("note_guid").and_then(Value::as_str).unwrap_or("");
            let ord = card.get("ord").and_then(Value::as_i64).unwrap_or(0);
            let key = format!("{guid}:{ord}");
            let Some(local) = local_cards.get(&key) else {
                server_card_content_keys.insert(key.clone());
                if v2_schedule_reset_cutoff(&card) > 0 {
                    server_card_schedule_reset_keys.insert(key.clone());
                }
                if v2_due_date_override(&card) > 0 {
                    server_card_due_date_keys.insert(key.clone());
                }
                server_card_study_state_keys.insert(key);
                if let Some(card_id) = card.get("card_id").and_then(Value::as_i64) {
                    server_card_ids.push(card_id);
                }
                continue;
            };

            // Card structure/scheduling and durable study state deliberately use
            // separate clocks and conflict decisions. In particular, an Anki
            // review updates c.mod without being an unsuspension.
            let server_checksum = card.get("checksum").and_then(Value::as_str).unwrap_or("");
            let structural_difference = server_checksum != local.checksum;
            let newest = v2_newest_side(&local.modified, &card, server_utc_now);
            let server_is_newer = newest == Some(V2NewestSide::Server);
            let local_is_newer = newest == Some(V2NewestSide::Local);
            let pull_content = if structural_difference && local.usn == -1 {
                if server_is_newer || conflict_policy == "server" {
                    true
                } else if local_is_newer || conflict_policy == "local" {
                    false
                } else {
                    content_conflicts.push(format!("card {key}"));
                    false
                }
            } else if use_server_scheduling {
                structural_difference || server_is_newer
            } else {
                // Local Anki scheduling mode ignores server FSRS projection-only
                // card updates. Structural changes (deck/logical card identity)
                // are still pulled, but applying the card below preserves the
                // local rslib scheduling fields.
                structural_difference
            };
            if pull_content {
                server_card_content_keys.insert(key.clone());
            }

            let local_reset_cutoff = effective_local_schedule_reset_cutoff(
                local.card_type,
                local.queue,
                local.max_qualifying_review_id,
                previous_state.schedule_resets.get(&key),
            );
            let server_reset_cutoff = v2_schedule_reset_cutoff(&card);
            match reconcile_v2_schedule_reset(local_reset_cutoff, server_reset_cutoff) {
                V2ScheduleResetDecision::Pull => {
                    server_card_schedule_reset_keys.insert(key.clone());
                }
                V2ScheduleResetDecision::Push => {
                    local_card_schedule_reset_push_keys.insert(key.clone());
                }
                V2ScheduleResetDecision::Equal
                    if server_reset_cutoff > 0
                        || previous_state.schedule_resets.contains_key(&key) =>
                {
                    previous_state.schedule_resets.insert(
                        key.clone(),
                        (
                            server_reset_cutoff,
                            v2_schedule_reset_modified_at(&card).to_string(),
                        ),
                    );
                }
                V2ScheduleResetDecision::Equal => {}
            }

            let server_due_date = v2_due_date_override(&card);
            let saved_due_date = previous_state
                .due_date_overrides
                .get(&key)
                .map(|(due_at_ms, _)| *due_at_ms);
            // ForkiCards currently receives manual due dates but does not expose
            // a local Set Due Date action. A differing server component is
            // therefore authoritative and must not be compared against c.mod,
            // which ordinary reviews also advance.
            if saved_due_date != Some(server_due_date)
                && (server_due_date > 0 || saved_due_date.is_some())
            {
                server_card_due_date_keys.insert(key.clone());
                if use_server_scheduling {
                    // Clearing an override restores the server projection's due
                    // value, so the scheduling component must be applied too.
                    server_card_content_keys.insert(key.clone());
                }
            }

            let baseline = previous_state.study_states.get(&key);
            match reconcile_v2_study_state(
                &local.study_state,
                &local.modified,
                baseline,
                &card,
                server_utc_now,
                conflict_policy,
            ) {
                V2StudyStateDecision::Pull => {
                    server_card_study_state_keys.insert(key.clone());
                }
                V2StudyStateDecision::KeepLocal => {}
                V2StudyStateDecision::Conflict => {
                    content_conflicts.push(format!("card study state {key}"));
                }
                V2StudyStateDecision::Converged => {
                    if let Some(baseline) = previous_state.study_states.get_mut(&key) {
                        // Both sides independently reached the same state. Advance
                        // the snapshot now so the upload scan does not send a
                        // redundant state write because an old baseline differs.
                        *baseline = (
                            v2_card_study_state(&card).to_string(),
                            v2_study_state_modified_at(&card).to_string(),
                        );
                    }
                }
            }

            if (server_card_content_keys.contains(&key)
                || server_card_schedule_reset_keys.contains(&key)
                || server_card_study_state_keys.contains(&key)
                || server_card_due_date_keys.contains(&key))
                && card.get("card_id").and_then(Value::as_i64).is_some()
            {
                server_card_ids.push(card.get("card_id").and_then(Value::as_i64).unwrap());
            }
        }
        if !content_conflicts.is_empty() && conflict_policy.is_empty() {
            return Err(format!(
                "KELMA_CONTENT_CONFIRM:{}",
                content_conflicts.join(", ")
            ));
        }

        let server_notetype_ids = manifest
            .get("notetypes")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|n| {
                let id = n.get("notetype_id").and_then(Value::as_i64).unwrap_or(0);
                let checksum = n.get("checksum").and_then(Value::as_str).unwrap_or("");
                local_notetypes
                    .get(&id)
                    .map(|local| local != checksum)
                    .unwrap_or(true)
            })
            .filter_map(|n| n.get("notetype_id").and_then(Value::as_i64))
            .collect::<Vec<_>>();
        let server_deck_names = manifest
            .get("decks")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|d| {
                let name = d.get("name").and_then(Value::as_str).unwrap_or("");
                let checksum = d.get("checksum").and_then(Value::as_str).unwrap_or("");
                local_decks
                    .get(name)
                    .map(|local| local != checksum)
                    .unwrap_or(true)
            })
            .filter_map(|d| d.get("name").and_then(Value::as_str).map(str::to_string))
            .collect::<Vec<_>>();

        // Review history is append-only. Presence of the manifest key is the
        // capability marker, so an upgraded mobile client can still talk to an
        // older self-hosted server without sending unknown batch fields.
        let server_review_checksums = manifest
            .get("reviews")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|review| {
                Some((
                    review.get("review_id")?.as_i64()?,
                    review.get("checksum")?.as_str()?.to_string(),
                ))
            })
            .collect::<HashMap<_, _>>();
        let mut review_conflicts = Vec::new();
        for (review_id, server_checksum) in &server_review_checksums {
            if let Some(local) = local_reviews.get(review_id) {
                let still_has_portable_card = !local.note_guid.is_empty();
                // Anki deliberately retains revlog rows after a card/note is
                // deleted. Once orphaned, the local DB no longer contains the
                // GUID needed to reproduce the portable checksum; retain the
                // server's already-known identity instead of inventing a
                // conflict for immutable history.
                if still_has_portable_card
                    && !server_checksum.is_empty()
                    && local.checksum != *server_checksum
                {
                    review_conflicts.push(*review_id);
                }
            }
        }
        if !review_conflicts.is_empty() {
            return Err(format!(
                "KELMA_CONTENT_CONFIRM:review history {}",
                review_conflicts
                    .iter()
                    .map(i64::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        let server_review_ids = server_review_checksums
            .keys()
            .filter(|review_id| !local_reviews.contains_key(review_id))
            .copied()
            .collect::<Vec<_>>();

        let mut pulled_notes = Vec::<Value>::new();
        for chunk in server_note_guids.chunks(3000) {
            let resp = v2_json(
                "POST",
                endpoint,
                "/v2/batch/pull",
                Some(token),
                Some(json!({
                    "notes": chunk, "cards": [], "notetypes": [], "decks": []
                })),
            )?;
            pulled_notes.extend(
                resp.get("notes")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
            );
        }
        let mut pulled_cards = Vec::<Value>::new();
        for chunk in server_card_ids.chunks(3000) {
            let resp = v2_json(
                "POST",
                endpoint,
                "/v2/batch/pull",
                Some(token),
                Some(json!({
                    "notes": [], "cards": chunk, "notetypes": [], "decks": []
                })),
            )?;
            pulled_cards.extend(
                resp.get("cards")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
            );
        }
        let mut pulled_notetypes = Vec::<Value>::new();
        for chunk in server_notetype_ids.chunks(200) {
            let resp = v2_json(
                "POST",
                endpoint,
                "/v2/batch/pull",
                Some(token),
                Some(json!({
                    "notes": [], "cards": [], "notetypes": chunk, "decks": []
                })),
            )?;
            pulled_notetypes.extend(
                resp.get("notetypes")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
            );
        }
        let mut pulled_decks = Vec::<Value>::new();
        for chunk in server_deck_names.chunks(200) {
            let resp = v2_json(
                "POST",
                endpoint,
                "/v2/batch/pull",
                Some(token),
                Some(json!({
                    "notes": [], "cards": [], "notetypes": [], "decks": chunk
                })),
            )?;
            pulled_decks.extend(
                resp.get("decks")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
            );
        }
        let mut pulled_reviews = Vec::<Value>::new();
        if review_sync_supported {
            for chunk in server_review_ids.chunks(3000) {
                let resp = v2_json(
                    "POST",
                    endpoint,
                    "/v2/batch/pull",
                    Some(token),
                    Some(json!({
                        "notes": [], "cards": [], "reviews": chunk,
                        "notetypes": [], "decks": []
                    })),
                )?;
                pulled_reviews.extend(
                    resp.get("reviews")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default(),
                );
            }
        }

        let mut note_apply_guids = HashSet::new();
        let mut note_conflicts = Vec::new();
        for note in &pulled_notes {
            let guid = note.get("guid").and_then(Value::as_str).unwrap_or("");
            if guid.is_empty() {
                continue;
            }
            let Some(local) = local_notes.get(guid) else {
                note_apply_guids.insert(guid.to_string());
                continue;
            };
            if local.usn != -1 {
                note_apply_guids.insert(guid.to_string());
                continue;
            }
            let newest = v2_newest_side(&local.modified, note, server_utc_now);
            if newest == Some(V2NewestSide::Server) || conflict_policy == "server" {
                note_apply_guids.insert(guid.to_string());
            } else if newest == Some(V2NewestSide::Local) || conflict_policy == "local" {
                // Keep the pending local version; it is pushed below using the
                // manifest checksum as its optimistic-concurrency base.
            } else {
                note_conflicts.push(format!("note {guid}"));
            }
        }
        if !note_conflicts.is_empty() && conflict_policy.is_empty() {
            return Err(format!(
                "KELMA_CONTENT_CONFIRM:{}",
                note_conflicts.join(", ")
            ));
        }

        let mut guard = self
            .inner
            .lock()
            .map_err(|_| "session poisoned".to_string())?;
        let col = guard
            .col
            .as_mut()
            .ok_or_else(|| "collection is not open".to_string())?;
        // The local collection's creation day. Anki review `due` values are days
        // since this crt, so scheduling written by a collection with a
        // different crt must be shifted to this collection's day scale.
        let local_crt: i64 = col
            .storage
            .db()
            .query_row("SELECT crt FROM col", [], |r| r.get(0))
            .unwrap_or(0);
        let local_crt_day = local_crt / 86400;
        let mut created_decks = 0usize;
        let mut applied_decks = 0usize;
        for deck in &pulled_decks {
            if apply_v2_deck(col, deck, server_utc_now)? {
                created_decks += 1;
            }
            applied_decks += 1;
        }

        let mut applied_notetypes = 0usize;
        for nt in &pulled_notetypes {
            let ntid = nt.get("notetype_id").and_then(Value::as_i64).unwrap_or(0);
            if ntid == 0 {
                continue;
            }
            let name = nt.get("name").and_then(Value::as_str).unwrap_or("Notetype");
            prepare_v2_notetype_slot(
                col,
                ntid,
                name,
                previous_state.notetypes.contains(&ntid),
                conflict_policy == "server",
            )?;
            let mut definition = nt.get("definition").cloned().unwrap_or_else(|| json!({}));
            complete_v2_notetype_defaults(&mut definition);
            if let Some(obj) = definition.as_object_mut() {
                obj.insert("id".to_string(), json!(ntid));
                if let Some(name) = nt.get("name").and_then(Value::as_str) {
                    obj.insert("name".to_string(), json!(name));
                }
                let modified = v2_server_modified_secs(nt, server_utc_now);
                obj.insert("mod".to_string(), json!(modified));
                obj.insert("usn".to_string(), json!(0));
            }
            let json_bytes =
                serde_json::to_vec(&definition).map_err(|e| format!("notetype json: {e}"))?;
            let _ = col
                .add_or_update_notetype(anki_proto::notetypes::AddOrUpdateNotetypeRequest {
                    json: json_bytes,
                    skip_checks: true,
                    preserve_usn_and_mtime: true,
                })
                .map_err(|e| format!("apply notetype {ntid}: {e:?}"))?;
            applied_notetypes += 1;
        }

        // Server card records carry the deck name for each note. Pick the first
        // card deck as the note's add target; card placement is corrected below.
        let mut note_deck: HashMap<String, String> = HashMap::new();
        for card in &pulled_cards {
            if let (Some(guid), Some(deck)) = (
                card.get("note_guid").and_then(Value::as_str),
                card.get("deck_name").and_then(Value::as_str),
            ) {
                note_deck
                    .entry(guid.to_string())
                    .or_insert_with(|| deck.to_string());
            }
        }

        let mut added_notes = 0usize;
        let mut updated_notes = 0usize;
        for note in &pulled_notes {
            let guid = note.get("guid").and_then(Value::as_str).unwrap_or("");
            if guid.is_empty() || !note_apply_guids.contains(guid) {
                continue;
            }
            let existing: Option<i64> = col
                .storage
                .db()
                .query_row("SELECT id FROM notes WHERE guid = ?", [guid], |r| r.get(0))
                .optional()
                .map_err(|e| format!("check note {guid}: {e}"))?;
            let ntid = note.get("notetype_id").and_then(Value::as_i64).unwrap_or(0);
            let fields = note
                .get("fields")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .map(|v| v.as_str().unwrap_or("").to_string())
                .collect::<Vec<_>>();
            let tags = note
                .get("tags")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect::<Vec<_>>();
            let modified = v2_server_modified_secs(note, server_utc_now);

            if let Some(nid) = existing {
                let _ = col
                    .update_notes(anki_proto::notes::UpdateNotesRequest {
                        notes: vec![anki_proto::notes::Note {
                            id: nid,
                            guid: guid.to_string(),
                            notetype_id: ntid,
                            mtime_secs: modified.clamp(0, u32::MAX as i64) as u32,
                            usn: 0,
                            tags,
                            fields,
                        }],
                        skip_undo_entry: true,
                    })
                    .map_err(|e| format!("update note {guid}: {e:?}"))?;
                col.storage
                    .db()
                    .execute("UPDATE notes SET mod=?, usn=0 WHERE id=?", (modified, nid))
                    .map_err(|e| format!("stamp note {guid}: {e}"))?;
                updated_notes += 1;
                continue;
            }

            let nt = col
                .get_notetype(NotetypeId(ntid))
                .map_err(|e| format!("get notetype {ntid}: {e:?}"))?
                .ok_or_else(|| format!("server note {guid} references missing notetype {ntid}"))?;
            let deck_name = note_deck.get(guid).map(String::as_str).unwrap_or("Default");
            ensure_deck(col, deck_name)?;
            let did = deck_id_by_name(col, deck_name)?.unwrap_or(DeckId(1));
            let mut local = nt.new_note();
            for (idx, field) in fields.iter().enumerate() {
                if idx < local.fields().len() {
                    local
                        .set_field(idx, field.clone())
                        .map_err(|e| format!("set note field {guid}: {e:?}"))?;
                }
            }
            local.tags = tags;
            col.add_note(&mut local, did)
                .map_err(|e| format!("add note {guid}: {e:?}"))?;
            col.storage
                .db()
                .execute(
                    "UPDATE notes SET guid = ?, mod = ?, usn = 0 WHERE id = ?",
                    (&guid, modified, local.id.0),
                )
                .map_err(|e| format!("stamp guid {guid}: {e}"))?;
            added_notes += 1;
        }

        // Resolve every logical card identity in one scan instead of one SQL
        // query per pulled card.
        let local_card_ids: HashMap<String, i64> = {
            let db = col.storage.db();
            let mut stmt = db.prepare(
                "SELECT n.guid, c.ord, c.id FROM cards c JOIN notes n ON n.id=c.nid WHERE n.guid <> ''",
            ).map_err(|e| format!("prepare local card identities: {e}"))?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, i64>(2)?,
                    ))
                })
                .map_err(|e| format!("query local card identities: {e}"))?;
            rows.filter_map(Result::ok)
                .map(|(guid, ord, card_id)| (format!("{guid}:{ord}"), card_id))
                .collect()
        };

        let mut applied_cards = 0usize;
        let mut applied_schedule_resets = 0usize;
        let mut applied_study_states = 0usize;
        let mut applied_due_dates = 0usize;
        for card in &pulled_cards {
            let guid = card.get("note_guid").and_then(Value::as_str).unwrap_or("");
            let ord = card.get("ord").and_then(Value::as_i64).unwrap_or(0);
            if guid.is_empty() {
                continue;
            }
            let key = format!("{guid}:{ord}");
            let Some(cid) = local_card_ids.get(&key).copied() else {
                continue;
            };
            let apply_content = server_card_content_keys.contains(&key);
            let apply_schedule_reset = server_card_schedule_reset_keys.contains(&key);
            let apply_study_state = server_card_study_state_keys.contains(&key);
            let apply_due_date = server_card_due_date_keys.contains(&key);

            // Structure is first. The full scheduling projection below repeats
            // this deck assignment after a reset, but doing it here preserves
            // component ordering when reset is the only scheduling action.
            if apply_content {
                let deck_name = card
                    .get("deck_name")
                    .and_then(Value::as_str)
                    .unwrap_or("Default");
                ensure_deck(col, deck_name)?;
                let did = deck_id_by_name(col, deck_name)?.unwrap_or(DeckId(1));
                col.storage
                    .db()
                    .execute("UPDATE cards SET did=? WHERE id=?", (did.0, cid))
                    .map_err(|e| format!("apply card deck {guid}:{ord}: {e}"))?;
            }

            if apply_schedule_reset {
                apply_v2_card_schedule_reset(col, CardId(cid))?;
                applied_schedule_resets += 1;
                previous_state.schedule_resets.insert(
                    key.clone(),
                    (
                        v2_schedule_reset_cutoff(card),
                        v2_schedule_reset_modified_at(card).to_string(),
                    ),
                );
            }

            if apply_content {
                let deck_name = card
                    .get("deck_name")
                    .and_then(Value::as_str)
                    .unwrap_or("Default");
                ensure_deck(col, deck_name)?;
                let did = deck_id_by_name(col, deck_name)?.unwrap_or(DeckId(1));
                let modified = v2_server_modified_secs(card, server_utc_now);
                if use_server_scheduling {
                    let sched = card.get("scheduling").and_then(Value::as_object);
                    let s_i64 = |key: &str| -> i64 {
                        sched
                            .and_then(|m| m.get(key))
                            .and_then(Value::as_i64)
                            .unwrap_or(0)
                    };
                    let s_str = |key: &str| -> String {
                        sched
                            .and_then(|m| m.get(key))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string()
                    };
                    let queue = s_i64("queue");
                    // Shift day-based due values from the writer's collection day scale
                    // to ours. Review (2) and day-learning (3) store `due` in days since
                    // the writing collection's crt; other queues are date/position
                    // values that are already collection-independent.
                    let writer_crt_day = card
                        .get("scheduling")
                        .and_then(|s| s.get("_crt"))
                        .and_then(Value::as_i64)
                        .map(|c| c / 86400)
                        .unwrap_or(local_crt_day);
                    let day_shift = writer_crt_day - local_crt_day;
                    let due = if queue == 2 || queue == 3 {
                        s_i64("due") + day_shift
                    } else {
                        s_i64("due")
                    };
                    let odue = if s_i64("odid") != 0 && (queue == 2 || queue == 3) {
                        s_i64("odue") + day_shift
                    } else {
                        s_i64("odue")
                    };
                    col.storage.db().execute(
                        "UPDATE cards SET did=?, type=?, queue=?, due=?, ivl=?, factor=?, reps=?, lapses=?, left=?, odue=?, odid=?, flags=?, data=?, mod=?, usn=0 WHERE id=?",
                        rusqlite::params![
                            did.0, s_i64("type"), queue, due, s_i64("ivl"),
                            s_i64("factor"), s_i64("reps"), s_i64("lapses"), s_i64("left"),
                            odue, s_i64("odid"), s_i64("flags"), s_str("data"), modified, cid
                        ],
                    )
                    .map_err(|e| format!("apply card {guid}:{ord}: {e}"))?;
                } else {
                    col.storage
                        .db()
                        .execute(
                            "UPDATE cards SET did=?, mod=?, usn=0 WHERE id=?",
                            rusqlite::params![did.0, modified, cid],
                        )
                        .map_err(|e| format!("apply card structure {guid}:{ord}: {e}"))?;
                }
                applied_cards += 1;
            }

            // Manual due intent follows structural/reset/projection scheduling,
            // but precedes suspension so a simultaneous suspended override
            // remains suspended.
            if apply_due_date {
                if apply_v2_card_due_date_override(col, CardId(cid), v2_due_date_override(card))? {
                    applied_due_dates += 1;
                }
            }

            // Study state is last. Restore the independently chosen durable
            // state after either FSRS projection or Schedule-as-New, even when
            // the state component itself was already converged.
            if apply_study_state || apply_schedule_reset || (apply_content && use_server_scheduling)
            {
                let desired_state = if apply_study_state {
                    v2_card_study_state(card)
                } else {
                    local_cards
                        .get(&key)
                        .map(|local| local.study_state.as_str())
                        .unwrap_or_else(|| v2_card_study_state(card))
                };
                apply_v2_card_study_state(col, CardId(cid), desired_state)?;
            }
            if apply_study_state {
                applied_study_states += 1;
                previous_state.study_states.insert(
                    key,
                    (
                        v2_card_study_state(card).to_string(),
                        v2_study_state_modified_at(card).to_string(),
                    ),
                );
            }
        }

        let (review_card_ids, occupied_card_ids) = v2_review_card_map(col)?;
        let mut applied_reviews = 0usize;
        for review in &pulled_reviews {
            if apply_v2_review(col, review, &review_card_ids, &occupied_card_ids)? {
                applied_reviews += 1;
            }
        }
        let server_study_days = manifest
            .get("study_days")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let merged_study_days = if review_sync_supported {
            merged_v2_study_days(&server_study_days, &local_study_days)
        } else {
            Vec::new()
        };
        let applied_study_days = apply_v2_study_days(col, &merged_study_days)?;

        // --- Upload local changes (usn = -1 marks rows changed since last sync,
        // e.g. a card answered during review, or a note edited on device). ---

        // Pending notes -> push as v2 note records.
        let pending_notes: Vec<(String, i64, i64, String, String)> = {
            let db = col.storage.db();
            let mut stmt = db
                .prepare(
                    "SELECT guid, mid, mod, flds, tags FROM notes WHERE usn = -1 AND guid <> ''",
                )
                .map_err(|e| format!("query pending notes: {e}"))?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                    ))
                })
                .map_err(|e| format!("map pending notes: {e}"))?;
            rows.filter_map(Result::ok).collect()
        };
        let mut note_payloads = Vec::<Value>::new();
        let mut already_synced_note_guids = Vec::<String>::new();
        for (guid, mid, nmod, flds, tags) in &pending_notes {
            let fields = flds.split('\u{1f}').map(str::to_string).collect::<Vec<_>>();
            let tags = tags
                .split_whitespace()
                .map(str::to_string)
                .collect::<Vec<_>>();
            let checksum = v2_note_checksum(&fields, &tags);
            let server_checksum = server_note_checksums.get(guid).map(String::as_str);
            if server_checksum == Some(checksum.as_str()) {
                already_synced_note_guids.push(guid.clone());
                continue;
            }
            note_payloads.push(json!({
                "guid": guid,
                "notetype_id": mid,
                "fields": fields,
                "tags": tags,
                "client_modified_at": rfc3339_from_secs(*nmod),
                "base_checksum": server_checksum.unwrap_or(""),
            }));
        }

        // Cards are eligible when their normal Anki row is pending or when
        // durable state differs from the last server snapshot. The latter also
        // catches suspension changes imported by another Anki-compatible path
        // that did not leave usn=-1.
        let pending_cards: Vec<(
            i64,
            String,
            i64,
            String,
            i64,
            i64,
            i64,
            i64,
            i64,
            i64,
            i64,
            i64,
            i64,
            i64,
            i64,
            i64,
            i64,
            String,
            i64,
        )> = {
            let db = col.storage.db();
            let mut stmt = db
                .prepare(
                    "SELECT c.id, n.guid, c.ord, d.name, c.mod, c.usn, c.type, c.queue, c.due, c.ivl, c.factor, \
                            c.reps, c.lapses, c.left, c.odue, c.odid, c.flags, c.data, \
                            coalesce((SELECT max(r.id) FROM revlog r WHERE r.cid=c.id AND r.ease BETWEEN 1 AND 4), 0) \
                     FROM cards c JOIN notes n ON n.id = c.nid JOIN decks d ON d.id = c.did \
                     WHERE n.guid <> ''",
                )
                .map_err(|e| format!("query pending cards: {e}"))?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, i64>(4)?,
                        r.get::<_, i64>(5)?,
                        r.get::<_, i64>(6)?,
                        r.get::<_, i64>(7)?,
                        r.get::<_, i64>(8)?,
                        r.get::<_, i64>(9)?,
                        r.get::<_, i64>(10)?,
                        r.get::<_, i64>(11)?,
                        r.get::<_, i64>(12)?,
                        r.get::<_, i64>(13)?,
                        r.get::<_, i64>(14)?,
                        r.get::<_, i64>(15)?,
                        r.get::<_, i64>(16)?,
                        r.get::<_, String>(17)?,
                        r.get::<_, i64>(18)?,
                    ))
                })
                .map_err(|e| format!("map pending cards: {e}"))?;
            rows.filter_map(Result::ok).collect()
        };
        let mut card_payloads = Vec::<Value>::new();
        for c in &pending_cards {
            let (
                cid,
                guid,
                ord,
                deck,
                cmod,
                usn,
                ctype,
                queue,
                due,
                ivl,
                factor,
                reps,
                lapses,
                left,
                odue,
                odid,
                flags,
                data,
                max_review_id,
            ) = c;
            let key = format!("{guid}:{ord}");
            let study_state = local_card_study_state(*queue);
            let state_changed =
                v2_study_state_update_required(study_state, previous_state.study_states.get(&key));
            let reset_cutoff = effective_local_schedule_reset_cutoff(
                *ctype,
                *queue,
                *max_review_id,
                previous_state.schedule_resets.get(&key),
            );
            let reset_changed = local_card_schedule_reset_push_keys.contains(&key)
                || v2_schedule_reset_update_required(
                    reset_cutoff,
                    previous_state.schedule_resets.get(&key),
                );
            if *usn != -1 && !state_changed && !reset_changed {
                continue;
            }
            let mut payload = json!({
                "card_id": cid,
                "note_guid": guid,
                "deck_name": deck,
                "ord": ord,
                "scheduling": {
                    "type": ctype, "queue": queue, "due": due, "ivl": ivl, "factor": factor,
                    "reps": reps, "lapses": lapses, "left": left, "odue": odue, "odid": odid,
                    "flags": flags, "data": data, "_crt": local_crt,
                },
                "client_modified_at": rfc3339_from_secs(*cmod),
            });
            if let Some(created_at) = anki_card_created_at(*cid) {
                payload
                    .as_object_mut()
                    .expect("card payload object")
                    .insert("created_at".to_string(), json!(created_at));
            }
            if reset_changed {
                add_v2_schedule_reset_fields(&mut payload, reset_cutoff, *cmod);
            }
            if state_changed {
                add_v2_study_state_fields(&mut payload, study_state, *cmod);
            }
            card_payloads.push(payload);
        }
        let state_push_attempted = card_payloads
            .iter()
            .any(|card| card.get("study_state").is_some());
        let reset_push_attempted = card_payloads
            .iter()
            .any(|card| card.get("schedule_reset_through_review_id").is_some());

        let review_payloads = if review_sync_supported {
            local_reviews
                .iter()
                .filter(|(review_id, _)| !server_review_checksums.contains_key(review_id))
                .map(|(review_id, review)| review.payload(*review_id))
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        let study_day_payloads = if review_sync_supported {
            local_study_days
                .iter()
                .filter(|record| {
                    V2_STUDY_DAY_FIELDS
                        .iter()
                        .any(|(_, wire)| json_i64(record.get(*wire)) != 0)
                })
                .cloned()
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };

        // Mobile-created notes/cards may reference metadata that does not exist
        // on the server yet. Publish that metadata first so FK validation can
        // never reject the content batch.
        let server_notetype_set = manifest
            .get("notetypes")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|v| v.get("notetype_id").and_then(Value::as_i64))
            .collect::<HashSet<_>>();
        let server_deck_set = manifest
            .get("decks")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|v| v.get("name").and_then(Value::as_str).map(str::to_string))
            .collect::<HashSet<_>>();
        let missing_notetypes = note_payloads
            .iter()
            .filter_map(|n| n.get("notetype_id").and_then(Value::as_i64))
            .filter(|id| !server_notetype_set.contains(id))
            .collect::<HashSet<_>>();
        let missing_decks = card_payloads
            .iter()
            .filter_map(|c| {
                c.get("deck_name")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .filter(|name| !server_deck_set.contains(name))
            .collect::<HashSet<_>>();
        let mut notetype_payloads = Vec::new();
        for ntid in missing_notetypes {
            notetype_payloads.push(v2_notetype_payload(col, ntid)?);
        }
        let mut deck_payloads = Vec::new();
        for name in missing_decks {
            deck_payloads.push(v2_deck_payload(col, &name)?);
        }

        let mut pushed_notetypes = 0usize;
        for chunk in notetype_payloads.chunks(200) {
            let resp = v2_json(
                "POST",
                endpoint,
                "/v2/batch/push",
                Some(token),
                Some(json!({
                    "notes": [], "cards": [], "notetypes": chunk, "decks": []
                })),
            )?;
            ensure_v2_batch_without_conflicts(&resp, "notetypes", chunk.len())?;
            pushed_notetypes += chunk.len();
        }
        let mut pushed_decks = 0usize;
        for chunk in deck_payloads.chunks(200) {
            let resp = v2_json(
                "POST",
                endpoint,
                "/v2/batch/push",
                Some(token),
                Some(json!({
                    "notes": [], "cards": [], "notetypes": [], "decks": chunk
                })),
            )?;
            ensure_v2_batch_without_conflicts(&resp, "decks", chunk.len())?;
            pushed_decks += chunk.len();
        }

        let db = col.storage.db();
        for guid in &already_synced_note_guids {
            db.execute("UPDATE notes SET usn=0 WHERE guid=? AND usn=-1", [guid])
                .map_err(|e| format!("clear matching note {guid}: {e}"))?;
        }

        let mut pushed_notes = 0usize;
        let mut accepted_note_guids = Vec::<String>::new();
        for chunk in note_payloads.chunks(3000) {
            let resp = v2_json(
                "POST",
                endpoint,
                "/v2/batch/push",
                Some(token),
                Some(json!({
                    "notes": chunk, "cards": [], "notetypes": [], "decks": []
                })),
            )?;
            let conflicts = resp
                .get("conflicts")
                .and_then(|v| v.get("notes"))
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if !conflicts.is_empty() {
                let ids = conflicts
                    .iter()
                    .filter_map(|v| v.get("guid").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join(", ");
                return Err(format!("KELMA_CONTENT_CONFIRM:note {ids}"));
            }
            let accepted = resp
                .get("accepted")
                .and_then(|a| a.get("notes"))
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize;
            if accepted != chunk.len() {
                return Err(format!(
                    "server accepted {accepted}/{} notes; keeping them pending",
                    chunk.len()
                ));
            }
            pushed_notes += accepted;
            accepted_note_guids.extend(
                chunk
                    .iter()
                    .filter_map(|v| v.get("guid").and_then(Value::as_str).map(str::to_string)),
            );
        }
        for guid in &accepted_note_guids {
            db.execute("UPDATE notes SET usn=0 WHERE guid=? AND usn=-1", [guid])
                .map_err(|e| format!("clear uploaded note {guid}: {e}"))?;
        }

        let mut pushed_cards = 0usize;
        let mut accepted_cards = Vec::<(String, i64)>::new();
        for chunk in card_payloads.chunks(3000) {
            let resp = v2_json(
                "POST",
                endpoint,
                "/v2/batch/push",
                Some(token),
                Some(json!({
                    "notes": [], "cards": chunk, "notetypes": [], "decks": []
                })),
            )?;
            let accepted = resp
                .get("accepted")
                .and_then(|a| a.get("cards"))
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize;
            pushed_cards += accepted;
            // Cards are newest-wins. If all were accepted, we know exactly
            // which local rows converged. If a concurrent newer server card
            // caused a skip, leave the whole chunk pending for the next pull.
            if accepted == chunk.len() {
                accepted_cards.extend(chunk.iter().filter_map(|v| {
                    Some((
                        v.get("note_guid")?.as_str()?.to_string(),
                        v.get("ord")?.as_i64()?,
                    ))
                }));
            }
        }
        for (guid, ord) in &accepted_cards {
            db.execute(
                "UPDATE cards SET usn=0 WHERE usn=-1 AND ord=? AND nid IN (SELECT id FROM notes WHERE guid=?)",
                (ord, guid),
            )
            .map_err(|e| format!("clear uploaded card {guid}:{ord}: {e}"))?;
        }

        let mut converged_review_ids = server_review_checksums
            .keys()
            .filter(|review_id| {
                local_reviews
                    .get(review_id)
                    .is_some_and(|review| review.usn == -1)
            })
            .copied()
            .collect::<Vec<_>>();
        let mut pushed_reviews = 0usize;
        for chunk in review_payloads.chunks(3000) {
            let resp = v2_json(
                "POST",
                endpoint,
                "/v2/batch/push",
                Some(token),
                Some(json!({
                    "notes": [], "cards": [], "reviews": chunk, "study_days": [],
                    "notetypes": [], "decks": []
                })),
            )?;
            let conflicts = resp
                .get("conflicts")
                .and_then(|value| value.get("reviews"))
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if !conflicts.is_empty() {
                let ids = conflicts
                    .iter()
                    .filter_map(|value| value.get("review_id").and_then(Value::as_i64))
                    .map(|id| id.to_string())
                    .collect::<Vec<_>>()
                    .join(", ");
                return Err(format!("KELMA_CONTENT_CONFIRM:review history {ids}"));
            }
            let accepted = resp
                .get("accepted")
                .and_then(|value| value.get("reviews"))
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize;
            if accepted != chunk.len() {
                return Err(format!(
                    "server accepted {accepted}/{} review-history rows",
                    chunk.len()
                ));
            }
            pushed_reviews += accepted;
            converged_review_ids.extend(
                chunk
                    .iter()
                    .filter_map(|value| value.get("review_id").and_then(Value::as_i64)),
            );
        }
        for chunk in converged_review_ids.chunks(3000) {
            let placeholders = std::iter::repeat_n("?", chunk.len())
                .collect::<Vec<_>>()
                .join(",");
            db.execute(
                &format!("UPDATE revlog SET usn=0 WHERE usn=-1 AND id IN ({placeholders})"),
                rusqlite::params_from_iter(chunk.iter()),
            )
            .map_err(|e| format!("clear uploaded review history: {e}"))?;
        }

        let mut pushed_study_days = 0usize;
        for chunk in study_day_payloads.chunks(1000) {
            let resp = v2_json(
                "POST",
                endpoint,
                "/v2/batch/push",
                Some(token),
                Some(json!({
                    "notes": [], "cards": [], "reviews": [], "study_days": chunk,
                    "notetypes": [], "decks": []
                })),
            )?;
            let accepted = resp
                .get("accepted")
                .and_then(|value| value.get("study_days"))
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize;
            if accepted != chunk.len() {
                return Err(format!(
                    "server accepted {accepted}/{} daily study snapshots",
                    chunk.len()
                ));
            }
            pushed_study_days += accepted;
        }

        // Capture canonical card IDs after pushes so future card tombstones can
        // be resolved to this collection's logical (guid, ord) identity.
        let mut final_manifest = if pushed_notes
            + pushed_cards
            + pushed_notetypes
            + pushed_decks
            + pushed_reviews
            + pushed_study_days
            > 0
            || state_push_attempted
            || reset_push_attempted
        {
            v2_json("GET", endpoint, "/v2/sync/manifest", Some(token), None)?
        } else {
            manifest.clone()
        };
        let projection_refresh_requested = refresh_projections
            && use_server_scheduling
            && (pushed_reviews > 0 || reset_push_attempted);
        let mut projection_refresh_ready = false;
        if projection_refresh_requested {
            for _ in 0..40 {
                let active = final_manifest
                    .get("cards")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .any(|card| {
                        matches!(
                            card.get("projection_status").and_then(Value::as_str),
                            Some("pending" | "running")
                        )
                    });
                if !active {
                    projection_refresh_ready = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(250));
                final_manifest = v2_json("GET", endpoint, "/v2/sync/manifest", Some(token), None)?;
            }
        }
        drop(guard);
        save_v2_sync_state(&collection_path, &final_manifest, &previous_state)?;

        let mut outcome = V2SyncOutcome {
            changed: deleted > 0
                || pushed_deletions > 0
                || added_notes > 0
                || updated_notes > 0
                || applied_cards > 0
                || applied_schedule_resets > 0
                || applied_study_states > 0
                || applied_due_dates > 0
                || applied_reviews > 0
                || applied_study_days > 0
                || applied_notetypes > 0
                || applied_decks > 0
                || pushed_notes > 0
                || pushed_cards > 0
                || pushed_reviews > 0
                || pushed_study_days > 0
                || pushed_notetypes > 0
                || pushed_decks > 0,
            message: format!(
                "v2 sync: pushed {pushed_deletions} local deletion(s), applied {deleted} server deletion(s); pulled {applied_decks} deck(s) ({created_decks} new), {applied_notetypes} notetype(s), {added_notes} new + {updated_notes} updated note(s), {applied_cards} card content/scheduling record(s), {applied_schedule_resets} schedule reset(s), {applied_study_states} card study state(s), {applied_due_dates} manual due date(s), {applied_reviews} review(s), {applied_study_days} daily counter(s); pushed {pushed_decks} deck(s), {pushed_notetypes} notetype(s), {pushed_notes} note(s), {pushed_cards} card(s), {pushed_reviews} review(s), {pushed_study_days} daily counter(s)"
            ),
        };
        if projection_refresh_ready {
            let projected = self.v2_sync_collection(
                endpoint,
                token,
                allow_deletions,
                conflict_policy,
                scheduling_mode,
                false,
            )?;
            outcome.changed |= projected.changed;
            outcome.message.push_str("; projection refresh: ");
            outcome.message.push_str(&projected.message);
        }
        Ok(outcome)
    }

    /// Cheap, network-free check of whether local changes are pending.
    pub fn sync_status(&self) -> Result<Value, String> {
        use anki::sync::collection::status::online_sync_status_check;
        let _ = online_sync_status_check; // referenced for docs; offline path below
        let required = self.with_col(|col| col.sync_status_offline())?;
        Ok(json!({ "changes": format!("{required:?}") }))
    }

    /// Full upload or download. `request` is `{hkey, endpoint, upload(bool)}`.
    /// rslib consumes the collection during a full sync, so we take it out and
    /// reopen from the same path afterwards.
    pub fn full_sync(&self, request: &Value) -> Result<Value, String> {
        let auth = sync_auth_from(request)?;
        let upload = request
            .get("upload")
            .and_then(Value::as_bool)
            .ok_or_else(|| "missing 'upload' boolean".to_string())?;

        let mut guard = self
            .inner
            .lock()
            .map_err(|_| "session poisoned".to_string())?;
        let col = guard
            .col
            .take()
            .ok_or_else(|| "collection is not open".to_string())?;

        let result = if upload {
            block_on(col.full_upload(auth, web_client()))
        } else {
            block_on(col.full_download(auth, web_client()))
        };
        result.map_err(|e| format!("{e:?}"))?;

        // The collection was consumed; reopen it so review can continue.
        let reopened = build_collection(
            &guard.collection_path,
            &guard.media_folder_path,
            &guard.media_db_path,
        )?;
        guard.col = Some(reopened);

        Ok(json!({ "completed": true, "upload": upload }))
    }

    /// Sync referenced media through KelmaSync v2. Large restores stream
    /// prepared TARs; ordinary updates use the bounded proxy-download pool.
    pub fn sync_media(&self, request: &Value) -> Result<Value, String> {
        if sync_protocol(request) == "ankiweb" {
            let auth = sync_auth_from(request)?;
            let (manager, progress) = self.with_col_result(|col| {
                let manager = col
                    .media()
                    .map_err(|e| format!("open Anki media manager: {e:?}"))?;
                Ok((manager, col.new_progress_handler()))
            })?;
            block_on(manager.sync_media(progress, auth, web_client(), None))
                .map_err(|e| format!("Anki-compatible media sync: {e:?}"))?;
            let guard = self
                .inner
                .lock()
                .map_err(|_| "session poisoned".to_string())?;
            let (files, bytes) = media_folder_totals(&guard.media_folder_path)?;
            return Ok(json!({ "files": files, "bytes": bytes }));
        }
        let token = str_field(request, "hkey")?;
        let endpoint = str_field(request, "endpoint")?;
        let (collection_path, media_folder, refs) = {
            let mut guard = self
                .inner
                .lock()
                .map_err(|_| "session poisoned".to_string())?;
            let collection_path = guard.collection_path.clone();
            let media_folder = guard.media_folder_path.clone();
            let col = guard
                .col
                .as_mut()
                .ok_or_else(|| "collection is not open".to_string())?;
            let refs = referenced_v2_media(col)?;
            (collection_path, media_folder, refs)
        };
        let downloaded = v2_sync_media_downloads(
            &endpoint,
            &token,
            &collection_path,
            &media_folder,
            refs,
            None,
        )?;
        let (files, bytes) = media_folder_totals(&media_folder)?;
        Ok(json!({ "files": files, "bytes": bytes, "downloaded": downloaded }))
    }

    /// Start a streaming v2 media sync on a background thread. The UI
    /// polls `sync_media_poll`, so review/UI work remains responsive.
    pub fn sync_media_start(&self, request: &Value) -> Result<Value, String> {
        if sync_protocol(request) == "ankiweb" {
            return self.start_anki_media_sync(request);
        }
        let token = str_field(request, "hkey")?;
        let endpoint = str_field(request, "endpoint")?;
        let (collection_path, media_folder, refs) = {
            let mut guard = self
                .inner
                .lock()
                .map_err(|_| "session poisoned".to_string())?;
            let collection_path = guard.collection_path.clone();
            let media_folder = guard.media_folder_path.clone();
            let col = guard
                .col
                .as_mut()
                .ok_or_else(|| "collection is not open".to_string())?;
            let refs = referenced_v2_media(col)?;
            (collection_path, media_folder, refs)
        };

        if self
            .media_progress
            .lock()
            .map_err(|_| "session poisoned".to_string())?
            .is_some()
            || self
                .anki_media_progress
                .lock()
                .map_err(|_| "session poisoned".to_string())?
                .is_some()
        {
            return Err("a media sync is already running".to_string());
        }

        let progress = Arc::new(Mutex::new(V2MediaProgress::default()));
        let done: Arc<Mutex<Option<Result<Value, String>>>> = Arc::new(Mutex::new(None));
        *self
            .media_progress
            .lock()
            .map_err(|_| "session poisoned".to_string())? = Some(progress.clone());
        *self
            .media_done
            .lock()
            .map_err(|_| "session poisoned".to_string())? = Some(done.clone());

        thread::spawn(move || {
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                v2_sync_media_downloads(
                    &endpoint,
                    &token,
                    &collection_path,
                    &media_folder,
                    refs,
                    Some(progress),
                )
            }));
            let result = match outcome {
                Ok(Ok(_)) => {
                    let (files, bytes) = media_folder_totals(&media_folder).unwrap_or((0, 0));
                    Ok(json!({ "files": files, "bytes": bytes }))
                }
                Ok(Err(error)) => Err(error),
                Err(_) => Err("media sync worker panicked".to_string()),
            };
            if let Ok(mut slot) = done.lock() {
                *slot = Some(result);
            }
        });

        Ok(json!({ "started": true }))
    }

    fn start_anki_media_sync(&self, request: &Value) -> Result<Value, String> {
        let auth = sync_auth_from(request)?;
        if self
            .media_progress
            .lock()
            .map_err(|_| "session poisoned".to_string())?
            .is_some()
            || self
                .anki_media_progress
                .lock()
                .map_err(|_| "session poisoned".to_string())?
                .is_some()
        {
            return Err("a media sync is already running".to_string());
        }
        let (manager, progress, shared_progress, media_folder) = {
            let mut guard = self
                .inner
                .lock()
                .map_err(|_| "session poisoned".to_string())?;
            let media_folder = guard.media_folder_path.clone();
            let col = guard
                .col
                .as_mut()
                .ok_or_else(|| "collection is not open".to_string())?;
            let manager = col
                .media()
                .map_err(|e| format!("open Anki media manager: {e:?}"))?;
            (
                manager,
                col.new_progress_handler(),
                col.shared_progress(),
                media_folder,
            )
        };
        let done: Arc<Mutex<Option<Result<Value, String>>>> = Arc::new(Mutex::new(None));
        *self
            .anki_media_progress
            .lock()
            .map_err(|_| "session poisoned".to_string())? = Some(shared_progress);
        *self
            .media_done
            .lock()
            .map_err(|_| "session poisoned".to_string())? = Some(done.clone());

        thread::spawn(move || {
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                block_on(manager.sync_media(progress, auth, web_client(), None))
                    .map_err(|e| format!("Anki-compatible media sync: {e:?}"))?;
                let (files, bytes) = media_folder_totals(&media_folder)?;
                Ok(json!({ "files": files, "bytes": bytes }))
            }));
            let result = match outcome {
                Ok(result) => result,
                Err(_) => Err("Anki-compatible media sync worker panicked".to_string()),
            };
            if let Ok(mut slot) = done.lock() {
                *slot = Some(result);
            }
        });
        Ok(json!({ "started": true }))
    }

    /// Poll an in-flight media sync. Returns `{done, checked, downloadedFiles,
    /// downloadedDeletions, uploadedFiles, uploadedDeletions}` while running, and
    /// once finished adds `{ok, files, bytes}` or `{ok:false, error}`.
    pub fn sync_media_poll(&self) -> Result<Value, String> {
        let v2_counters = {
            let cell = self
                .media_progress
                .lock()
                .map_err(|_| "session poisoned".to_string())?;
            cell.as_ref().and_then(|arc| arc.lock().ok()).map(|p| {
                (
                    p.checked,
                    p.downloaded_files,
                    0,
                    p.uploaded_files,
                    0,
                    p.transferred_bytes,
                    p.total_bytes,
                    p.total_files,
                    p.transport.clone(),
                    p.active_downloads,
                    p.prepared_batches,
                    p.total_batches,
                )
            })
        };
        let (
            checked,
            dl_files,
            dl_del,
            up_files,
            up_del,
            transferred_bytes,
            total_bytes,
            total_files,
            transport,
            active_downloads,
            prepared_batches,
            total_batches,
        ) = if let Some(counters) = v2_counters {
            counters
        } else {
            let cell = self
                .anki_media_progress
                .lock()
                .map_err(|_| "session poisoned".to_string())?;
            match cell
                .as_ref()
                .and_then(|arc| arc.lock().ok().and_then(|state| state.last_progress))
            {
                Some(Progress::MediaSync(p)) => (
                    p.checked,
                    p.downloaded_files,
                    p.downloaded_deletions,
                    p.uploaded_files,
                    p.uploaded_deletions,
                    0,
                    0,
                    0,
                    "anki".to_string(),
                    0,
                    0,
                    0,
                ),
                _ => (0, 0, 0, 0, 0, 0, 0, 0, String::new(), 0, 0, 0),
            }
        };

        let finished = {
            let slot = self
                .media_done
                .lock()
                .map_err(|_| "session poisoned".to_string())?;
            match slot.as_ref() {
                Some(done_arc) => done_arc
                    .lock()
                    .map_err(|_| "session poisoned".to_string())?
                    .clone(),
                None => return Err("no media sync is running".to_string()),
            }
        };

        let progress_fields = json!({
            "checked": checked,
            "downloadedFiles": dl_files,
            "downloadedDeletions": dl_del,
            "uploadedFiles": up_files,
            "uploadedDeletions": up_del,
            "transferredBytes": transferred_bytes,
            "totalBytes": total_bytes,
            "totalFiles": total_files,
            "transport": transport,
            "activeDownloads": active_downloads,
            "preparedBatches": prepared_batches,
            "totalBatches": total_batches,
        });

        if let Some(result) = finished {
            *self
                .media_progress
                .lock()
                .map_err(|_| "session poisoned".to_string())? = None;
            *self
                .anki_media_progress
                .lock()
                .map_err(|_| "session poisoned".to_string())? = None;
            *self
                .media_done
                .lock()
                .map_err(|_| "session poisoned".to_string())? = None;
            let mut response = progress_fields.as_object().cloned().unwrap_or_default();
            response.insert("done".to_string(), json!(true));
            return match result {
                Ok(totals) => {
                    response.insert("ok".to_string(), json!(true));
                    response.insert(
                        "files".to_string(),
                        totals.get("files").cloned().unwrap_or_else(|| json!(0)),
                    );
                    response.insert(
                        "bytes".to_string(),
                        totals.get("bytes").cloned().unwrap_or_else(|| json!(0)),
                    );
                    Ok(Value::Object(response))
                }
                Err(error) => {
                    response.insert("ok".to_string(), json!(false));
                    response.insert("error".to_string(), json!(error));
                    Ok(Value::Object(response))
                }
            };
        }

        let mut response = progress_fields.as_object().cloned().unwrap_or_default();
        response.insert("done".to_string(), json!(false));
        Ok(Value::Object(response))
    }

    /// Start a full collection sync (`upload=false` → download, replacing local)
    /// on a background thread and return immediately. `full_sync_poll` reports
    /// byte progress and, once finished, reopens the collection.
    pub fn full_sync_start(&self, request: &Value) -> Result<Value, String> {
        let auth = sync_auth_from(request)?;
        let upload = request
            .get("upload")
            .and_then(Value::as_bool)
            .ok_or_else(|| "missing 'upload' boolean".to_string())?;

        if self
            .full_progress
            .lock()
            .map_err(|_| "session poisoned".to_string())?
            .is_some()
        {
            return Err("a full sync is already running".to_string());
        }

        // Take the collection out (full sync consumes it) and grab its progress
        // cell before moving it to the worker.
        let (col, progress_cell) = {
            let mut guard = self
                .inner
                .lock()
                .map_err(|_| "session poisoned".to_string())?;
            let col = guard
                .col
                .take()
                .ok_or_else(|| "collection is not open".to_string())?;
            let progress_cell = col.shared_progress();
            (col, progress_cell)
        };

        let done: Arc<Mutex<Option<Result<Value, String>>>> = Arc::new(Mutex::new(None));
        *self
            .full_progress
            .lock()
            .map_err(|_| "session poisoned".to_string())? = Some(progress_cell);
        *self
            .full_done
            .lock()
            .map_err(|_| "session poisoned".to_string())? = Some(done.clone());

        thread::spawn(move || {
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                if upload {
                    block_on(col.full_upload(auth, web_client()))
                } else {
                    block_on(col.full_download(auth, web_client()))
                }
            }));
            let result = match outcome {
                Ok(Ok(())) => Ok(json!({ "completed": true, "upload": upload })),
                Ok(Err(error)) => Err(format!("{error:?}")),
                Err(_) => Err("full sync worker panicked".to_string()),
            };
            if let Ok(mut slot) = done.lock() {
                *slot = Some(result);
            }
        });

        Ok(json!({ "started": true }))
    }

    /// Poll an in-flight full sync. Returns `{done, transferredBytes,
    /// totalBytes}`; once finished, reopens the (consumed) collection and adds
    /// `{ok}` or `{ok:false, error}`.
    pub fn full_sync_poll(&self) -> Result<Value, String> {
        let (transferred, total) = {
            let cell = self
                .full_progress
                .lock()
                .map_err(|_| "session poisoned".to_string())?;
            match cell
                .as_ref()
                .and_then(|arc| arc.lock().ok().and_then(|s| s.last_progress))
            {
                Some(Progress::FullSync(p)) => (p.transferred_bytes, p.total_bytes),
                _ => (0, 0),
            }
        };

        let finished = {
            let slot = self
                .full_done
                .lock()
                .map_err(|_| "session poisoned".to_string())?;
            match slot.as_ref() {
                Some(done_arc) => done_arc
                    .lock()
                    .map_err(|_| "session poisoned".to_string())?
                    .clone(),
                None => return Err("no full sync is running".to_string()),
            }
        };

        if let Some(result) = finished {
            // The collection was consumed (and replaced on disk); reopen it so
            // review can resume, whether the sync succeeded or failed.
            {
                let mut guard = self
                    .inner
                    .lock()
                    .map_err(|_| "session poisoned".to_string())?;
                if guard.col.is_none() {
                    let reopened = build_collection(
                        &guard.collection_path,
                        &guard.media_folder_path,
                        &guard.media_db_path,
                    )?;
                    guard.col = Some(reopened);
                }
            }
            *self
                .full_progress
                .lock()
                .map_err(|_| "session poisoned".to_string())? = None;
            *self
                .full_done
                .lock()
                .map_err(|_| "session poisoned".to_string())? = None;
            return match result {
                Ok(_) => Ok(json!({
                    "done": true, "ok": true,
                    "transferredBytes": transferred, "totalBytes": total,
                })),
                Err(error) => Ok(json!({
                    "done": true, "ok": false, "error": error,
                    "transferredBytes": transferred, "totalBytes": total,
                })),
            };
        }

        Ok(json!({
            "done": false,
            "transferredBytes": transferred, "totalBytes": total,
        }))
    }

    /// Delete local collection content + media while preserving the device-local
    /// sync-auth sidecar. The next v2 sync sees a genuinely
    /// fresh client, restores server structure/content, and cannot interpret the
    /// reset as outgoing tombstones because the v2 snapshot is removed.
    pub fn reset_for_v2_restore(&self) -> Result<Value, String> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| "session poisoned".to_string())?;
        let collection_path = guard.collection_path.clone();
        let media_folder_path = guard.media_folder_path.clone();
        let media_db_path = guard.media_db_path.clone();

        let (notes_removed, cards_removed, reviews_removed, decks_removed) = {
            let col = guard
                .col
                .as_mut()
                .ok_or_else(|| "collection not open".to_string())?;
            let note_ids: Vec<i64> = col
                .storage
                .db()
                .prepare("SELECT id FROM notes")
                .and_then(|mut statement| {
                    statement
                        .query_map([], |row| row.get(0))?
                        .collect::<rusqlite::Result<Vec<i64>>>()
                })
                .map_err(|e| format!("list notes for reset: {e}"))?;
            for chunk in note_ids.chunks(1000) {
                let ids = chunk.iter().copied().map(NoteId).collect::<Vec<_>>();
                col.remove_notes(&ids)
                    .map_err(|e| format!("remove notes for reset: {e:?}"))?;
            }

            let card_ids: Vec<i64> = col
                .storage
                .db()
                .prepare("SELECT id FROM cards")
                .and_then(|mut statement| {
                    statement
                        .query_map([], |row| row.get(0))?
                        .collect::<rusqlite::Result<Vec<i64>>>()
                })
                .map_err(|e| format!("list remaining cards for reset: {e}"))?;
            for chunk in card_ids.chunks(1000) {
                let _ = col
                    .remove_cards(anki_proto::cards::RemoveCardsRequest {
                        card_ids: chunk.to_vec(),
                    })
                    .map_err(|e| format!("remove remaining cards for reset: {e:?}"))?;
            }

            let deck_ids: Vec<i64> = col
                .storage
                .db()
                .prepare("SELECT id FROM decks WHERE id != 1 ORDER BY id DESC")
                .and_then(|mut statement| {
                    statement
                        .query_map([], |row| row.get(0))?
                        .collect::<rusqlite::Result<Vec<i64>>>()
                })
                .map_err(|e| format!("list decks for reset: {e}"))?;
            if !deck_ids.is_empty() {
                let ids = deck_ids.iter().copied().map(DeckId).collect::<Vec<_>>();
                col.remove_decks_and_child_decks(&ids)
                    .map_err(|e| format!("remove decks for reset: {e:?}"))?;
            }
            let reviews_removed: i64 = col
                .storage
                .db()
                .query_row("SELECT count(*) FROM revlog", [], |row| row.get(0))
                .unwrap_or(0);
            col.storage.db().execute("DELETE FROM revlog", []).ok();
            // These native sync graves describe the local wipe, not user intent.
            col.storage.db().execute("DELETE FROM graves", []).ok();
            (
                note_ids.len(),
                card_ids.len(),
                reviews_removed.max(0) as usize,
                deck_ids.len(),
            )
        };

        // Close media handles before clearing files/state, then reopen the same
        // collection database. Sync credentials remain in their local sidecar.
        guard.col.take();
        let media_dir = std::path::Path::new(&media_folder_path);
        if media_dir.exists() {
            for entry in std::fs::read_dir(media_dir).map_err(|e| format!("read media dir: {e}"))? {
                let entry = entry.map_err(|e| format!("read media entry: {e}"))?;
                if entry
                    .file_type()
                    .map(|kind| kind.is_file())
                    .unwrap_or(false)
                {
                    std::fs::remove_file(entry.path())
                        .map_err(|e| format!("remove media file: {e}"))?;
                }
            }
        } else {
            std::fs::create_dir_all(media_dir).map_err(|e| format!("create media dir: {e}"))?;
        }
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{media_db_path}{suffix}"));
        }
        for path in [
            v2_state_path(&collection_path),
            format!("{}.tmp", v2_state_path(&collection_path)),
        ] {
            let _ = std::fs::remove_file(path);
        }

        guard.col = Some(build_collection(
            &collection_path,
            &media_folder_path,
            &media_db_path,
        )?);
        Ok(json!({
            "reset": true,
            "notesRemoved": notes_removed,
            "cardsRemoved": cards_removed,
            "reviewsRemoved": reviews_removed,
            "decksRemoved": decks_removed,
        }))
    }

    /// Wipe this device's local media: delete every file in the media folder and
    /// the media DB (so media-sync state resets to empty), then reopen. After
    /// this, a media sync has nothing local to push and downloads the server's
    /// media instead — the media half of a "reset & download from server".
    pub fn reset_media(&self) -> Result<Value, String> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| "session poisoned".to_string())?;

        // Close the collection first so no handle keeps media.db open.
        guard.col.take();

        let media_dir = std::path::Path::new(&guard.media_folder_path).to_path_buf();
        if media_dir.exists() {
            for entry in
                std::fs::read_dir(&media_dir).map_err(|e| format!("read media dir: {e}"))?
            {
                let entry = entry.map_err(|e| format!("read media entry: {e}"))?;
                if entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
        } else {
            std::fs::create_dir_all(&media_dir).map_err(|e| format!("create media dir: {e}"))?;
        }

        // Drop the media DB (+ WAL/SHM) so sync state starts clean.
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{}", guard.media_db_path, suffix));
        }

        let reopened = build_collection(
            &guard.collection_path,
            &guard.media_folder_path,
            &guard.media_db_path,
        )?;
        guard.col = Some(reopened);
        Ok(json!({ "reset": true }))
    }
}

/// Build a unique, filesystem-safe `.apkg` path in the OS temp dir for an
/// export. Slugs the deck name (falling back to "export") and stamps the
/// current time so repeated exports of the same deck don't collide.
fn export_path_for(deck_name: &str) -> String {
    let slug: String = deck_name
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let slug = if slug.is_empty() {
        "export".to_owned()
    } else {
        slug
    };
    let stamp = TimestampMillis::now().0;
    let mut path = std::env::temp_dir();
    path.push(format!("{slug}-{stamp}.apkg"));
    path.to_string_lossy().into_owned()
}

fn media_folder_totals(path: &str) -> Result<(u64, u64), String> {
    let entries = std::fs::read_dir(path).map_err(|e| format!("reading media folder: {e}"))?;
    let mut files = 0;
    let mut bytes = 0;
    for entry in entries {
        let entry = entry.map_err(|e| format!("reading media entry: {e}"))?;
        let metadata = entry
            .metadata()
            .map_err(|e| format!("reading media metadata: {e}"))?;
        if metadata.is_file() {
            files += 1;
            bytes += metadata.len();
        }
    }
    Ok((files, bytes))
}

struct V2SyncOutcome {
    changed: bool,
    message: String,
}

struct LocalV2Note {
    checksum: String,
    modified: String,
    usn: i64,
}

struct LocalV2Card {
    checksum: String,
    modified: String,
    usn: i64,
    study_state: String,
    card_type: i64,
    queue: i64,
    max_qualifying_review_id: i64,
}

struct LocalV2Review {
    checksum: String,
    source_card_id: i64,
    note_guid: String,
    card_ord: i64,
    deck_name: String,
    ease: i64,
    interval: i64,
    last_interval: i64,
    factor: i64,
    taken_millis: i64,
    review_kind: i64,
    usn: i64,
}

impl LocalV2Review {
    fn payload(&self, review_id: i64) -> Value {
        json!({
            "review_id": review_id,
            "source_card_id": self.source_card_id,
            "note_guid": self.note_guid,
            "card_ord": self.card_ord,
            "deck_name": self.deck_name,
            "ease": self.ease,
            "interval": self.interval,
            "last_interval": self.last_interval,
            "factor": self.factor,
            "taken_millis": self.taken_millis,
            "review_kind": self.review_kind,
        })
    }
}

#[derive(Default)]
struct V2SyncState {
    initialized: bool,
    server_time: Option<String>,
    notes: HashSet<String>,
    cards: HashMap<String, (String, i64)>,
    notetypes: HashSet<i64>,
    decks: HashSet<String>,
    media: HashSet<String>,
    pending_notes: HashSet<String>,
    pending_cards: HashSet<i64>,
    downloaded_media: HashMap<String, String>,
    study_states: HashMap<String, (String, String)>,
    schedule_resets: HashMap<String, (i64, String)>,
    due_date_overrides: HashMap<String, (i64, String)>,
    scheduler_profile: Option<Value>,
    study_day_policy: Option<Value>,
}

enum V2LocalDeletion {
    Note { guid: String, nid: i64 },
    Card { guid: String, ord: i64, cid: i64 },
    Deck { name: String, did: i64 },
    Notetype(i64),
    Media(String),
}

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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum V2StudyStateDecision {
    Converged,
    Pull,
    KeepLocal,
    Conflict,
}

fn reconcile_v2_study_state(
    local_state: &str,
    local_modified: &str,
    baseline: Option<&(String, String)>,
    server_card: &Value,
    server_utc_now: Option<i64>,
    conflict_policy: &str,
) -> V2StudyStateDecision {
    if local_state == v2_card_study_state(server_card) {
        return V2StudyStateDecision::Converged;
    }
    if baseline.is_some_and(|(state, _)| state == local_state) {
        // No local state action occurred. A card review may have advanced c.mod,
        // but it must not block a differing remote suspend/unsuspend action.
        return V2StudyStateDecision::Pull;
    }
    match v2_study_state_newest_side(local_modified, server_card, server_utc_now) {
        Some(V2NewestSide::Server) => V2StudyStateDecision::Pull,
        Some(V2NewestSide::Local) => V2StudyStateDecision::KeepLocal,
        None if conflict_policy == "server" => V2StudyStateDecision::Pull,
        None if conflict_policy == "local" => V2StudyStateDecision::KeepLocal,
        None => V2StudyStateDecision::Conflict,
    }
}

fn review_timestamp_after_reset(now_millis: i64, reset_cutoff: i64) -> i64 {
    now_millis.max(reset_cutoff.saturating_add(1))
}

fn v2_schedule_reset_cutoff(card: &Value) -> i64 {
    card.get("schedule_reset_through_review_id")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .max(0)
}

fn v2_schedule_reset_modified_at(card: &Value) -> &str {
    card.get("schedule_reset_modified_at")
        .and_then(Value::as_str)
        .filter(|value| rfc3339_to_secs(value).is_some())
        .or_else(|| {
            card.get("modified_at")
                .and_then(Value::as_str)
                .filter(|value| rfc3339_to_secs(value).is_some())
        })
        .unwrap_or("")
}

fn v2_due_date_override(card: &Value) -> i64 {
    card.get("due_date_override_ms")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .max(0)
}

fn v2_due_date_override_modified_at(card: &Value) -> &str {
    card.get("due_date_override_modified_at")
        .and_then(Value::as_str)
        .filter(|value| rfc3339_to_secs(value).is_some())
        .or_else(|| {
            card.get("modified_at")
                .and_then(Value::as_str)
                .filter(|value| rfc3339_to_secs(value).is_some())
        })
        .unwrap_or("")
}

fn effective_local_schedule_reset_cutoff(
    card_type: i64,
    queue: i64,
    max_qualifying_review_id: i64,
    baseline: Option<&(i64, String)>,
) -> i64 {
    let baseline_cutoff = baseline.map(|(cutoff, _)| *cutoff).unwrap_or(0).max(0);
    if card_type == 0 && queue == 0 && max_qualifying_review_id > baseline_cutoff {
        max_qualifying_review_id
    } else {
        baseline_cutoff
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum V2ScheduleResetDecision {
    Pull,
    Push,
    Equal,
}

fn reconcile_v2_schedule_reset(local_cutoff: i64, server_cutoff: i64) -> V2ScheduleResetDecision {
    match local_cutoff.cmp(&server_cutoff) {
        std::cmp::Ordering::Less => V2ScheduleResetDecision::Pull,
        std::cmp::Ordering::Greater => V2ScheduleResetDecision::Push,
        std::cmp::Ordering::Equal => V2ScheduleResetDecision::Equal,
    }
}

fn v2_schedule_reset_update_required(
    effective_cutoff: i64,
    baseline: Option<&(i64, String)>,
) -> bool {
    effective_cutoff > baseline.map(|(cutoff, _)| *cutoff).unwrap_or(0)
}

fn add_v2_schedule_reset_fields(payload: &mut Value, cutoff: i64, modified: i64) {
    if cutoff <= 0 {
        return;
    }
    if let Some(object) = payload.as_object_mut() {
        object.insert(
            "schedule_reset_through_review_id".to_string(),
            json!(cutoff),
        );
        object.insert(
            "schedule_reset_client_modified_at".to_string(),
            json!(rfc3339_from_secs(modified)),
        );
    }
}

fn v2_study_state_update_required(study_state: &str, baseline: Option<&(String, String)>) -> bool {
    baseline
        .map(|(baseline_state, _)| baseline_state != study_state)
        .unwrap_or(true)
}

fn add_v2_study_state_fields(payload: &mut Value, study_state: &str, modified: i64) {
    if let Some(object) = payload.as_object_mut() {
        object.insert("study_state".to_string(), json!(study_state));
        object.insert(
            "study_state_client_modified_at".to_string(),
            json!(rfc3339_from_secs(modified)),
        );
    }
}

/// Apply only durable suspension. rslib's combined unsuspend/unbury operation
/// is intentionally called only for queue -1, so queues -2 and -3 are never
/// mistaken for suspension. Preserve the row's existing stamps: this is a
/// remote application, not a fresh local state edit, and a state-only pull must
/// not clear unrelated pending scheduling/content.
fn apply_v2_card_study_state(
    col: &mut Collection,
    card_id: CardId,
    study_state: &str,
) -> Result<bool, String> {
    let (queue, modified, usn): (i64, i64, i64) = col
        .storage
        .db()
        .query_row(
            "SELECT queue, mod, usn FROM cards WHERE id=?",
            [card_id.0],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .map_err(|e| format!("read card study state {}: {e}", card_id.0))?;
    let changed = if study_state == "suspended" {
        if queue == -1 {
            false
        } else {
            col.bury_or_suspend_cards(
                &[card_id],
                anki_proto::scheduler::bury_or_suspend_cards_request::Mode::Suspend,
            )
            .map_err(|e| format!("suspend synced card {}: {e:?}", card_id.0))?;
            true
        }
    } else if queue == -1 {
        col.unbury_or_unsuspend_cards(&[card_id])
            .map_err(|e| format!("unsuspend synced card {}: {e:?}", card_id.0))?;
        true
    } else {
        false
    };
    if changed {
        col.storage
            .db()
            .execute(
                "UPDATE cards SET mod=?, usn=? WHERE id=?",
                (modified, usn, card_id.0),
            )
            .map_err(|e| format!("restore synced card stamps {}: {e}", card_id.0))?;
    }
    Ok(changed)
}

fn apply_v2_card_schedule_reset(col: &mut Collection, card_id: CardId) -> Result<(), String> {
    let (modified, usn): (i64, i64) = col
        .storage
        .db()
        .query_row(
            "SELECT mod, usn FROM cards WHERE id=?",
            [card_id.0],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|e| format!("read card reset stamps {}: {e}", card_id.0))?;
    col.reschedule_cards_as_new(&[card_id], false, true, true, None)
        .map_err(|e| format!("apply synced schedule reset {}: {e:?}", card_id.0))?;
    col.storage
        .db()
        .execute(
            "UPDATE cards SET mod=?, usn=? WHERE id=?",
            (modified, usn, card_id.0),
        )
        .map_err(|e| format!("restore reset card stamps {}: {e}", card_id.0))?;
    Ok(())
}

/// Apply KelmaSync's independent manual due-date intent with rslib, while
/// removing the local-only manual revlog row that Set Due Date normally emits.
/// The synchronized override is state, not a new review-history fact authored
/// by this device.
fn apply_v2_card_due_date_override(
    col: &mut Collection,
    card_id: CardId,
    due_at_ms: i64,
) -> Result<bool, String> {
    if due_at_ms <= 0 {
        return Ok(false);
    }
    let (modified, usn): (i64, i64) = col
        .storage
        .db()
        .query_row(
            "SELECT mod, usn FROM cards WHERE id=?",
            [card_id.0],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|e| format!("read card due-date stamps {}: {e}", card_id.0))?;
    let before_review_id: i64 = col
        .storage
        .db()
        .query_row(
            "SELECT coalesce(max(id), 0) FROM revlog WHERE cid=?",
            [card_id.0],
            |row| row.get(0),
        )
        .unwrap_or(0);
    let collection_crt: i64 = col
        .storage
        .db()
        .query_row("SELECT crt FROM col", [], |row| row.get(0))
        .unwrap_or(0);
    let today = col
        .timing_today()
        .map_err(|e| format!("read scheduler day for due-date override: {e:?}"))?
        .days_elapsed as i64;
    let target_collection_day = due_at_ms / 86_400_000 - collection_crt / 86_400;
    let days_from_today = (target_collection_day - today).max(0);
    col.set_due_date(&[card_id], &days_from_today.to_string(), None)
        .map_err(|e| format!("apply synced due-date override {}: {e:?}", card_id.0))?;
    col.storage
        .db()
        .execute(
            "DELETE FROM revlog WHERE cid=? AND id>? AND type=4",
            (card_id.0, before_review_id),
        )
        .map_err(|e| format!("remove synthetic due-date history {}: {e}", card_id.0))?;
    col.storage
        .db()
        .execute(
            "UPDATE cards SET mod=?, usn=? WHERE id=?",
            (modified, usn, card_id.0),
        )
        .map_err(|e| format!("restore due-date card stamps {}: {e}", card_id.0))?;
    Ok(true)
}

fn v2_manifest_contains_changes(manifest: &Value) -> bool {
    [
        "notes",
        "cards",
        "reviews",
        "study_days",
        "notetypes",
        "decks",
        "media",
        "tombstones",
    ]
    .iter()
    .any(|field| {
        manifest
            .get(*field)
            .and_then(Value::as_array)
            .is_some_and(|entries| !entries.is_empty())
    })
}

fn v2_has_local_sync_work(col: &mut Collection) -> Result<bool, String> {
    let pending: i64 = col
        .storage
        .db()
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM notes WHERE usn=-1) OR \
                    EXISTS(SELECT 1 FROM cards WHERE usn=-1) OR \
                    EXISTS(SELECT 1 FROM revlog WHERE usn=-1) OR \
                    EXISTS(SELECT 1 FROM decks WHERE usn=-1 AND id != 1) OR \
                    EXISTS(SELECT 1 FROM notetypes WHERE usn=-1) OR \
                    EXISTS(SELECT 1 FROM graves WHERE usn=-1)",
            [],
            |row| row.get(0),
        )
        .map_err(|error| format!("check local v2 sync status: {error}"))?;
    Ok(pending != 0)
}

fn v2_state_path(collection_path: &str) -> String {
    format!("{collection_path}.kelma-v2-state.json")
}

fn load_v2_sync_state(collection_path: &str) -> V2SyncState {
    let Ok(bytes) = std::fs::read(v2_state_path(collection_path)) else {
        return V2SyncState::default();
    };
    let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
        return V2SyncState::default();
    };
    let mut state = V2SyncState {
        initialized: value.get("version").and_then(Value::as_i64).unwrap_or(0) >= 1,
        ..V2SyncState::default()
    };
    state.server_time = value
        .get("serverTime")
        .and_then(Value::as_str)
        .filter(|value| rfc3339_to_secs(value).is_some())
        .map(str::to_string);
    state.notes = json_string_set(value.get("notes"));
    state.notetypes = value
        .get("notetypes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_i64)
        .collect();
    state.decks = json_string_set(value.get("decks"));
    state.media = json_string_set(value.get("media"));
    state.pending_notes = json_string_set(value.get("pendingNotes"));
    state.pending_cards = value
        .get("pendingCards")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_i64)
        .collect();
    state.downloaded_media = value
        .get("downloadedMedia")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter_map(|(name, modified)| Some((name.clone(), modified.as_str()?.to_string())))
        .collect();
    state.study_states = value
        .get("cardStudyStates")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter_map(|(key, snapshot)| {
            Some((
                key.clone(),
                (
                    if snapshot.get("state")?.as_str()? == "suspended" {
                        "suspended".to_string()
                    } else {
                        "active".to_string()
                    },
                    snapshot.get("modifiedAt")?.as_str()?.to_string(),
                ),
            ))
        })
        .collect();
    state.schedule_resets = value
        .get("cardScheduleResets")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter_map(|(key, snapshot)| {
            Some((
                key.clone(),
                (
                    snapshot.get("throughReviewId")?.as_i64()?.max(0),
                    snapshot.get("modifiedAt")?.as_str()?.to_string(),
                ),
            ))
        })
        .collect();
    state.due_date_overrides = value
        .get("cardDueDateOverrides")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter_map(|(key, snapshot)| {
            Some((
                key.clone(),
                (
                    snapshot.get("dueAtMillis")?.as_i64()?.max(0),
                    snapshot.get("modifiedAt")?.as_str()?.to_string(),
                ),
            ))
        })
        .collect();
    state.scheduler_profile = value.get("schedulerProfile").cloned();
    state.study_day_policy = value.get("studyDayPolicy").cloned();
    if let Some(cards) = value.get("cards").and_then(Value::as_object) {
        for (canonical_id, logical) in cards {
            let guid = logical.get("guid").and_then(Value::as_str).unwrap_or("");
            let ord = logical.get("ord").and_then(Value::as_i64).unwrap_or(0);
            if !guid.is_empty() {
                state
                    .cards
                    .insert(canonical_id.clone(), (guid.to_string(), ord));
            }
        }
    }
    state
}

fn json_string_set(value: Option<&Value>) -> HashSet<String> {
    value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect()
}

fn save_v2_sync_state(
    collection_path: &str,
    manifest: &Value,
    pending: &V2SyncState,
) -> Result<(), String> {
    let notes = manifest
        .get("notes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|v| v.get("guid").and_then(Value::as_str))
        .collect::<Vec<_>>();
    let notetypes = manifest
        .get("notetypes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|v| v.get("notetype_id").and_then(Value::as_i64))
        .collect::<Vec<_>>();
    let decks = manifest
        .get("decks")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|v| v.get("name").and_then(Value::as_str))
        .collect::<Vec<_>>();
    let mut cards = serde_json::Map::new();
    let mut study_states = serde_json::Map::new();
    let mut schedule_resets = serde_json::Map::new();
    let mut due_date_overrides = serde_json::Map::new();
    for card in manifest
        .get("cards")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(card_id) = card.get("card_id").and_then(Value::as_i64) else {
            continue;
        };
        let guid = card.get("note_guid").and_then(Value::as_str).unwrap_or("");
        let ord = card.get("ord").and_then(Value::as_i64).unwrap_or(0);
        if !guid.is_empty() {
            cards.insert(card_id.to_string(), json!({ "guid": guid, "ord": ord }));
            let study_state = v2_card_study_state(card);
            let modified = v2_study_state_modified_at(card);
            let key = format!("{guid}:{ord}");
            study_states.insert(
                key.clone(),
                json!({ "state": study_state, "modifiedAt": modified }),
            );
            schedule_resets.insert(
                key.clone(),
                json!({
                    "throughReviewId": v2_schedule_reset_cutoff(card),
                    "modifiedAt": v2_schedule_reset_modified_at(card),
                }),
            );
            due_date_overrides.insert(
                key,
                json!({
                    "dueAtMillis": v2_due_date_override(card),
                    "modifiedAt": v2_due_date_override_modified_at(card),
                }),
            );
        }
    }
    let state = json!({
        "version": 4,
        "serverTime": manifest.get("server_time").cloned().unwrap_or(Value::Null),
        "notes": notes,
        "cards": cards,
        "notetypes": notetypes,
        "decks": decks,
        // Media baselines advance only after media sync has installed or
        // confirmed the corresponding files. Collection sync must not turn a
        // server-side deletion into inferred local upload intent.
        "media": pending.media,
        "pendingNotes": pending.pending_notes,
        "pendingCards": pending.pending_cards,
        "downloadedMedia": pending.downloaded_media,
        "cardStudyStates": study_states,
        "cardScheduleResets": schedule_resets,
        "cardDueDateOverrides": due_date_overrides,
        "schedulerProfile": pending.scheduler_profile,
        "studyDayPolicy": pending.study_day_policy,
    });
    let path = v2_state_path(collection_path);
    let temporary = format!("{path}.tmp");
    let bytes = serde_json::to_vec(&state).map_err(|e| format!("encode v2 state: {e}"))?;
    let mut file =
        std::fs::File::create(&temporary).map_err(|e| format!("create v2 state: {e}"))?;
    use std::io::Write;
    file.write_all(&bytes)
        .map_err(|e| format!("write v2 state: {e}"))?;
    file.sync_all().map_err(|e| format!("sync v2 state: {e}"))?;
    std::fs::rename(&temporary, &path).map_err(|e| format!("install v2 state: {e}"))
}

fn save_existing_v2_sync_state(collection_path: &str, state: &V2SyncState) -> Result<(), String> {
    let mut cards = serde_json::Map::new();
    for (canonical_id, (guid, ord)) in &state.cards {
        cards.insert(canonical_id.clone(), json!({ "guid": guid, "ord": ord }));
    }
    let study_states = state
        .study_states
        .iter()
        .map(|(key, (study_state, modified))| {
            (
                key.clone(),
                json!({ "state": study_state, "modifiedAt": modified }),
            )
        })
        .collect::<serde_json::Map<_, _>>();
    let schedule_resets = state
        .schedule_resets
        .iter()
        .map(|(key, (cutoff, modified))| {
            (
                key.clone(),
                json!({ "throughReviewId": cutoff, "modifiedAt": modified }),
            )
        })
        .collect::<serde_json::Map<_, _>>();
    let due_date_overrides = state
        .due_date_overrides
        .iter()
        .map(|(key, (due_at_ms, modified))| {
            (
                key.clone(),
                json!({ "dueAtMillis": due_at_ms, "modifiedAt": modified }),
            )
        })
        .collect::<serde_json::Map<_, _>>();
    let value = json!({
        "version": 4,
        "serverTime": state.server_time,
        "notes": state.notes,
        "cards": cards,
        "notetypes": state.notetypes,
        "decks": state.decks,
        "media": state.media,
        "pendingNotes": state.pending_notes,
        "pendingCards": state.pending_cards,
        "downloadedMedia": state.downloaded_media,
        "cardStudyStates": study_states,
        "cardScheduleResets": schedule_resets,
        "cardDueDateOverrides": due_date_overrides,
        "schedulerProfile": state.scheduler_profile,
        "studyDayPolicy": state.study_day_policy,
    });
    let path = v2_state_path(collection_path);
    let temporary = format!("{path}.tmp");
    let bytes = serde_json::to_vec(&value).map_err(|e| format!("encode v2 state: {e}"))?;
    let mut file =
        std::fs::File::create(&temporary).map_err(|e| format!("create v2 state: {e}"))?;
    use std::io::Write;
    file.write_all(&bytes)
        .map_err(|e| format!("write v2 state: {e}"))?;
    file.sync_all().map_err(|e| format!("sync v2 state: {e}"))?;
    std::fs::rename(&temporary, &path).map_err(|e| format!("install v2 state: {e}"))
}

fn manifest_string_set(manifest: &Value, resource: &str, key: &str) -> HashSet<String> {
    manifest
        .get(resource)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|v| v.get(key).and_then(Value::as_str).map(str::to_string))
        .collect()
}

fn manifest_i64_set(manifest: &Value, resource: &str, key: &str) -> HashSet<i64> {
    manifest
        .get(resource)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|v| v.get(key).and_then(Value::as_i64))
        .collect()
}

fn push_v2_pending_deletes(
    endpoint: &str,
    token: &str,
    collection_path: &str,
    state: &mut V2SyncState,
) -> Result<usize, String> {
    let mut notes = state.pending_notes.iter().cloned().collect::<Vec<_>>();
    let mut cards = state.pending_cards.iter().copied().collect::<Vec<_>>();
    notes.sort();
    cards.sort_unstable();
    let requested = notes.len() + cards.len();
    if requested == 0 {
        return Ok(0);
    }

    let mut batch_available = true;
    for chunk in notes.chunks(3000) {
        if batch_available {
            match v2_json(
                "POST",
                endpoint,
                "/v2/batch/delete",
                Some(token),
                Some(json!({
                    "notes": chunk, "cards": [], "notetypes": [], "decks": []
                })),
            ) {
                Ok(_) => continue,
                Err(error) if error.contains("404 Not Found") => batch_available = false,
                Err(error) => return Err(error),
            }
        }
        for guid in chunk {
            v2_json(
                "DELETE",
                endpoint,
                &format!("/v2/notes/{}", urlencode(guid)),
                Some(token),
                None,
            )?;
        }
    }
    for chunk in cards.chunks(3000) {
        if batch_available {
            match v2_json(
                "POST",
                endpoint,
                "/v2/batch/delete",
                Some(token),
                Some(json!({
                    "notes": [], "cards": chunk, "notetypes": [], "decks": []
                })),
            ) {
                Ok(_) => continue,
                Err(error) if error.contains("404 Not Found") => batch_available = false,
                Err(error) => return Err(error),
            }
        }
        for card_id in chunk {
            v2_json(
                "DELETE",
                endpoint,
                &format!("/v2/cards/{card_id}"),
                Some(token),
                None,
            )?;
        }
    }
    state.pending_notes.clear();
    state.pending_cards.clear();
    save_existing_v2_sync_state(collection_path, state)?;
    Ok(requested)
}

fn apply_v2_tombstones(
    col: &mut Collection,
    manifest: &Value,
    state: &V2SyncState,
    media_folder: &str,
    allow_deletions: bool,
) -> Result<usize, String> {
    let current_notes = manifest_string_set(manifest, "notes", "guid");
    let current_cards = manifest_i64_set(manifest, "cards", "card_id");
    let current_notetypes = manifest_i64_set(manifest, "notetypes", "notetype_id");
    let current_decks = manifest_string_set(manifest, "decks", "name");
    let current_media = manifest_string_set(manifest, "media", "filename");
    let tombstones = manifest
        .get("tombstones")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut planned = Vec::<V2LocalDeletion>::new();
    let mut conflicts = Vec::<String>::new();
    for wanted_type in ["note", "card", "deck", "notetype", "media"] {
        for tombstone in tombstones
            .iter()
            .filter(|t| t.get("type").and_then(Value::as_str) == Some(wanted_type))
        {
            let rid = tombstone
                .get("resource_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            if rid.is_empty() {
                continue;
            }
            match wanted_type {
                "note" => {
                    if current_notes.contains(rid) {
                        continue; // resource was restored after an older tombstone
                    }
                    if state.initialized && !state.notes.contains(rid) {
                        continue;
                    }
                    let row: Option<(i64, i64)> = col
                        .storage
                        .db()
                        .query_row("SELECT id, usn FROM notes WHERE guid=?", [rid], |r| {
                            Ok((r.get(0)?, r.get(1)?))
                        })
                        .optional()
                        .map_err(|e| format!("check note tombstone {rid}: {e}"))?;
                    let Some((nid, usn)) = row else { continue };
                    let pending_cards: i64 = col
                        .storage
                        .db()
                        .query_row(
                            "SELECT count(*) FROM cards WHERE nid=? AND usn=-1",
                            [nid],
                            |r| r.get(0),
                        )
                        .unwrap_or(0);
                    if usn == -1 || pending_cards > 0 {
                        conflicts.push(format!("note {rid}"));
                    }
                    planned.push(V2LocalDeletion::Note {
                        guid: rid.to_string(),
                        nid,
                    });
                }
                "card" => {
                    let Ok(canonical_id) = rid.parse::<i64>() else {
                        continue;
                    };
                    if current_cards.contains(&canonical_id) {
                        continue;
                    }
                    let logical = state.cards.get(rid).cloned();
                    let row: Option<(String, i64, i64, i64)> = if let Some((guid, ord)) = logical {
                        col.storage
                            .db()
                            .query_row(
                                "SELECT n.guid, c.ord, c.id, c.usn FROM cards c JOIN notes n ON n.id=c.nid WHERE n.guid=? AND c.ord=?",
                                (&guid, ord),
                                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                            )
                            .optional()
                            .map_err(|e| format!("check card tombstone {rid}: {e}"))?
                    } else if !state.initialized {
                        col.storage
                            .db()
                            .query_row(
                                "SELECT n.guid, c.ord, c.id, c.usn FROM cards c JOIN notes n ON n.id=c.nid WHERE c.id=?",
                                [canonical_id],
                                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                            )
                            .optional()
                            .map_err(|e| format!("check legacy card tombstone {rid}: {e}"))?
                    } else {
                        None
                    };
                    let Some((guid, ord, cid, usn)) = row else {
                        continue;
                    };
                    if usn == -1 {
                        conflicts.push(format!("card {guid}:{ord}"));
                    }
                    planned.push(V2LocalDeletion::Card { guid, ord, cid });
                }
                "deck" => {
                    let child_prefix = format!("{rid}::");
                    if current_decks.contains(rid)
                        || current_decks
                            .iter()
                            .any(|name| name.starts_with(&child_prefix))
                        || !state.initialized
                        || !state.decks.contains(rid)
                    {
                        continue;
                    }
                    let Some(did) = deck_id_by_name(col, rid)? else {
                        continue;
                    };
                    let pending: i64 = col
                        .storage
                        .db()
                        .query_row(
                            "SELECT count(*) FROM cards WHERE did=? AND usn=-1",
                            [did.0],
                            |r| r.get(0),
                        )
                        .unwrap_or(0);
                    if pending > 0 {
                        conflicts.push(format!("deck {rid}"));
                    }
                    planned.push(V2LocalDeletion::Deck {
                        name: rid.to_string(),
                        did: did.0,
                    });
                }
                "notetype" => {
                    let Ok(ntid) = rid.parse::<i64>() else {
                        continue;
                    };
                    if current_notetypes.contains(&ntid)
                        || !state.initialized
                        || !state.notetypes.contains(&ntid)
                    {
                        continue;
                    }
                    if col
                        .get_notetype(NotetypeId(ntid))
                        .map_err(|e| format!("check notetype {ntid}: {e:?}"))?
                        .is_some()
                    {
                        planned.push(V2LocalDeletion::Notetype(ntid));
                    }
                }
                "media" => {
                    if current_media.contains(rid)
                        || !state.initialized
                        || !state.media.contains(rid)
                        || !safe_media_name(rid)
                    {
                        continue;
                    }
                    planned.push(V2LocalDeletion::Media(rid.to_string()));
                }
                _ => {}
            }
        }
    }
    if !conflicts.is_empty() && !allow_deletions {
        return Err(format!("KELMA_DELETION_CONFIRM:{}", conflicts.join(", ")));
    }

    let mut applied = 0usize;
    for deletion in planned {
        match deletion {
            V2LocalDeletion::Note { guid, nid } => {
                if col
                    .storage
                    .db()
                    .query_row("SELECT 1 FROM notes WHERE id=?", [nid], |_| Ok(()))
                    .optional()
                    .map_err(|e| format!("recheck note {guid}: {e}"))?
                    .is_some()
                {
                    col.remove_notes(&[NoteId(nid)])
                        .map_err(|e| format!("delete note {guid}: {e:?}"))?;
                    applied += 1;
                }
            }
            V2LocalDeletion::Card { guid, ord, cid } => {
                let exists: bool = col
                    .storage
                    .db()
                    .query_row("SELECT 1 FROM cards WHERE id=?", [cid], |_| Ok(()))
                    .optional()
                    .map_err(|e| format!("recheck card {guid}:{ord}: {e}"))?
                    .is_some();
                if exists {
                    let _ = col
                        .remove_cards(anki_proto::cards::RemoveCardsRequest {
                            card_ids: vec![cid],
                        })
                        .map_err(|e| format!("delete card {guid}:{ord}: {e:?}"))?;
                    applied += 1;
                }
            }
            V2LocalDeletion::Deck { name, did } => {
                let count: i64 = col
                    .storage
                    .db()
                    .query_row("SELECT count(*) FROM cards WHERE did=?", [did], |r| {
                        r.get(0)
                    })
                    .unwrap_or(0);
                if count == 0 {
                    col.remove_decks_and_child_decks(&[DeckId(did)])
                        .map_err(|e| format!("delete deck {name}: {e:?}"))?;
                    applied += 1;
                }
            }
            V2LocalDeletion::Notetype(ntid) => {
                let count: i64 = col
                    .storage
                    .db()
                    .query_row("SELECT count(*) FROM notes WHERE mid=?", [ntid], |r| {
                        r.get(0)
                    })
                    .unwrap_or(0);
                if count == 0 {
                    col.remove_notetype(NotetypeId(ntid))
                        .map_err(|e| format!("delete notetype {ntid}: {e:?}"))?;
                    applied += 1;
                }
            }
            V2LocalDeletion::Media(filename) => {
                let path = std::path::Path::new(media_folder).join(&filename);
                if path.is_file() {
                    std::fs::remove_file(&path)
                        .map_err(|e| format!("delete media {filename}: {e}"))?;
                    applied += 1;
                }
            }
        }
    }
    Ok(applied)
}

fn safe_media_name(filename: &str) -> bool {
    !filename.is_empty()
        && filename != "."
        && filename != ".."
        && !filename.contains('/')
        && !filename.contains('\\')
}

fn v2_checksum_parts(parts: &[Value]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(serde_json::to_vec(part).unwrap_or_default());
        hasher.update(b"\n");
    }
    let digest = hasher.finalize();
    let mut output = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(output, "{byte:02x}");
    }
    output
}

fn v2_note_checksum(fields: &[String], tags: &[String]) -> String {
    v2_checksum_parts(&[json!(fields), json!(tags)])
}

fn v2_review_checksum(
    note_guid: &str,
    card_ord: i64,
    ease: i64,
    interval: i64,
    last_interval: i64,
    factor: i64,
    taken_millis: i64,
    review_kind: i64,
) -> String {
    v2_checksum_parts(&[
        json!(note_guid),
        json!(card_ord),
        json!(ease),
        json!(interval),
        json!(last_interval),
        json!(factor),
        json!(taken_millis),
        json!(review_kind),
    ])
}

fn local_v2_reviews(col: &mut Collection) -> Result<HashMap<i64, LocalV2Review>, String> {
    let db = col.storage.db();
    let mut stmt = db
        .prepare(
            "SELECT r.id, r.cid, r.usn, r.ease, r.ivl, r.lastIvl, r.factor, r.time, r.type, \
                    COALESCE(n.guid, ''), COALESCE(c.ord, 0), COALESCE(d.name, '') \
             FROM revlog r \
             LEFT JOIN cards c ON c.id=r.cid \
             LEFT JOIN notes n ON n.id=c.nid \
             LEFT JOIN decks d ON d.id=CASE WHEN c.odid != 0 THEN c.odid ELSE c.did END \
             ORDER BY r.id",
        )
        .map_err(|e| format!("prepare local review history: {e}"))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, i64>(6)?,
                row.get::<_, i64>(7)?,
                row.get::<_, i64>(8)?,
                row.get::<_, String>(9)?,
                row.get::<_, i64>(10)?,
                row.get::<_, String>(11)?,
            ))
        })
        .map_err(|e| format!("query local review history: {e}"))?;
    let mut reviews = HashMap::new();
    for row in rows {
        let (
            review_id,
            source_card_id,
            usn,
            ease,
            interval,
            last_interval,
            factor,
            taken_millis,
            review_kind,
            note_guid,
            card_ord,
            deck_name,
        ) = row.map_err(|e| format!("read local review history: {e}"))?;
        let checksum = v2_review_checksum(
            &note_guid,
            card_ord,
            ease,
            interval,
            last_interval,
            factor,
            taken_millis,
            review_kind,
        );
        reviews.insert(
            review_id,
            LocalV2Review {
                checksum,
                source_card_id,
                note_guid,
                card_ord,
                deck_name,
                ease,
                interval,
                last_interval,
                factor,
                taken_millis,
                review_kind,
                usn,
            },
        );
    }
    Ok(reviews)
}

fn v2_review_card_map(
    col: &Collection,
) -> Result<(HashMap<(String, i64), i64>, HashSet<i64>), String> {
    let db = col.storage.db();
    let mut statement = db
        .prepare("SELECT n.guid, c.ord, c.id FROM cards c JOIN notes n ON n.id=c.nid")
        .map_err(|e| format!("prepare review card map: {e}"))?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })
        .map_err(|e| format!("query review card map: {e}"))?;
    let mut by_identity = HashMap::new();
    let mut occupied = HashSet::new();
    for row in rows {
        let (guid, card_ord, card_id) = row.map_err(|e| format!("read review card map: {e}"))?;
        by_identity.insert((guid, card_ord), card_id);
        occupied.insert(card_id);
    }
    Ok((by_identity, occupied))
}

fn apply_v2_review(
    col: &mut Collection,
    record: &Value,
    card_ids: &HashMap<(String, i64), i64>,
    occupied_card_ids: &HashSet<i64>,
) -> Result<bool, String> {
    let review_id = json_i64(record.get("review_id"));
    if review_id <= 0 {
        return Ok(false);
    }

    let note_guid = record
        .get("note_guid")
        .and_then(Value::as_str)
        .unwrap_or("");
    let card_ord = json_i64(record.get("card_ord"));
    let mut cid = if note_guid.is_empty() {
        None
    } else {
        card_ids.get(&(note_guid.to_string(), card_ord)).copied()
    };
    if cid.is_none() {
        let source_cid = json_i64(record.get("source_card_id"));
        cid = Some(
            if source_cid != 0 && !occupied_card_ids.contains(&source_cid) {
                source_cid
            } else {
                -(source_cid
                    .checked_abs()
                    .unwrap_or(i64::MAX)
                    .max(review_id.checked_abs().unwrap_or(i64::MAX)))
            },
        );
    }

    col.storage
        .db()
        .execute(
            "INSERT OR IGNORE INTO revlog \
             (id,cid,usn,ease,ivl,lastIvl,factor,time,type) \
             VALUES (?,?,0,?,?,?,?,?,?)",
            params![
                review_id,
                cid.unwrap_or(-review_id),
                json_i64(record.get("ease")),
                json_i64(record.get("interval")),
                json_i64(record.get("last_interval")),
                json_i64(record.get("factor")),
                json_i64(record.get("taken_millis")),
                json_i64(record.get("review_kind")),
            ],
        )
        .map_err(|e| format!("apply review {review_id}: {e}"))?;
    Ok(true)
}

const V2_STUDY_DAY_FIELDS: [(&str, &str); 4] = [
    ("newToday", "new_studied"),
    ("revToday", "review_studied"),
    ("lrnToday", "learning_studied"),
    ("timeToday", "milliseconds_studied"),
];

fn v2_counter_pair(value: Option<&Value>) -> Option<(i64, i64)> {
    let values = value?.as_array()?;
    Some((json_i64(values.first()), json_i64(values.get(1))))
}

fn local_v2_study_days(col: &mut Collection) -> Result<Vec<Value>, String> {
    let crt: i64 = col
        .storage
        .db()
        .query_row("SELECT crt FROM col", [], |row| row.get(0))
        .unwrap_or(0);
    let crt_day = crt / 86400;
    let mut records = Vec::new();
    for (did, name) in col
        .get_all_deck_names(false)
        .map_err(|e| format!("list decks for daily counters: {e:?}"))?
    {
        let raw = col
            .get_deck_legacy(anki_proto::decks::DeckId { did: did.0 })
            .map_err(|e| format!("read daily counters for {name}: {e:?}"))?;
        let deck: Value = serde_json::from_slice(&raw.json)
            .map_err(|e| format!("decode daily counters for {name}: {e}"))?;
        let pairs = V2_STUDY_DAY_FIELDS
            .iter()
            .map(|(local, _)| v2_counter_pair(deck.get(*local)))
            .collect::<Vec<_>>();
        let Some(local_day) = pairs.iter().flatten().map(|pair| pair.0).max() else {
            continue;
        };
        let mut record = serde_json::Map::new();
        record.insert("day".to_string(), json!(crt_day + local_day));
        record.insert("deck_name".to_string(), json!(name));
        for ((_, wire), pair) in V2_STUDY_DAY_FIELDS.iter().zip(pairs) {
            let amount = pair
                .filter(|(day, _)| *day == local_day)
                .map(|(_, amount)| amount)
                .unwrap_or(0);
            record.insert((*wire).to_string(), json!(amount));
        }
        records.push(Value::Object(record));
    }
    Ok(records)
}

fn merge_v2_study_day(left: Option<&Value>, right: &Value) -> Value {
    let Some(left) = left else {
        return right.clone();
    };
    let left_day = json_i64(left.get("day"));
    let right_day = json_i64(right.get("day"));
    if left_day != right_day {
        return if right_day > left_day {
            right.clone()
        } else {
            left.clone()
        };
    }
    let mut merged = left.as_object().cloned().unwrap_or_default();
    for (_, wire) in V2_STUDY_DAY_FIELDS {
        merged.insert(
            wire.to_string(),
            json!(json_i64(left.get(wire)).max(json_i64(right.get(wire)))),
        );
    }
    Value::Object(merged)
}

fn merged_v2_study_days(server: &[Value], local: &[Value]) -> Vec<Value> {
    let mut by_key: HashMap<(i64, String), Value> = HashMap::new();
    for record in server.iter().chain(local) {
        let day = json_i64(record.get("day"));
        let name = record
            .get("deck_name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if name.is_empty() {
            continue;
        }
        let key = (day, name);
        let merged = merge_v2_study_day(by_key.get(&key), record);
        by_key.insert(key, merged);
    }
    let mut latest: HashMap<String, Value> = HashMap::new();
    for ((day, name), record) in by_key {
        let replace = latest
            .get(&name)
            .map(|current| day > json_i64(current.get("day")))
            .unwrap_or(true);
        if replace {
            latest.insert(name, record);
        }
    }
    latest.into_values().collect()
}

fn apply_v2_study_days(col: &mut Collection, records: &[Value]) -> Result<usize, String> {
    let crt: i64 = col
        .storage
        .db()
        .query_row("SELECT crt FROM col", [], |row| row.get(0))
        .unwrap_or(0);
    let crt_day = crt / 86400;
    let mut applied = 0;
    for record in records {
        let name = record
            .get("deck_name")
            .and_then(Value::as_str)
            .unwrap_or("");
        let Some(did) = deck_id_by_name(col, name)? else {
            continue;
        };
        let raw = col
            .get_deck_legacy(anki_proto::decks::DeckId { did: did.0 })
            .map_err(|e| format!("read deck {name} for daily counters: {e:?}"))?;
        let mut deck: Value = serde_json::from_slice(&raw.json)
            .map_err(|e| format!("decode deck {name} for daily counters: {e}"))?;
        let Some(object) = deck.as_object_mut() else {
            continue;
        };
        let local_day = json_i64(record.get("day")) - crt_day;
        let mut changed = false;
        for (local, wire) in V2_STUDY_DAY_FIELDS {
            let next = json!([local_day, json_i64(record.get(wire))]);
            if object.get(local) != Some(&next) {
                object.insert(local.to_string(), next);
                changed = true;
            }
        }
        if !changed {
            continue;
        }
        let encoded = serde_json::to_vec(&deck)
            .map_err(|e| format!("encode deck {name} daily counters: {e}"))?;
        let _ = col
            .add_or_update_deck_legacy(anki_proto::decks::AddOrUpdateDeckLegacyRequest {
                deck: encoded,
                preserve_usn_and_mtime: true,
            })
            .map_err(|e| format!("apply deck {name} daily counters: {e:?}"))?;
        applied += 1;
    }
    Ok(applied)
}

fn normalize_v2_deck_config(value: &Value) -> Value {
    let mut object = value.as_object().cloned().unwrap_or_default();
    for key in [
        "id",
        "mod",
        "usn",
        "name",
        "newToday",
        "revToday",
        "lrnToday",
        "timeToday",
    ] {
        object.remove(key);
    }
    Value::Object(object)
}

/// Older KelmaSync writers omitted a few legacy schema-11 properties that do
/// not exist in their portable notetype model. Current rslib requires them when
/// importing legacy JSON. Fill only absent compatibility values, preserving all
/// structural fields, templates, CSS, and explicit server values.
fn complete_v2_notetype_defaults(definition: &mut Value) {
    let Some(object) = definition.as_object_mut() else {
        return;
    };

    if !object.get("type").is_some_and(|value| {
        value
            .as_i64()
            .or_else(|| value.as_str()?.parse::<i64>().ok())
            .is_some_and(|kind| matches!(kind, 0 | 1))
    }) {
        let kind = object
            .get("kind")
            .and_then(|value| {
                value
                    .as_i64()
                    .or_else(|| value.as_str()?.parse::<i64>().ok())
            })
            .filter(|kind| matches!(kind, 0 | 1))
            .unwrap_or_else(|| {
                let uses_cloze = object
                    .get("tmpls")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_object)
                    .flat_map(|template| [template.get("qfmt"), template.get("afmt")])
                    .flatten()
                    .filter_map(Value::as_str)
                    .any(|template| template.to_ascii_lowercase().contains("{{cloze:"));
                i64::from(uses_cloze)
            });
        object.insert("type".to_string(), json!(kind));
    }
    object.entry("sortf").or_insert_with(|| json!(0));
    object.entry("did").or_insert(Value::Null);
    object.entry("css").or_insert_with(|| json!(""));

    let Some(fields) = object.get_mut("flds").and_then(Value::as_array_mut) else {
        return;
    };
    for field in fields {
        let Some(field) = field.as_object_mut() else {
            continue;
        };
        field.entry("sticky").or_insert_with(|| json!(false));
        field.entry("rtl").or_insert_with(|| json!(false));
        field.entry("font").or_insert_with(|| json!("Arial"));
        field.entry("size").or_insert_with(|| json!(20));
    }
}

fn normalize_v2_notetype_definition(value: &Value) -> Value {
    let mut object = value.as_object().cloned().unwrap_or_default();
    for key in ["id", "mod", "usn"] {
        object.remove(key);
    }
    for key in ["flds", "tmpls"] {
        if let Some(items) = object.get_mut(key).and_then(Value::as_array_mut) {
            for item in items {
                if let Some(item) = item.as_object_mut() {
                    item.remove("id");
                }
            }
        }
    }
    Value::Object(object)
}

fn local_v2_notetype_checksums(col: &mut Collection) -> Result<HashMap<i64, String>, String> {
    let entries = col
        .get_notetype_names()
        .map_err(|e| format!("list notetypes: {e:?}"))?
        .entries;
    let mut checksums = HashMap::new();
    for entry in entries {
        let raw = col
            .get_notetype_legacy(anki_proto::notetypes::NotetypeId { ntid: entry.id })
            .map_err(|e| format!("export notetype {}: {e:?}", entry.id))?;
        let value: Value = serde_json::from_slice(&raw.json)
            .map_err(|e| format!("decode notetype {}: {e}", entry.id))?;
        let name = value
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or(&entry.name);
        let definition = normalize_v2_notetype_definition(&value);
        checksums.insert(entry.id, v2_checksum_parts(&[json!(name), definition]));
    }
    Ok(checksums)
}

fn local_v2_deck_checksums(col: &mut Collection) -> Result<HashMap<String, String>, String> {
    let decks = col
        .get_all_deck_names(false)
        .map_err(|e| format!("list decks: {e:?}"))?;
    let mut checksums = HashMap::new();
    for (did, name) in decks {
        let raw = col
            .get_deck_legacy(anki_proto::decks::DeckId { did: did.0 })
            .map_err(|e| format!("export deck {name}: {e:?}"))?;
        let value: Value =
            serde_json::from_slice(&raw.json).map_err(|e| format!("decode deck {name}: {e}"))?;
        let config = normalize_v2_deck_config(&value);
        checksums.insert(name, v2_checksum_parts(&[config]));
    }
    Ok(checksums)
}

fn json_i64(value: Option<&Value>) -> i64 {
    value
        .and_then(|v| v.as_i64().or_else(|| v.as_str()?.parse().ok()))
        .unwrap_or(0)
}

fn v2_notetype_payload(col: &mut Collection, ntid: i64) -> Result<Value, String> {
    let raw = col
        .get_notetype_legacy(anki_proto::notetypes::NotetypeId { ntid })
        .map_err(|e| format!("export notetype {ntid}: {e:?}"))?;
    let value: Value =
        serde_json::from_slice(&raw.json).map_err(|e| format!("decode notetype {ntid}: {e}"))?;
    let name = value
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("Mobile Notetype");
    Ok(json!({
        "notetype_id": ntid,
        "name": name,
        "definition": normalize_v2_notetype_definition(&value),
        "client_modified_at": rfc3339_from_secs(json_i64(value.get("mod"))),
        "base_checksum": "",
    }))
}

fn v2_deck_payload(col: &mut Collection, name: &str) -> Result<Value, String> {
    let did =
        deck_id_by_name(col, name)?.ok_or_else(|| format!("local deck disappeared: {name}"))?;
    let raw = col
        .get_deck_legacy(anki_proto::decks::DeckId { did: did.0 })
        .map_err(|e| format!("export deck {name}: {e:?}"))?;
    let value: Value =
        serde_json::from_slice(&raw.json).map_err(|e| format!("decode deck {name}: {e}"))?;
    Ok(json!({
        "name": name,
        "config": normalize_v2_deck_config(&value),
        "client_modified_at": rfc3339_from_secs(json_i64(value.get("mod"))),
        "base_checksum": "",
    }))
}

fn prepare_v2_notetype_slot(
    col: &mut Collection,
    server_id: i64,
    server_name: &str,
    previously_known: bool,
    force_server: bool,
) -> Result<(), String> {
    // A brand-new Anki collection comes with unused stock notetypes whose IDs
    // are generated locally. They can collide with a server ID/name while
    // representing a different stock model (Basic vs Basic+). Remove only
    // UNUSED collisions before preserving the canonical server ID.
    let entries = col
        .get_notetype_names()
        .map_err(|e| format!("list notetypes before apply: {e:?}"))?
        .entries;
    let mut removals = HashSet::new();
    for entry in entries {
        if entry.id != server_id && entry.name != server_name {
            continue;
        }
        let count: i64 = col
            .storage
            .db()
            .query_row("SELECT count(*) FROM notes WHERE mid=?", [entry.id], |r| {
                r.get(0)
            })
            .unwrap_or(0);
        if count == 0 {
            removals.insert(entry.id);
        } else if entry.id != server_id || (!previously_known && !force_server) {
            return Err(format!(
                "KELMA_CONTENT_CONFIRM:notetype {server_name} conflicts with local notes"
            ));
        }
    }
    for ntid in removals {
        col.remove_notetype(NotetypeId(ntid))
            .map_err(|e| format!("remove unused notetype collision {ntid}: {e:?}"))?;
    }
    Ok(())
}

fn apply_v2_deck(
    col: &mut Collection,
    record: &Value,
    server_utc_now: Option<i64>,
) -> Result<bool, String> {
    let name = record
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("Default");
    let created = ensure_deck(col, name)?;
    let did = deck_id_by_name(col, name)?.unwrap_or(DeckId(1));
    let mut value = record
        .get("config")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let modified = v2_server_modified_secs(record, server_utc_now);
    value.insert("id".to_string(), json!(did.0));
    value.insert("name".to_string(), json!(name));
    value.insert("mod".to_string(), json!(modified));
    value.insert("usn".to_string(), json!(0));
    value.entry("newToday".to_string()).or_insert(json!([0, 0]));
    value.entry("revToday".to_string()).or_insert(json!([0, 0]));
    value.entry("lrnToday".to_string()).or_insert(json!([0, 0]));
    value
        .entry("timeToday".to_string())
        .or_insert(json!([0, 0]));
    value.entry("collapsed".to_string()).or_insert(json!(false));
    value
        .entry("browserCollapsed".to_string())
        .or_insert(json!(false));
    value.entry("dyn".to_string()).or_insert(json!(0));
    value.entry("conf".to_string()).or_insert(json!(1));
    let deck = serde_json::to_vec(&Value::Object(value))
        .map_err(|e| format!("encode deck {name}: {e}"))?;
    let _ = col
        .add_or_update_deck_legacy(anki_proto::decks::AddOrUpdateDeckLegacyRequest {
            deck,
            preserve_usn_and_mtime: true,
        })
        .map_err(|e| format!("apply deck {name}: {e:?}"))?;
    Ok(created)
}

fn v2_manifest_for_compare(manifest: &Value) -> Value {
    let mut deck_names = manifest
        .get("decks")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|deck| deck.get("name").and_then(Value::as_str))
        .map(str::to_string)
        .collect::<HashSet<_>>();
    for card in manifest
        .get("cards")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if let Some(name) = card.get("deck_name").and_then(Value::as_str) {
            deck_names.insert(name.to_string());
        }
    }
    let mut deck_names = deck_names.into_iter().collect::<Vec<_>>();
    deck_names.sort_by_key(|name| name.to_lowercase());
    let deck_ids = deck_names
        .iter()
        .enumerate()
        .map(|(index, name)| (name.clone(), index as i64 + 1))
        .collect::<HashMap<_, _>>();

    let mut cards_by_note: HashMap<String, HashMap<String, i64>> = HashMap::new();
    let mut deck_card_counts: HashMap<String, i64> = HashMap::new();
    for card in manifest
        .get("cards")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(guid) = card.get("note_guid").and_then(Value::as_str) else {
            continue;
        };
        let Some(deck) = card.get("deck_name").and_then(Value::as_str) else {
            continue;
        };
        *cards_by_note
            .entry(guid.to_string())
            .or_default()
            .entry(deck.to_string())
            .or_default() += 1;
        *deck_card_counts.entry(deck.to_string()).or_default() += 1;
    }

    let mut deck_note_counts: HashMap<String, i64> = HashMap::new();
    let mut deck_mods: HashMap<String, i64> = HashMap::new();
    let notes = manifest
        .get("notes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .enumerate()
        .map(|(index, note)| {
            let guid = note
                .get("guid")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let modified = note
                .get("modified_at")
                .and_then(Value::as_str)
                .and_then(rfc3339_to_secs)
                .unwrap_or(0);
            let mut memberships = cards_by_note
                .remove(&guid)
                .unwrap_or_default()
                .into_iter()
                .collect::<Vec<_>>();
            memberships.sort_by_key(|(name, _)| name.to_lowercase());
            let mut decks = Vec::with_capacity(memberships.len());
            let mut cards_per_deck = Vec::with_capacity(memberships.len());
            for (name, count) in memberships {
                if let Some(did) = deck_ids.get(&name) {
                    decks.push(*did);
                    cards_per_deck.push(count);
                    *deck_note_counts.entry(name.clone()).or_default() += 1;
                    deck_mods
                        .entry(name)
                        .and_modify(|value| *value = (*value).max(modified))
                        .or_insert(modified);
                }
            }
            json!({
                "guid": guid,
                // v2 has no collection-local nid. A stable truthy placeholder
                // keeps the existing detail controls available; detail lookup
                // itself is GUID-based.
                "nid": index as i64 + 1,
                "mid": note.get("notetype_id").and_then(Value::as_i64).unwrap_or(0),
                "mod": modified,
                "decks": decks,
                "cards_per_deck": cards_per_deck,
                "hash": note.get("checksum").and_then(Value::as_str).unwrap_or(""),
                "preview": guid,
            })
        })
        .collect::<Vec<_>>();

    let raw_decks = manifest
        .get("decks")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|deck| {
            Some((
                deck.get("name")?.as_str()?.to_string(),
                deck.get("checksum")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                deck.get("modified_at")
                    .and_then(Value::as_str)
                    .and_then(rfc3339_to_secs)
                    .unwrap_or(0),
            ))
        })
        .map(|(name, checksum, modified)| (name, (checksum, modified)))
        .collect::<HashMap<_, _>>();
    let decks = deck_names
        .iter()
        .map(|name| {
            let (hash, structural_mod) = raw_decks
                .get(name)
                .cloned()
                .unwrap_or_else(|| (String::new(), 0));
            json!({
                "id": deck_ids.get(name).copied().unwrap_or(0),
                "name": name,
                "cards": deck_card_counts.get(name).copied().unwrap_or(0),
                "notes": deck_note_counts.get(name).copied().unwrap_or(0),
                "mod": deck_mods.get(name).copied().unwrap_or(structural_mod),
                "hash": hash,
            })
        })
        .collect::<Vec<_>>();
    let server_time = manifest
        .get("server_time")
        .and_then(Value::as_str)
        .and_then(rfc3339_to_secs)
        .unwrap_or(0);
    let media_files = manifest
        .get("media")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    json!({
        "ts": server_time,
        "mod": server_time,
        "scm": 0,
        "usn": 0,
        "schema": 2,
        "decks": decks,
        "notes": notes,
        "media": { "usn": 0, "files": media_files },
    })
}

fn ensure_v2_batch_without_conflicts(
    response: &Value,
    resource: &str,
    expected: usize,
) -> Result<(), String> {
    let conflicts = response
        .get("conflicts")
        .and_then(|v| v.get(resource))
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let accepted = response
        .get("accepted")
        .and_then(|v| v.get(resource))
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    if conflicts > 0 {
        return Err(format!(
            "KELMA_CONTENT_CONFIRM:{conflicts} {resource} conflict(s)"
        ));
    }
    if accepted != expected {
        return Err(format!(
            "server accepted {accepted}/{expected} {resource}; keeping local changes pending"
        ));
    }
    Ok(())
}

fn sync_v2_study_day_policy(
    endpoint: &str,
    token: &str,
    previous: Option<Value>,
) -> Result<Option<Value>, String> {
    let Some(mut policy) = optional_v2_json(endpoint, "/v2/study-day-policy", token, previous)?
    else {
        return Ok(None);
    };
    if policy.get("version").and_then(Value::as_i64).unwrap_or(0) == 0 {
        let timezone = std::env::var("TZ").unwrap_or_else(|_| "UTC".to_string());
        let candidate = json!({
            "base_version": 0,
            "timezone_id": timezone,
            "day_start_hour": 4,
            "idempotency_key": format!("forkicards-study-day-{timezone}-4"),
        });
        match v2_json(
            "PUT",
            endpoint,
            "/v2/study-day-policy",
            Some(token),
            Some(candidate),
        ) {
            Ok(saved) => policy = saved,
            Err(error) if error.contains("409 Conflict") => {
                policy = v2_json("GET", endpoint, "/v2/study-day-policy", Some(token), None)?;
            }
            Err(error) => return Err(error),
        }
    }
    Ok(Some(policy))
}

fn optional_v2_json(
    endpoint: &str,
    path: &str,
    token: &str,
    previous: Option<Value>,
) -> Result<Option<Value>, String> {
    match v2_json("GET", endpoint, path, Some(token), None) {
        Ok(value) => Ok(Some(value)),
        Err(error)
            if error.contains("404 Not Found") || error.contains("405 Method Not Allowed") =>
        {
            Ok(previous)
        }
        Err(error) => Err(error),
    }
}

fn v2_json(
    method: &str,
    endpoint: &str,
    path: &str,
    token: Option<&str>,
    body: Option<Value>,
) -> Result<Value, String> {
    let url = format!("{}{}", endpoint.trim_end_matches('/'), path);
    block_on(async {
        let client = web_client();
        let mut req = match method {
            "GET" => client.get(&url),
            "POST" => client.post(&url),
            "PUT" => client.put(&url),
            "DELETE" => client.delete(&url),
            other => return Err(format!("unsupported v2 method {other}")),
        }
        .header("user-agent", forki_client_label());
        if let Some(t) = token {
            req = req.bearer_auth(t);
        }
        if let Some(b) = body {
            req = req.json(&b);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| format!("v2 request {path}: {e}"))?;
        let status = resp.status();
        let text = resp
            .text()
            .await
            .map_err(|e| format!("v2 read {path}: {e}"))?;
        if !status.is_success() {
            return Err(format!("v2 {path} failed ({status}): {text}"));
        }
        if text.trim().is_empty() {
            Ok(Value::Null)
        } else {
            serde_json::from_str(&text).map_err(|e| format!("v2 JSON {path}: {e}: {text}"))
        }
    })
}

/// Canonical structural checksum for a card. Scheduling is deliberately not
/// included because due values are collection-relative.
fn v2_card_checksum(guid: &str, deck_name: &str, ord: i64) -> String {
    v2_checksum_parts(&[json!(guid), json!(deck_name), json!(ord)])
}

/// Parse RFC3339 timestamps (including explicit offsets) without adding a
/// second date/time dependency to the native bridge.
fn rfc3339_to_secs(value: &str) -> Option<i64> {
    if value.len() < 19 {
        return None;
    }
    let year = value.get(0..4)?.parse::<i64>().ok()?;
    let month = value.get(5..7)?.parse::<i64>().ok()?;
    let day = value.get(8..10)?.parse::<i64>().ok()?;
    let hour = value.get(11..13)?.parse::<i64>().ok()?;
    let minute = value.get(14..16)?.parse::<i64>().ok()?;
    let second = value.get(17..19)?.parse::<i64>().ok()?;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let adjusted_year = year - i64::from(month <= 2);
    let era = if adjusted_year >= 0 {
        adjusted_year
    } else {
        adjusted_year - 399
    } / 400;
    let year_of_era = adjusted_year - era * 400;
    let shifted_month = month + if month > 2 { -3 } else { 9 };
    let day_of_year = (153 * shifted_month + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = era * 146097 + day_of_era - 719468;
    let mut secs = days * 86400 + hour * 3600 + minute * 60 + second;

    let timezone = &value[19..];
    let offset_start = timezone.find('+').or_else(|| timezone.find('-'));
    if let Some(index) = offset_start {
        let sign = if timezone.as_bytes().get(index) == Some(&b'-') {
            -1
        } else {
            1
        };
        let offset = &timezone[index + 1..];
        let offset_hour = offset.get(0..2)?.parse::<i64>().ok()?;
        let offset_minute = offset.get(3..5)?.parse::<i64>().ok()?;
        secs -= sign * (offset_hour * 3600 + offset_minute * 60);
    }
    Some(secs.max(0))
}

const V2_MAX_FUTURE_CLOCK_SKEW_SECS: i64 = 5 * 60;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum V2NewestSide {
    Local,
    Server,
}

/// Return the server record's normalized UTC source time. `modified_at` is the
/// trusted time KelmaSync accepted the write; `client_modified_at` is preferred
/// only while it remains plausible relative to that receipt and the manifest's
/// authenticated `server_time`.
fn v2_study_state_modified_at(record: &Value) -> &str {
    record
        .get("study_state_modified_at")
        .and_then(Value::as_str)
        .filter(|value| rfc3339_to_secs(value).is_some())
        .or_else(|| {
            record
                .get("modified_at")
                .and_then(Value::as_str)
                .filter(|value| rfc3339_to_secs(value).is_some())
        })
        .unwrap_or("")
}

fn v2_study_state_modified_secs(record: &Value) -> i64 {
    rfc3339_to_secs(v2_study_state_modified_at(record)).unwrap_or(0)
}

/// Compare a local suspend/unsuspend timestamp with the server's trusted state
/// receipt timestamp. Card content and scheduling timestamps are deliberately
/// not consulted here.
fn v2_study_state_newest_side(
    local_modified: &str,
    server: &Value,
    server_utc_now: Option<i64>,
) -> Option<V2NewestSide> {
    let mut local_time = rfc3339_to_secs(local_modified).unwrap_or(0);
    let server_time = v2_study_state_modified_secs(server);
    let local_is_future = server_utc_now
        .filter(|value| *value > 0)
        .is_some_and(|now| local_time > now.saturating_add(V2_MAX_FUTURE_CLOCK_SKEW_SECS));
    if local_is_future {
        local_time = 0;
        if server_time > 0 {
            return Some(V2NewestSide::Server);
        }
    }
    if local_time <= 0 || server_time <= 0 || local_time == server_time {
        return None;
    }
    Some(if local_time > server_time {
        V2NewestSide::Local
    } else {
        V2NewestSide::Server
    })
}

fn v2_server_modified_secs(record: &Value, server_utc_now: Option<i64>) -> i64 {
    let receipt_time = record
        .get("modified_at")
        .and_then(Value::as_str)
        .and_then(rfc3339_to_secs)
        .unwrap_or(0);
    let mut source_time = record
        .get("client_modified_at")
        .and_then(Value::as_str)
        .and_then(rfc3339_to_secs)
        .filter(|value| *value > 0)
        .unwrap_or(receipt_time);
    let reference_time = server_utc_now
        .filter(|value| *value > 0)
        .or((receipt_time > 0).then_some(receipt_time));

    if let Some(reference_time) = reference_time {
        let ceiling = reference_time.saturating_add(V2_MAX_FUTURE_CLOCK_SKEW_SECS);
        if source_time > ceiling {
            source_time = if receipt_time > 0 && receipt_time <= ceiling {
                receipt_time
            } else {
                0
            };
        }
    }
    source_time
}

/// Compare a local Anki integer `mod` timestamp with a server resource using
/// KelmaSync's UTC clock. If the local clock is implausibly in the future, a
/// valid upstream copy wins instead of being blocked or overwritten forever.
fn v2_newest_side(
    local_modified: &str,
    server: &Value,
    server_utc_now: Option<i64>,
) -> Option<V2NewestSide> {
    let mut local_time = rfc3339_to_secs(local_modified).unwrap_or(0);
    let server_time = v2_server_modified_secs(server, server_utc_now);
    let local_is_future = server_utc_now
        .filter(|value| *value > 0)
        .is_some_and(|now| local_time > now.saturating_add(V2_MAX_FUTURE_CLOCK_SKEW_SECS));
    if local_is_future {
        local_time = 0;
        if server_time > 0 {
            return Some(V2NewestSide::Server);
        }
    }
    if local_time <= 0 || server_time <= 0 || local_time == server_time {
        return None;
    }
    Some(if local_time > server_time {
        V2NewestSide::Local
    } else {
        V2NewestSide::Server
    })
}

/// Format a unix-seconds timestamp as an RFC3339 UTC string, matching the
/// `client_modified_at` shape the v2 server parses (`time.Time` JSON).
fn anki_card_created_at(card_id: i64) -> Option<String> {
    const EARLIEST_ANKI_CARD_MILLIS: i64 = 946_684_800_000;
    let latest = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .ok()?
        .as_millis()
        .min(i64::MAX as u128) as i64
        + 5 * 60 * 1000;
    if !(EARLIEST_ANKI_CARD_MILLIS..=latest).contains(&card_id) {
        return None;
    }
    let seconds = card_id / 1000;
    let millis = card_id.rem_euclid(1000);
    let base = rfc3339_from_secs(seconds);
    Some(format!("{}.{millis:03}Z", base.trim_end_matches('Z')))
}

fn rfc3339_from_secs(secs: i64) -> String {
    use std::time::{Duration, UNIX_EPOCH};
    // Minimal RFC3339 formatter without pulling in chrono at this layer.
    let secs = secs.max(0) as u64;
    let days = secs / 86400;
    let rem = secs % 86400;
    let (hh, mm, ss) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    // Civil-from-days (Howard Hinnant's algorithm), epoch 1970-01-01.
    let z = days as i64 + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    let _ = UNIX_EPOCH + Duration::from_secs(secs);
    format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}Z")
}

fn referenced_v2_media(col: &mut Collection) -> Result<HashSet<String>, String> {
    let db = col.storage.db();
    let image = regex::Regex::new(r#"(?i)<img\b[^>]*\bsrc=["']([^"']+)["']"#)
        .map_err(|e| format!("image media regex: {e}"))?;
    let sound =
        regex::Regex::new(r"\[sound:([^\]]+)\]").map_err(|e| format!("sound media regex: {e}"))?;
    let mut statement = db
        .prepare("SELECT flds FROM notes")
        .map_err(|e| format!("prepare media note scan: {e}"))?;
    let rows = statement
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|e| format!("scan media notes: {e}"))?;
    let mut names = HashSet::new();
    for fields in rows.filter_map(Result::ok) {
        for captures in image
            .captures_iter(&fields)
            .chain(sound.captures_iter(&fields))
        {
            let name = captures
                .get(1)
                .map(|m| m.as_str().trim().replace("%20", " "))
                .unwrap_or_default();
            if safe_media_name(&name)
                && !name.starts_with("http://")
                && !name.starts_with("https://")
                && !name.starts_with("data:")
            {
                names.insert(name);
            }
        }
    }
    Ok(names)
}

#[derive(Clone)]
struct V2MediaManifestEntry {
    modified_at: String,
    size_bytes: Option<u64>,
}

fn v2_media_manifest(
    manifest: &Value,
    refs: &HashSet<String>,
) -> HashMap<String, V2MediaManifestEntry> {
    manifest
        .get("media")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let name = entry.get("filename")?.as_str()?;
            if !refs.contains(name) || !safe_media_name(name) {
                return None;
            }
            Some((
                name.to_string(),
                V2MediaManifestEntry {
                    modified_at: entry
                        .get("modified_at")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    size_bytes: entry.get("size_bytes").and_then(Value::as_u64),
                },
            ))
        })
        .collect()
}

/// Install one downloaded v2 media file without wedging on case aliases.
///
/// Anki collections can contain both `Name.mp3` and `name.mp3`, while iOS uses
/// a case-insensitive filesystem. Concurrent downloads then resolve to the same
/// target (and even the same temporary path), and rename returns EEXIST. Keep
/// network requests concurrent, but serialize the short disk installation and
/// replace an existing case alias when necessary.
fn install_v2_media_file(media_folder: &str, filename: &str, bytes: &[u8]) -> Result<(), String> {
    crate::media_download::install_media_bytes(media_folder, filename, bytes)
}

fn v2_media_upload_candidates(
    root: &Path,
    refs: &HashSet<String>,
    server_media: &HashMap<String, V2MediaManifestEntry>,
    retained_server_media: &HashSet<String>,
) -> Vec<String> {
    refs.iter()
        .filter(|name| {
            !server_media.contains_key(*name)
                && !retained_server_media.contains(*name)
                && root.join(name).is_file()
        })
        .cloned()
        .collect()
}

fn v2_sync_media_downloads(
    endpoint: &str,
    token: &str,
    collection_path: &str,
    media_folder: &str,
    refs: HashSet<String>,
    progress: Option<Arc<Mutex<V2MediaProgress>>>,
) -> Result<usize, String> {
    std::fs::create_dir_all(media_folder).map_err(|e| format!("create media dir: {e}"))?;
    let mut state = load_v2_sync_state(collection_path);
    let mut manifest = v2_json("GET", endpoint, "/v2/sync/manifest", Some(token), None)?;
    let mut server_media = v2_media_manifest(&manifest, &refs);
    let root = std::path::Path::new(media_folder);
    // Match Kelma Review's media-outbox semantics: a server-side absence is
    // not, by itself, upload intent. Only infer a local addition when the file
    // was never part of the retained server-media baseline. In particular, a
    // downloaded file must not be re-uploaded if its remote metadata is later
    // removed or temporarily absent.
    let uploads = v2_media_upload_candidates(root, &refs, &server_media, &state.media);

    let endpoint_owned = endpoint.trim_end_matches('/').to_string();
    let token_owned = token.to_string();
    let media_folder_owned = media_folder.to_string();
    let upload_progress = progress.clone();
    let uploaded_names = block_on(async move {
        let client = web_client();
        let mut names = uploads.into_iter();
        let mut tasks = tokio::task::JoinSet::new();
        let spawn_upload = |tasks: &mut tokio::task::JoinSet<Result<String, String>>,
                            filename: String| {
            let client = client.clone();
            let endpoint = endpoint_owned.clone();
            let token = token_owned.clone();
            let media_folder = media_folder_owned.clone();
            tasks.spawn(async move {
                let bytes = std::fs::read(std::path::Path::new(&media_folder).join(&filename))
                    .map_err(|_| "unable to read media for upload".to_string())?;
                let path = format!("/v2/media/{}", urlencode(&filename));
                let mut last_error = String::new();
                for attempt in 0..3 {
                    match client
                        .put(format!("{endpoint}{path}"))
                        .bearer_auth(&token)
                        .header("content-type", "application/octet-stream")
                        .header("user-agent", forki_client_label())
                        .body(bytes.clone())
                        .send()
                        .await
                    {
                        Ok(response) if response.status().is_success() => return Ok(filename),
                        Ok(response) => {
                            last_error = if matches!(
                                response.status(),
                                reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN
                            ) {
                                "KelmaSync media authentication failed".to_string()
                            } else {
                                "KelmaSync media upload failed".to_string()
                            };
                        }
                        Err(_) => {
                            last_error = "KelmaSync media upload transport failed".to_string()
                        }
                    }
                    if attempt < 2 {
                        tokio::time::sleep(std::time::Duration::from_millis(500 * (attempt + 1)))
                            .await;
                    }
                }
                Err(last_error)
            });
        };
        for filename in names.by_ref().take(50) {
            spawn_upload(&mut tasks, filename);
        }
        let mut uploaded = Vec::new();
        while let Some(joined) = tasks.join_next().await {
            uploaded.push(joined.map_err(|e| format!("media upload task failed: {e}"))??);
            if let Some(cell) = &upload_progress {
                if let Ok(mut p) = cell.lock() {
                    p.uploaded_files = uploaded.len();
                }
            }
            if let Some(filename) = names.next() {
                spawn_upload(&mut tasks, filename);
            }
        }
        Ok::<_, String>(uploaded)
    })?;

    // Upload responses do not include modified_at. Refresh once so the local
    // media baseline records the exact server version.
    if !uploaded_names.is_empty() {
        manifest = v2_json("GET", endpoint, "/v2/sync/manifest", Some(token), None)?;
        server_media = v2_media_manifest(&manifest, &refs);
    }
    let uploaded_names = uploaded_names.into_iter().collect::<HashSet<_>>();
    let mut checked = 0usize;
    let mut downloads = Vec::new();
    for name in &refs {
        let Some(server_entry) = server_media.get(name) else {
            checked += 1; // referenced but absent both locally/server-side
            continue;
        };
        let path = root.join(name);
        if uploaded_names.contains(name) {
            state
                .downloaded_media
                .insert(name.clone(), server_entry.modified_at.clone());
            checked += 1;
        } else if path.is_file()
            && state.downloaded_media.get(name) == Some(&server_entry.modified_at)
        {
            checked += 1;
        } else {
            // An existing file with no durable baseline is not assumed to be
            // the current server object. It must be size-verified by a planned
            // or prepared download before acquiring a baseline.
            downloads.push(crate::media_download::RequiredMedia {
                filename: name.clone(),
                modified_at: server_entry.modified_at.clone(),
                size_bytes: server_entry.size_bytes,
            });
        }
    }
    if let Some(cell) = &progress {
        if let Ok(mut p) = cell.lock() {
            p.checked = checked;
        }
    }

    state.media = server_media.keys().cloned().collect();
    state
        .downloaded_media
        .retain(|name, _| server_media.contains_key(name));

    let outcome = block_on(crate::media_download::download_required_media(
        web_client(),
        endpoint,
        token,
        collection_path,
        media_folder,
        downloads,
        progress,
        |completed| {
            for entry in completed {
                state
                    .downloaded_media
                    .insert(entry.filename.clone(), entry.modified_at.clone());
            }
            save_existing_v2_sync_state(collection_path, &state)?;
            crate::media_download::clear_staging_entries(collection_path, completed);
            Ok(())
        },
    ))?;
    for missing in outcome.missing {
        state.downloaded_media.remove(&missing);
    }
    save_existing_v2_sync_state(collection_path, &state)?;
    Ok(outcome.downloaded)
}

fn deck_id_by_name(col: &mut Collection, name: &str) -> Result<Option<DeckId>, String> {
    let names = col
        .get_all_deck_names(false)
        .map_err(|e| format!("deck names: {e:?}"))?;
    Ok(names.into_iter().find(|(_, n)| n == name).map(|(id, _)| id))
}

fn ensure_deck(col: &mut Collection, name: &str) -> Result<bool, String> {
    if deck_id_by_name(col, name)?.is_some() {
        return Ok(false);
    }
    let mut deck = Deck::new_normal();
    deck.name = NativeDeckName::from_human_name(name);
    col.add_or_update_deck(&mut deck)
        .map_err(|e| format!("create deck {name}: {e:?}"))?;
    Ok(true)
}

fn build_collection(
    collection_path: &str,
    media_folder_path: &str,
    media_db_path: &str,
) -> Result<Collection, String> {
    CollectionBuilder::new(collection_path)
        .set_media_paths(media_folder_path, media_db_path)
        .build()
        .map_err(|e| format!("{e:?}"))
}

fn sync_auth_path(collection_path: &str) -> String {
    format!("{collection_path}.forkicards-sync-auth.json")
}

fn sync_profile_identity_path(collection_path: &str) -> String {
    format!("{collection_path}.forkicards-sync-profile.json")
}

fn sync_profile_registry_path(collection_path: &str) -> String {
    format!("{collection_path}.forkicards-sync-profiles.json")
}

fn save_json_sidecar(path: &str, value: &Value, label: &str) -> Result<(), String> {
    let temporary = format!("{path}.tmp");
    let bytes = serde_json::to_vec(value).map_err(|e| format!("encode {label}: {e}"))?;
    std::fs::write(&temporary, bytes).map_err(|e| format!("write {label}: {e}"))?;
    std::fs::rename(&temporary, path).map_err(|e| format!("install {label}: {e}"))
}

fn save_sync_auth_file(collection_path: &str, value: &Value) -> Result<(), String> {
    save_json_sidecar(&sync_auth_path(collection_path), value, "sync credentials")
}

fn sync_protocol(request: &Value) -> &'static str {
    if request.get("protocol").and_then(Value::as_str) == Some("ankiweb") {
        "ankiweb"
    } else {
        "kelma"
    }
}

fn sync_auth_from(request: &Value) -> Result<SyncAuth, String> {
    let hkey = str_field(request, "hkey")?;
    let endpoint = str_field(request, "endpoint")?;
    let endpoint = url::Url::parse(&endpoint).map_err(|e| format!("invalid endpoint: {e}"))?;
    Ok(SyncAuth {
        hkey,
        endpoint: Some(endpoint),
        // Generous per-request timeout so a large full-download or a big media
        // batch over a slow connection isn't killed mid-transfer. rslib applies
        // this to its sync HTTP requests; None would fall back to a shorter
        // default that a first-time full sync can exceed.
        io_timeout_secs: Some(600),
    })
}

fn rating_from_u64(value: u64) -> Result<Rating, String> {
    match value {
        0 => Ok(Rating::Again),
        1 => Ok(Rating::Hard),
        2 => Ok(Rating::Good),
        3 => Ok(Rating::Easy),
        other => Err(format!("invalid rating {other}")),
    }
}

/// Anki-compatible sync header for the Anki-native inspect/write endpoints.
/// Percent-encode a query/path value (Anki GUIDs contain URL-unsafe base91
/// chars). Encodes everything that isn't an unreserved char.
pub(crate) fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 3);
    for b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Generate a unique base91 GUID, matching rslib's note-guid alphabet.
fn gen_guid() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let c = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let n = nanos ^ (c.wrapping_mul(0x9E37_79B9_7F4A_7C15));
    anki::notes::to_base_n(
        n,
        b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ\
0123456789!#$%&()*+,-./:;<=>?@[]^_`{|}~",
    )
}

fn note_preview(flds: &str) -> String {
    let first = flds.split('\u{1f}').next().unwrap_or("");
    let mut plain = String::new();
    let mut in_tag = false;
    for ch in first.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => plain.push(ch),
            _ => {}
        }
    }
    let decoded = plain
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'");
    let collapsed = decoded.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() > 120 {
        let mut out = collapsed.chars().take(120).collect::<String>();
        out.push('…');
        out
    } else {
        collapsed
    }
}

/// Read `media.db`'s `meta` row (last_usn + total_nonempty_files) for the local
/// manifest. Returns zeros if the file doesn't exist or isn't a valid media db.
fn media_manifest_from_path(media_db_path: &str) -> Value {
    use rusqlite::OpenFlags;
    if media_db_path.is_empty() {
        return json!({ "usn": 0, "files": 0 });
    }
    let path = std::path::Path::new(media_db_path);
    if !path.exists() {
        return json!({ "usn": 0, "files": 0 });
    }
    let conn = match rusqlite::Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) {
        Ok(c) => c,
        Err(_) => return json!({ "usn": 0, "files": 0 }),
    };
    let row: Option<(i64, i64)> = conn
        .query_row("SELECT last_usn, total_nonempty_files FROM meta", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .ok();
    match row {
        Some((usn, files)) => json!({ "usn": usn, "files": files }),
        None => json!({ "usn": 0, "files": 0 }),
    }
}

fn deck_node_to_json(node: &anki_proto::decks::DeckTreeNode) -> Value {
    json!({
        "deckId": node.deck_id,
        "name": node.name,
        "level": node.level,
        "collapsed": node.collapsed,
        "filtered": node.filtered,
        "newCount": node.new_count,
        "learnCount": node.learn_count,
        "reviewCount": node.review_count,
        "children": node.children.iter().map(deck_node_to_json).collect::<Vec<_>>(),
    })
}

/// Locate a deck (by id) inside a `deck_tree()` result, recursing into
/// children. The tree's synthetic root carries deck id 0, so the deck of
/// interest is always one of its descendants.
fn find_deck_node<'a>(node: &'a DeckTreeNode, deck_id: DeckId) -> Option<&'a DeckTreeNode> {
    if node.deck_id == deck_id.0 {
        return Some(node);
    }
    for child in &node.children {
        if let Some(found) = find_deck_node(child, deck_id) {
            return Some(found);
        }
    }
    None
}

fn str_field(value: &Value, key: &str) -> Result<String, String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| format!("missing string field '{key}'"))
}

fn i64_field(value: &Value, key: &str) -> Result<i64, String> {
    value
        .get(key)
        .and_then(Value::as_i64)
        .ok_or_else(|| format!("missing integer field '{key}'"))
}

fn u64_field(value: &Value, key: &str) -> Result<u64, String> {
    value
        .get(key)
        .and_then(Value::as_u64)
        .ok_or_else(|| format!("missing unsigned field '{key}'"))
}

// `Usn` is referenced so the platform layer can extend full-sync to honor a
// server-provided usn later without another API change.
#[allow(dead_code)]
fn _usn(value: i32) -> Usn {
    Usn(value)
}

// --- Statistics serialization (GraphsResponse -> JSON) -----------------------
// Serialize the full rslib graph payload for `deck_stats`. Maps become JSON
// objects with stringified integer keys; the RN layer sorts them into series.

fn graphs_to_json(deck_name: &str, days: u32, g: &anki_proto::stats::GraphsResponse) -> Value {
    use anki_proto::stats::graphs_response as gr;

    fn imap_i32(m: &std::collections::HashMap<i32, u32>) -> Value {
        let mut o = serde_json::Map::new();
        for (k, v) in m {
            o.insert(k.to_string(), json!(v));
        }
        Value::Object(o)
    }
    fn imap_u32(m: &std::collections::HashMap<u32, u32>) -> Value {
        let mut o = serde_json::Map::new();
        for (k, v) in m {
            o.insert(k.to_string(), json!(v));
        }
        Value::Object(o)
    }
    fn today(t: &gr::Today) -> Value {
        json!({
            "answerCount": t.answer_count,
            "answerMillis": t.answer_millis,
            "correctCount": t.correct_count,
            "matureCorrect": t.mature_correct,
            "matureCount": t.mature_count,
            "learnCount": t.learn_count,
            "reviewCount": t.review_count,
            "relearnCount": t.relearn_count,
            "earlyReviewCount": t.early_review_count,
        })
    }
    fn counts(c: &gr::card_counts::Counts) -> Value {
        json!({
            "new": c.new_cards, "learn": c.learn, "relearn": c.relearn,
            "young": c.young, "mature": c.mature,
            "suspended": c.suspended, "buried": c.buried,
        })
    }
    fn reviews_map(
        m: &std::collections::HashMap<i32, gr::review_counts_and_times::Reviews>,
    ) -> Value {
        let mut o = serde_json::Map::new();
        for (k, r) in m {
            o.insert(
                k.to_string(),
                json!({"learn": r.learn, "relearn": r.relearn, "young": r.young, "mature": r.mature, "filtered": r.filtered}),
            );
        }
        Value::Object(o)
    }
    fn hours(v: &[gr::hours::Hour]) -> Value {
        Value::Array(
            v.iter()
                .map(|h| json!({"total": h.total, "correct": h.correct}))
                .collect(),
        )
    }
    fn buttons(b: &gr::buttons::ButtonCounts) -> Value {
        json!({"learning": b.learning, "young": b.young, "mature": b.mature})
    }
    fn tr(t: &gr::true_retention_stats::TrueRetention) -> Value {
        json!({
            "youngPassed": t.young_passed, "youngFailed": t.young_failed,
            "maturePassed": t.mature_passed, "matureFailed": t.mature_failed,
        })
    }

    let mut out = serde_json::Map::new();
    out.insert("deckName".into(), json!(deck_name));
    out.insert("days".into(), json!(days));
    out.insert("fsrs".into(), json!(g.fsrs));
    out.insert("rolloverHour".into(), json!(g.rollover_hour));

    if let Some(t) = &g.today {
        out.insert("today".into(), today(t));
    }
    if let Some(cc) = &g.card_counts {
        out.insert(
            "cardCounts".into(),
            json!({
                "includingInactive": cc.including_inactive.as_ref().map(counts),
                "excludingInactive": cc.excluding_inactive.as_ref().map(counts),
            }),
        );
    }
    if let Some(fd) = &g.future_due {
        out.insert(
            "futureDue".into(),
            json!({
                "futureDue": imap_i32(&fd.future_due),
                "haveBacklog": fd.have_backlog,
                "dailyLoad": fd.daily_load,
            }),
        );
    }
    if let Some(a) = &g.added {
        out.insert("added".into(), json!({ "added": imap_i32(&a.added) }));
    }
    if let Some(i) = &g.intervals {
        out.insert(
            "intervals".into(),
            json!({ "intervals": imap_u32(&i.intervals) }),
        );
    }
    if let Some(s) = &g.stability {
        out.insert(
            "stability".into(),
            json!({ "intervals": imap_u32(&s.intervals) }),
        );
    }
    if let Some(e) = &g.eases {
        out.insert(
            "eases".into(),
            json!({ "eases": imap_u32(&e.eases), "average": e.average }),
        );
    }
    if let Some(d) = &g.difficulty {
        out.insert(
            "difficulty".into(),
            json!({ "eases": imap_u32(&d.eases), "average": d.average }),
        );
    }
    if let Some(r) = &g.retrievability {
        out.insert(
            "retrievability".into(),
            json!({
                "retrievability": imap_u32(&r.retrievability),
                "average": r.average, "sumByCard": r.sum_by_card, "sumByNote": r.sum_by_note,
            }),
        );
    }
    if let Some(rv) = &g.reviews {
        out.insert(
            "reviews".into(),
            json!({ "count": reviews_map(&rv.count), "time": reviews_map(&rv.time) }),
        );
    }
    if let Some(h) = &g.hours {
        out.insert(
            "hours".into(),
            json!({
                "oneMonth": hours(&h.one_month), "threeMonths": hours(&h.three_months),
                "oneYear": hours(&h.one_year), "allTime": hours(&h.all_time),
            }),
        );
    }
    if let Some(b) = &g.buttons {
        out.insert(
            "buttons".into(),
            json!({
                "oneMonth": b.one_month.as_ref().map(buttons),
                "threeMonths": b.three_months.as_ref().map(buttons),
                "oneYear": b.one_year.as_ref().map(buttons),
                "allTime": b.all_time.as_ref().map(buttons),
            }),
        );
    }
    if let Some(t) = &g.true_retention {
        out.insert(
            "trueRetention".into(),
            json!({
                "today": t.today.as_ref().map(tr), "yesterday": t.yesterday.as_ref().map(tr),
                "week": t.week.as_ref().map(tr), "month": t.month.as_ref().map(tr),
                "year": t.year.as_ref().map(tr), "allTime": t.all_time.as_ref().map(tr),
            }),
        );
    }

    Value::Object(out)
}

#[cfg(test)]
mod v2_tests {
    use super::*;

    #[test]
    fn note_checksum_matches_canonical_hasher() {
        assert_eq!(
            v2_note_checksum(&["a".to_string(), "b".to_string()], &["x".to_string()]),
            "a148b9a3db29df2e6dd510b634c61765701e2c0795bb900e9ab07b035988c16f"
        );
    }

    #[test]
    fn review_checksum_matches_python_and_server() {
        assert_eq!(
            v2_review_checksum("g1", 0, 3, 10, 1, 2500, 4000, 1),
            "46a3a58da871440db7ede339f4ccaf508f5283d5060e20a705c1c3b889d7a17a"
        );
    }

    #[test]
    fn daily_study_snapshots_merge_monotonically() {
        let server = vec![json!({
            "day": 20653, "deck_name": "Deck", "new_studied": 20,
            "review_studied": 10, "learning_studied": 0,
            "milliseconds_studied": 1000,
        })];
        let local = vec![json!({
            "day": 20653, "deck_name": "Deck", "new_studied": 5,
            "review_studied": 62, "learning_studied": 0,
            "milliseconds_studied": 500,
        })];
        let merged = merged_v2_study_days(&server, &local);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0]["new_studied"], 20);
        assert_eq!(merged[0]["review_studied"], 62);
        assert_eq!(merged[0]["milliseconds_studied"], 1000);
    }

    #[test]
    fn rfc3339_round_trip() {
        for seconds in [0, 1, 1_720_656_789, 1_783_820_000] {
            let encoded = rfc3339_from_secs(seconds);
            assert_eq!(rfc3339_to_secs(&encoded), Some(seconds));
        }
        assert_eq!(
            rfc3339_to_secs("2026-07-12T01:02:03.123456Z"),
            rfc3339_to_secs("2026-07-12T01:02:03Z")
        );
        assert_eq!(
            rfc3339_to_secs("2026-07-11T21:02:03-04:00"),
            rfc3339_to_secs("2026-07-12T01:02:03Z")
        );
    }

    #[test]
    fn manifest_utc_clock_rejects_future_local_winner() {
        let utc_now = rfc3339_to_secs("2026-07-15T00:00:00Z").unwrap();
        let server = json!({
            "client_modified_at": "2026-07-14T23:59:00Z",
            "modified_at": "2026-07-14T23:59:30Z",
        });
        assert_eq!(
            v2_newest_side("2026-07-15T04:00:00Z", &server, Some(utc_now)),
            Some(V2NewestSide::Server)
        );
        assert_eq!(
            v2_newest_side("2026-07-14T23:58:00Z", &server, Some(utc_now)),
            Some(V2NewestSide::Server)
        );
        assert_eq!(
            v2_newest_side("2026-07-15T00:00:00Z", &server, Some(utc_now)),
            Some(V2NewestSide::Local)
        );
    }

    #[test]
    fn future_server_source_falls_back_to_utc_receipt_time() {
        let utc_now = rfc3339_to_secs("2026-07-15T00:00:00Z").unwrap();
        let server = json!({
            "client_modified_at": "2026-07-16T00:00:00Z",
            "modified_at": "2026-07-14T23:59:30Z",
        });
        assert_eq!(
            v2_server_modified_secs(&server, Some(utc_now)),
            rfc3339_to_secs("2026-07-14T23:59:30Z").unwrap()
        );
    }

    #[test]
    fn adapts_v2_manifest_for_visible_comparison() {
        let adapted = v2_manifest_for_compare(&json!({
            "server_time": "2026-07-13T01:02:03Z",
            "decks": [{
                "name": "German", "checksum": "deck-checksum",
                "modified_at": "2026-07-13T01:00:00Z"
            }],
            "notes": [{
                "guid": "guid-1", "notetype_id": 42, "checksum": "note-checksum",
                "modified_at": "2026-07-13T01:01:00Z"
            }],
            "cards": [{
                "card_id": 99, "note_guid": "guid-1", "deck_name": "German", "ord": 0,
                "modified_at": "2026-07-13T01:01:00Z"
            }],
            "media": [{"filename": "sound.mp3", "modified_at": "2026-07-13T01:00:00Z"}]
        }));
        assert_eq!(adapted["decks"][0]["name"], "German");
        assert_eq!(adapted["decks"][0]["cards"], 1);
        assert_eq!(adapted["decks"][0]["notes"], 1);
        assert_eq!(adapted["notes"][0]["hash"], "note-checksum");
        assert_eq!(adapted["notes"][0]["cards_per_deck"][0], 1);
        assert_eq!(adapted["media"]["files"], 1);
    }

    #[test]
    fn normalizes_volatile_metadata() {
        let deck = normalize_v2_deck_config(&json!({
            "id": 123, "name": "Test", "mod": 456, "usn": -1,
            "newToday": [1, 2], "dyn": 0, "conf": 1
        }));
        assert_eq!(deck, json!({ "dyn": 0, "conf": 1 }));
        let notetype = normalize_v2_notetype_definition(&json!({
            "id": 123, "mod": 456, "usn": -1, "name": "Basic",
            "flds": [{"name": "Front", "id": 99}],
            "tmpls": [{"name": "Card 1", "id": 100}]
        }));
        assert_eq!(
            notetype,
            json!({
                "name": "Basic",
                "flds": [{"name": "Front"}],
                "tmpls": [{"name": "Card 1"}]
            })
        );
    }

    #[test]
    fn pulled_notetype_defaults_missing_field_editor_properties() {
        let root = std::env::temp_dir().join(format!(
            "forkicards-notetype-defaults-{}-{}",
            std::process::id(),
            TimestampMillis::now().0
        ));
        let session = test_session(&root, "profile");
        session
            .with_col_result(|col| {
                let ntid = col
                    .get_notetype_names()
                    .map_err(|error| format!("list notetypes: {error:?}"))?
                    .entries
                    .first()
                    .map(|entry| entry.id)
                    .ok_or_else(|| "missing stock notetype".to_string())?;
                let raw = col
                    .get_notetype_legacy(anki_proto::notetypes::NotetypeId { ntid })
                    .map_err(|error| format!("export notetype: {error:?}"))?;
                let mut definition: Value =
                    serde_json::from_slice(&raw.json).map_err(|error| error.to_string())?;
                definition
                    .as_object_mut()
                    .ok_or_else(|| "notetype is not an object".to_string())?
                    .remove("type");
                for field in definition
                    .get_mut("flds")
                    .and_then(Value::as_array_mut)
                    .into_iter()
                    .flatten()
                {
                    if let Some(field) = field.as_object_mut() {
                        field.remove("sticky");
                        field.remove("rtl");
                        field.remove("font");
                        field.remove("size");
                    }
                }

                complete_v2_notetype_defaults(&mut definition);
                assert_eq!(definition["type"], 0);
                for field in definition["flds"].as_array().into_iter().flatten() {
                    assert_eq!(field["sticky"], false);
                    assert_eq!(field["rtl"], false);
                    assert_eq!(field["font"], "Arial");
                    assert_eq!(field["size"], 20);
                }
                let json = serde_json::to_vec(&definition).map_err(|error| error.to_string())?;
                let _ = col
                    .add_or_update_notetype(anki_proto::notetypes::AddOrUpdateNotetypeRequest {
                        json,
                        skip_checks: true,
                        preserve_usn_and_mtime: true,
                    })
                    .map_err(|error| format!("apply compatible notetype: {error:?}"))?;
                Ok(())
            })
            .unwrap();
        drop(session);
        let _ = std::fs::remove_dir_all(root);
    }

    fn test_session(root: &std::path::Path, name: &str) -> Box<AnkiSession> {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        AnkiSession::open(&json!({
            "collectionPath": dir.join("collection.anki2").to_string_lossy(),
            "mediaFolderPath": dir.join("collection.media").to_string_lossy(),
            "mediaDbPath": dir.join("collection.media.db2").to_string_lossy(),
            "timeZone": "UTC",
        }))
        .unwrap()
    }

    fn add_test_card(session: &AnkiSession) -> i64 {
        let ntid = session.notetypes().unwrap()["notetypes"][0]["id"]
            .as_i64()
            .unwrap();
        let nid = session
            .add_note(&json!({
                "notetypeId": ntid,
                "deckId": 1,
                "fields": ["front", "back"],
                "tags": []
            }))
            .unwrap()["noteId"]
            .as_i64()
            .unwrap();
        session
            .with_col_result(|col| {
                col.storage
                    .db()
                    .query_row("SELECT id FROM cards WHERE nid=?", [nid], |row| row.get(0))
                    .map_err(|e| e.to_string())
            })
            .unwrap()
    }

    #[test]
    fn sync_protocol_defaults_to_kelma_and_accepts_ankiweb() {
        assert_eq!(sync_protocol(&json!({})), "kelma");
        assert_eq!(sync_protocol(&json!({ "protocol": "kelma" })), "kelma");
        assert_eq!(sync_protocol(&json!({ "protocol": "ankiweb" })), "ankiweb");
        assert_eq!(sync_protocol(&json!({ "protocol": "unknown" })), "kelma");
    }

    #[test]
    fn sync_credentials_stay_out_of_anki_collection_config() {
        let root = std::env::temp_dir().join(format!(
            "forkicards-sync-auth-{}-{}",
            std::process::id(),
            TimestampMillis::now().0
        ));
        let session = test_session(&root, "collection");
        let auth = json!({
            "hkey": "host-key",
            "endpoint": "https://anki.example.test/",
            "protocol": "ankiweb",
        });
        session.set_sync_auth(&auth).unwrap();
        session
            .set_sync_profile_identity(&json!({ "serverKey": "ankiweb:https://anki.example.test" }))
            .unwrap();
        session
            .set_sync_profile_registry(&json!({
                "ankiweb:https://anki.example.test": "default",
                "kelma:https://sync.example.test": "sync-1234567890abcdef"
            }))
            .unwrap();
        assert_eq!(session.get_sync_auth().unwrap(), auth);
        session.clear_sync_auth().unwrap();
        assert_eq!(session.get_sync_auth().unwrap(), Value::Null);
        assert_eq!(
            session.get_sync_profile_identity().unwrap(),
            json!({ "serverKey": "ankiweb:https://anki.example.test" })
        );
        assert_eq!(
            session.get_sync_profile_registry().unwrap(),
            json!({
                "ankiweb:https://anki.example.test": "default",
                "kelma:https://sync.example.test": "sync-1234567890abcdef"
            })
        );
        let config_rows: i64 = session
            .with_col_result(|col| {
                col.storage
                    .db()
                    .query_row(
                        "SELECT count(*) FROM config WHERE key='kelmaSyncAuth'",
                        [],
                        |row| row.get(0),
                    )
                    .map_err(|e| e.to_string())
            })
            .unwrap();
        assert_eq!(config_rows, 0);
        drop(session);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn anki_queue_maps_only_durable_suspension() {
        assert_eq!(local_card_study_state(-1), "suspended");
        assert_eq!(local_card_study_state(-2), "active");
        assert_eq!(local_card_study_state(-3), "active");
        assert_eq!(local_card_study_state(2), "active");
        assert_eq!(
            v2_card_study_state(&json!({"study_state": "invalid"})),
            "active"
        );
    }

    #[test]
    fn incremental_v2_preflight_detects_server_and_local_work() {
        assert!(!v2_manifest_contains_changes(&json!({
            "server_time": "2026-07-14T12:00:00Z",
            "notes": [], "cards": [], "reviews": [], "study_days": [],
            "notetypes": [], "decks": [], "media": [], "tombstones": []
        })));
        assert!(v2_manifest_contains_changes(&json!({
            "server_time": "2026-07-14T12:00:00Z",
            "cards": [{"card_id": 1}]
        })));

        let root = std::env::temp_dir().join(format!(
            "forki-incremental-preflight-{}-{}",
            std::process::id(),
            TimestampMillis::now().0
        ));
        let session = test_session(&root, "collection");
        session
            .with_col_result(|col| {
                assert!(!v2_has_local_sync_work(col)?);
                Ok(())
            })
            .unwrap();
        add_test_card(&session);
        session
            .with_col_result(|col| {
                assert!(v2_has_local_sync_work(col)?);
                Ok(())
            })
            .unwrap();
        drop(session);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn card_study_states_persist_and_reload() {
        let root = std::env::temp_dir().join(format!(
            "forki-state-file-{}-{}",
            std::process::id(),
            TimestampMillis::now().0
        ));
        std::fs::create_dir_all(&root).unwrap();
        let collection_path = root.join("collection.anki2");
        let manifest = json!({
            "server_time": "2026-07-14T12:01:00Z",
            "cards": [{
                "card_id": 7,
                "note_guid": "guid-1",
                "ord": 0,
                "study_state": "suspended",
                "study_state_modified_at": "2026-07-14T11:00:00Z",
                "due_date_override_ms": 1784678400000_i64,
                "due_date_override_modified_at": "2026-07-14T11:30:00Z",
                "modified_at": "2026-07-14T12:00:00Z"
            }],
            "media": [{"filename": "new-server.mp3"}]
        });
        let pending = V2SyncState {
            media: HashSet::from(["confirmed-download.mp3".to_string()]),
            scheduler_profile: Some(json!({"profile": {"version": 3}})),
            study_day_policy: Some(json!({
                "version": 2, "timezone_id": "America/New_York", "day_start_hour": 4
            })),
            ..V2SyncState::default()
        };
        save_v2_sync_state(collection_path.to_str().unwrap(), &manifest, &pending).unwrap();

        let loaded = load_v2_sync_state(collection_path.to_str().unwrap());
        assert!(loaded.initialized);
        assert_eq!(loaded.server_time.as_deref(), Some("2026-07-14T12:01:00Z"));
        assert_eq!(
            loaded.study_states.get("guid-1:0"),
            Some(&("suspended".to_string(), "2026-07-14T11:00:00Z".to_string()))
        );
        assert_eq!(
            loaded.schedule_resets.get("guid-1:0"),
            Some(&(0, "2026-07-14T12:00:00Z".to_string()))
        );
        assert_eq!(
            loaded.due_date_overrides.get("guid-1:0"),
            Some(&(1784678400000, "2026-07-14T11:30:00Z".to_string()))
        );
        assert_eq!(
            loaded
                .scheduler_profile
                .as_ref()
                .and_then(|value| value.pointer("/profile/version"))
                .and_then(Value::as_i64),
            Some(3)
        );
        assert_eq!(
            loaded
                .study_day_policy
                .as_ref()
                .and_then(|value| value.get("timezone_id"))
                .and_then(Value::as_str),
            Some("America/New_York")
        );
        assert_eq!(
            loaded.media,
            HashSet::from(["confirmed-download.mp3".to_string()])
        );
        save_existing_v2_sync_state(collection_path.to_str().unwrap(), &loaded).unwrap();
        assert_eq!(
            load_v2_sync_state(collection_path.to_str().unwrap())
                .server_time
                .as_deref(),
            Some("2026-07-14T12:01:00Z")
        );

        // Version-2 files did not contain reset/due-date/account state and
        // remain readable.

        std::fs::write(
            v2_state_path(collection_path.to_str().unwrap()),
            br#"{"version":2,"cards":{},"cardStudyStates":{}}"#,
        )
        .unwrap();
        assert!(load_v2_sync_state(collection_path.to_str().unwrap())
            .schedule_resets
            .is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn native_card_creation_timestamp_is_exact_and_bounded() {
        assert_eq!(
            anki_card_created_at(1_580_607_845_123),
            Some("2020-02-02T01:44:05.123Z".to_string())
        );
        assert_eq!(anki_card_created_at(-1), None);
        assert_eq!(anki_card_created_at(42), None);
    }

    #[test]
    fn synced_due_date_uses_rslib_without_creating_review_history() {
        let root = std::env::temp_dir().join(format!(
            "forki-due-date-{}-{}",
            std::process::id(),
            TimestampMillis::now().0
        ));
        let session = test_session(&root, "collection");
        let cid = add_test_card(&session);
        session
            .with_col_result(|col| {
                col.storage
                    .db()
                    .execute(
                        "UPDATE cards SET type=2, queue=2, due=1, ivl=1 WHERE id=?",
                        [cid],
                    )
                    .map_err(|error| error.to_string())?;
                let crt: i64 = col
                    .storage
                    .db()
                    .query_row("SELECT crt FROM col", [], |row| row.get(0))
                    .map_err(|error| error.to_string())?;
                let today = col
                    .timing_today()
                    .map_err(|error| format!("timing: {error:?}"))?
                    .days_elapsed as i64;
                let due_at = (crt / 86_400 + today + 3) * 86_400_000;
                assert!(apply_v2_card_due_date_override(col, CardId(cid), due_at)?);
                let due: i64 = col
                    .storage
                    .db()
                    .query_row("SELECT due FROM cards WHERE id=?", [cid], |row| row.get(0))
                    .map_err(|error| error.to_string())?;
                let reviews: i64 = col
                    .storage
                    .db()
                    .query_row("SELECT count(*) FROM revlog WHERE cid=?", [cid], |row| {
                        row.get(0)
                    })
                    .map_err(|error| error.to_string())?;
                assert_eq!(due, today + 3);
                assert_eq!(reviews, 0);
                Ok(())
            })
            .unwrap();
        drop(session);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn local_schedule_reset_uses_max_review_and_retains_history() {
        let root = std::env::temp_dir().join(format!(
            "forki-local-reset-{}-{}",
            std::process::id(),
            TimestampMillis::now().0
        ));
        let session = test_session(&root, "collection");
        let cid = add_test_card(&session);
        session
            .with_col_result(|col| {
                for (id, ease) in [(100_i64, 2_i64), (200, 4), (300, 0)] {
                    col.storage
                        .db()
                        .execute(
                            "INSERT INTO revlog (id,cid,usn,ease,ivl,lastIvl,factor,time,type) VALUES (?,?,0,?,1,1,2500,0,1)",
                            (id, cid, ease),
                        )
                        .map_err(|e| e.to_string())?;
                }
                col.storage
                    .db()
                    .execute("UPDATE cards SET type=2, queue=2, reps=8 WHERE id=?", [cid])
                    .map_err(|e| e.to_string())?;
                Ok(())
            })
            .unwrap();
        session.reset_card(&json!({ "cardId": cid })).unwrap();
        session
            .with_col_result(|col| {
                let card: (i64, i64, i64) = col
                    .storage
                    .db()
                    .query_row("SELECT type, queue, reps FROM cards WHERE id=?", [cid], |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                    })
                    .map_err(|e| e.to_string())?;
                assert_eq!(card, (0, 0, 0));
                let retained: i64 = col
                    .storage
                    .db()
                    .query_row(
                        "SELECT count(*) FROM revlog WHERE cid=? AND id IN (100,200,300)",
                        [cid],
                        |r| r.get(0),
                    )
                    .map_err(|e| e.to_string())?;
                assert_eq!(retained, 3);
                let max_review: i64 = col
                    .storage
                    .db()
                    .query_row(
                        "SELECT coalesce(max(id),0) FROM revlog WHERE cid=? AND ease BETWEEN 1 AND 4",
                        [cid],
                        |r| r.get(0),
                    )
                    .map_err(|e| e.to_string())?;
                assert_eq!(max_review, 200);
                assert_eq!(effective_local_schedule_reset_cutoff(0, 0, max_review, None), 200);
                Ok(())
            })
            .unwrap();
        drop(session);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn schedule_reset_payloads_are_independent_and_do_not_loop() {
        let baseline = (100_i64, "2026-07-14T10:00:00Z".to_string());
        assert!(!v2_schedule_reset_update_required(100, Some(&baseline)));
        assert_eq!(
            reconcile_v2_schedule_reset(100, 100),
            V2ScheduleResetDecision::Equal
        );
        assert_eq!(
            reconcile_v2_schedule_reset(100, 200),
            V2ScheduleResetDecision::Pull
        );
        assert_eq!(
            reconcile_v2_schedule_reset(200, 100),
            V2ScheduleResetDecision::Push
        );
        // A later review changes scheduling but retains the saved cutoff.
        assert_eq!(
            effective_local_schedule_reset_cutoff(2, 2, 200, Some(&baseline)),
            100
        );
        let mut payload = json!({ "scheduling": { "type": 0, "queue": 0 } });
        let local_cutoff = effective_local_schedule_reset_cutoff(0, 0, 200, Some(&baseline));
        assert!(v2_schedule_reset_update_required(
            local_cutoff,
            Some(&baseline)
        ));
        add_v2_schedule_reset_fields(&mut payload, local_cutoff, 1234);
        add_v2_study_state_fields(&mut payload, "suspended", 1234);
        assert_eq!(payload["schedule_reset_through_review_id"], 200);
        assert_eq!(payload["study_state"], "suspended");
        assert!(payload.get("scheduling").is_some());
    }

    #[test]
    fn suspended_and_buried_cards_are_not_inferred_as_resets() {
        let baseline = (50_i64, "2026-07-14T10:00:00Z".to_string());
        for queue in [-1, -2, -3] {
            assert_eq!(
                effective_local_schedule_reset_cutoff(0, queue, 100, Some(&baseline)),
                50
            );
        }
    }

    #[test]
    fn remote_reset_applies_in_both_modes_and_suspension_is_last() {
        let root = std::env::temp_dir().join(format!(
            "forki-remote-reset-{}-{}",
            std::process::id(),
            TimestampMillis::now().0
        ));
        let session = test_session(&root, "collection");
        let cid = add_test_card(&session);
        session
            .with_col_result(|col| {
                for _mode in ["local_anki", "server_fsrs"] {
                    col.storage
                        .db()
                        .execute(
                            "UPDATE cards SET type=2, queue=2, reps=9, lapses=3, mod=456, usn=0 WHERE id=?",
                            [cid],
                        )
                        .map_err(|e| e.to_string())?;
                    apply_v2_card_schedule_reset(col, CardId(cid))?;
                    let reset: (i64, i64, i64, i64) = col
                        .storage
                        .db()
                        .query_row(
                            "SELECT type, queue, reps, lapses FROM cards WHERE id=?",
                            [cid],
                            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                        )
                        .map_err(|e| e.to_string())?;
                    assert_eq!(reset, (0, 0, 0, 0));
                }
                apply_v2_card_study_state(col, CardId(cid), "suspended")?;
                let final_state: (i64, i64) = col
                    .storage
                    .db()
                    .query_row("SELECT type, queue FROM cards WHERE id=?", [cid], |r| {
                        Ok((r.get(0)?, r.get(1)?))
                    })
                    .map_err(|e| e.to_string())?;
                assert_eq!(final_state, (0, -1));
                Ok(())
            })
            .unwrap();
        drop(session);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn next_review_timestamp_is_after_reset_cutoff() {
        assert_eq!(review_timestamp_after_reset(1_000, 1_000), 1_001);
        assert_eq!(review_timestamp_after_reset(2_000, 1_000), 2_000);
    }

    #[test]
    fn outgoing_study_state_fields_only_track_state_changes() {
        let active_baseline = ("active".to_string(), "2026-07-14T10:00:00Z".to_string());
        assert!(!v2_study_state_update_required(
            "active",
            Some(&active_baseline)
        ));
        let mut ordinary_review = json!({"client_modified_at": "2026-07-14T12:00:00Z"});
        if v2_study_state_update_required("active", Some(&active_baseline)) {
            add_v2_study_state_fields(&mut ordinary_review, "active", 1_752_491_500);
        }
        assert!(ordinary_review.get("study_state").is_none());

        let mut suspension = json!({});
        assert!(v2_study_state_update_required(
            "suspended",
            Some(&active_baseline)
        ));
        add_v2_study_state_fields(&mut suspension, "suspended", 1_752_491_600);
        assert_eq!(suspension["study_state"], "suspended");
        assert!(suspension.get("study_state_client_modified_at").is_some());

        let suspended_baseline = ("suspended".to_string(), "2026-07-14T10:00:00Z".to_string());
        let mut unsuspension = json!({});
        assert!(v2_study_state_update_required(
            "active",
            Some(&suspended_baseline)
        ));
        add_v2_study_state_fields(&mut unsuspension, "active", 1_752_491_700);
        assert_eq!(unsuspension["study_state"], "active");
    }

    #[test]
    fn remote_suspension_applies_independently_of_local_anki_scheduling() {
        let root = std::env::temp_dir().join(format!(
            "forki-remote-suspend-{}-{}",
            std::process::id(),
            TimestampMillis::now().0
        ));
        let session = test_session(&root, "collection");
        let cid = add_test_card(&session);
        session
            .with_col_result(|col| {
                col.storage
                    .db()
                    .execute(
                        "UPDATE cards SET queue=0, mod=123, usn=-1 WHERE id=?",
                        [cid],
                    )
                    .map_err(|e| e.to_string())?;
                assert!(apply_v2_card_study_state(col, CardId(cid), "suspended")?);
                let row: (i64, i64, i64) = col
                    .storage
                    .db()
                    .query_row("SELECT queue, mod, usn FROM cards WHERE id=?", [cid], |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                    })
                    .map_err(|e| e.to_string())?;
                assert_eq!(row, (-1, 123, -1));
                Ok(())
            })
            .unwrap();
        drop(session);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn remote_unsuspension_never_unburies_cards() {
        let root = std::env::temp_dir().join(format!(
            "forki-remote-unsuspend-{}-{}",
            std::process::id(),
            TimestampMillis::now().0
        ));
        let session = test_session(&root, "collection");
        let cid = add_test_card(&session);
        session
            .with_col_result(|col| {
                for (queue, expected, changed) in [(-1, 0, true), (-2, -2, false), (-3, -3, false)]
                {
                    col.storage
                        .db()
                        .execute("UPDATE cards SET type=0, queue=? WHERE id=?", (queue, cid))
                        .map_err(|e| e.to_string())?;
                    assert_eq!(
                        apply_v2_card_study_state(col, CardId(cid), "active")?,
                        changed
                    );
                    let actual: i64 = col
                        .storage
                        .db()
                        .query_row("SELECT queue FROM cards WHERE id=?", [cid], |r| r.get(0))
                        .map_err(|e| e.to_string())?;
                    assert_eq!(actual, expected);
                }
                Ok(())
            })
            .unwrap();
        drop(session);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn server_fsrs_projection_cannot_overwrite_suspension() {
        let root = std::env::temp_dir().join(format!(
            "forki-fsrs-suspend-{}-{}",
            std::process::id(),
            TimestampMillis::now().0
        ));
        let session = test_session(&root, "collection");
        let cid = add_test_card(&session);
        session
            .with_col_result(|col| {
                col.storage
                    .db()
                    .execute("UPDATE cards SET queue=-1 WHERE id=?", [cid])
                    .map_err(|e| e.to_string())?;
                let desired_state = local_card_study_state(-1);
                // This is the ordering used by v2 sync when state is already
                // converged: scheduling first, then restore the local durable
                // state through rslib even though no state pull was selected.
                col.storage
                    .db()
                    .execute(
                        "UPDATE cards SET type=2, queue=2, due=30, mod=456, usn=0 WHERE id=?",
                        [cid],
                    )
                    .map_err(|e| e.to_string())?;
                apply_v2_card_study_state(col, CardId(cid), desired_state)?;
                let row: (i64, i64, i64) = col
                    .storage
                    .db()
                    .query_row("SELECT queue, mod, usn FROM cards WHERE id=?", [cid], |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                    })
                    .map_err(|e| e.to_string())?;
                assert_eq!(row, (-1, 456, 0));
                Ok(())
            })
            .unwrap();
        drop(session);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn study_state_uses_its_own_server_timestamp() {
        let server = json!({
            "modified_at": "2026-07-14T14:00:00Z",
            "client_modified_at": "2026-07-14T15:00:00Z",
            "study_state": "suspended",
            "study_state_modified_at": "2026-07-14T11:00:00Z",
        });
        assert_eq!(
            v2_newest_side("2026-07-14T12:00:00Z", &server, None),
            Some(V2NewestSide::Server)
        );
        assert_eq!(
            v2_study_state_newest_side("2026-07-14T12:00:00Z", &server, None),
            Some(V2NewestSide::Local)
        );

        // A later ordinary review must not make unchanged local active state
        // outrank a suspension received after the persisted active baseline.
        let baseline = ("active".to_string(), "2026-07-14T10:00:00Z".to_string());
        assert_eq!(
            reconcile_v2_study_state(
                "active",
                "2026-07-14T12:00:00Z",
                Some(&baseline),
                &server,
                None,
                "",
            ),
            V2StudyStateDecision::Pull
        );
    }

    #[test]
    fn browse_deck_free_text_query_handles_multiple_terms() {
        let root = std::env::temp_dir().join(format!(
            "forki-browse-query-{}-{}",
            std::process::id(),
            TimestampMillis::now().0
        ));
        let session = test_session(&root, "collection");
        let ntid = session.notetypes().unwrap()["notetypes"][0]["id"]
            .as_i64()
            .unwrap();
        session
            .add_note(&json!({
                "notetypeId": ntid,
                "deckId": 1,
                "fields": ["take care", "اعتن بنفسك"],
                "tags": []
            }))
            .unwrap();

        let result = session
            .browse_deck(&json!({ "deckId": 1, "query": "take ca", "limit": 10, "offset": 0 }))
            .unwrap();
        assert_eq!(result["total"].as_i64(), Some(1));

        // A desktop can sync its browser's note-mode preference into this
        // collection. ForkiCards still browses card IDs and must preserve that
        // preference rather than failing to resolve those IDs as notes.
        session
            .with_col(|col| {
                col.set_config_bool(BoolKey::BrowserTableShowNotesMode, true, false)?;
                Ok(())
            })
            .unwrap();
        let result = session
            .browse_deck(&json!({ "deckId": 1, "query": "take ca", "limit": 10, "offset": 0 }))
            .unwrap();
        assert_eq!(result["total"].as_i64(), Some(1));
        assert_eq!(result["cards"].as_array().map(Vec::len), Some(1));
        session
            .with_col(|col| {
                assert!(col.get_config_bool(BoolKey::BrowserTableShowNotesMode));
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn v2_media_uploads_only_new_local_intent() {
        let root = std::env::temp_dir().join(format!(
            "forki-media-upload-intent-{}-{}",
            std::process::id(),
            TimestampMillis::now().0
        ));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("local.mp3"), b"local").unwrap();
        std::fs::write(root.join("downloaded.mp3"), b"downloaded").unwrap();
        std::fs::write(root.join("current.mp3"), b"current").unwrap();
        let refs = ["local.mp3", "downloaded.mp3", "current.mp3"]
            .into_iter()
            .map(str::to_string)
            .collect();
        let server_media = HashMap::from([(
            "current.mp3".to_string(),
            V2MediaManifestEntry {
                modified_at: "v1".to_string(),
                size_bytes: Some(7),
            },
        )]);
        let retained = HashSet::from(["downloaded.mp3".to_string()]);

        let uploads = v2_media_upload_candidates(&root, &refs, &server_media, &retained);

        assert_eq!(uploads, vec!["local.mp3"]);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn v2_media_install_replaces_case_aliased_files() {
        let root = std::env::temp_dir().join(format!(
            "forki-media-case-alias-{}-{}",
            std::process::id(),
            TimestampMillis::now().0
        ));
        std::fs::create_dir_all(&root).unwrap();

        install_v2_media_file(root.to_str().unwrap(), "Notably.mp3", b"first").unwrap();
        install_v2_media_file(root.to_str().unwrap(), "notably.mp3", b"second").unwrap();

        assert_eq!(std::fs::read(root.join("notably.mp3")).unwrap(), b"second");
        assert!(!root.join(".Notably.mp3.forki-download").exists());
        assert!(!root.join(".notably.mp3.forki-download").exists());
        let _ = std::fs::remove_dir_all(root);
    }

    /// Full native-v2 regression against the local isolated server user. Run:
    /// `cargo test --manifest-path rust/anki-core/Cargo.toml -- --ignored`
    #[test]
    #[ignore = "requires the local v2 server on localhost:8081"]
    fn native_v2_fresh_pull_updates_scheduling_and_tombstones() {
        let endpoint = "http://localhost:8081";
        let unique = format!(
            "ios-e2e-{}-{}",
            std::process::id(),
            TimestampMillis::now().0
        );
        let password = "ios-native-v2-test";
        v2_json(
            "POST",
            endpoint,
            "/v2/auth/register",
            None,
            Some(json!({ "username": unique, "password": password })),
        )
        .unwrap();
        let login = v2_json(
            "POST",
            endpoint,
            "/v2/auth/login",
            None,
            Some(json!({
                "username": unique,
                "password": password,
                "client_label": "forkicards-ios-e2e"
            })),
        )
        .unwrap();
        let token = login.get("token").and_then(Value::as_str).unwrap();
        let auth = json!({ "hkey": token, "endpoint": endpoint });

        let root = std::env::temp_dir().join(format!("forkicards-ios-v2-{unique}"));
        let source = test_session(&root, "source");
        let target = test_session(&root, "target");
        let ntid = source.notetypes().unwrap()["notetypes"][0]["id"]
            .as_i64()
            .unwrap();
        let added = source
            .add_note(&json!({
                "notetypeId": ntid,
                "deckId": 1,
                "fields": ["mobile front [sound:ios-e2e.mp3]", "mobile back"],
                "tags": ["ios-e2e"]
            }))
            .unwrap();
        let source_nid = added["noteId"].as_i64().unwrap();
        let source_guid: String = source
            .with_col_result(|col| {
                col.storage
                    .db()
                    .query_row("SELECT guid FROM notes WHERE id=?", [source_nid], |row| {
                        row.get(0)
                    })
                    .map_err(|error| error.to_string())
            })
            .unwrap();
        let source_media = root.join("source/collection.media/ios-e2e.mp3");
        std::fs::create_dir_all(source_media.parent().unwrap()).unwrap();
        std::fs::write(&source_media, b"mobile-media-v1").unwrap();

        source.sync_collection(&auth).unwrap();
        source.sync_media(&auth).unwrap();
        target.sync_collection(&auth).unwrap();
        target.sync_media(&auth).unwrap();
        let target_media = root.join("target/collection.media/ios-e2e.mp3");
        assert_eq!(std::fs::read(&target_media).unwrap(), b"mobile-media-v1");
        let stable = target.sync_collection(&auth).unwrap();
        assert_eq!(
            stable["required"], "noChanges",
            "{}",
            stable["serverMessage"]
        );

        // Full review history is append-only and card ids are remapped through
        // (note_guid, ord) when another collection downloads it.
        let review_id = TimestampMillis::now().0;
        let source_review_card: i64 = source
            .with_col_result(|col| {
                let cid = col
                    .storage
                    .db()
                    .query_row("SELECT id FROM cards WHERE nid=?", [source_nid], |r| {
                        r.get(0)
                    })
                    .map_err(|e| e.to_string())?;
                col.storage
                    .db()
                    .execute(
                        "INSERT INTO revlog (id,cid,usn,ease,ivl,lastIvl,factor,time,type) \
                         VALUES (?,?,-1,3,10,1,2500,4000,1)",
                        (review_id, cid),
                    )
                    .map_err(|e| e.to_string())?;
                let raw = col
                    .get_deck_legacy(anki_proto::decks::DeckId { did: 1 })
                    .map_err(|e| format!("read source daily counter: {e:?}"))?;
                let mut deck: Value =
                    serde_json::from_slice(&raw.json).map_err(|e| e.to_string())?;
                let local_day = deck
                    .get("newToday")
                    .and_then(Value::as_array)
                    .and_then(|values| values.first())
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let object = deck.as_object_mut().unwrap();
                object.insert("newToday".to_string(), json!([local_day, 20]));
                object.insert("timeToday".to_string(), json!([local_day, 60000]));
                let encoded = serde_json::to_vec(&deck).map_err(|e| e.to_string())?;
                let _ = col
                    .add_or_update_deck_legacy(anki_proto::decks::AddOrUpdateDeckLegacyRequest {
                        deck: encoded,
                        preserve_usn_and_mtime: true,
                    })
                    .map_err(|e| format!("write source daily counter: {e:?}"))?;
                Ok(cid)
            })
            .unwrap();
        source.sync_collection(&auth).unwrap();
        target.sync_collection(&auth).unwrap();
        let (target_review, target_review_card): ((i64, i64, i64), i64) = target
            .with_col_result(|col| {
                let review = col
                    .storage
                    .db()
                    .query_row(
                        "SELECT r.cid, r.usn, r.ease FROM revlog r WHERE r.id=?",
                        [review_id],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .map_err(|e| e.to_string())?;
                let cid = col
                    .storage
                    .db()
                    .query_row(
                        "SELECT c.id FROM cards c JOIN notes n ON n.id=c.nid WHERE n.guid=? AND c.ord=0",
                        [source_guid.as_str()],
                        |r| r.get(0),
                    )
                    .map_err(|e| e.to_string())?;
                Ok((review, cid))
            })
            .unwrap();
        let _ = source_review_card;
        assert_eq!(target_review.0, target_review_card);
        assert_eq!((target_review.1, target_review.2), (0, 3));
        let target_daily_new: i64 = target
            .with_col_result(|col| {
                let raw = col
                    .get_deck_legacy(anki_proto::decks::DeckId { did: 1 })
                    .map_err(|e| format!("read target daily counter: {e:?}"))?;
                let deck: Value = serde_json::from_slice(&raw.json).map_err(|e| e.to_string())?;
                Ok(deck
                    .get("newToday")
                    .and_then(Value::as_array)
                    .and_then(|values| values.get(1))
                    .and_then(Value::as_i64)
                    .unwrap_or(0))
            })
            .unwrap();
        assert_eq!(target_daily_new, 20);

        // The visible comparison and its note detail/force controls must use
        // v2 resources too; the legacy /sync/inspect API does not exist.
        let visible = target.server_manifest(&auth).unwrap();
        assert!(visible["notes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|note| note["guid"].as_str() == Some(source_guid.as_str())));
        assert!(visible["decks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|deck| deck["cards"].as_i64().unwrap_or(0) > 0));
        let server_detail = target
            .server_note_detail(&json!({
                "hkey": token, "endpoint": endpoint, "guid": source_guid, "nid": 1
            }))
            .unwrap();
        assert!(server_detail["flds"]
            .as_str()
            .unwrap()
            .contains("mobile front"));
        let local_detail = target
            .local_note_detail(&json!({"guid": source_guid}))
            .unwrap();
        target
            .write_server_note(&json!({
                "hkey": token, "endpoint": endpoint, "note": local_detail
            }))
            .unwrap();

        // "Reset & download" is entirely local + v2: preserve auth, remove
        // local content/media/state, then restore without any Anki-wire route.
        target.set_sync_auth(&auth).unwrap();
        let reset = target.reset_for_v2_restore().unwrap();
        assert_eq!(reset["reset"], true);
        assert_eq!(target.get_sync_auth().unwrap()["hkey"], token);
        let empty: (i64, i64, i64) = target
            .with_col_result(|col| {
                let db = col.storage.db();
                let notes = db
                    .query_row("SELECT count(*) FROM notes", [], |row| row.get(0))
                    .map_err(|e| e.to_string())?;
                let cards = db
                    .query_row("SELECT count(*) FROM cards", [], |row| row.get(0))
                    .map_err(|e| e.to_string())?;
                let reviews = db
                    .query_row("SELECT count(*) FROM revlog", [], |row| row.get(0))
                    .map_err(|e| e.to_string())?;
                Ok((notes, cards, reviews))
            })
            .unwrap();
        assert_eq!(empty, (0, 0, 0));
        assert!(!target_media.exists());
        target.sync_collection(&auth).unwrap();
        target.sync_media(&auth).unwrap();
        assert_eq!(std::fs::read(&target_media).unwrap(), b"mobile-media-v1");
        let restored_reviews: i64 = target
            .with_col_result(|col| {
                col.storage
                    .db()
                    .query_row("SELECT count(*) FROM revlog", [], |row| row.get(0))
                    .map_err(|e| e.to_string())
            })
            .unwrap();
        assert_eq!(restored_reviews, 1);

        // Same-name server replacements must invalidate the downloaded-media
        // baseline and overwrite the stale local file.
        let response = block_on(async {
            web_client()
                .put(format!("{endpoint}/v2/media/ios-e2e.mp3"))
                .bearer_auth(token)
                .header("content-type", "application/octet-stream")
                .body(b"mobile-media-v2".to_vec())
                .send()
                .await
        })
        .unwrap();
        assert!(response.status().is_success());
        target.sync_media(&auth).unwrap();
        assert_eq!(std::fs::read(&target_media).unwrap(), b"mobile-media-v2");
        let (target_nid, guid, fields): (i64, String, String) = target
            .with_col_result(|col| {
                col.storage
                    .db()
                    .query_row(
                        "SELECT id, guid, flds FROM notes WHERE tags LIKE '%ios-e2e%'",
                        [],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .map_err(|e| e.to_string())
            })
            .unwrap();
        assert!(!guid.is_empty());
        assert!(fields.contains("mobile front"));

        std::thread::sleep(std::time::Duration::from_secs(1));
        source
            .update_note(&json!({
                "noteId": source_nid,
                "notetypeId": ntid,
                "fields": ["updated on iOS", "mobile back"],
                "tags": ["ios-e2e"]
            }))
            .unwrap();
        source.sync_collection(&auth).unwrap();
        target.sync_collection(&auth).unwrap();
        let updated: String = target
            .with_col_result(|col| {
                col.storage
                    .db()
                    .query_row("SELECT flds FROM notes WHERE id=?", [target_nid], |r| {
                        r.get(0)
                    })
                    .map_err(|e| e.to_string())
            })
            .unwrap();
        assert!(updated.starts_with("updated on iOS"));

        std::thread::sleep(std::time::Duration::from_secs(1));
        source
            .with_col_result(|col| {
                col.storage
                    .db()
                    .execute("UPDATE col SET crt=crt-(5*86400)", [])
                    .map_err(|e| e.to_string())?;
                col.storage
                    .db()
                    .execute(
                        "UPDATE cards SET type=2, queue=2, due=30, mod=?, usn=-1 WHERE nid=?",
                        (TimestampSecs::now().0, source_nid),
                    )
                    .map_err(|e| e.to_string())?;
                Ok(())
            })
            .unwrap();
        source.sync_collection(&auth).unwrap();
        target.sync_collection(&auth).unwrap();
        let source_due: i64 = source
            .with_col_result(|col| {
                col.storage
                    .db()
                    .query_row("SELECT due FROM cards WHERE nid=?", [source_nid], |r| {
                        r.get(0)
                    })
                    .map_err(|e| e.to_string())
            })
            .unwrap();
        let target_due: i64 = target
            .with_col_result(|col| {
                col.storage
                    .db()
                    .query_row("SELECT due FROM cards WHERE nid=?", [target_nid], |r| {
                        r.get(0)
                    })
                    .map_err(|e| e.to_string())
            })
            .unwrap();
        let source_crt: i64 = source
            .with_col_result(|col| {
                col.storage
                    .db()
                    .query_row("SELECT crt FROM col", [], |r| r.get(0))
                    .map_err(|e| e.to_string())
            })
            .unwrap();
        let target_crt: i64 = target
            .with_col_result(|col| {
                col.storage
                    .db()
                    .query_row("SELECT crt FROM col", [], |r| r.get(0))
                    .map_err(|e| e.to_string())
            })
            .unwrap();
        assert_eq!(
            source_crt / 86400 + source_due,
            target_crt / 86400 + target_due
        );

        // A deletion authored on Mobile is persisted as an outgoing tombstone,
        // uploaded on the next sync, and removed from another device.
        let delete_note = source
            .add_note(&json!({
                "notetypeId": ntid,
                "deckId": 1,
                "fields": ["delete me", "mobile tombstone"],
                "tags": ["ios-delete-e2e"]
            }))
            .unwrap();
        let delete_source_nid = delete_note["noteId"].as_i64().unwrap();
        source.sync_collection(&auth).unwrap();
        target.sync_collection(&auth).unwrap();
        let delete_target_card: i64 = target
            .with_col_result(|col| {
                col.storage
                    .db()
                    .query_row(
                        "SELECT c.id FROM cards c JOIN notes n ON n.id=c.nid WHERE n.tags LIKE '%ios-delete-e2e%'",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(|e| e.to_string())
            })
            .unwrap();
        target
            .delete_card(&json!({ "cardId": delete_target_card }))
            .unwrap();
        target.sync_collection(&auth).unwrap();
        source.sync_collection(&auth).unwrap();
        let source_deleted: i64 = source
            .with_col_result(|col| {
                col.storage
                    .db()
                    .query_row(
                        "SELECT count(*) FROM notes WHERE id=?",
                        [delete_source_nid],
                        |r| r.get(0),
                    )
                    .map_err(|e| e.to_string())
            })
            .unwrap();
        assert_eq!(source_deleted, 0);

        // A local review against server-deleted data requires explicit one-sync
        // approval; no device work is discarded silently.
        target
            .with_col_result(|col| {
                col.storage
                    .db()
                    .execute(
                        "UPDATE cards SET due=due+1, mod=?, usn=-1 WHERE nid=?",
                        (TimestampSecs::now().0, target_nid),
                    )
                    .map_err(|e| e.to_string())?;
                Ok(())
            })
            .unwrap();
        v2_json(
            "DELETE",
            endpoint,
            &format!("/v2/notes/{}", urlencode(&guid)),
            Some(token),
            None,
        )
        .unwrap();
        let blocked = target.sync_collection(&auth).unwrap_err();
        assert!(blocked.contains("KELMA_DELETION_CONFIRM:"));
        let approved = json!({
            "hkey": token,
            "endpoint": endpoint,
            "allowDeletions": true,
        });
        target.sync_collection(&approved).unwrap();
        let remaining: i64 = target
            .with_col_result(|col| {
                col.storage
                    .db()
                    .query_row("SELECT count(*) FROM notes WHERE id=?", [target_nid], |r| {
                        r.get(0)
                    })
                    .map_err(|e| e.to_string())
            })
            .unwrap();
        assert_eq!(remaining, 0);

        drop(source);
        drop(target);
        let _ = std::fs::remove_dir_all(root);
    }
}
