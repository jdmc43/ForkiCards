/**
 * User-facing ForkiCards preferences.
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

import { useState } from 'react';
import {
  Alert,
  Linking,
  Platform,
  Pressable,
  ScrollView,
  StyleSheet,
  Switch,
  Text,
  View,
} from 'react-native';
import { MOBILE_APP_VERSION } from '../config';
import { type SchedulingMode, type SyncProtocol } from '../core/AnkiCore';
import { availableMobileUpdate } from '../update';
import { headerStyles, palette, radius, shadow, spacing } from './theme';

type Props = {
  autoplayAudio: boolean;
  onAutoplayAudioChange: (enabled: boolean) => void;
  schedulingMode: SchedulingMode;
  syncProtocol: SyncProtocol | null;
  onSchedulingModeChange: (mode: SchedulingMode) => void;
};

export function SettingsScreen({
  autoplayAudio,
  onAutoplayAudioChange,
  schedulingMode,
  syncProtocol,
  onSchedulingModeChange,
}: Props) {
  const [checkingUpdate, setCheckingUpdate] = useState(false);

  const checkForUpdate = () => {
    if (checkingUpdate) return;
    setCheckingUpdate(true);
    availableMobileUpdate()
      .then(update => {
        if (!update) {
          Alert.alert('ForkiCards is up to date', `Version ${MOBILE_APP_VERSION} is installed.`);
          return;
        }
        Alert.alert(
          `ForkiCards ${update.version} is available`,
          'AltStore performs iOS updates. Open the ForkiCards release page now?',
          [
            { text: 'Cancel', style: 'cancel' },
            { text: 'Open update page', onPress: () => Linking.openURL(update.notesUrl) },
          ],
        );
      })
      .catch(error =>
        Alert.alert(
          'Could not check for updates',
          error instanceof Error ? error.message : String(error),
        ),
      )
      .finally(() => setCheckingUpdate(false));
  };

  return (
    <ScrollView
      style={styles.screen}
      contentContainerStyle={styles.content}
      alwaysBounceVertical>
      <View style={[headerStyles.titleRow, styles.titleRow]}>
        <View style={headerStyles.accentTall} />
        <Text style={styles.title}>Settings</Text>
      </View>

      <Text style={styles.sectionLabel}>Reviewing</Text>
      <View style={styles.card}>
        <View style={styles.row}>
          <View style={styles.rowText}>
            <Text style={styles.rowTitle}>Automatically play audio</Text>
            <Text style={styles.rowDescription}>
              Play the first sound on each card side, like AnkiDroid.
            </Text>
          </View>
          <Switch
            accessibilityLabel="Automatically play audio"
            value={autoplayAudio}
            onValueChange={onAutoplayAudioChange}
            trackColor={{ false: palette.surfaceBorder, true: palette.accent }}
            thumbColor={palette.textPrimary}
          />
        </View>
      </View>

      {syncProtocol === 'kelma' ? (
        <>
          <Text style={styles.sectionLabel}>Sync</Text>
          <View style={styles.card}>
            <Text style={styles.rowTitle}>Scheduling source</Text>
            <Text style={styles.rowDescription}>
              Server FSRS uses the schedule calculated by your KelmaSync server.
              Local Anki keeps scheduling on this device.
            </Text>
            <View style={styles.segmentRow}>
              <ModeButton
                label="Server FSRS"
                selected={schedulingMode === 'server_fsrs'}
                onPress={() => onSchedulingModeChange('server_fsrs')}
              />
              <ModeButton
                label="Local Anki"
                selected={schedulingMode === 'local_anki'}
                onPress={() => onSchedulingModeChange('local_anki')}
              />
            </View>
          </View>
        </>
      ) : null}

      <Text style={styles.sectionLabel}>About</Text>
      <View style={styles.card}>
        <Text style={styles.rowTitle}>ForkiCards {MOBILE_APP_VERSION}</Text>
        {Platform.OS === 'ios' ? (
          <Pressable
            accessibilityRole="button"
            accessibilityLabel="Check for ForkiCards updates"
            disabled={checkingUpdate}
            onPress={checkForUpdate}
            style={({ pressed }) => [
              styles.updateButton,
              pressed && styles.updatePressed,
            ]}>
            <Text style={styles.updateText}>
              {checkingUpdate ? 'Checking…' : 'Check for updates'}
            </Text>
          </Pressable>
        ) : null}
        <Text style={styles.license}>AGPL-3.0-or-later</Text>
      </View>
    </ScrollView>
  );
}

function ModeButton({
  label,
  selected,
  onPress,
}: {
  label: string;
  selected: boolean;
  onPress: () => void;
}) {
  return (
    <Pressable
      accessibilityRole="button"
      accessibilityState={{ selected }}
      onPress={onPress}
      style={[styles.modeButton, selected && styles.modeButtonSelected]}>
      <Text style={[styles.modeButtonText, selected && styles.modeButtonTextSelected]}>{label}</Text>
    </Pressable>
  );
}

const styles = StyleSheet.create({
  screen: { flex: 1, backgroundColor: palette.background },
  content: { paddingHorizontal: 24, paddingTop: 36, paddingBottom: 40 },
  titleRow: { marginBottom: 28 },
  title: {
    color: palette.textPrimary,
    fontSize: 38,
    fontWeight: '800',
    letterSpacing: -1.2,
  },
  sectionLabel: {
    color: palette.textSecondary,
    fontSize: 13,
    fontWeight: '800',
    letterSpacing: 0.2,
    marginTop: 18,
    marginBottom: 8,
  },
  card: {
    backgroundColor: palette.surface,
    borderColor: palette.surfaceBorder,
    borderWidth: 1,
    borderRadius: radius.lg,
    padding: spacing.lg + 2,
    ...shadow.card,
  },
  row: { flexDirection: 'row', alignItems: 'center', gap: 18 },
  rowText: { flex: 1 },
  rowTitle: { color: palette.textPrimary, fontSize: 16, fontWeight: '700' },
  segmentRow: { flexDirection: 'row', gap: 10, marginTop: 12 },
  modeButton: {
    flex: 1,
    alignItems: 'center',
    borderColor: palette.surfaceBorder,
    borderWidth: 1,
    borderRadius: radius.md,
    paddingVertical: 10,
  },
  modeButtonSelected: { backgroundColor: palette.accent, borderColor: palette.accent },
  modeButtonText: { color: palette.textSecondary, fontSize: 13, fontWeight: '800' },
  modeButtonTextSelected: { color: palette.background },
  rowDescription: {
    color: palette.textSecondary,
    fontSize: 13,
    lineHeight: 19,
    marginTop: 5,
  },
  license: { color: palette.accentSoft, fontSize: 13, marginTop: 12 },
  updateButton: {
    alignSelf: 'flex-start',
    borderColor: palette.surfaceBorder,
    borderWidth: 1,
    borderRadius: radius.md,
    marginTop: 14,
    paddingHorizontal: 14,
    paddingVertical: 9,
  },
  updatePressed: { opacity: 0.7 },
  updateText: { color: palette.textPrimary, fontSize: 13, fontWeight: '700' },
});
