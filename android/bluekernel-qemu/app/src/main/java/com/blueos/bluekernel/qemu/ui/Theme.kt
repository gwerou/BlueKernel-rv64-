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

package com.blueos.bluekernel.qemu.ui

import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.darkColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.ui.graphics.Color

private val Colors = darkColorScheme(
    primary = Color(0xFF7CE38B),
    onPrimary = Color(0xFF06230F),
    primaryContainer = Color(0xFF1D3B27),
    onPrimaryContainer = Color(0xFFB8F5C2),
    secondary = Color(0xFF8FC7A5),
    background = Color(0xFF0D1512),
    onBackground = Color(0xFFE3EFE6),
    surface = Color(0xFF141E19),
    onSurface = Color(0xFFE3EFE6),
    surfaceVariant = Color(0xFF1E2B24),
    onSurfaceVariant = Color(0xFFB7C9BC),
    error = Color(0xFFFFB4AB),
    onError = Color(0xFF690005),
)

@Composable
fun BlueKernelTheme(content: @Composable () -> Unit) {
    MaterialTheme(colorScheme = Colors, content = content)
}
