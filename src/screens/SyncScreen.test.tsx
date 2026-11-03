/**
 * Sync progress UI contract.
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

jest.mock('../core/AnkiCore', () => ({
  fullSyncMonitored: jest.fn(),
  resetForV2Restore: jest.fn().mockResolvedValue(undefined),
  resetMedia: jest.fn().mockResolvedValue(undefined),
  getSchedulingMode: jest.fn().mockResolvedValue('server_fsrs'),
  syncCollection: jest.fn().mockResolvedValue({
    required: 'noChanges',
    uploadOk: false,
    downloadOk: false,
    serverMessage: '',
    newEndpoint: null,
  }),
  syncLogin: jest.fn().mockResolvedValue({
    hkey: 'key',
    endpoint: 'http://127.0.0.1:8080',
    protocol: 'kelma',
  }),
  syncMediaMonitored: jest.fn().mockResolvedValue({ files: 123, bytes: 1024 }),
}));

import React from 'react';
import { Alert } from 'react-native';
import ReactTestRenderer from 'react-test-renderer';
import {
  fullSyncMonitored,
  resetForV2Restore,
  syncCollection,
  syncLogin,
  syncMediaMonitored,
} from '../core/AnkiCore';
import { SyncScreen } from './SyncScreen';

const syncCollectionMock = syncCollection as jest.Mock;
const syncLoginMock = syncLogin as jest.Mock;
const syncMediaMock = syncMediaMonitored as jest.Mock;
const resetForV2RestoreMock = resetForV2Restore as jest.Mock;
const fullSyncMock = fullSyncMonitored as jest.Mock;

beforeEach(() => {
  syncLoginMock.mockReset().mockResolvedValue({
    hkey: 'key',
    endpoint: 'https://sync2.kelma.tech',
    protocol: 'kelma',
  });
  syncCollectionMock.mockReset();
  syncCollectionMock.mockResolvedValue({
    required: 'noChanges',
    uploadOk: false,
    downloadOk: false,
    serverMessage: '',
    newEndpoint: null,
  });
  syncMediaMock.mockReset();
  syncMediaMock.mockResolvedValue({ files: 123, bytes: 1024 });
  resetForV2RestoreMock.mockReset().mockResolvedValue(undefined);
  fullSyncMock.mockReset();
});

// Flush the awaited sign-in -> collection -> media promise chain.
async function flush() {
  for (let i = 0; i < 10; i++) {
    await Promise.resolve();
  }
}

test('shows collection and media progress with final on-disk totals', async () => {
  let renderer!: ReactTestRenderer.ReactTestRenderer;
  await ReactTestRenderer.act(async () => {
    renderer = ReactTestRenderer.create(
      <SyncScreen onSynced={jest.fn()} onSignedIn={jest.fn()} onSignedOut={jest.fn()} />,
    );
  });

  await ReactTestRenderer.act(async () => {
    renderer.root.findByProps({ placeholder: 'Email' }).props.onChangeText('user@example.com');
    renderer.root.findByProps({ placeholder: 'Password' }).props.onChangeText('pass');
  });

  await ReactTestRenderer.act(async () => {
    renderer.root
      .findByProps({ accessibilityLabel: 'Sync collection and media' })
      .props.onPress();
    await flush();
  });

  const output = JSON.stringify(renderer.toJSON());
  expect(output).toContain('No collection changes');
  expect(output).toContain('123 files · 1.0 KiB');
  expect(output).toContain('Sync complete in');
});

test('logs streamed GiB and prepared TAR progress without media names', async () => {
  syncMediaMock.mockImplementationOnce(async (_auth, onProgress) => {
    onProgress({
      done: false,
      checked: 100,
      downloadedFiles: 80,
      downloadedDeletions: 0,
      uploadedFiles: 0,
      uploadedDeletions: 0,
      transferredBytes: 1024 ** 3,
      totalBytes: 2 * 1024 ** 3,
      totalFiles: 200,
      transport: 'tar',
      activeDownloads: 1,
      preparedBatches: 2,
      totalBatches: 5,
    });
    return { files: 123, bytes: 1024 };
  });
  let renderer!: ReactTestRenderer.ReactTestRenderer;
  await ReactTestRenderer.act(async () => {
    renderer = ReactTestRenderer.create(
      <SyncScreen onSynced={jest.fn()} onSignedIn={jest.fn()} onSignedOut={jest.fn()} />,
    );
  });
  await ReactTestRenderer.act(async () => {
    renderer.root.findByProps({ placeholder: 'Email' }).props.onChangeText('user@example.com');
    renderer.root.findByProps({ placeholder: 'Password' }).props.onChangeText('pass');
  });
  await ReactTestRenderer.act(async () => {
    renderer.root
      .findByProps({ accessibilityLabel: 'Sync collection and media' })
      .props.onPress();
    await flush();
  });

  const output = JSON.stringify(renderer.toJSON());
  expect(output).toContain('1.00 GiB / 2.00 GiB');
  expect(output).toContain('80 downloaded · 0 uploaded');
  expect(output).toContain('prepared 2 / 5');
  expect(output).toContain('downloading 1');
  expect(output).not.toContain('X-Amz-');
});

test('selects the Anki protocol and sends the user-entered server URL', async () => {
  syncLoginMock.mockResolvedValueOnce({
    hkey: 'host-key',
    endpoint: 'https://anki.example.test/custom/',
    protocol: 'ankiweb',
  });
  let renderer!: ReactTestRenderer.ReactTestRenderer;
  await ReactTestRenderer.act(async () => {
    renderer = ReactTestRenderer.create(
      <SyncScreen onSynced={jest.fn()} onSignedIn={jest.fn()} onSignedOut={jest.fn()} />,
    );
  });
  await ReactTestRenderer.act(async () => {
    renderer.root
      .findByProps({ accessibilityLabel: 'Use AnkiWeb sync protocol' })
      .props.onPress();
  });

  await ReactTestRenderer.act(async () => {
    renderer.root
      .findByProps({ placeholder: 'https://sync.example.com/' })
      .props.onChangeText('https://anki.example.test/custom');
    renderer.root
      .findByProps({ placeholder: 'Username or email' })
      .props.onChangeText('anki-user');
    renderer.root.findByProps({ placeholder: 'Password' }).props.onChangeText('pass');
  });
  await ReactTestRenderer.act(async () => {
    renderer.root
      .findByProps({ accessibilityLabel: 'Sync collection and media' })
      .props.onPress();
    await flush();
  });

  expect(syncLoginMock).toHaveBeenCalledWith(
    'anki-user',
    'pass',
    'https://anki.example.test/custom/',
    'ankiweb',
  );
});

test('starts signed-in when credentials are already persisted (no re-login)', async () => {
  let renderer!: ReactTestRenderer.ReactTestRenderer;
  await ReactTestRenderer.act(async () => {
    renderer = ReactTestRenderer.create(
      <SyncScreen
        onSynced={jest.fn()}
        onSignedIn={jest.fn()} onSignedOut={jest.fn()}
        initialAuth={{
          hkey: 'key',
          endpoint: 'http://127.0.0.1:8080',
          protocol: 'kelma',
        }}
      />,
    );
  });

  // No login form (email field) is shown, and the "Sync now" affordance is used.
  expect(renderer.root.findAllByProps({ placeholder: 'Email' })).toHaveLength(0);
  const output = JSON.stringify(renderer.toJSON());
  expect(output).toContain('Signed in');
  expect(output).toContain('Sync now');
});

test('reset uses the v2 local-reset route instead of legacy full sync', async () => {
  const alert = jest.spyOn(Alert, 'alert').mockImplementation((
    _title,
    _message,
    buttons,
  ) => {
    buttons?.find(button => button.text === 'Reset & download')?.onPress?.();
  });
  let renderer!: ReactTestRenderer.ReactTestRenderer;
  await ReactTestRenderer.act(async () => {
    renderer = ReactTestRenderer.create(
      <SyncScreen
        onSynced={jest.fn()}
        onSignedIn={jest.fn()}
        onSignedOut={jest.fn()}
        initialAuth={{
          hkey: 'key',
          endpoint: 'https://sync2.kelma.tech',
          protocol: 'kelma',
        }}
      />,
    );
  });
  await ReactTestRenderer.act(async () => {
    renderer.root
      .findByProps({ accessibilityLabel: 'Reset and download from server' })
      .props.onPress();
    await flush();
  });

  expect(resetForV2RestoreMock).toHaveBeenCalledTimes(1);
  expect(syncCollectionMock).toHaveBeenCalledTimes(1);
  expect(fullSyncMock).not.toHaveBeenCalled();
  expect(syncMediaMock).toHaveBeenCalledTimes(1);
  alert.mockRestore();
});

test('Anki-compatible reset uses a standard full download, not the v2 reset route', async () => {
  const alert = jest.spyOn(Alert, 'alert').mockImplementation((
    _title,
    _message,
    buttons,
  ) => {
    buttons?.find(button => button.text === 'Reset & download')?.onPress?.();
  });
  let renderer!: ReactTestRenderer.ReactTestRenderer;
  await ReactTestRenderer.act(async () => {
    renderer = ReactTestRenderer.create(
      <SyncScreen
        onSynced={jest.fn()}
        onSignedIn={jest.fn()}
        onSignedOut={jest.fn()}
        initialAuth={{
          hkey: 'host-key',
          endpoint: 'https://sync.ankiweb.net/',
          protocol: 'ankiweb',
        }}
      />,
    );
  });
  await ReactTestRenderer.act(async () => {
    renderer.root
      .findByProps({ accessibilityLabel: 'Reset and download from server' })
      .props.onPress();
    await flush();
  });

  expect(fullSyncMock).toHaveBeenCalledWith(
    expect.objectContaining({ protocol: 'ankiweb' }),
    false,
    expect.any(Function),
  );
  expect(resetForV2RestoreMock).not.toHaveBeenCalled();
  expect(syncCollectionMock).not.toHaveBeenCalled();
  alert.mockRestore();
});

test('requires one-sync approval before discarding local work on server deletion', async () => {
  syncCollectionMock
    .mockRejectedValueOnce(new Error('KELMA_DELETION_CONFIRM:card Arabic:0'))
    .mockResolvedValueOnce({
      required: 'normalSyncRequired',
      uploadOk: false,
      downloadOk: false,
      serverMessage: 'applied deletion',
      newEndpoint: null,
    });
  const alert = jest.spyOn(Alert, 'alert').mockImplementation((
    _title,
    _message,
    buttons,
  ) => {
    buttons?.find(button => button.text === 'Delete locally')?.onPress?.();
  });

  let renderer!: ReactTestRenderer.ReactTestRenderer;
  await ReactTestRenderer.act(async () => {
    renderer = ReactTestRenderer.create(
      <SyncScreen
        onSynced={jest.fn()}
        onSignedIn={jest.fn()}
        onSignedOut={jest.fn()}
        initialAuth={{
          hkey: 'key',
          endpoint: 'https://sync2.kelma.tech',
          protocol: 'kelma',
        }}
      />,
    );
  });
  await ReactTestRenderer.act(async () => {
    renderer.root
      .findByProps({ accessibilityLabel: 'Sync collection and media' })
      .props.onPress();
    await flush();
  });

  expect(alert).toHaveBeenCalledWith(
    'Server deleted synced items',
    expect.stringContaining('card Arabic:0'),
    expect.any(Array),
    expect.any(Object),
  );
  expect(syncCollectionMock).toHaveBeenCalledTimes(2);
  expect(syncCollectionMock.mock.calls[1][0]).toMatchObject({
    allowDeletions: true,
  });
  alert.mockRestore();
});

test('lists and switches between saved accounts', async () => {
  const first = {
    profileId: 'sync-1111111111111111',
    accountName: 'one@example.com',
    endpoint: 'https://sync.example.test',
    protocol: 'kelma' as const,
  };
  const second = {
    profileId: 'sync-2222222222222222',
    accountName: 'two@example.com',
    endpoint: 'https://sync.example.test',
    protocol: 'kelma' as const,
  };
  const secondAuth = { ...second, hkey: 'second-key' };
  const onSelectAccount = jest.fn().mockResolvedValue(secondAuth);
  let renderer!: ReactTestRenderer.ReactTestRenderer;
  await ReactTestRenderer.act(async () => {
    renderer = ReactTestRenderer.create(
      <SyncScreen
        onSynced={jest.fn()}
        onSignedIn={jest.fn()}
        onSignedOut={jest.fn()}
        accounts={[first, second]}
        activeProfileId={first.profileId}
        onSelectAccount={onSelectAccount}
        initialAuth={{ ...first, hkey: 'first-key' }}
      />,
    );
  });

  await ReactTestRenderer.act(async () => {
    renderer.root
      .findByProps({ accessibilityLabel: 'Switch to two@example.com' })
      .props.onPress();
    await flush();
  });

  expect(onSelectAccount).toHaveBeenCalledWith(second);
  expect(JSON.stringify(renderer.toJSON())).toContain('two@example.com');
});
