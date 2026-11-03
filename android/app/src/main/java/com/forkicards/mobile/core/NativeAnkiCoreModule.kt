/*
 * ForkiCards
 * SPDX-License-Identifier: AGPL-3.0-or-later
 *
 * Android adapter for the shared Anki Rust session. The platform layer owns
 * paths, lifecycle, threading, and JSON/string conversion only; collection,
 * scheduling, rendering, imports/exports, and KelmaSync v2 stay in Rust.
 */

package com.forkicards.mobile.core

import com.facebook.react.bridge.Promise
import com.facebook.react.bridge.ReactApplicationContext
import org.json.JSONObject
import java.io.File
import java.util.concurrent.Executors

class NativeAnkiCoreModule(
  reactContext: ReactApplicationContext,
) : NativeAnkiCoreSpec(reactContext) {
  override fun getName(): String = NAME

  // One long-lived Rust session. Every access is ordered on this executor so
  // SQLite/scheduler operations never race and never block the JS thread.
  private val executor = Executors.newSingleThreadExecutor()
  private var session: Long = 0

  override fun getCoreInfo(promise: Promise) {
    executor.execute {
      try {
        promise.resolve(AnkiCoreJni.coreInfo())
      } catch (error: Throwable) {
        promise.reject("ANKI_CORE_INIT", error.message ?: "Unable to load the collection engine", error)
      }
    }
  }

  override fun getActiveProfileId(promise: Promise) {
    val profileId = reactApplicationContext
      .getSharedPreferences("forkicards", 0)
      .getString("activeProfileId", "default")
      .orEmpty()
      .ifEmpty { "default" }
    promise.resolve(profileId)
  }

  override fun getAccountRegistry(promise: Promise) {
    promise.resolve(
      reactApplicationContext
        .getSharedPreferences("forkicards", 0)
        .getString("accounts", "[]")
        ?: "[]",
    )
  }

  override fun setAccountRegistry(accounts: String, promise: Promise) {
    reactApplicationContext
      .getSharedPreferences("forkicards", 0)
      .edit()
      .putString("accounts", accounts)
      .apply()
    promise.resolve(null)
  }

  override fun openCollection(request: String, promise: Promise) {
    executor.execute {
      try {
        closeSession()

        // JS supplies only profile identity and timezone. Native code owns the
        // application-private filesystem layout and sends concrete paths to Rust.
        val input = JSONObject(request)
        val profileId = input.optString("profileId", "default").ifEmpty { "default" }
        val profileDir = File(reactApplicationContext.filesDir, "forkicards/$profileId")
        check(profileDir.mkdirs() || profileDir.isDirectory) {
          "Unable to create profile directory ${profileDir.absolutePath}"
        }
        val mediaDir = File(profileDir, "collection.media")
        check(mediaDir.mkdirs() || mediaDir.isDirectory) {
          "Unable to create media directory ${mediaDir.absolutePath}"
        }

        val openRequest = JSONObject()
          .put("collectionPath", File(profileDir, "collection.anki2").absolutePath)
          .put("mediaFolderPath", mediaDir.absolutePath)
          .put("mediaDbPath", File(profileDir, "collection.media.db2").absolutePath)
        input.optString("timeZone").takeIf(String::isNotEmpty)?.let {
          openRequest.put("timeZone", it)
        }

        session = AnkiCoreJni.open(openRequest.toString())
        check(session != 0L) { "The native core did not return a collection session." }
        reactApplicationContext
          .getSharedPreferences("forkicards", 0)
          .edit()
          .putString("activeProfileId", profileId)
          .apply()
        promise.resolve("{\"opened\":true}")
      } catch (error: Throwable) {
        session = 0
        promise.reject("FORKI_OPEN", error.message ?: "Unable to open collection.", error)
      }
    }
  }

  override fun closeCollection(promise: Promise) {
    executor.execute {
      try {
        closeSession()
        promise.resolve(null)
      } catch (error: Throwable) {
        promise.reject("FORKI_CLOSE", error.message ?: "Unable to close collection.", error)
      }
    }
  }

  override fun runCollectionOp(op: String, request: String, promise: Promise) {
    executor.execute {
      if (session == 0L) {
        promise.reject("FORKI_NO_SESSION", "No collection is open.")
        return@execute
      }
      try {
        promise.resolve(AnkiCoreJni.run(session, op, request))
      } catch (error: Throwable) {
        promise.reject("FORKI_OP", error.message ?: "Collection operation failed.", error)
      }
    }
  }

  override fun invalidate() {
    executor.execute { runCatching { closeSession() } }
    executor.shutdown()
    super.invalidate()
  }

  private fun closeSession() {
    if (session != 0L) {
      AnkiCoreJni.close(session)
      session = 0
    }
  }

  companion object {
    const val NAME = "NativeAnkiCore"
  }
}
