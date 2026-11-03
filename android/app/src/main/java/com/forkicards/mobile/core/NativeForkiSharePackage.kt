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

class NativeForkiSharePackage : BaseReactPackage() {
  override fun getModule(
    name: String,
    reactContext: ReactApplicationContext,
  ): NativeModule? =
    if (name == NativeForkiShareModule.NAME) {
      NativeForkiShareModule(reactContext)
    } else {
      null
    }

  override fun getReactModuleInfoProvider() =
    ReactModuleInfoProvider {
      mapOf(
        NativeForkiShareModule.NAME to
          ReactModuleInfo(
            name = NativeForkiShareModule.NAME,
            className = NativeForkiShareModule.NAME,
            canOverrideExistingModule = false,
            needsEagerInit = false,
            isCxxModule = false,
            isTurboModule = true,
          ),
      )
    }
}
