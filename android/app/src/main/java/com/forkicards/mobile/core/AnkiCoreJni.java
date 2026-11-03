/*
 * ForkiCards
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

package com.forkicards.mobile.core;

/** Thin JNI declarations for the shared Anki Rust session. */
final class AnkiCoreJni {
  static {
    System.loadLibrary("anki_core");
  }

  private AnkiCoreJni() {}

  static native String coreInfo();

  static native long open(String request);

  static native String run(long handle, String operation, String request);

  static native void close(long handle);
}
