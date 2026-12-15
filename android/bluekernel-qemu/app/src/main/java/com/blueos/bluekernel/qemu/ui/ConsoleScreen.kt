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

import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Button
import androidx.compose.material3.Card
import androidx.compose.material3.CardDefaults
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.FilledTonalButton
import androidx.compose.material3.FilterChip
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Scaffold
import androidx.compose.material3.SnackbarHost
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TopAppBar
import androidx.compose.material3.TopAppBarDefaults
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.core.content.ContextCompat
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import androidx.lifecycle.viewmodel.compose.viewModel
import com.blueos.bluekernel.qemu.Backend
import com.blueos.bluekernel.qemu.GUEST_MEMORY_MB
import com.blueos.bluekernel.qemu.HomeViewModel
import com.blueos.bluekernel.qemu.Machine
import com.blueos.bluekernel.qemu.QemuState

@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun ConsoleScreen(viewModel: HomeViewModel = viewModel()) {
    val ui by viewModel.ui.collectAsStateWithLifecycle()
    val engine by viewModel.engine.collectAsStateWithLifecycle()
    val snackbar = remember { SnackbarHostState() }
    val context = LocalContext.current

    val pickKernel = rememberLauncherForActivityResult(ActivityResultContracts.OpenDocument()) { uri ->
        uri?.let(viewModel::importKernel)
    }
    val pickFatBase = rememberLauncherForActivityResult(ActivityResultContracts.OpenDocument()) { uri ->
        uri?.let(viewModel::importFatBase)
    }

    LaunchedEffect(ui.message) {
        val message = ui.message ?: return@LaunchedEffect
        viewModel.clearMessage()
        snackbar.showSnackbar(message)
    }

    // Show/hide the Termux command sheet.
    var commandSheetOpen by remember { mutableStateOf(false) }

    Scaffold(
        containerColor = MaterialTheme.colorScheme.background,
        snackbarHost = { SnackbarHost(snackbar) },
        topBar = {
            TopAppBar(
                title = {
                    Column {
                        Text("BlueKernel QEMU", fontWeight = FontWeight.SemiBold)
                        Text(
                            "在手机上启动 BlueKernel 镜像",
                            style = MaterialTheme.typography.labelSmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                },
                colors = TopAppBarDefaults.topAppBarColors(
                    containerColor = MaterialTheme.colorScheme.background,
                ),
            )
        },
    ) { inner ->
        Column(
            modifier = Modifier
                .padding(inner)
                .fillMaxSize()
                .imePadding()
                .padding(horizontal = 16.dp),
        ) {
            SpecStrip(engine = engine, cores = ui.cores)
            Spacer(Modifier.height(12.dp))

            Card(
                colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surface),
                modifier = Modifier.fillMaxWidth(),
            ) {
                Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(12.dp)) {
                    ResourceRow(
                        title = "内核镜像",
                        value = ui.kernelName ?: "未选择",
                        detail = ui.imageDetail
                            ?: "选择构建出的 ELF（bin/shell 或 kernel_image）",
                    ) {
                        OutlinedButton(
                            onClick = { pickKernel.launch(arrayOf("*/*")) },
                            enabled = !engine.running && !ui.busy,
                        ) { Text("选择") }
                    }

                    HorizontalDivider(color = MaterialTheme.colorScheme.surfaceVariant)

                    ResourceRow(
                        title = "磁盘镜像",
                        value = "8 GiB",
                        detail = when {
                            ui.diskSeeded -> "已写入 FAT 基础镜像，扩展到 8 GiB"
                            ui.machine == Machine.AARCH64 ->
                                "AArch64 必须写入 user_app_fat.img，否则 /fat 挂载失败"
                            ui.machine == Machine.RISCV64 ->
                                "空白稀疏盘；RV64 不挂载 /fat，可直接启动"
                            else -> "空白稀疏盘；AArch64 需要 FAT 基础镜像"
                        },
                    ) {
                        OutlinedButton(
                            onClick = { pickFatBase.launch(arrayOf("*/*")) },
                            enabled = !engine.running && !ui.busy,
                        ) { Text("写入 FAT") }
                    }
                }
            }

            if (ui.machine != null) {
                Spacer(Modifier.height(10.dp))
                CoresRow(
                    selected = ui.cores,
                    enabled = !engine.running,
                    onSelect = viewModel::setCores,
                )
            }

            if (ui.machine != null) {
                Spacer(Modifier.height(10.dp))
                TermuxBlock(
                    ui = ui,
                    engine = engine,
                    onInstallTermux = viewModel::openTermuxInstallIntent,
                    onExport = {
                        viewModel.exportToPublic { msg ->
                            snackbar.showSnackbar(msg)
                        }
                    },
                    onCopyCommand = {
                        viewModel.exportToPublic { _ ->
                            val cmd = viewModel.termuxLaunchCommand()
                            copyToClipboard(context, cmd)
                            snackbar.showSnackbar("已导出并复制 Termux 启动命令")
                        }
                    },
                )
            }

            Spacer(Modifier.height(12.dp))
            Row(horizontalArrangement = Arrangement.spacedBy(12.dp)) {
                Button(
                    onClick = viewModel::start,
                    enabled = ui.machine != null && !engine.running && !ui.busy,
                    modifier = Modifier.weight(1f),
                ) {
                    Text(
                        when {
                            engine.running -> "运行中"
                            ui.termuxReady -> "连接 Termux QEMU"
                            ui.qemuReady -> "启动"
                            else -> "启动（需 Termux）"
                        }
                    )
                }
                OutlinedButton(
                    onClick = viewModel::stop,
                    enabled = engine.running,
                    modifier = Modifier.weight(1f),
                ) { Text("停止") }
                OutlinedButton(
                    onClick = viewModel::rebuildBlankDisk,
                    enabled = !engine.running,
                ) { Text("新磁盘") }
            }

            Spacer(Modifier.height(12.dp))
            ConsolePanel(
                state = engine,
                onClear = viewModel::clearConsole,
                modifier = Modifier.weight(1f),
            )
            Spacer(Modifier.height(8.dp))
            InputRow(enabled = engine.running, onSend = viewModel::send)
            Spacer(Modifier.height(12.dp))
        }
    }
}

@Composable
private fun TermuxBlock(
    ui: com.blueos.bluekernel.qemu.UiState,
    engine: QemuState,
    onInstallTermux: () -> Unit,
    onExport: () -> Unit,
    onCopyCommand: () -> Unit,
) {
    Card(
        colors = CardDefaults.cardColors(
            containerColor = if (ui.termuxReady) {
                MaterialTheme.colorScheme.surface
            } else {
                MaterialTheme.colorScheme.errorContainer
            },
        ),
        modifier = Modifier.fillMaxWidth(),
    ) {
        Column(Modifier.padding(14.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
            Row(verticalAlignment = Alignment.CenterVertically) {
                Box(
                    Modifier
                        .size(10.dp)
                        .clip(CircleShape)
                        .background(
                            if (ui.termuxReady) Color(0xFF7CE38B)
                            else MaterialTheme.colorScheme.error,
                        ),
                )
                Spacer(Modifier.width(8.dp))
                Text(
                    "Termux QEMU",
                    style = MaterialTheme.typography.titleSmall,
                    fontWeight = FontWeight.SemiBold,
                )
            }
            Text(
                when {
                    engine.backend == Backend.TERMUX_BRIDGE -> "通过 TCP 连接 Termux 中运行的 QEMU"
                    ui.termuxReady -> "Termux 和 QEMU 都已就绪。点下方按钮导出内核+磁盘并复制启动命令，在 Termux 里执行后回本应用按「连接 Termux QEMU」。"
                    ui.qemuReady -> "内嵌 QEMU binary 也可用，但推荐 Termux 方案（无需 cross-build）。"
                    else -> ui.termuxStatus ?: "需要 Termux + qemu-system-* 的 headless 包"
                },
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurface,
            )
            Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                if (!ui.termuxReady) {
                    OutlinedButton(onClick = onInstallTermux) { Text("安装 Termux") }
                } else {
                    OutlinedButton(onClick = onExport) { Text("导出文件") }
                    FilledTonalButton(onClick = onCopyCommand) { Text("导出并复制命令") }
                }
            }
        }
    }
}

/**
 * Copies [text] to the system clipboard using Compose / AndroidX 1.6+ ClipboardManager.
 * Falls back to android.content.ClipboardManager on older Compose versions.
 */
private fun copyToClipboard(context: android.content.Context, text: String) {
    val cm = context.getSystemService(android.content.Context.CLIPBOARD_SERVICE) as? android.content.ClipboardManager ?: return
    cm.setPrimaryClip(android.content.ClipData.newPlainText("BlueKernel Termux 命令", text))
}

@Composable
private fun SpecStrip(engine: QemuState, cores: Int) {
    Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
        Spec("vCPU", "$cores", Modifier.weight(1f))
        Spec("内存", "$GUEST_MEMORY_MB MB", Modifier.weight(1f))
        Spec("磁盘", "8 GiB", Modifier.weight(1f))
        Spec("状态", if (engine.running) "运行中" else "已停止", Modifier.weight(1f))
    }
}

@Composable
private fun CoresRow(selected: Int, enabled: Boolean, onSelect: (Int) -> Unit) {
    Column {
        Row(verticalAlignment = Alignment.CenterVertically) {
            Text(
                "vCPU",
                style = MaterialTheme.typography.labelMedium,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
            Spacer(Modifier.width(10.dp))
            listOf(4, 8, 16, 32).forEach { count ->
                FilterChip(
                    selected = selected == count,
                    onClick = { onSelect(count) },
                    enabled = enabled,
                    label = { Text("$count") },
                    modifier = Modifier.padding(end = 6.dp),
                )
            }
        }
        Text(
            "不能超过内核 CONFIG_NUM_CORES（RV64 默认 32，AArch64 默认 8）",
            style = MaterialTheme.typography.labelSmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
    }
}

@Composable
private fun Spec(label: String, value: String, modifier: Modifier = Modifier) {
    Column(
        modifier = modifier
            .clip(RoundedCornerShape(10.dp))
            .background(MaterialTheme.colorScheme.surface)
            .padding(horizontal = 10.dp, vertical = 8.dp),
    ) {
        Text(label, style = MaterialTheme.typography.labelSmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
        Text(value, style = MaterialTheme.typography.titleSmall, fontWeight = FontWeight.SemiBold)
    }
}

@Composable
private fun ResourceRow(
    title: String,
    value: String,
    detail: String,
    action: @Composable () -> Unit,
) {
    Row(verticalAlignment = Alignment.CenterVertically) {
        Column(Modifier.weight(1f)) {
            Text(title, style = MaterialTheme.typography.labelMedium, color = MaterialTheme.colorScheme.onSurfaceVariant)
            Text(
                value,
                style = MaterialTheme.typography.titleMedium,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
            )
            Text(
                detail,
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
        Spacer(Modifier.width(12.dp))
        action()
    }
}

@Composable
private fun ConsolePanel(state: QemuState, onClear: () -> Unit, modifier: Modifier = Modifier) {
    val scroll = rememberScrollState()
    LaunchedEffect(state.console) {
        scroll.scrollTo(scroll.maxValue)
    }

    Column(
        modifier = modifier
            .fillMaxWidth()
            .clip(RoundedCornerShape(12.dp))
            .background(Color(0xFF07100B))
            .border(1.dp, MaterialTheme.colorScheme.surfaceVariant, RoundedCornerShape(12.dp)),
    ) {
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .padding(horizontal = 12.dp, vertical = 6.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Box(
                Modifier
                    .size(8.dp)
                    .clip(CircleShape)
                    .background(if (state.running) Color(0xFF7CE38B) else Color(0xFF5B6B60)),
            )
            Spacer(Modifier.width(8.dp))
            Text(
                "串口控制台",
                style = MaterialTheme.typography.labelMedium,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
            Spacer(Modifier.weight(1f))
            if (state.error != null) {
                Text(
                    state.error.orEmpty(),
                    style = MaterialTheme.typography.labelSmall,
                    color = MaterialTheme.colorScheme.error,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                    modifier = Modifier.weight(1f, fill = false),
                )
                Spacer(Modifier.width(8.dp))
            } else if (state.exitCode != null) {
                Text(
                    "退出码 ${state.exitCode}",
                    style = MaterialTheme.typography.labelSmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
                Spacer(Modifier.width(8.dp))
            }
            TextButton(onClick = onClear) { Text("清空", fontSize = 12.sp) }
        }
        HorizontalDivider(color = MaterialTheme.colorScheme.surfaceVariant)
        Box(
            modifier = Modifier
                .fillMaxWidth()
                .weight(1f)
                .verticalScroll(scroll)
                .padding(10.dp),
        ) {
            androidx.compose.foundation.text.selection.SelectionContainer {
                Text(
                    text = state.console.ifEmpty { "（等待串口输出…）" },
                    fontFamily = FontFamily.Monospace,
                    fontSize = 11.sp,
                    lineHeight = 15.sp,
                    color = Color(0xFF9AE6A8),
                )
            }
        }
    }
}

@Composable
private fun InputRow(enabled: Boolean, onSend: (String) -> Unit) {
    var input by remember { mutableStateOf("") }
    val submit = {
        onSend(input)
        input = ""
    }
    Row(verticalAlignment = Alignment.CenterVertically) {
        OutlinedTextField(
            value = input,
            onValueChange = { input = it },
            modifier = Modifier.weight(1f),
            singleLine = true,
            enabled = enabled,
            placeholder = { Text("向串口发送命令") },
            textStyle = MaterialTheme.typography.bodyMedium.copy(fontFamily = FontFamily.Monospace),
            keyboardOptions = KeyboardOptions(imeAction = ImeAction.Send),
            keyboardActions = KeyboardActions(onSend = { submit() }),
        )
        Spacer(Modifier.width(8.dp))
        FilledTonalButton(onClick = submit, enabled = enabled) { Text("发送") }
    }
}
