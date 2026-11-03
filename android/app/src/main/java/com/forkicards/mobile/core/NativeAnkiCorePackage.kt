/*
 * ForkiCards
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

package com.forkicards.mobile.core

import com.facebook.react.BaseReactPackage
import com.facebook.react.bridge.NativeModule
import com.facebook.react.bridge.ReactApplicationContext
import com.facebook.react.module.model.ReactModuleInfo
import com.facebook.react.module.model.ReactModuleInfoProvider

class NativeAnkiCorePackage : BaseReactPackage() {
  override fun getModule(
    name: String,
    reactContext: ReactApplicationContext,
  ): NativeModule? =
    if (name == NativeAnkiCoreModule.NAME) {
      NativeAnkiCoreModule(reactContext)
    } else {
      null
    }

  override fun getReactModuleInfoProvider() =
    ReactModuleInfoProvider {
      mapOf(
        NativeAnkiCoreModule.NAME to
          ReactModuleInfo(
            name = NativeAnkiCoreModule.NAME,
            className = NativeAnkiCoreModule.NAME,
            canOverrideExistingModule = false,
            needsEagerInit = false,
            isCxxModule = false,
            isTurboModule = true,
          ),
      )
    }
}
