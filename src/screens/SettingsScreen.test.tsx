import React from 'react';
import ReactTestRenderer from 'react-test-renderer';
import { SettingsScreen } from './SettingsScreen';

const baseProps = {
  autoplayAudio: true,
  onAutoplayAudioChange: jest.fn(),
  schedulingMode: 'server_fsrs' as const,
  onSchedulingModeChange: jest.fn(),
};

test('shows server FSRS only for a KelmaSync account', async () => {
  let renderer!: ReactTestRenderer.ReactTestRenderer;
  await ReactTestRenderer.act(async () => {
    renderer = ReactTestRenderer.create(
      <SettingsScreen {...baseProps} syncProtocol="kelma" />,
    );
  });
  expect(JSON.stringify(renderer.toJSON())).toContain('Server FSRS');

  await ReactTestRenderer.act(async () => {
    renderer.update(<SettingsScreen {...baseProps} syncProtocol="ankiweb" />);
  });
  expect(JSON.stringify(renderer.toJSON())).not.toContain('Server FSRS');
});
