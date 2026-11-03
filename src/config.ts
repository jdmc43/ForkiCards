/**
 * ForkiCards runtime configuration.
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

/**
 * The default KelmaSync v2 REST server. Native clients append `/v2/*` routes
 * to this base URL.
 *
 * Points at the public KelmaSync v2 deployment, reachable from any network
 * (served through Cloudflare → cloudflared tunnel → Go server on bev). Users
 * can override it from the Sync screen.
 */
export const DEFAULT_SYNC_ENDPOINT = 'https://sync2.kelma.tech';

/** Default endpoint for rslib's standard Anki collection/media protocol. */
export const DEFAULT_ANKIWEB_SYNC_ENDPOINT = 'https://sync.ankiweb.net/';

/** App/update identity. AltStore performs the actual iOS installation. */
export const MOBILE_APP_VERSION = '1.1.8';
export const UPDATE_MANIFEST_URL =
  'https://raw.githubusercontent.com/bluelife8/ForkiCards/main/dist/ios-altstore/source.json';
export const ALTSTORE_UPDATE_URL =
  'https://github.com/bluelife8/ForkiCards/releases/latest';

/** Previous production aliases that reach the same token/database service. */
export const LEGACY_SYNC_ENDPOINTS = ['https://sync2.ankiai.tech'] as const;


/**
 * Where users create a Kelma account. Account creation is owned by Kelma
 * Immersion (the web app at kelma.tech) — the app links out here for sign-up
 * and only signs in with the resulting email + password.
 */
export const KELMA_SIGNUP_URL = 'https://kelma.tech';

/** Identifier of the active profile (single-profile for now). */
export const DEFAULT_PROFILE_ID = 'default';
