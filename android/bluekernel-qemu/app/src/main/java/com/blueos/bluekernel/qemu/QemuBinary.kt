/*
 * Copyright (c) 2026 vivo Mobile Communication Co., Ltd.
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *       http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

package com.blueos.bluekernel.qemu

import android.content.Context
import java.io.File

/**
 * Locates the QEMU executable that matches [machine].
 *
 * Android 10+ refuses to exec() files the app can write to, so the emulator is
 * shipped as a native library (`libqemu-system-*.so`) and executed from
 * `nativeLibraryDir`, which the installer extracts read-only and marks
 * executable. A binary dropped into `filesDir/qemu/` during development is
 * tried as a fallback.
 */
object QemuBinary {

    fun resolve(context: Context, machine: Machine): File? {
        val packaged = File(context.applicationInfo.nativeLibraryDir, machine.libraryName)
        if (packaged.isFile) {
            if (packaged.canExecute() || packaged.setExecutable(true)) return packaged
        }

        val sideLoaded = File(File(context.filesDir, "qemu"), machine.executableName)
        if (sideLoaded.isFile) {
            sideLoaded.setExecutable(true)
            return sideLoaded
        }
        return null
    }
}
