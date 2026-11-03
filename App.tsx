/**
 * ForkiCards
 * SPDX-License-Identifier: AGPL-3.0-or-later
 *
 * App shell: opens the active profile's
 * collection, then hands off to decks, sync, settings, or the reviewer.
 */

import { useCallback, useEffect, useState, type ReactNode } from 'react';
import {
  ActivityIndicator,
  Alert,
  Linking,
  Platform,
  Pressable,
  StatusBar,
  StyleSheet,
  Text,
  View,
} from 'react-native';
import { SafeAreaProvider, SafeAreaView } from 'react-native-safe-area-context';
import {
  clearStoredSyncAuth,
  getActiveProfileId,
  getCoreInfo,
  getSchedulingMode,
  getStoredSyncAuth,
  getSyncAccounts,
  getSyncProfileIdentity,
  getSyncProfileRegistry,
  importApkg,
  openProfile,
  resolveSyncProfileId,
  runSyncNow,
  selectDeck,
  setSchedulingMode as persistSchedulingMode,
  setSyncAccounts as persistSyncAccounts,
  setSyncProfileIdentity,
  setSyncProfileRegistry,
  storeSyncAuth,
  syncServerKey,
  type SchedulingMode,
  type SyncAccount,
  type SyncAuth,
  type SyncProfileIdentity,
  type SyncProfileRegistry,
} from './src/core/AnkiCore';
import { copyUriToTempPath, downloadUrlToTempPath, looksLikeApkgUrl, pickFile } from './src/core/Share';
import { CardDetailScreen } from './src/screens/CardDetailScreen';
import { DeckInspectorScreen } from './src/screens/DeckInspectorScreen';
import { NoteEditorScreen } from './src/screens/NoteEditorScreen';
import { AddNoteScreen } from './src/screens/AddNoteScreen';
import { DeckListScreen } from './src/screens/DeckListScreen';
import { ReviewerScreen } from './src/screens/ReviewerScreen';
import { SettingsScreen } from './src/screens/SettingsScreen';
import { StatisticsScreen } from './src/screens/StatisticsScreen';
import { SyncScreen } from './src/screens/SyncScreen';
import { palette, radius, spacing } from './src/screens/theme';
import { DeckIcon, SettingsIcon, StatsIcon, SyncIcon } from './src/screens/TabIcons';
import { availableMobileUpdate } from './src/update';

let updatePromptShown = false;

type Boot =
  | { kind: 'loading' }
  | { kind: 'ready' }
  | { kind: 'error'; reason: string };

type MainScreen = 'decks' | 'stats' | 'sync' | 'settings';
type Screen =
  | { name: MainScreen }
  | { name: 'review'; deckId: number; deckName: string }
  | { name: 'deckInspector'; deckId: number; deckName: string }
  | { name: 'cardDetail'; cardId: number; deckId: number; deckName: string }
  | {
      name: 'noteEditor';
      cardId: number;
      returnTo: 'review' | 'cardDetail';
      deckId: number;
      deckName: string;
    }
  | { name: 'addNote'; deckId: number; deckName: string };

function App() {
  const [boot, setBoot] = useState<Boot>({ kind: 'loading' });
  const [screen, setScreen] = useState<Screen>({ name: 'decks' });
  const [deckReloadToken, setDeckReloadToken] = useState(0);
  const [autoplayAudio, setAutoplayAudio] = useState(true);
  const [schedulingMode, setSchedulingMode] = useState<SchedulingMode>('server_fsrs');

  // Persisted sync credentials, so the home Sync button works without
  // re-prompting for a login. Loaded from the collection's config store after
  // the collection opens; updated by SyncScreen on a successful sign-in.
  const [syncAuth, setSyncAuth] = useState<SyncAuth | null>(null);
  const [syncAccounts, setSyncAccounts] = useState<SyncAccount[]>([]);
  const [activeProfileId, setActiveProfileId] = useState('default');
  const [syncProfileIdentity, setSyncProfileIdentityState] =
    useState<SyncProfileIdentity | null>(null);
  const [syncProfileRegistry, setSyncProfileRegistryState] =
    useState<SyncProfileRegistry>({});
  const [syncState, setSyncState] = useState<'idle' | 'syncing' | 'error' | 'done'>('idle');
  const [syncStatus, setSyncStatus] = useState<string | null>(null);

  // Run an incremental sync (collection + media) using the stored credentials.
  // If the user has never signed in, fall through to the Sync/Account screen
  // instead. Bumps the deck reload token so badges refresh afterwards.
  const syncNow = useCallback(() => {
    if (!syncAuth) {
      setScreen({ name: 'sync' });
      return;
    }
    setSyncState('syncing');
    setSyncStatus('Syncing collection and media…');
    runSyncNow(syncAuth, setSyncStatus)
      .then(summary => {
        setSyncState('done');
        setSyncStatus(summary);
        setDeckReloadToken(token => token + 1);
      })
      .catch(error => {
        const msg = error instanceof Error ? error.message : String(error);
        // A full sync needs an explicit upload/download choice — send the user
        // to the Sync screen to make it, rather than failing or picking blindly.
        if (msg === 'FULL_SYNC_REQUIRED') {
          setSyncState('idle');
          setSyncStatus(null);
          // The standard Anki server may assign a redirected sync host during
          // the status check. Reload the persisted auth before opening the
          // interactive full-sync chooser so it uses that assigned endpoint.
          getStoredSyncAuth()
            .then(latest => {
              if (latest) setSyncAuth(latest);
            })
            .finally(() => setScreen({ name: 'sync' }));
          return;
        }
        setSyncState('error');
        setSyncStatus(msg);
      });
  }, [syncAuth]);

  const onSignedIn = useCallback(async (auth: SyncAuth): Promise<SyncAuth> => {
    const requestedServerKey = syncServerKey(auth);
    // Redirected Anki hosts retain the original profile identity. A fresh login
    // has no profileId and is matched/created from the URL the user selected.
    const profileServerKey = auth.profileId
      ? (syncProfileIdentity?.serverKey ?? requestedServerKey)
      : requestedServerKey;
    const legacyServerKey = syncServerKey({
      protocol: auth.protocol,
      endpoint: auth.endpoint,
    });
    const targetProfileId = !syncAuth
      && !auth.profileId
      && syncProfileIdentity?.serverKey === legacyServerKey
      ? activeProfileId
      : resolveSyncProfileId(
          auth,
          activeProfileId,
          syncProfileIdentity,
          syncProfileRegistry,
        );
    const updatedRegistry = {
      ...syncProfileRegistry,
      [profileServerKey]: targetProfileId,
    };

    if (targetProfileId !== activeProfileId) {
      // Persist the complete lookup on both sides of a switch. This lets a user
      // return to an older profile (including the legacy `default` profile)
      // without deriving a new empty directory for the same server.
      await setSyncProfileRegistry(updatedRegistry);
      await openProfile(targetProfileId);
      setActiveProfileId(targetProfileId);
      setSchedulingMode(
        auth.protocol === 'kelma'
          ? await getSchedulingMode().catch(() => 'server_fsrs' as SchedulingMode)
          : 'local_anki',
      );
    }

    const profileAuth = { ...auth, profileId: targetProfileId };
    await setSyncProfileIdentity(profileServerKey);
    await setSyncProfileRegistry(updatedRegistry);
    await storeSyncAuth(profileAuth);
    setSyncProfileIdentityState({ serverKey: profileServerKey });
    setSyncProfileRegistryState(updatedRegistry);
    setSyncAuth(profileAuth);
    const accountName = profileAuth.accountName?.trim() || profileAuth.endpoint;
    const account: SyncAccount = {
      profileId: targetProfileId,
      accountName,
      endpoint: profileAuth.endpoint,
      protocol: profileAuth.protocol,
    };
    const accounts = [
      ...syncAccounts.filter(item => item.profileId !== targetProfileId),
      account,
    ];
    setSyncAccounts(accounts);
    await persistSyncAccounts(accounts);
    setDeckReloadToken(token => token + 1);
    return { ...profileAuth, accountName };
  }, [activeProfileId, syncAccounts, syncAuth, syncProfileIdentity, syncProfileRegistry]);

  const onSignedOut = useCallback(() => {
    setSyncAuth(null);
    clearStoredSyncAuth().catch(() => {});
    const accounts = syncAccounts.filter(item => item.profileId !== activeProfileId);
    setSyncAccounts(accounts);
    persistSyncAccounts(accounts).catch(() => {});
  }, [activeProfileId, syncAccounts]);

  const switchAccount = useCallback(async (account: SyncAccount): Promise<SyncAuth | null> => {
    await openProfile(account.profileId);
    const [storedAuth, identity, registry, mode] = await Promise.all([
      getStoredSyncAuth().catch(() => null),
      getSyncProfileIdentity().catch(() => null),
      getSyncProfileRegistry().catch(() => ({} as SyncProfileRegistry)),
      getSchedulingMode().catch(() => 'local_anki' as SchedulingMode),
    ]);
    const auth = storedAuth
      ? {
          ...storedAuth,
          profileId: account.profileId,
          accountName: storedAuth.accountName || account.accountName,
        }
      : null;
    setActiveProfileId(account.profileId);
    setSyncAuth(auth);
    setSyncProfileIdentityState(identity);
    setSyncProfileRegistryState(registry);
    setSchedulingMode(account.protocol === 'kelma' ? mode : 'local_anki');
    setDeckReloadToken(token => token + 1);
    setScreen({ name: 'sync' });
    return auth;
  }, []);

  const removeAccount = useCallback(async (account: SyncAccount): Promise<void> => {
    if (account.profileId === activeProfileId) {
      await clearStoredSyncAuth();
      setSyncAuth(null);
    } else {
      await openProfile(account.profileId);
      try {
        await clearStoredSyncAuth();
      } finally {
        await openProfile(activeProfileId);
      }
    }
    const accounts = syncAccounts.filter(item => item.profileId !== account.profileId);
    setSyncAccounts(accounts);
    await persistSyncAccounts(accounts);
  }, [activeProfileId, syncAccounts]);

  // Tap a deck -> open its inspector (overview + browse), the AnkiDroid
  // StudyOptions + Card Browser equivalent. Selecting the deck for review and
  // jumping into the reviewer happens from the inspector's Study button.
  const openDeck = useCallback((deckId: number, deckName: string) => {
    setScreen({ name: 'deckInspector', deckId, deckName });
  }, []);

  const startReview = useCallback((deckId: number, deckName: string) => {
    selectDeck(deckId)
      .then(() => setScreen({ name: 'review', deckId, deckName }))
      .catch(error =>
        setBoot({
          kind: 'error',
          reason:
            error instanceof Error
              ? error.message
              : 'Could not open that deck.',
        }),
      );
  }, []);

  const start = useCallback(() => {
    setBoot({ kind: 'loading' });
    // Native preferences point at the last active profile. Each profile owns
    // a separate collection and media directory.
    getCoreInfo()
      .then(async () => {
        const profileId = await getActiveProfileId();
        await openProfile(profileId);
        setActiveProfileId(profileId);
        const [auth, identity, registry, mode, savedAccounts] = await Promise.all([
          getStoredSyncAuth().catch(() => null),
          getSyncProfileIdentity().catch(() => null),
          getSyncProfileRegistry().catch(() => ({} as SyncProfileRegistry)),
          getSchedulingMode().catch(() => 'server_fsrs' as SchedulingMode),
          getSyncAccounts().catch(() => [] as SyncAccount[]),
        ]);
        const existingAccount = savedAccounts.find(account => account.profileId === profileId);
        const profileAuth = auth
          ? {
              ...auth,
              profileId,
              ...(auth.accountName
                ? {}
                : {
                    accountName:
                      existingAccount?.accountName
                      || (auth.protocol === 'kelma' ? 'Kelma account' : 'Anki account'),
                  }),
            }
          : null;
        setSyncAuth(profileAuth);
        const accounts: SyncAccount[] = profileAuth
          ? [
              ...savedAccounts.filter(account => account.profileId !== profileId),
              {
                profileId,
                accountName: profileAuth.accountName || profileAuth.endpoint,
                endpoint: profileAuth.endpoint,
                protocol: profileAuth.protocol,
              },
            ]
          : savedAccounts;
        setSyncAccounts(accounts);
        if (profileAuth) {
          await persistSyncAccounts(accounts);
        }
        if (profileAuth && (auth?.profileId !== profileId || !auth?.accountName)) {
          await storeSyncAuth(profileAuth);
        }
        setSchedulingMode(profileAuth?.protocol === 'kelma' ? mode : 'local_anki');
        const serverKey = identity?.serverKey
          ?? (profileAuth ? syncServerKey(profileAuth) : null);
        const updatedRegistry = serverKey
          ? { ...registry, [serverKey]: profileId }
          : registry;
        if (serverKey && registry[serverKey] !== profileId) {
          await setSyncProfileRegistry(updatedRegistry);
        }
        setSyncProfileRegistryState(updatedRegistry);
        if (identity) {
          setSyncProfileIdentityState(identity);
        } else if (profileAuth) {
          const migratedIdentity = { serverKey: syncServerKey(profileAuth) };
          await setSyncProfileIdentity(migratedIdentity.serverKey);
          setSyncProfileIdentityState(migratedIdentity);
        }
        setBoot({ kind: 'ready' });
      })
      .catch(error =>
        setBoot({
          kind: 'error',
          reason:
            error instanceof Error
              ? error.message
              : 'ForkiCards could not open your collection.',
        }),
      );
  }, []);

  useEffect(start, [start]);

  // AltStore owns installation on iOS, but the app still checks ForkiCards'
  // versioned manifest and sends the user directly to the update page.
  useEffect(() => {
    if (boot.kind !== 'ready' || Platform.OS !== 'ios' || updatePromptShown) {
      return;
    }
    const timer = setTimeout(() => {
      availableMobileUpdate()
        .then(update => {
          if (!update || updatePromptShown) return;
          updatePromptShown = true;
          Alert.alert(
            `ForkiCards ${update.version} is available`,
            'Open the ForkiCards AltStore page to install the verified new build.',
            [
              { text: 'Later', style: 'cancel' },
              {
                text: 'Open AltStore page',
                onPress: () => Linking.openURL(update.notesUrl),
              },
            ],
          );
        })
        .catch(() => {
          // Startup update checks are intentionally silent when offline.
        });
    }, 1500);
    return () => clearTimeout(timer);
  }, [boot.kind]);

  // --- Import from .apkg ---------------------------------------------------
  // Two entry points feed the same importer:
  //   1. A deep link: the OS launched ForkiCards with a file:// (iOS) or
  //      content:// (Android) URI for an .apkg. Linking surfaces it via
  //      getInitialURL() and the url event.
  //   2. An explicit Import button in the deck list that opens the OS file
  //      picker.
  // Both resolve to a real filesystem path (copied into the app temp/cache
  // directory, then import the package.
  const [importing, setImporting] = useState(false);
  // Guard against re-importing the same launch URL twice (initial URL + event).
  const [handledUrl, setHandledUrl] = useState<string | null>(null);

  const runImport = useCallback(
    (path: string) => {
      if (!path || importing) {
        return;
      }
      setImporting(true);
      importApkg(path)
        .then(result => {
          setDeckReloadToken(token => token + 1);
          const parts: string[] = [];
          if (result.added) {
            parts.push(`${result.added} added`);
          }
          if (result.updated) {
            parts.push(`${result.updated} updated`);
          }
          const skipped = result.duplicates + result.conflicts;
          if (skipped) {
            parts.push(`${skipped} skipped`);
          }
          Alert.alert(
            'Import complete',
            parts.length
              ? `${parts.join(' · ')}${result.foundNotes ? `\nof ${result.foundNotes} notes` : ''}.`
              : 'No new notes were found in the package.',
          );
        })
        .catch(error => {
          Alert.alert(
            'Import failed',
            error instanceof Error ? error.message : 'Could not import the package.',
          );
        })
        .finally(() => setImporting(false));
    },
    [importing],
  );

  const importFromUri = useCallback(
    (uri: string) => {
      if (!uri || uri === handledUrl) {
        return;
      }
      setHandledUrl(uri);
      // Route by scheme: remote http(s) URLs are downloaded, local file/content
      // URIs are copied. Both resolve to a local file that can be imported.
      const fetchPath = /^https?:\/\//i.test(uri)
        ? downloadUrlToTempPath(uri)
        : copyUriToTempPath(uri);
      fetchPath
        .then(runImport)
        .catch(error =>
          Alert.alert(
            'Import failed',
            error instanceof Error ? error.message : 'Could not read the shared file.',
          ),
        );
    },
    [handledUrl, runImport],
  );

  // Import an .apkg the app was launched/opened with.
  useEffect(() => {
    if (boot.kind !== 'ready') {
      return;
    }
    Linking.getInitialURL()
      .then(url => {
        if (url && looksLikeApkgUrl(url)) {
          importFromUri(url);
        }
      })
      .catch(() => {});
    const sub = Linking.addEventListener('url', ({ url }) => {
      if (looksLikeApkgUrl(url)) {
        importFromUri(url);
      }
    });
    return () => sub.remove();
  }, [boot.kind, importFromUri]);

  const importFromPicker = useCallback(() => {
    pickFile()
      .then(path => {
        if (path) {
          runImport(path);
        }
      })
      .catch(error =>
        Alert.alert(
          'Import failed',
          error instanceof Error ? error.message : 'Could not open the file picker.',
        ),
      );
  }, [runImport]);

  // Download an .apkg from a pasted remote URL (Import from URL sheet).
  const importFromUrl = useCallback(
    (url: string) => {
      const trimmed = url.trim();
      if (!/^https?:\/\//i.test(trimmed)) {
        Alert.alert('Import failed', 'Enter a full http(s) URL to an .apkg file.');
        return;
      }
      downloadUrlToTempPath(trimmed)
        .then(runImport)
        .catch(error =>
          Alert.alert(
            'Import failed',
            error instanceof Error ? error.message : 'Could not download the file.',
          ),
        );
    },
    [runImport],
  );

  return (
    <SafeAreaProvider>
      <StatusBar barStyle="light-content" backgroundColor={palette.background} />
      <SafeAreaView style={styles.safeArea}>
        {boot.kind === 'loading' && (
          <View style={styles.center}>
            <ActivityIndicator color={palette.accent} />
            <Text style={styles.muted}>Opening your collection…</Text>
          </View>
        )}

        {boot.kind === 'error' && (
          <View style={styles.center}>
            <Text style={styles.eyebrow}>Forki</Text>
            <Text style={styles.errorTitle}>Couldn’t open ForkiCards</Text>
            <Text style={styles.errorBody}>{boot.reason}</Text>
            <Pressable onPress={start} style={styles.retry}>
              <Text style={styles.retryText}>Try again</Text>
            </Pressable>
          </View>
        )}

        {boot.kind === 'ready' &&
          (screen.name === 'review' ? (
            <ReviewerScreen
              deckName={screen.deckName}
              autoplayAudio={autoplayAudio}
              onEditCard={cardId =>
                setScreen({
                  name: 'noteEditor',
                  cardId,
                  returnTo: 'review',
                  deckId: screen.deckId,
                  deckName: screen.deckName,
                })
              }
              onBack={() => {
                setScreen({ name: 'deckInspector', deckId: screen.deckId, deckName: screen.deckName });
                setDeckReloadToken(token => token + 1);
              }}
            />
          ) : screen.name === 'deckInspector' ? (
            <DeckInspectorScreen
              deckId={screen.deckId}
              deckName={screen.deckName}
              onStudy={() => startReview(screen.deckId, screen.deckName)}
              onOpenCard={cardId =>
                setScreen({
                  name: 'cardDetail',
                  cardId,
                  deckId: screen.deckId,
                  deckName: screen.deckName,
                })
              }
              onAdd={() =>
                setScreen({ name: 'addNote', deckId: screen.deckId, deckName: screen.deckName })
              }
              onBack={() => setScreen({ name: 'decks' })}
              reloadToken={deckReloadToken}
            />
          ) : screen.name === 'cardDetail' ? (
            <CardDetailScreen
              cardId={screen.cardId}
              deckName={screen.deckName}
              onEditCard={cardId =>
                setScreen({
                  name: 'noteEditor',
                  cardId,
                  returnTo: 'cardDetail',
                  deckId: screen.deckId,
                  deckName: screen.deckName,
                })
              }
              onChanged={() => setDeckReloadToken(token => token + 1)}
              onBack={() => {
                setDeckReloadToken(token => token + 1);
                setScreen({
                  name: 'deckInspector',
                  deckId: screen.deckId,
                  deckName: screen.deckName,
                });
              }}
            />
          ) : screen.name === 'noteEditor' ? (
            <NoteEditorScreen
              cardId={screen.cardId}
              onSaved={() => setDeckReloadToken(token => token + 1)}
              onClose={() =>
                setScreen(
                  screen.returnTo === 'review'
                    ? { name: 'review', deckId: screen.deckId, deckName: screen.deckName }
                    : {
                        name: 'cardDetail',
                        cardId: screen.cardId,
                        deckId: screen.deckId,
                        deckName: screen.deckName,
                      },
                )
              }
            />
          ) : screen.name === 'addNote' ? (
            <AddNoteScreen
              deckId={screen.deckId}
              deckName={screen.deckName}
              onSaved={() => setDeckReloadToken(token => token + 1)}
              onClose={() =>
                setScreen({
                  name: 'deckInspector',
                  deckId: screen.deckId,
                  deckName: screen.deckName,
                })
              }
            />
          ) : (
            <View style={styles.main}>
              <View
                style={[
                  styles.page,
                  screen.name !== 'decks' && styles.hiddenPage,
                ]}>
                <DeckListScreen
                  onOpenDeck={openDeck}
                  onSyncNow={syncNow}
                  onImport={importFromPicker}
                  onImportUrl={importFromUrl}
                  importing={importing}
                  reloadToken={deckReloadToken}
                  syncState={syncState}
                  syncStatus={syncStatus}
                />
              </View>
              <View
                style={[
                  styles.page,
                  screen.name !== 'stats' && styles.hiddenPage,
                ]}>
                <StatisticsScreen reloadToken={deckReloadToken} />
              </View>
              <View
                style={[
                  styles.page,
                  screen.name !== 'sync' && styles.hiddenPage,
                ]}>
                <SyncScreen
                  onSynced={() => setDeckReloadToken(token => token + 1)}
                  onSignedIn={onSignedIn}
                  onSignedOut={onSignedOut}
                  onSelectAccount={switchAccount}
                  onRemoveAccount={removeAccount}
                  accounts={syncAccounts}
                  activeProfileId={activeProfileId}
                  initialAuth={syncAuth}
                />
              </View>
              <View
                style={[
                  styles.page,
                  screen.name !== 'settings' && styles.hiddenPage,
                ]}>
                <SettingsScreen
                  autoplayAudio={autoplayAudio}
                  onAutoplayAudioChange={setAutoplayAudio}
                  schedulingMode={schedulingMode}
                  syncProtocol={syncAuth?.protocol ?? null}
                  onSchedulingModeChange={mode => {
                    setSchedulingMode(mode);
                    persistSchedulingMode(mode).catch(() => {});
                  }}
                />
              </View>
              <MainTabBar
                active={screen.name}
                onSelect={name => setScreen({ name })}
              />
            </View>
          ))}
      </SafeAreaView>
    </SafeAreaProvider>
  );
}

function MainTabBar({
  active,
  onSelect,
}: {
  active: MainScreen;
  onSelect: (screen: MainScreen) => void;
}) {
  const tabs: {
    name: MainScreen;
    glyph?: string;
    Icon?: (props: { color: string }) => ReactNode;
    label: string;
  }[] = [
    { name: 'decks', Icon: DeckIcon, label: 'Decks' },
    { name: 'stats', Icon: StatsIcon, label: 'Stats' },
    { name: 'sync', Icon: SyncIcon, label: 'Sync' },
    { name: 'settings', Icon: SettingsIcon, label: 'Settings' },
  ];

  return (
    <View style={styles.tabBar}>
      {tabs.map(tab => {
        const selected = tab.name === active;
        return (
          <Pressable
            key={tab.name}
            accessibilityRole="tab"
            accessibilityState={{ selected }}
            onPress={() => onSelect(tab.name)}
            style={styles.tab}>
            <View style={[styles.tabIcon, selected && styles.tabIconActive]}>
              {tab.Icon ? (
                <tab.Icon color={selected ? palette.background : palette.textMuted} />
              ) : (
                <Text style={[styles.tabIconGlyph, selected && styles.tabGlyphSelected]}>
                  {tab.glyph}
                </Text>
              )}
            </View>
            <Text style={[styles.tabLabel, selected && styles.tabSelected]}>
              {tab.label}
            </Text>
          </Pressable>
        );
      })}
    </View>
  );
}

const styles = StyleSheet.create({
  safeArea: { flex: 1, backgroundColor: palette.background },
  main: { flex: 1 },
  page: { flex: 1 },
  hiddenPage: { display: 'none' },
  center: { flex: 1, alignItems: 'center', justifyContent: 'center', gap: 14, paddingHorizontal: 30 },
  muted: { color: palette.textSecondary, fontSize: 14 },
  eyebrow: {
    color: palette.accent,
    fontSize: 15,
    fontWeight: '800',
    letterSpacing: 0.2,
  },
  errorTitle: { color: palette.textPrimary, fontSize: 24, fontWeight: '800' },
  errorBody: { color: palette.textSecondary, fontSize: 14, lineHeight: 21, textAlign: 'center' },
  retry: {
    backgroundColor: palette.accent,
    borderRadius: radius.md,
    paddingHorizontal: 20,
    paddingVertical: 12,
    marginTop: 6,
  },
  retryText: { color: palette.background, fontSize: 15, fontWeight: '800' },
  tabBar: {
    flexDirection: 'row',
    minHeight: 64,
    // Same colour as the canvas so it flows seamlessly into the bottom safe
    // area (home indicator) instead of showing a two-tone band; a hairline is
    // the only separator from content.
    backgroundColor: palette.background,
    borderTopColor: palette.hairline,
    borderTopWidth: 1,
    paddingTop: spacing.sm,
    paddingBottom: spacing.xs,
  },
  tab: { flex: 1, alignItems: 'center', justifyContent: 'center', gap: 3 },
  tabIcon: {
    alignItems: 'center',
    justifyContent: 'center',
    minHeight: 30,
    minWidth: 52,
    borderRadius: radius.pill,
    paddingHorizontal: 14,
    paddingVertical: 4,
  },
  tabIconActive: { backgroundColor: palette.accent },
  tabIconGlyph: { color: palette.textMuted, fontSize: 20, lineHeight: 24 },
  tabGlyphSelected: { color: palette.background },
  tabLabel: {
    color: palette.textMuted,
    fontSize: 11,
    fontWeight: '700',
  },
  tabSelected: { color: palette.accentSoft },
});

export default App;
