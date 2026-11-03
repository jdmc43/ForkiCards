/**
 * The only application-facing entry point to Anki collection behavior.
 *
 * Every function here is backed by rslib through the NativeAnkiCore
 * TurboModule. No scheduler, FSRS, template, or sync logic is reimplemented in
 * TypeScript — this module only types the JSON contract and shuttles intent.
 *
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

import { Platform } from 'react-native';
import NativeAnkiCore from '../../specs/NativeAnkiCore';
import {
  DEFAULT_PROFILE_ID,
  DEFAULT_SYNC_ENDPOINT,
  LEGACY_SYNC_ENDPOINTS,
} from '../config';

export type CoreInfo = {
  ankiVersion: string;
  ankiCommit: string;
  bridgeVersion: string;
  platform: 'android' | 'ios';
};

export type StudyCounts = {
  new: number;
  learning: number;
  review: number;
};

export type ReviewCard = {
  cardId: number;
  deckName: string;
  question: string;
  answer: string;
  css: string;
  /** Next-interval labels for the rating buttons: [again, hard, good, easy]. */
  intervals: string[];
};

export type NextCard = {
  counts: StudyCounts;
  card: ReviewCard | null;
};

export type DeckNode = {
  deckId: number;
  name: string;
  level: number;
  collapsed: boolean;
  filtered: boolean;
  newCount: number;
  learnCount: number;
  reviewCount: number;
  children: DeckNode[];
};

/** Anki rating: Again=0, Hard=1, Good=2, Easy=3. */
export enum Rating {
  Again = 0,
  Hard = 1,
  Good = 2,
  Easy = 3,
}

export type SyncProtocol = 'kelma' | 'ankiweb';

export type SyncAuth = {
  hkey: string;
  endpoint: string;
  /** `kelma` is KelmaSync v2; `ankiweb` is rslib's standard Anki protocol. */
  protocol: SyncProtocol;
  /** Device-local collection profile. Older stored credentials omit this. */
  profileId?: string;
  /** Login name used to distinguish accounts on the same server. */
  accountName?: string;
};

export type SyncAccount = {
  profileId: string;
  accountName: string;
  endpoint: string;
  protocol: SyncProtocol;
};

export type SchedulingMode = 'server_fsrs' | 'local_anki';

export type SyncOutcome = {
  required: 'noChanges' | 'normalSyncRequired' | 'fullSyncRequired';
  uploadOk: boolean;
  downloadOk: boolean;
  serverMessage: string;
  newEndpoint: string | null;
};

function requireModule(): NonNullable<typeof NativeAnkiCore> {
  if (!NativeAnkiCore) {
    throw new Error(
      Platform.OS === 'ios'
        ? 'A required iOS component is missing. Reinstall or rebuild ForkiCards.'
        : 'A required Android component is missing. Reinstall or rebuild ForkiCards.',
    );
  }
  return NativeAnkiCore;
}

async function runOp<T>(op: string, request: unknown = ''): Promise<T> {
  const module = requireModule();
  const payload = request === '' ? '' : JSON.stringify(request);
  const result = await module.runCollectionOp(op, payload);
  return JSON.parse(result) as T;
}

// --- Core identity -----------------------------------------------------------

function isCoreInfo(value: unknown): value is CoreInfo {
  if (!value || typeof value !== 'object') {
    return false;
  }
  const info = value as Partial<CoreInfo>;
  return (
    typeof info.ankiVersion === 'string' &&
    typeof info.ankiCommit === 'string' &&
    typeof info.bridgeVersion === 'string' &&
    (info.platform === 'android' || info.platform === 'ios')
  );
}

export function decodeCoreInfo(payload: string): CoreInfo {
  const parsed: unknown = JSON.parse(payload);
  if (!isCoreInfo(parsed)) {
    throw new Error('The native core returned an invalid identity payload.');
  }
  return parsed;
}

export async function getCoreInfo(): Promise<CoreInfo> {
  return decodeCoreInfo(await requireModule().getCoreInfo());
}

export async function getActiveProfileId(): Promise<string> {
  const profileId = await requireModule().getActiveProfileId();
  return profileId || DEFAULT_PROFILE_ID;
}

export async function getSyncAccounts(): Promise<SyncAccount[]> {
  try {
    const module = requireModule();
    if (typeof module.getAccountRegistry !== 'function') return [];
    const value: unknown = JSON.parse(await module.getAccountRegistry());
    if (!Array.isArray(value)) return [];
    return value.filter((entry): entry is SyncAccount => {
      if (!entry || typeof entry !== 'object') return false;
      const account = entry as Partial<SyncAccount>;
      return (
        typeof account.profileId === 'string' &&
        !!account.profileId &&
        typeof account.accountName === 'string' &&
        !!account.accountName &&
        typeof account.endpoint === 'string' &&
        !!account.endpoint &&
        (account.protocol === 'kelma' || account.protocol === 'ankiweb')
      );
    });
  } catch {
    return [];
  }
}

export async function setSyncAccounts(accounts: SyncAccount[]): Promise<void> {
  const module = requireModule();
  // Fast Refresh can briefly pair a new JS bundle with the previous native
  // binary. Account persistence becomes available after the native rebuild;
  // do not prevent the collection from opening in the meantime.
  if (typeof module.setAccountRegistry !== 'function') return;
  await module.setAccountRegistry(JSON.stringify(accounts));
}

// --- Collection lifecycle ----------------------------------------------------

/**
 * Open (or create) the active profile's collection. The native layer resolves
 * the on-device paths from the profile id, so the JS layer never hardcodes a
 * filesystem location.
 *
 * Also passes the device's IANA timezone (e.g. "America/Chicago"), which the
 * Rust core uses to set `TZ` before touching rslib's scheduler. rslib's
 * day-rollover math (what counts as "today", and the seed for new/review
 * queue shuffling) depends on `chrono::Local`, which reads `TZ`/the OS
 * timezone database — a step that's reliable on desktop but not guaranteed
 * inside an embedded mobile Rust runtime. Without an explicit `TZ`, the app
 * can silently compute a different "today" than Anki Desktop/AnkiMobile for
 * the same collection, producing a different due-card order.
 */
export async function openProfile(
  profileId: string = DEFAULT_PROFILE_ID,
): Promise<void> {
  const timeZone = Intl.DateTimeFormat().resolvedOptions().timeZone;
  await requireModule().openCollection(JSON.stringify({ profileId, timeZone }));
}

export async function closeProfile(): Promise<void> {
  await requireModule().closeCollection();
}

// --- Decks -------------------------------------------------------------------

export async function getDeckTree(): Promise<DeckNode> {
  return runOp<DeckNode>('deckTree');
}

/** Absolute path of the collection's media folder (for resolving audio files). */
export async function getMediaDir(): Promise<string> {
  return (await runOp<{ dir: string }>('mediaDir')).dir;
}

export type CardHtmlFile = {
  /** file:// URI of the freshly written scratch HTML file. */
  uri: string;
  /** file:// URI of the directory to grant the WebView read access to (covers
   *  both the scratch file and the media folder). iOS only — WKWebView's
   *  `loadHTMLString:baseURL:` (used by `source.html`) never grants its
   *  sandboxed renderer read access to local `file://` subresources, which is
   *  why card images wouldn't load; `source.uri` + this grant does. */
  allowedRoot: string;
};

/**
 * Persist rendered card HTML (from `buildCardHtml`) to a scratch file next to
 * the media folder, so the reviewer can load it via `source.uri` instead of
 * `source.html` and have its images actually resolve.
 */
export async function writeCardHtml(html: string): Promise<CardHtmlFile> {
  return runOp<CardHtmlFile>('writeCardHtml', { html });
}

// --- Statistics --------------------------------------------------------------

export type CardCounts = {
  total: number;
  new: number;
  learning: number;
  young: number;
  mature: number;
  suspended: number;
};

export type Stats = {
  /** Localised "Studied N cards in M minutes today" message from rslib. */
  studiedToday: string;
  counts: CardCounts;
};

export async function getStats(): Promise<Stats> {
  return runOp<Stats>('stats');
}

// --- Per-deck statistics (full rslib graph payload, like AnkiDroid) ----------

/** Integer-keyed histogram, serialized as a string-keyed object by the core. */
export type IntMap = Record<string, number>;

export type DeckStatsToday = {
  answerCount: number;
  answerMillis: number;
  correctCount: number;
  matureCorrect: number;
  matureCount: number;
  learnCount: number;
  reviewCount: number;
  relearnCount: number;
  earlyReviewCount: number;
};
export type StatCounts = {
  new: number;
  learn: number;
  relearn: number;
  young: number;
  mature: number;
  suspended: number;
  buried: number;
};
export type ReviewsByType = {
  learn: number;
  relearn: number;
  young: number;
  mature: number;
  filtered: number;
};
export type HourBucket = { total: number; correct: number };
export type ButtonCounts = { learning: number[]; young: number[]; mature: number[] };
export type TrueRetention = {
  youngPassed: number;
  youngFailed: number;
  maturePassed: number;
  matureFailed: number;
};

export type DeckStats = {
  deckName: string;
  days: number;
  fsrs: boolean;
  rolloverHour: number;
  today?: DeckStatsToday;
  cardCounts?: {
    includingInactive?: StatCounts;
    excludingInactive?: StatCounts;
  };
  futureDue?: { futureDue: IntMap; haveBacklog: boolean; dailyLoad: number };
  added?: { added: IntMap };
  intervals?: { intervals: IntMap };
  stability?: { intervals: IntMap };
  eases?: { eases: IntMap; average: number };
  difficulty?: { eases: IntMap; average: number };
  retrievability?: {
    retrievability: IntMap;
    average: number;
    sumByCard: number;
    sumByNote: number;
  };
  reviews?: { count: Record<string, ReviewsByType>; time: Record<string, ReviewsByType> };
  hours?: {
    oneMonth: HourBucket[];
    threeMonths: HourBucket[];
    oneYear: HourBucket[];
    allTime: HourBucket[];
  };
  buttons?: {
    oneMonth?: ButtonCounts;
    threeMonths?: ButtonCounts;
    oneYear?: ButtonCounts;
    allTime?: ButtonCounts;
  };
  trueRetention?: {
    today?: TrueRetention;
    yesterday?: TrueRetention;
    week?: TrueRetention;
    month?: TrueRetention;
    year?: TrueRetention;
    allTime?: TrueRetention;
  };
};

/** Full statistics for one deck (and its subdecks). `days` bounds the revlog
 *  window (0 = all time), matching AnkiDroid's 1m/3m/1y/all ranges. */
export async function getDeckStats(deckId: number, days: number): Promise<DeckStats> {
  return runOp<DeckStats>('deckStats', { deckId, days });
}

// --- Deck inspector ----------------------------------------------------------

/** Per-deck overview: the AnkiDroid StudyOptionsFragment numbers. */
export type DeckOverview = {
  deckId: number;
  name: string;
  /** Raw deck description (markdown source if the deck uses markdown). */
  description: string;
  filtered: boolean;
  /** Today's due counts, including subdecks, after per-deck limits. */
  todayNew: number;
  todayLearn: number;
  todayReview: number;
  /** Total new cards in this deck and its subdecks. */
  totalNew: number;
  /** Total cards in this deck and its subdecks. */
  totalCards: number;
};

/** One row of the deck card browser. `color` mirrors rslib's BrowserRow.Color. */
export type BrowseCard = {
  cardId: number;
  question: string;
  due: string;
  interval: string;
  reps: string;
  lapses: string;
  color: number;
};

export type BrowseDeckResult = {
  deckId: number;
  total: number;
  offset: number;
  limit: number;
  cards: BrowseCard[];
};

/** rslib BrowserRow.Color discriminants we surface as `BrowseCard.color`. */
export const CardColor = {
  Default: 0,
  Marked: 1,
  Suspended: 2,
  FlagRed: 3,
  FlagOrange: 4,
  FlagGreen: 5,
  FlagBlue: 6,
  FlagPink: 7,
  FlagTurquoise: 8,
  FlagPurple: 9,
  Buried: 10,
} as const;

/** The Card Browser scoped to one deck (and its subdecks). */
export async function getDeckOverview(deckId: number): Promise<DeckOverview> {
  return runOp<DeckOverview>('deckOverview', { deckId });
}

export async function browseDeck(
  deckId: number,
  options: { query?: string; limit?: number; offset?: number } = {},
): Promise<BrowseDeckResult> {
  return runOp<BrowseDeckResult>('browseDeck', {
    deckId,
    query: options.query ?? '',
    limit: options.limit ?? 50,
    offset: options.offset ?? 0,
  });
}

/** A fully rendered card (front/back + the note type's CSS), for the card
 * detail view. Mirrors the reviewer's `ReviewCard` minus the intervals.
 * Also carries the card's scheduling/flag state and the note's mark state so
 * the detail screen can show browser-style actions (suspend / bury / flag /
 * deck / mark / delete) and reflect the current state. */
export type CardDetail = {
  cardId: number;
  question: string;
  answer: string;
  css: string;
  /** The note id owning this card (mark is a note-level tag). */
  noteId: number;
  /** The deck id the card currently lives in. */
  deckId: number;
  /** rslib `CardQueue` value: 0=new,1=learn,2=review,3=day-learn,4=preview,
   * -1=suspended, -2=sched-buried, -3=user-buried. */
  queue: number;
  /** Flag 0-7 (0 = no flag). */
  flags: number;
  /** Whether the note currently has the "marked" tag. */
  marked: boolean;
};

export async function getCardDetail(cardId: number): Promise<CardDetail> {
  return runOp<CardDetail>('cardDetail', { cardId });
}

// --- Card actions (browser-style, all rslib transactional) ------------------

export async function suspendCard(cardId: number): Promise<{ count: number }> {
  return runOp('suspendCard', { cardId });
}

export async function unsuspendCard(cardId: number): Promise<{ restored: boolean }> {
  return runOp('unsuspendCard', { cardId });
}

export async function buryCard(cardId: number): Promise<{ count: number }> {
  return runOp('buryCard', { cardId });
}

/** Forget scheduling and return a card to New without deleting review history. */
export async function resetCard(cardId: number): Promise<{ reset: boolean }> {
  return runOp('resetCard', { cardId });
}

/** Set the flag (0-7) on a card. 0 = no flag. */
export async function setCardFlag(cardId: number, flag: number): Promise<{ flag: number }> {
  return runOp('setCardFlag', { cardId, flag });
}

export async function setCardDeck(cardId: number, deckId: number): Promise<{ deckId: number }> {
  return runOp('setCardDeck', { cardId, deckId });
}

export async function deleteCard(cardId: number): Promise<{ count: number }> {
  return runOp('deleteCard', { cardId });
}

/** Toggle the "marked" tag on the card's note; returns the new marked state. */
export async function toggleCardMark(cardId: number): Promise<{ marked: boolean }> {
  return runOp('toggleCardMark', { cardId });
}

// --- Note editing ----------------------------------------------------------

/** One editable field of a note: the notetype's field name + current value. */
export type NoteField = { name: string; value: string };

/** A note loaded for editing (from a card id). */
export type NoteEdit = {
  noteId: number;
  notetypeId: number;
  notetypeName: string;
  fields: NoteField[];
  tags: string[];
};

export async function getNoteEdit(cardId: number): Promise<NoteEdit> {
  return runOp<NoteEdit>('getNoteEdit', { cardId });
}

/** Save an edited note. `fields` must be in the notetype's field order. */
export async function updateNote(
  noteId: number,
  notetypeId: number,
  fields: string[],
  tags: string[],
): Promise<{ saved: boolean }> {
  return runOp('updateNote', { noteId, notetypeId, fields, tags });
}

// --- Add / notetypes --------------------------------------------------------

/** A notetype listed by the Add screen's notetype picker. */
export type NotetypeInfo = {
  id: number;
  name: string;
  /** Field names in notetype order; the editor lays out one input each. */
  fields: string[];
  /** Number of notes currently using this notetype. */
  useCount: number;
};

/** List every notetype in the collection, for the Add screen's picker. */
export async function getNotetypes(): Promise<NotetypeInfo[]> {
  const result = await runOp<{ notetypes: NotetypeInfo[] }>('notetypes');
  return result.notetypes;
}

/** Create a new note (and its generated cards) in the given deck — AnkiDroid's
 *  Add. `fields` must be in the notetype's field order. Returns the new note id
 *  and the number of cards generated. */
export async function addNote(
  notetypeId: number,
  deckId: number,
  fields: string[],
  tags: string[],
): Promise<{ noteId: number; cards: number }> {
  return runOp('addNote', { notetypeId, deckId, fields, tags });
}

/** rslib `NoteFieldsCheckResponse.State`: the result of checking a note's
 *  fields before adding — mirrors Anki's Add screen duplicate check. */
export const NoteFieldState = {
  Normal: 0,
  Empty: 1,
  Duplicate: 2,
  MissingCloze: 3,
  NotetypeNotCloze: 4,
  FieldNotCloze: 5,
} as const;

/** Check a note's fields before adding — the same check Anki's Add screen runs
 *  via `Collection::note_fields_check`. Returns the state (normal / empty /
 *  duplicate / cloze issues). The UI uses this to warn the user before creating
 *  a duplicate note, which is the cause of 1-card sync divergences when the
 *  same content already exists on the server with a different GUID. */
export async function checkNoteFields(
  notetypeId: number,
  fields: string[],
): Promise<{ state: number }> {
  return runOp<{ state: number }>('checkNoteFields', { notetypeId, fields });
}

// --- Export -----------------------------------------------------------------

/** The absolute path + note count returned by a deck export. */
export type ExportResult = {
  /** Absolute filesystem path to the generated `.apkg` file. */
  path: string;
  /** Number of notes included in the package. */
  notes: number;
};

/** Export a deck (and its subdecks) to an `.apkg` package in the OS temp dir,
 *  like AnkiDroid's Export. Returns the file path for a share sheet. */
export async function exportDeck(
  deckId: number,
  deckName: string,
  options: { withScheduling?: boolean; withMedia?: boolean; withDeckConfigs?: boolean } = {},
): Promise<ExportResult> {
  return runOp<ExportResult>('exportDeck', {
    deckId,
    deckName,
    withScheduling: options.withScheduling ?? true,
    withMedia: options.withMedia ?? true,
    withDeckConfigs: options.withDeckConfigs ?? true,
  });
}

// --- Import -----------------------------------------------------------------

/** Summary of an `.apkg` import, mirroring rslib's ImportResponse log. */
export type ImportResult = {
  /** Notes newly added to the collection. */
  added: number;
  /** Existing notes whose fields were updated. */
  updated: number;
  /** Notes skipped as duplicates of existing first fields. */
  duplicates: number;
  /** Notes that conflicted (e.g. notetype mismatch) and were skipped. */
  conflicts: number;
  /** Total notes the package contained. */
  foundNotes: number;
};

/** Import an `.apkg` package into the collection — AnkiDroid's Import. The
 *  `packagePath` must be a real filesystem path rslib can open (use
 *  `pickFile`/`copyUriToTempPath` to resolve a picker selection or shared
 *  file URI to a path first). */
export async function importApkg(
  packagePath: string,
  options: { mergeNotetypes?: boolean; withScheduling?: boolean; withDeckConfigs?: boolean } = {},
): Promise<ImportResult> {
  return runOp<ImportResult>('importApkg', {
    packagePath,
    mergeNotetypes: options.mergeNotetypes ?? false,
    withScheduling: options.withScheduling ?? true,
    withDeckConfigs: options.withDeckConfigs ?? true,
  });
}

// --- Sync state (per-deck pending badges + stored credentials) ----------------

/** Per-deck unsynced card counts, mirroring the ForkiCards plugin's deck badges. */
export type PendingDeckChanges = {
  deckId: number;
  /** Cards created since the last sync (card id newer than `col.ls`). */
  added: number;
  /** Pre-existing cards reviewed/edited since the last sync. */
  changed: number;
};

export type PendingChanges = {
  /** rslib's authoritative collection-wide "local changes pending" signal. */
  hasChanges: boolean;
  /** rslib's last-sync timestamp (ms), or 0 if never synced. */
  lastSyncMs: number;
  decks: PendingDeckChanges[];
};

export async function getPendingChanges(): Promise<PendingChanges> {
  return runOp<PendingChanges>('pendingChanges');
}

/** Load persisted credentials for either bundled sync protocol. Older records
 * without a protocol are KelmaSync credentials for backward compatibility. */
export async function getStoredSyncAuth(): Promise<SyncAuth | null> {
  const raw = await runOp<unknown>('getSyncAuth');
  if (raw == null) return null;
  const result = decodeSyncAuth(raw, 'stored sync credentials');

  if (result.protocol === 'kelma') {
    const endpoint = result.endpoint.replace(/\/+$/, '');
    if ((LEGACY_SYNC_ENDPOINTS as readonly string[]).includes(endpoint)) {
      // The old ankiai.tech hostname and the canonical kelma.tech hostname reach
      // the same v2 service/token database. Preserve login while migrating URL.
      const migrated = { ...result, endpoint: DEFAULT_SYNC_ENDPOINT };
      await storeSyncAuth(migrated);
      return migrated;
    }
    return { ...result, endpoint };
  }
  return result;
}

/** Persist the sync host key, endpoint, and protocol so the home Sync button can sync
 * without re-prompting for a login. */
export async function storeSyncAuth(auth: SyncAuth): Promise<void> {
  await runOp('setSyncAuth', auth);
}

export async function clearStoredSyncAuth(): Promise<void> {
  await runOp('clearSyncAuth');
}

export type SyncProfileIdentity = { serverKey: string };

export function syncServerKey(
  auth: Pick<SyncAuth, 'protocol' | 'endpoint' | 'accountName'>,
): string {
  const endpoint = auth.endpoint.trim().replace(/\/+$/, '').toLowerCase();
  const accountName = auth.accountName?.trim().toLowerCase();
  return `${auth.protocol}:${endpoint}${accountName ? `:${accountName}` : ''}`;
}

function profileHash(value: string, seed: number): string {
  let hash = seed >>> 0;
  for (let index = 0; index < value.length; index += 1) {
    hash = Math.imul(hash ^ value.charCodeAt(index), 0x01000193) >>> 0;
  }
  return hash.toString(16).padStart(8, '0');
}

export function profileIdForSyncServer(
  auth: Pick<SyncAuth, 'protocol' | 'endpoint' | 'accountName'>,
): string {
  const key = syncServerKey(auth);
  return `sync-${profileHash(key, 0x811c9dc5)}${profileHash(key, 0x9e3779b9)}`;
}

export function resolveSyncProfileId(
  auth: Pick<SyncAuth, 'protocol' | 'endpoint' | 'profileId' | 'accountName'>,
  activeProfileId: string,
  activeIdentity: SyncProfileIdentity | null,
  registry: SyncProfileRegistry,
): string {
  if (auth.profileId) return auth.profileId;
  const serverKey = syncServerKey(auth);
  return registry[serverKey]
    ?? (activeIdentity?.serverKey === serverKey
      ? activeProfileId
      : profileIdForSyncServer(auth));
}

export async function getSyncProfileIdentity(): Promise<SyncProfileIdentity | null> {
  const value = await runOp<unknown>('getSyncProfileIdentity');
  if (!value || typeof value !== 'object') return null;
  const serverKey = (value as { serverKey?: unknown }).serverKey;
  return typeof serverKey === 'string' && serverKey ? { serverKey } : null;
}

export async function setSyncProfileIdentity(serverKey: string): Promise<void> {
  await runOp('setSyncProfileIdentity', { serverKey });
}

export type SyncProfileRegistry = Record<string, string>;

export async function getSyncProfileRegistry(): Promise<SyncProfileRegistry> {
  const value = await runOp<unknown>('getSyncProfileRegistry');
  if (!value || typeof value !== 'object') return {};
  return Object.fromEntries(
    Object.entries(value).filter(
      (entry): entry is [string, string] =>
        typeof entry[0] === 'string' &&
        typeof entry[1] === 'string' &&
        /^sync-[a-f0-9]{16}$|^default$/.test(entry[1]),
    ),
  );
}

export async function setSyncProfileRegistry(registry: SyncProfileRegistry): Promise<void> {
  await runOp('setSyncProfileRegistry', registry);
}

export async function getSchedulingMode(): Promise<SchedulingMode> {
  const value = await runOp<{ mode?: SchedulingMode }>('getSchedulingMode');
  return value.mode === 'local_anki' ? 'local_anki' : 'server_fsrs';
}

export async function setSchedulingMode(mode: SchedulingMode): Promise<void> {
  await runOp('setSchedulingMode', { mode });
}

// --- Inspect / compare (visible server state) ----------------------------------

/** Per-deck summary in a collection manifest. */
export type DeckManifest = {
  id: number;
  name: string;
  cards: number;
  notes: number;
  /** Max note modified time in this deck (unix seconds). */
  mod: number;
  /** `sha256:` + hex of the deck's `(guid, mod, flds)` tuples. Stable across
   *  collections (guid-keyed), so two collections with the same notes at the
   *  same mtimes produce the same hash → “in sync”. */
  hash: string;
};

/** Per-note entry in a collection manifest — the drill-in diff data. */
export type NoteManifest = {
  guid: string;
  nid: number;
  mid: number;
  mod: number;
  decks?: number[];
  cards_per_deck?: number[];
  hash?: string;
  preview?: string;
};

/** Media.db summary in a collection manifest. */
export type MediaManifest = {
  usn: number;
  files: number;
};

/** The normalized manifest returned by `localManifest` and by the native
 *  adapter over KelmaSync v2's `/v2/sync/manifest`. */
export type Manifest = {
  ts: number;
  mod: number;
  scm: number;
  usn: number;
  schema: number;
  decks: DeckManifest[];
  notes: NoteManifest[];
  media: MediaManifest;
};

/** The local collection's manifest, for diffing against the server's. */
export async function getLocalManifest(): Promise<Manifest> {
  return runOp<Manifest>('localManifest');
}

/** Fetch the server's read-only KelmaSync v2 manifest. */
export async function getServerManifest(
  auth: SyncAuth,
  since?: number,
): Promise<Manifest> {
  return runOp<Manifest>('serverManifest', since == null ? auth : { ...auth, since });
}

/** Full field/card content for one note, on either side. Mirrors the
 *  server's `NoteDetail` shape so the drill-in can diff field-by-field. */
export type NoteDetail = {
  guid: string;
  nid: number;
  mid: number;
  mod: number;
  flds: string;
  tags: string;
  cards: { ord: number; did: number }[];
};

export type WriteOutcome = {
  action: string;
  nid: number;
  usn: number;
  cards_added: number[];
  cards_deleted: number[];
};

/** Read one local note's full content (by nid, or guid fallback). */
export async function getLocalNoteDetail(
  nid: number,
  guid?: string,
): Promise<NoteDetail | null> {
  return runOp<NoteDetail | null>('localNoteDetail', { nid, guid: guid ?? '' });
}

/** Fetch one note's full content from its KelmaSync v2 GUID resource. */
export async function getServerNoteDetail(
  auth: SyncAuth,
  nid: number,
  guid?: string,
): Promise<NoteDetail | null> {
  return runOp<NoteDetail | null>('serverNoteDetail', {
    ...auth,
    nid,
    guid: guid ?? '',
  });
}

/** Force a local note onto its KelmaSync v2 GUID resource. */
export async function writeServerNote(
  auth: SyncAuth,
  note: NoteDetail,
): Promise<WriteOutcome> {
  return runOp<WriteOutcome>('writeServerNote', { ...auth, note });
}

/** Update a local note to match the server copy ("accept server"). */
export async function acceptServerNote(
  nid: number,
  server: NoteDetail,
): Promise<{ saved: boolean }> {
  return runOp<{ saved: boolean }>('acceptServerNote', { nid, server });
}

/** Assign a fresh GUID to a local note that has none. */
export async function generateNoteGuid(nid: number): Promise<{ guid: string }> {
  return runOp<{ guid: string }>('generateNoteGuid', { nid });
}

/** A per-deck diff classification used by the compare view. */
export type DeckDiff =
  | { status: 'in-sync'; deck: DeckManifest }
  | { status: 'local-newer'; deck: DeckManifest; server?: DeckManifest }
  | { status: 'server-newer'; deck: DeckManifest; local?: DeckManifest }
  | { status: 'server-only'; deck: DeckManifest }
  | { status: 'local-only'; deck: DeckManifest }
  | { status: 'conflict'; deck: DeckManifest; server: DeckManifest };

export type NoteDiffStatus =
  | 'in-sync'
  | 'conflict'
  | 'card-count'
  | 'local-newer'
  | 'server-newer'
  | 'local-only'
  | 'server-only'
  | 'local-extra'
  | 'server-extra';

export type NoteDiff = {
  guid: string;
  preview: string;
  status: NoteDiffStatus;
  local?: NoteManifest;
  server?: NoteManifest;
};

const MAX_FUTURE_SYNC_CLOCK_SKEW_SECONDS = 5 * 60;

type NewestManifestSide = 'local' | 'server';

/** Compare integer UTC modification epochs using the authenticated server
 * manifest clock. A local collection clock far in the future must not make an
 * upstream Immersion card appear stale forever. */
function newestManifestSide(
  localMod: number,
  serverMod: number,
  serverUtcNow: number,
): NewestManifestSide | null {
  const localIsFuture =
    serverUtcNow > 0 &&
    localMod > serverUtcNow + MAX_FUTURE_SYNC_CLOCK_SKEW_SECONDS;
  if (localIsFuture) {
    return serverMod > 0 ? 'server' : null;
  }
  if (localMod <= 0 || serverMod <= 0 || localMod === serverMod) {
    return null;
  }
  return localMod > serverMod ? 'local' : 'server';
}

/** Diff two manifests deck-by-deck (keyed by name, since ids differ across
 *  collections). Returns one entry per deck that exists on either side. */
function deckContentSignature(manifest: Manifest, deckId: number): string {
  const deck = manifest.decks.find(candidate => candidate.id === deckId);
  const notes = manifest.notes
    .filter(note => (note.decks ?? []).includes(deckId))
    .map(note => `${note.guid}\u0000${note.hash ?? ''}\u0000${cardCountInDeck(note, deckId)}`)
    .sort();
  return notes.length
    ? notes.join('\u0001')
    : `empty\u0000${deck?.cards ?? 0}\u0000${deck?.notes ?? 0}`;
}

export function diffManifests(local: Manifest, server: Manifest): DeckDiff[] {
  const localByName = new Map(local.decks.map(d => [d.name, d]));
  const serverByName = new Map(server.decks.map(d => [d.name, d]));
  const allNames = new Set([...localByName.keys(), ...serverByName.keys()]);
  const diffs: DeckDiff[] = [];
  for (const name of allNames) {
    const l = localByName.get(name);
    const s = serverByName.get(name);
    if (l && s) {
      if (deckContentSignature(local, l.id) === deckContentSignature(server, s.id)) {
        diffs.push({ status: 'in-sync', deck: l });
      } else {
        const newest = newestManifestSide(l.mod, s.mod, server.ts);
        if (newest === 'local') {
          diffs.push({ status: 'local-newer', deck: l, server: s });
        } else if (newest === 'server') {
          diffs.push({ status: 'server-newer', deck: s, local: l });
        } else {
          diffs.push({ status: 'conflict', deck: l, server: s });
        }
      }
    } else if (s) {
      diffs.push({ status: 'server-only', deck: s });
    } else if (l) {
      diffs.push({ status: 'local-only', deck: l });
    }
  }
  return diffs.sort((a, b) => a.deck.name.localeCompare(b.deck.name));
}

function cardCountInDeck(note: NoteManifest | undefined, deckId: number): number {
  if (!note) return 0;
  const decks = note.decks ?? [];
  const counts = note.cards_per_deck ?? [];
  return decks.reduce((total, did, i) => total + (did === deckId ? (counts[i] ?? 0) : 0), 0);
}

function groupNotesByGuid(notes: NoteManifest[], deckId: number): Map<string, NoteManifest[]> {
  const out = new Map<string, NoteManifest[]>();
  for (const note of notes) {
    if (!(note.decks ?? []).includes(deckId)) continue;
    const arr = out.get(note.guid) ?? [];
    arr.push(note);
    out.set(note.guid, arr);
  }
  return out;
}

function noteStatus(
  local: NoteManifest | undefined,
  server: NoteManifest | undefined,
  localDeckId: number,
  serverDeckId: number,
  serverUtcNow: number,
): NoteDiffStatus {
  if (local && server) {
    const fieldsMatch = local.hash === server.hash;
    if (fieldsMatch) {
      return cardCountInDeck(local, localDeckId) !== cardCountInDeck(server, serverDeckId)
        ? 'card-count'
        : 'in-sync';
    }
    const newest = newestManifestSide(local.mod, server.mod, serverUtcNow);
    if (newest === 'local') return 'local-newer';
    if (newest === 'server') return 'server-newer';
    return 'conflict';
  }
  return local ? 'local-only' : 'server-only';
}

export function diffDeckNotes(local: Manifest, server: Manifest, deckDiff: DeckDiff): NoteDiff[] {
  const localDeck = 'local' in deckDiff && deckDiff.local ? deckDiff.local : deckDiff.deck;
  const serverDeck = 'server' in deckDiff && deckDiff.server ? deckDiff.server : deckDiff.status === 'server-only' ? deckDiff.deck : undefined;
  if (!localDeck || !serverDeck) return [];

  const localByGuid = groupNotesByGuid(local.notes ?? [], localDeck.id);
  const serverByGuid = groupNotesByGuid(server.notes ?? [], serverDeck.id);
  const allGuids = new Set([...localByGuid.keys(), ...serverByGuid.keys()]);
  const out: NoteDiff[] = [];

  const append = (guid: string, localNote?: NoteManifest, serverNote?: NoteManifest, statusOverride?: NoteDiffStatus) => {
    const note = localNote ?? serverNote;
    out.push({
      guid,
      preview: note?.preview || '(no preview)',
      status:
        statusOverride ??
        noteStatus(
          localNote,
          serverNote,
          localDeck.id,
          serverDeck.id,
          server.ts,
        ),
      local: localNote,
      server: serverNote,
    });
  };

  for (const guid of allGuids) {
    const locals = [...(localByGuid.get(guid) ?? [])].sort((a, b) => (a.nid ?? 0) - (b.nid ?? 0));
    const servers = [...(serverByGuid.get(guid) ?? [])].sort((a, b) => (a.nid ?? 0) - (b.nid ?? 0));
    const hadLocal = locals.length > 0;
    const hadServer = servers.length > 0;

    while (locals.length && servers.length) {
      const localNote = locals.shift()!;
      const matchIdx = servers.findIndex(s => s.hash === localNote.hash && s.mod === localNote.mod);
      const serverNote = servers.splice(matchIdx >= 0 ? matchIdx : 0, 1)[0];
      append(guid, localNote, serverNote);
    }
    for (const localNote of locals) append(guid, localNote, undefined, hadServer ? 'local-extra' : 'local-only');
    for (const serverNote of servers) append(guid, undefined, serverNote, hadLocal ? 'server-extra' : 'server-only');
  }

  const priority: Record<NoteDiffStatus, number> = {
    conflict: 0,
    'card-count': 0,
    'local-newer': 1,
    'server-newer': 1,
    'local-extra': 2,
    'server-extra': 2,
    'local-only': 2,
    'server-only': 2,
    'in-sync': 3,
  };
  return out.sort((a, b) => priority[a.status] - priority[b.status] || a.preview.localeCompare(b.preview) || a.guid.localeCompare(b.guid));
}

/** Run a full incremental sync (collection + media) using stored credentials,
 * for the home-screen Sync button. Handles the full-sync case the server may
 * demand. Returns a one-line status string for the UI. */
export async function runSyncNow(
  auth: SyncAuth,
  onProgress: (status: string) => void = () => {},
): Promise<string> {
  onProgress('Checking collection changes…');
  const collectionRequest: SyncAuth & SyncCollectionOptions = { ...auth };
  if (auth.protocol === 'kelma') {
    collectionRequest.schedulingMode = await getSchedulingMode();
  }
  const outcome = await syncCollection(collectionRequest);
  const activeAuth = outcome.newEndpoint
    ? { ...auth, endpoint: outcome.newEndpoint }
    : auth;
  if (outcome.newEndpoint) {
    await storeSyncAuth(activeAuth);
  }
  if (outcome.required === 'fullSyncRequired') {
    // A full sync replaces one side wholesale (data loss risk — this is what
    // reverted freshly-reviewed cards to "new"). The headless home button must
    // not pick a direction; signal the app to open the Sync screen so the user
    // chooses upload vs download.
    throw new Error('FULL_SYNC_REQUIRED');
  }
  onProgress('Checking media…');
  const media = await syncMediaMonitored(activeAuth, progress => {
    if (progress.retrying) {
      onProgress(`Media connection interrupted — retrying (${progress.retrying})…`);
      return;
    }
    const byteDetail = progress.totalBytes > 0
      ? ` · ${(progress.transferredBytes / 1024 ** 3).toFixed(2)} GiB / ${(progress.totalBytes / 1024 ** 3).toFixed(2)} GiB`
      : '';
    onProgress(
      `Syncing media… ${progress.downloadedFiles.toLocaleString()} downloaded · ${progress.uploadedFiles.toLocaleString()} uploaded · ${progress.checked.toLocaleString()} checked${byteDetail}`,
    );
  });
  const collectionSummary =
    outcome.required === 'noChanges' ? 'no collection changes' : 'collection updated';
  const mediaSummary = `${media.files.toLocaleString()} media file${media.files === 1 ? '' : 's'}`;
  return `Synced (${collectionSummary}, ${mediaSummary}).`;
}

// --- Review / scheduling -----------------------------------------------------

/**
 * Set the deck that `getNextCard` pulls from (rslib's "current deck").
 * Descendant decks are included automatically, exactly like tapping a deck in
 * AnkiDroid to start its review session.
 */
export async function selectDeck(deckId: number): Promise<void> {
  await runOp('setDeck', { deckId });
}

export async function getNextCard(): Promise<NextCard> {
  return runOp<NextCard>('nextCard');
}

/**
 * Answer the current card. rslib recomputes the scheduling states from the card
 * id and the chosen rating, so the only inputs are the card, the rating, and
 * how long the answer took.
 */
export async function answerCard(
  cardId: number,
  rating: Rating,
  millisecondsTaken: number,
): Promise<void> {
  await runOp('answerCard', { cardId, rating, millisecondsTaken });
}

/** Answer and fetch the next rendered card in one native review operation. */
export async function answerCardAndGetNext(
  cardId: number,
  rating: Rating,
  millisecondsTaken: number,
): Promise<NextCard> {
  return runOp<NextCard>('answerAndNext', { cardId, rating, millisecondsTaken });
}

export type UndoStatus = {
  canUndo: boolean;
  /** Debug name of rslib's internal `Op` (e.g. "AnswerCard"), not localized. */
  operation: string | null;
};

/**
 * Whether there's a change to undo — an answered card, or a suspend/bury/
 * flag/delete from the card menu — so the reviewer can show/hide its "Undo"
 * control, matching the desktop client's Ctrl+Z availability.
 */
export async function getUndoStatus(): Promise<UndoStatus> {
  return runOp<UndoStatus>('undoStatus');
}

export type UndoResult = {
  undone: boolean;
  operation: string | null;
};

/**
 * Undo the last change, exactly like Ctrl+Z on the desktop client. rslib has
 * a single global undo stack, so if the last change was answering the current
 * card, the reviewer should reload the next card afterwards to show it again.
 */
export async function undo(): Promise<UndoResult> {
  return runOp<UndoResult>('undo');
}

// --- Sync (KelmaSync by default) --------------------------------------------

function invalidSyncPayload(kind: string): Error {
  const androidHint =
    Platform.OS === 'android'
      ? ' Rebuild the Android app so its native core matches the JavaScript bundle.'
      : '';
  return new Error(`The native core returned an invalid ${kind} response.${androidHint}`);
}

function decodeSyncAuth(value: unknown, kind = 'sync login'): SyncAuth {
  if (!value || typeof value !== 'object') throw invalidSyncPayload(kind);
  const auth = value as Partial<SyncAuth>;
  if (!auth.hkey || typeof auth.hkey !== 'string' || typeof auth.endpoint !== 'string') {
    throw invalidSyncPayload(kind);
  }
  return {
    hkey: auth.hkey,
    endpoint: auth.endpoint,
    protocol: auth.protocol === 'ankiweb' ? 'ankiweb' : 'kelma',
    ...(typeof auth.profileId === 'string' && auth.profileId
      ? { profileId: auth.profileId }
      : {}),
    ...(typeof auth.accountName === 'string' && auth.accountName
      ? { accountName: auth.accountName }
      : {}),
  };
}

export async function syncLogin(
  username: string,
  password: string,
  endpoint: string = DEFAULT_SYNC_ENDPOINT,
  protocol: SyncProtocol = 'kelma',
): Promise<SyncAuth> {
  return {
    ...decodeSyncAuth(
      await runOp<unknown>('syncLogin', { username, password, endpoint, protocol }),
    ),
    accountName: username.trim(),
  };
}

export type SyncCollectionOptions = {
  /** Explicit one-sync approval to discard local edits to server-deleted data. */
  allowDeletions?: boolean;
  /** Explicit resolution for tied content conflicts. */
  conflictPolicy?: 'server' | 'local';
  /** Whether pulled server FSRS projections overwrite local rslib scheduling. */
  schedulingMode?: SchedulingMode;
};

export async function syncCollection(
  auth: SyncAuth & SyncCollectionOptions,
): Promise<SyncOutcome> {
  const value = await runOp<unknown>('syncCollection', auth);
  if (!value || typeof value !== 'object') throw invalidSyncPayload('collection sync');
  const outcome = value as Partial<SyncOutcome>;
  if (
    !['noChanges', 'normalSyncRequired', 'fullSyncRequired'].includes(outcome.required ?? '') ||
    typeof outcome.uploadOk !== 'boolean' ||
    typeof outcome.downloadOk !== 'boolean' ||
    typeof outcome.serverMessage !== 'string' ||
    !(typeof outcome.newEndpoint === 'string' || outcome.newEndpoint === null)
  ) {
    throw invalidSyncPayload('collection sync');
  }
  return outcome as SyncOutcome;
}

export type MediaSyncResult = {
  files: number;
  bytes: number;
};

function isCount(value: unknown): value is number {
  return typeof value === 'number' && Number.isFinite(value) && value >= 0;
}

function decodeMediaSyncResult(value: unknown): MediaSyncResult {
  if (!value || typeof value !== 'object') throw invalidSyncPayload('media sync');
  const result = value as Partial<MediaSyncResult>;
  if (!isCount(result.files) || !isCount(result.bytes)) {
    throw invalidSyncPayload('media sync');
  }
  return { files: result.files, bytes: result.bytes };
}

export async function syncMedia(auth: SyncAuth): Promise<MediaSyncResult> {
  return decodeMediaSyncResult(await runOp<unknown>('syncMedia', auth));
}

/** Live progress of a background media sync (see `syncMediaMonitored`). */
export type MediaProgress = {
  done: boolean;
  ok?: boolean;
  error?: string;
  files?: number; // final total files on disk, once done
  bytes?: number; // final total bytes on disk, once done
  checked: number;
  downloadedFiles: number;
  downloadedDeletions: number;
  uploadedFiles: number;
  uploadedDeletions: number;
  /** Streamed payload bytes completed or currently in flight. */
  transferredBytes: number;
  /** Total payload bytes required by this media run. */
  totalBytes: number;
  totalFiles: number;
  transport: '' | 'anki' | 'ordinary' | 'tar';
  activeDownloads: number;
  preparedBatches: number;
  totalBatches: number;
  /** Set on the progress callback when a dropped connection is being retried. */
  retrying?: number;
};

/** A dropped/interrupted connection worth auto-resuming (media sync commits
 * progress per batch, so restarting picks up where it left off). */
function isTransientSyncError(message: string): boolean {
  return /network|transport|sending request|timed? ?out|timeout|connection|reset|closed|broken pipe|eof|502|503|504|522|524/i.test(
    message,
  );
}

function decodeMediaProgress(value: unknown): MediaProgress {
  if (!value || typeof value !== 'object') throw invalidSyncPayload('media progress');
  const progress = value as Partial<MediaProgress>;
  if (
    typeof progress.done !== 'boolean' ||
    !isCount(progress.checked) ||
    !isCount(progress.downloadedFiles) ||
    !isCount(progress.downloadedDeletions) ||
    !isCount(progress.uploadedFiles) ||
    !isCount(progress.uploadedDeletions) ||
    (progress.files !== undefined && !isCount(progress.files)) ||
    (progress.bytes !== undefined && !isCount(progress.bytes)) ||
    (progress.transferredBytes !== undefined && !isCount(progress.transferredBytes)) ||
    (progress.totalBytes !== undefined && !isCount(progress.totalBytes)) ||
    (progress.totalFiles !== undefined && !isCount(progress.totalFiles)) ||
    (progress.activeDownloads !== undefined && !isCount(progress.activeDownloads)) ||
    (progress.preparedBatches !== undefined && !isCount(progress.preparedBatches)) ||
    (progress.totalBatches !== undefined && !isCount(progress.totalBatches)) ||
    (progress.transport !== undefined &&
      !['', 'anki', 'ordinary', 'tar'].includes(progress.transport))
  ) {
    throw invalidSyncPayload('media progress');
  }
  return {
    ...(progress as MediaProgress),
    transferredBytes: progress.transferredBytes ?? 0,
    totalBytes: progress.totalBytes ?? 0,
    totalFiles: progress.totalFiles ?? 0,
    transport: progress.transport ?? '',
    activeDownloads: progress.activeDownloads ?? 0,
    preparedBatches: progress.preparedBatches ?? 0,
    totalBatches: progress.totalBatches ?? 0,
  };
}

async function syncMediaStart(auth: SyncAuth): Promise<void> {
  const value = await runOp<unknown>('syncMediaStart', auth);
  if (
    !value ||
    typeof value !== 'object' ||
    (value as { started?: unknown }).started !== true
  ) {
    throw invalidSyncPayload('media sync start');
  }
}

async function syncMediaPoll(): Promise<MediaProgress> {
  return decodeMediaProgress(await runOp<unknown>('syncMediaPoll'));
}

/**
 * Media sync with live progress. Runs the transfer on a background thread in the
 * core and polls it, invoking `onProgress` with running counts — so a large
 * (multi-GB) media download shows real activity instead of a frozen spinner.
 * Falls back to the blocking `syncMedia` on cores that predate the start/poll
 * ops (i.e. before the app is rebuilt).
 */
export async function syncMediaMonitored(
  auth: SyncAuth,
  onProgress: (p: MediaProgress) => void,
  intervalMs = 700,
): Promise<MediaSyncResult> {
  const sleep = (ms: number) => new Promise<void>(r => setTimeout(r, ms));
  // A big media library transferred over a metered/CDN connection can drop
  // mid-transfer. Media sync commits progress per batch, so we auto-restart on
  // a transient error and resume from where the server already has files.
  const maxAttempts = 6;
  let lastError: Error | null = null;

  for (let attempt = 1; attempt <= maxAttempts; attempt++) {
    try {
      try {
        await syncMediaStart(auth);
      } catch (error) {
        const message = error instanceof Error ? error.message : String(error);
        // Only old native builds need the blocking fallback. Errors from a
        // current core (including an already-running sync) must be surfaced;
        // falling back there can queue a second blocking transfer forever.
        if (/unknown session operation.*syncMediaStart/i.test(message)) {
          return syncMedia(auth);
        }
        throw error;
      }
      for (;;) {
        await sleep(intervalMs);
        const p = await syncMediaPoll();
        onProgress(p);
        if (p.done) {
          if (p.ok === false) {
            throw new Error(p.error ?? 'Media sync failed.');
          }
          return { files: p.files ?? 0, bytes: p.bytes ?? 0 };
        }
      }
    } catch (e) {
      lastError = e instanceof Error ? e : new Error(String(e));
      if (attempt < maxAttempts && isTransientSyncError(lastError.message)) {
        onProgress({
          done: false,
          checked: 0,
          downloadedFiles: 0,
          downloadedDeletions: 0,
          uploadedFiles: 0,
          uploadedDeletions: 0,
          transferredBytes: 0,
          totalBytes: 0,
          totalFiles: 0,
          transport: '',
          activeDownloads: 0,
          preparedBatches: 0,
          totalBatches: 0,
          retrying: attempt,
        });
        await sleep(2000);
        continue;
      }
      throw lastError;
    }
  }
  throw lastError ?? new Error('Media sync failed.');
}

export async function fullSync(
  auth: SyncAuth,
  upload: boolean,
): Promise<void> {
  await runOp('fullSync', { ...auth, upload });
}

/** Delete local collection content/media and v2 state while preserving the
 * stored KelmaSync account. The next v2 collection sync is a server-authoritative
 * fresh restore; no legacy Anki full-sync route is involved. */
export async function resetForV2Restore(): Promise<void> {
  await runOp('resetForV2Restore');
}

/**
 * Wipe this device's local media (files + media DB) so the next media sync has
 * nothing to push and instead downloads the server's copy.
 */
export async function resetMedia(): Promise<void> {
  await runOp('resetMedia');
}

/** Live progress of a background full collection sync (byte counts). */
export type FullSyncProgress = {
  done: boolean;
  ok?: boolean;
  error?: string;
  transferredBytes: number;
  totalBytes: number;
  /** Set on the progress callback when a dropped connection is being retried. */
  retrying?: number;
};

async function fullSyncStart(auth: SyncAuth, upload: boolean): Promise<void> {
  await runOp('fullSyncStart', {...auth, upload});
}

async function fullSyncPoll(): Promise<FullSyncProgress> {
  return runOp<FullSyncProgress>('fullSyncPoll');
}

/**
 * Full collection sync (`upload=false` downloads and replaces local) with live
 * byte progress. Runs on a background thread in the core and polls, so the
 * "replacing local collection" phase shows transferred/total bytes instead of
 * freezing. Falls back to the blocking `fullSync` on un-rebuilt cores.
 */
export async function fullSyncMonitored(
  auth: SyncAuth,
  upload: boolean,
  onProgress: (p: FullSyncProgress) => void,
  intervalMs = 500,
): Promise<void> {
  const sleep = (ms: number) => new Promise<void>(r => setTimeout(r, ms));
  const maxAttempts = 6;
  let lastError: Error | null = null;

  for (let attempt = 1; attempt <= maxAttempts; attempt++) {
    try {
      try {
        await fullSyncStart(auth, upload);
      } catch {
        await fullSync(auth, upload);
        return;
      }
      for (;;) {
        await sleep(intervalMs);
        const p = await fullSyncPoll();
        onProgress(p);
        if (p.done) {
          if (p.ok === false) {
            throw new Error(p.error ?? 'Full sync failed.');
          }
          return;
        }
      }
    } catch (e) {
      lastError = e instanceof Error ? e : new Error(String(e));
      if (attempt < maxAttempts && isTransientSyncError(lastError.message)) {
        onProgress({ done: false, retrying: attempt, transferredBytes: 0, totalBytes: 0 });
        await sleep(2000);
        continue;
      }
      throw lastError;
    }
  }
  throw lastError ?? new Error('Full sync failed.');
}
