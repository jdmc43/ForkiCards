import { availableMobileUpdate, fetchMobileUpdate, isNewerVersion } from './update';

beforeEach(() => {
  globalThis.fetch = jest.fn().mockResolvedValue({
    ok: true,
    json: async () => ({
      apps: [
        {
          name: 'ForkiCards',
          version: '1.1.9',
          buildVersion: '10',
          downloadURL:
            'https://github.com/bluelife8/ForkiCards/releases/download/ios-v1.1.9/ForkiCards-1.1.9.ipa',
          sha256: 'a'.repeat(64),
          size: 123,
        },
      ],
    }),
  });
});

test('compares dotted versions numerically', () => {
  expect(isNewerVersion('1.1.10', '1.1.9')).toBe(true);
  expect(isNewerVersion('1.1.4', '1.1.4')).toBe(false);
  expect(isNewerVersion('1.2', '1.1.99')).toBe(true);
});

test('validates and returns the iOS update', async () => {
  await expect(fetchMobileUpdate()).resolves.toMatchObject({
    version: '1.1.9',
    build: 10,
  });
  await expect(availableMobileUpdate()).resolves.toMatchObject({ version: '1.1.9' });
});
