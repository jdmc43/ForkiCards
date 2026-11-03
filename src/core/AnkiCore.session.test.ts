/**
 * Verifies the JSON contract the TS layer sends to / receives from the native
 * rslib bridge. The native module is mocked; we assert the wrappers encode
 * intent correctly and decode typed results.
 *
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

jest.mock('../../specs/NativeAnkiCore', () => ({
  __esModule: true,
  // Defined inside the factory so they exist when jest instantiates the mock.
  default: {
    getCoreInfo: jest.fn(),
    getActiveProfileId: jest.fn(),
    getAccountRegistry: jest.fn(),
    setAccountRegistry: jest.fn(),
    openCollection: jest.fn(),
    closeCollection: jest.fn(),
    runCollectionOp: jest.fn(),
  },
}));

import NativeAnkiCore from '../../specs/NativeAnkiCore';
import {
  answerCard,
  answerCardAndGetNext,
  fullSync,
  getActiveProfileId,
  getDeckTree,
  getMediaDir,
  getNextCard,
  getSyncAccounts,
  getStoredSyncAuth,
  openProfile,
  profileIdForSyncServer,
  resolveSyncProfileId,
  Rating,
  resetCard,
  resetForV2Restore,
  runSyncNow,
  selectDeck,
  setSyncAccounts,
  syncCollection,
  syncLogin,
  syncMedia,
  syncMediaMonitored,
} from './AnkiCore';
import { DEFAULT_SYNC_ENDPOINT } from '../config';

// The mocked module exposes plain jest.fns; cast away the strict Spec typing.
const native = NativeAnkiCore as unknown as {
  openCollection: jest.Mock<Promise<string>, [string]>;
  getAccountRegistry: jest.Mock<Promise<string>, []>;
  setAccountRegistry: jest.Mock<Promise<void>, [string]>;
  runCollectionOp: jest.Mock<Promise<string>, [string, string]>;
};

beforeEach(() => {
  native.openCollection.mockReset().mockResolvedValue('{"opened":true}');
  native.getAccountRegistry.mockReset().mockResolvedValue('[]');
  native.setAccountRegistry.mockReset().mockResolvedValue();
  native.runCollectionOp.mockReset().mockResolvedValue('{}');
});

describe('collection lifecycle', () => {
  it('reads the last native profile id', async () => {
    (NativeAnkiCore!.getActiveProfileId as jest.Mock).mockResolvedValueOnce('sync-123');
    await expect(getActiveProfileId()).resolves.toBe('sync-123');
  });

  it('opens the default profile by id (native resolves the path)', async () => {
    await openProfile();
    expect(native.openCollection).toHaveBeenCalledTimes(1);
    expect(JSON.parse(native.openCollection.mock.calls[0][0])).toEqual({
      profileId: 'default',
      timeZone: expect.any(String),
    });
  });
});

describe('review + scheduling', () => {
  it('decodes the next card and counts', async () => {
    native.runCollectionOp.mockResolvedValueOnce(
      JSON.stringify({
        counts: { new: 5, learning: 2, review: 9 },
        card: { cardId: 17, deckName: 'Arabic', question: 'q', answer: 'a', css: '' },
      }),
    );

    const next = await getNextCard();
    expect(native.runCollectionOp).toHaveBeenCalledWith('nextCard', '');
    expect(next.card?.cardId).toBe(17);
    expect(next.counts.review).toBe(9);
  });

  it('reports the chosen rating and elapsed time without touching scheduling', async () => {
    await answerCard(17, Rating.Good, 4200);
    expect(native.runCollectionOp).toHaveBeenCalledWith(
      'answerCard',
      JSON.stringify({ cardId: 17, rating: 2, millisecondsTaken: 4200 }),
    );
  });

  it('answers and fetches the next card in one native operation', async () => {
    native.runCollectionOp.mockResolvedValueOnce(
      JSON.stringify({ counts: { new: 1, learning: 0, review: 2 }, card: null }),
    );
    await expect(answerCardAndGetNext(17, Rating.Easy, 900)).resolves.toEqual({
      counts: { new: 1, learning: 0, review: 2 },
      card: null,
    });
    expect(native.runCollectionOp).toHaveBeenCalledWith(
      'answerAndNext',
      JSON.stringify({ cardId: 17, rating: 3, millisecondsTaken: 900 }),
    );
  });

  it('reads the deck tree', async () => {
    native.runCollectionOp.mockResolvedValueOnce(
      JSON.stringify({
        deckId: 1,
        name: 'Default',
        level: 0,
        collapsed: false,
        filtered: false,
        newCount: 0,
        learnCount: 0,
        reviewCount: 0,
        children: [],
      }),
    );
    const tree = await getDeckTree();
    expect(native.runCollectionOp).toHaveBeenCalledWith('deckTree', '');
    expect(tree.name).toBe('Default');
  });

  it('resets card scheduling through rslib', async () => {
    native.runCollectionOp.mockResolvedValueOnce(JSON.stringify({ reset: true }));
    await expect(resetCard(42)).resolves.toEqual({ reset: true });
    expect(native.runCollectionOp).toHaveBeenCalledWith(
      'resetCard',
      JSON.stringify({ cardId: 42 }),
    );
  });

  it('sets the current deck before review', async () => {
    await selectDeck(42);
    expect(native.runCollectionOp).toHaveBeenCalledWith(
      'setDeck',
      JSON.stringify({ deckId: 42 }),
    );
  });

  it('exposes the collection media directory for audio playback', async () => {
    native.runCollectionOp.mockResolvedValueOnce(JSON.stringify({ dir: '/data/media' }));
    const dir = await getMediaDir();
    expect(native.runCollectionOp).toHaveBeenCalledWith('mediaDir', '');
    expect(dir).toBe('/data/media');
  });
});

describe('sync protocols', () => {
  it('stores device-local account metadata', async () => {
    const accounts = [{
      profileId: 'sync-1234567890abcdef',
      accountName: 'person@example.com',
      endpoint: 'https://sync.example.com',
      protocol: 'kelma' as const,
    }];
    native.getAccountRegistry.mockResolvedValueOnce(JSON.stringify(accounts));
    await expect(getSyncAccounts()).resolves.toEqual(accounts);
    await setSyncAccounts(accounts);
    expect(native.setAccountRegistry).toHaveBeenCalledWith(JSON.stringify(accounts));
  });

  it('assigns stable, separate collection ids to different sync servers', () => {
    const first = profileIdForSyncServer({
      protocol: 'kelma',
      endpoint: 'https://sync.one.test',
    });
    expect(first).toBe(profileIdForSyncServer({
      protocol: 'kelma',
      endpoint: 'https://sync.one.test/',
    }));
    expect(first).not.toBe(profileIdForSyncServer({
      protocol: 'ankiweb',
      endpoint: 'https://sync.one.test/',
    }));
    expect(first).not.toBe(profileIdForSyncServer({
      protocol: 'kelma',
      endpoint: 'https://sync.two.test',
    }));
    expect(profileIdForSyncServer({
      protocol: 'kelma',
      endpoint: 'https://sync.one.test',
      accountName: 'one@example.com',
    })).not.toBe(profileIdForSyncServer({
      protocol: 'kelma',
      endpoint: 'https://sync.one.test',
      accountName: 'two@example.com',
    }));

    const firstKey = 'kelma:https://sync.one.test';
    expect(resolveSyncProfileId(
      { protocol: 'kelma', endpoint: 'https://sync.one.test' },
      'sync-current',
      { serverKey: 'kelma:https://sync.two.test' },
      { [firstKey]: 'default' },
    )).toBe('default');
    expect(resolveSyncProfileId(
      { protocol: 'kelma', endpoint: 'https://sync.two.test' },
      'default',
      { serverKey: firstKey },
      { [firstKey]: 'default' },
    )).not.toBe('default');
  });

  const kelmaAuth = {
    hkey: 'abc',
    endpoint: DEFAULT_SYNC_ENDPOINT,
    protocol: 'kelma' as const,
  };

  it('defaults login to KelmaSync v2', async () => {
    native.runCollectionOp.mockResolvedValueOnce(JSON.stringify(kelmaAuth));
    const auth = await syncLogin('user', 'pass');
    expect(native.runCollectionOp).toHaveBeenCalledWith(
      'syncLogin',
      JSON.stringify({
        username: 'user',
        password: 'pass',
        endpoint: DEFAULT_SYNC_ENDPOINT,
        protocol: 'kelma',
      }),
    );
    expect(auth).toEqual({ ...kelmaAuth, accountName: 'user' });
  });

  it('passes a custom endpoint to the standard Anki protocol', async () => {
    const ankiAuth = {
      hkey: 'host-key',
      endpoint: 'https://anki.example.test/',
      protocol: 'ankiweb' as const,
    };
    native.runCollectionOp.mockResolvedValueOnce(JSON.stringify(ankiAuth));

    await expect(
      syncLogin('user', 'pass', ankiAuth.endpoint, 'ankiweb'),
    ).resolves.toEqual({ ...ankiAuth, accountName: 'user' });
    expect(native.runCollectionOp).toHaveBeenCalledWith(
      'syncLogin',
      JSON.stringify({
        username: 'user',
        password: 'pass',
        endpoint: ankiAuth.endpoint,
        protocol: 'ankiweb',
      }),
    );
  });

  it('rejects an invalid login payload instead of continuing with undefined credentials', async () => {
    native.runCollectionOp.mockResolvedValueOnce('{}');
    await expect(syncLogin('user', 'pass')).rejects.toThrow(
      'invalid sync login response',
    );
  });

  it('migrates the old Kelma production hostname without discarding its token', async () => {
    native.runCollectionOp
      .mockResolvedValueOnce(
        JSON.stringify({ hkey: 'abc', endpoint: 'https://sync2.ankiai.tech' }),
      )
      .mockResolvedValueOnce('{}');

    await expect(getStoredSyncAuth()).resolves.toEqual(kelmaAuth);
    expect(native.runCollectionOp).toHaveBeenNthCalledWith(1, 'getSyncAuth', '');
    expect(native.runCollectionOp).toHaveBeenNthCalledWith(
      2,
      'setSyncAuth',
      JSON.stringify(kelmaAuth),
    );
  });

  it('preserves custom Anki-compatible server credentials', async () => {
    const stored = {
      hkey: 'host-key',
      endpoint: 'https://anki.example.test/custom/',
      protocol: 'ankiweb',
    };
    native.runCollectionOp.mockResolvedValueOnce(JSON.stringify(stored));
    await expect(getStoredSyncAuth()).resolves.toEqual(stored);
    expect(native.runCollectionOp).toHaveBeenCalledTimes(1);
  });

  it('passes protocol auth through for a normal sync', async () => {
    native.runCollectionOp.mockResolvedValueOnce(
      JSON.stringify({
        required: 'noChanges',
        uploadOk: false,
        downloadOk: false,
        serverMessage: '',
        newEndpoint: null,
      }),
    );
    const outcome = await syncCollection(kelmaAuth);
    expect(outcome.required).toBe('noChanges');
  });

  it('reports media totals separately from collection sync', async () => {
    native.runCollectionOp.mockResolvedValueOnce(
      JSON.stringify({ files: 123, bytes: 456789 }),
    );
    const result = await syncMedia(kelmaAuth);
    expect(native.runCollectionOp).toHaveBeenCalledWith(
      'syncMedia',
      JSON.stringify(kelmaAuth),
    );
    expect(result).toEqual({ files: 123, bytes: 456789 });
  });

  it('does not start a blocking media sync when a background sync is already running', async () => {
    native.runCollectionOp.mockRejectedValueOnce(new Error('a media sync is already running'));
    await expect(syncMediaMonitored(kelmaAuth, jest.fn(), 0)).rejects.toThrow(
      'already running',
    );
    expect(native.runCollectionOp).toHaveBeenCalledTimes(1);
    expect(native.runCollectionOp).toHaveBeenCalledWith(
      'syncMediaStart',
      JSON.stringify(kelmaAuth),
    );
  });

  it('uses blocking media sync only with an older native build', async () => {
    native.runCollectionOp
      .mockRejectedValueOnce(new Error("unknown session operation 'syncMediaStart'"))
      .mockResolvedValueOnce(JSON.stringify({ files: 2, bytes: 3 }));
    await expect(syncMediaMonitored(kelmaAuth, jest.fn(), 0)).resolves.toEqual({
      files: 2,
      bytes: 3,
    });
    expect(native.runCollectionOp).toHaveBeenNthCalledWith(
      2,
      'syncMedia',
      JSON.stringify(kelmaAuth),
    );
  });

  it('labels media directions explicitly during home-screen sync', async () => {
    native.runCollectionOp
      .mockResolvedValueOnce('{}')
      .mockResolvedValueOnce(JSON.stringify({
        required: 'noChanges',
        uploadOk: false,
        downloadOk: false,
        serverMessage: '',
        newEndpoint: null,
      }))
      .mockResolvedValueOnce(JSON.stringify({ started: true }))
      .mockResolvedValueOnce(JSON.stringify({
        done: true,
        ok: true,
        files: 12,
        bytes: 4096,
        checked: 9,
        downloadedFiles: 7,
        downloadedDeletions: 0,
        uploadedFiles: 2,
        uploadedDeletions: 0,
        transferredBytes: 1024,
        totalBytes: 4096,
        totalFiles: 12,
        transport: 'ordinary',
        activeDownloads: 0,
        preparedBatches: 0,
        totalBatches: 0,
      }));
    const onProgress = jest.fn();

    await runSyncNow(kelmaAuth, onProgress);

    expect(onProgress).toHaveBeenCalledWith(
      'Syncing media… 7 downloaded · 2 uploaded · 9 checked · 0.00 GiB / 0.00 GiB',
    );
  });

  it('decodes streamed Kelma media byte and TAR progress', async () => {
    native.runCollectionOp
      .mockResolvedValueOnce(JSON.stringify({ started: true }))
      .mockResolvedValueOnce(JSON.stringify({
        done: true,
        ok: true,
        files: 2,
        bytes: 3,
        checked: 1,
        downloadedFiles: 1,
        downloadedDeletions: 0,
        uploadedFiles: 0,
        uploadedDeletions: 0,
        transferredBytes: 1024,
        totalBytes: 4096,
        totalFiles: 4,
        transport: 'tar',
        activeDownloads: 1,
        preparedBatches: 2,
        totalBatches: 5,
      }));
    const onProgress = jest.fn();

    await expect(syncMediaMonitored(kelmaAuth, onProgress, 0)).resolves.toEqual({
      files: 2,
      bytes: 3,
    });
    expect(onProgress).toHaveBeenCalledWith(expect.objectContaining({
      transferredBytes: 1024,
      totalBytes: 4096,
      totalFiles: 4,
      transport: 'tar',
      activeDownloads: 1,
      preparedBatches: 2,
      totalBatches: 5,
    }));
  });

  it('rejects malformed monitored progress instead of formatting undefined counters', async () => {
    native.runCollectionOp
      .mockResolvedValueOnce(JSON.stringify({ started: true }))
      .mockResolvedValueOnce('{}');

    await expect(syncMediaMonitored(kelmaAuth, jest.fn(), 0)).rejects.toThrow(
      'invalid media progress response',
    );
  });

  it('resets local v2 content without invoking a server route', async () => {
    await resetForV2Restore();
    expect(native.runCollectionOp).toHaveBeenCalledWith('resetForV2Restore', '');
  });

  it('encodes protocol and direction for a full sync', async () => {
    await fullSync(kelmaAuth, false);
    expect(native.runCollectionOp).toHaveBeenCalledWith(
      'fullSync',
      JSON.stringify({ ...kelmaAuth, upload: false }),
    );
  });
});
