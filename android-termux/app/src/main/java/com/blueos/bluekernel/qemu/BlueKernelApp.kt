package com.blueos.bluekernel.qemu

import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.background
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
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.Card
import androidx.compose.material3.CardDefaults
import androidx.compose.material3.FilterChip
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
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
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import androidx.lifecycle.viewmodel.compose.viewModel

@Composable
fun BlueKernelApp(vm: MainViewModel = viewModel()) {
    val ui by vm.ui.collectAsStateWithLifecycle()

    val pickKernel = rememberLauncherForActivityResult(ActivityResultContracts.OpenDocument()) {
        if (it != null) vm.importKernel(it)
    }
    val pickFat = rememberLauncherForActivityResult(ActivityResultContracts.OpenDocument()) {
        if (it != null) vm.importFat(it)
    }

    LaunchedEffect(Unit) { vm.refreshEnvironment() }

    val notificationPermission = rememberLauncherForActivityResult(
        ActivityResultContracts.RequestPermission()
    ) { /* denial only hides the notification; the bridge still works while visible */ }
    LaunchedEffect(Unit) {
        if (android.os.Build.VERSION.SDK_INT >= 33) {
            notificationPermission.launch(android.Manifest.permission.POST_NOTIFICATIONS)
        }
    }

    ui.message?.let { message ->
        AlertDialog(
            onDismissRequest = vm::clearMessage,
            confirmButton = { TextButton(onClick = vm::clearMessage) { Text("知道了") } },
            title = { Text("提示") },
            text = { Text(message) },
        )
    }

    if (ui.showSetup) {
        SetupDialog(ui = ui, vm = vm, onDismiss = { vm.toggleSetup(false) })
    }

    Column(
        modifier = Modifier
            .fillMaxSize()
            .imePadding()
            .padding(horizontal = 14.dp, vertical = 10.dp),
    ) {
        Row(verticalAlignment = Alignment.CenterVertically) {
            Column(Modifier.weight(1f)) {
                Text("BlueKernel QEMU", style = MaterialTheme.typography.titleLarge, fontWeight = FontWeight.Bold)
                Text(
                    "Termux 加速 · 1 GiB RAM · 8 GiB 磁盘",
                    style = MaterialTheme.typography.labelSmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
            StatusDot(ui.connected)
            Spacer(Modifier.width(6.dp))
            Text(if (ui.connected) "已连接" else "未连接", style = MaterialTheme.typography.labelMedium)
        }

        Spacer(Modifier.height(10.dp))

        Card(colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surface)) {
            Column(Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                Row(verticalAlignment = Alignment.CenterVertically) {
                    Column(Modifier.weight(1f)) {
                        Text("内核 ELF", style = MaterialTheme.typography.labelMedium, color = MaterialTheme.colorScheme.onSurfaceVariant)
                        Text(
                            ui.kernelName ?: "尚未选择",
                            style = MaterialTheme.typography.titleMedium,
                            maxLines = 1,
                        )
                        Text(
                            ui.info?.let {
                                "ELF64 · ${it.machine.label}" +
                                    (it.entry?.let { e -> " · entry 0x${java.lang.Long.toHexString(e)}" } ?: "")
                            } ?: "out/.../bin/shell（RV64 或 AArch64）",
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                    OutlinedButton(onClick = { pickKernel.launch(arrayOf("*/*")) }, enabled = !ui.busy) {
                        Text(if (ui.busy) "导入中" else "选择内核")
                    }
                }

                HorizontalDivider(color = MaterialTheme.colorScheme.surfaceVariant)

                Row(verticalAlignment = Alignment.CenterVertically) {
                    Column(Modifier.weight(1f)) {
                        Text("AArch64 /fat 镜像（可选）", style = MaterialTheme.typography.labelMedium)
                        Text(
                            "首次写入会覆盖磁盘起始区域；RV64 不需要",
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                    OutlinedButton(onClick = { pickFat.launch(arrayOf("*/*")) }) { Text("选择 FAT") }
                }
            }
        }

        if (ui.info != null) {
            Spacer(Modifier.height(8.dp))
            Row(verticalAlignment = Alignment.CenterVertically) {
                Text("vCPU", style = MaterialTheme.typography.labelMedium)
                Spacer(Modifier.width(8.dp))
                listOf(4, 8, 16, 32).forEach { n ->
                    FilterChip(
                        selected = ui.cores == n,
                        onClick = { vm.setCores(n) },
                        label = { Text("$n") },
                        modifier = Modifier.padding(end = 6.dp),
                    )
                }
                Spacer(Modifier.weight(1f))
                TextButton(onClick = { vm.toggleSetup(true) }) { Text("Termux 设置") }
            }
        }

        Spacer(Modifier.height(8.dp))

        Text(
            ui.status,
            style = MaterialTheme.typography.bodySmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
            maxLines = 2,
        )

        Spacer(Modifier.height(8.dp))

        Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            Button(
                onClick = { vm.launch() },
                enabled = ui.info != null && !ui.launching && !ui.connected,
                modifier = Modifier.weight(1.3f),
            ) {
                Text(
                    when {
                        ui.connected -> "QEMU 运行中"
                        ui.launching -> "正在启动…"
                        else -> "启动 QEMU"
                    }
                )
            }

            OutlinedButton(onClick = vm::stopGuest, enabled = ui.connected, modifier = Modifier.weight(1f)) {
                Text("关机")
            }
            OutlinedButton(onClick = vm::restartConnection) { Text("重连") }
        }

        Spacer(Modifier.height(10.dp))

        ConsoleView(
            text = ui.console,
            onClear = vm::clearConsole,
            modifier = Modifier.weight(1f),
        )

        Spacer(Modifier.height(8.dp))

        Row(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
            OutlinedButton(onClick = vm::sendCtrlC) { Text("Ctrl-C") }
            OutlinedButton(onClick = vm::sendTab) { Text("Tab") }
            var command by remember { mutableStateOf("") }
            OutlinedTextField(
                value = command,
                onValueChange = { command = it },
                modifier = Modifier.weight(1f),
                singleLine = true,
                placeholder = { Text("输入 shell 命令") },
                textStyle = MaterialTheme.typography.bodyMedium.copy(fontFamily = FontFamily.Monospace),
                keyboardOptions = KeyboardOptions(imeAction = ImeAction.Send),
                keyboardActions = KeyboardActions(onSend = {
                    vm.send(command)
                    command = ""
                }),
            )
            Button(onClick = {
                vm.send(command)
                command = ""
            }) { Text("发送") }
        }
    }
}

@Composable
private fun StatusDot(connected: Boolean) {
    Box(
        Modifier
            .size(9.dp)
            .clip(CircleShape)
            .background(if (connected) Color(0xFF7CE38B) else Color(0xFF66736A)),
    )
}

@Composable
private fun ConsoleView(text: String, onClear: () -> Unit, modifier: Modifier = Modifier) {
    val scroll = rememberScrollState()
    LaunchedEffect(text.length) { scroll.scrollTo(scroll.maxValue) }

    Column(
        modifier = modifier
            .fillMaxWidth()
            .clip(RoundedCornerShape(10.dp))
            .background(Color(0xFF050A07))
            .padding(8.dp),
    ) {
        Row(verticalAlignment = Alignment.CenterVertically) {
            Text(
                "串口控制台",
                style = MaterialTheme.typography.labelSmall,
                color = Color(0xFF7CE38B),
                modifier = Modifier.weight(1f),
            )
            TextButton(onClick = onClear) { Text("清空", fontSize = 11.sp) }
        }
        SelectionContainer {
            Text(
                text = text.ifEmpty { "（等待串口输出。首次启动会先在 Termux 中安装 QEMU。）" },
                modifier = Modifier
                    .fillMaxSize()
                    .verticalScroll(scroll),
                fontFamily = FontFamily.Monospace,
                fontSize = 11.sp,
                lineHeight = 15.sp,
                color = Color(0xFFA7E8B2),
            )
        }
    }
}

@Composable
private fun SetupDialog(ui: UiState, vm: MainViewModel, onDismiss: () -> Unit) {
    AlertDialog(
        onDismissRequest = onDismiss,
        confirmButton = { TextButton(onClick = onDismiss) { Text("完成") } },
        title = { Text("Termux 一次性设置") },
        text = {
            Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                SetupStep(
                    done = ui.termuxInstalled,
                    title = "1. 安装 Termux",
                    detail = "推荐 F-Droid 版本；Play 商店版本已过时。",
                    action = { TextButton(onClick = vm::installTermux) { Text("下载") } },
                )
                SetupStep(
                    done = ui.runPermission,
                    title = "2. 允许运行 Termux 命令",
                    detail = "系统设置 → 应用 → BlueKernel QEMU → 权限 → 其他权限 → 运行 Termux 命令。",
                    action = { TextButton(onClick = vm::openPermissionSettings) { Text("设置") } },
                )
                SetupStep(
                    done = false,
                    title = "3. 允许外部应用调用 Termux",
                    detail = "在 Termux 中执行下面一行，然后重启 Termux：",
                    action = null,
                )
                val command = "mkdir -p ~/.termux && echo 'allow-external-apps=true' >> ~/.termux/termux.properties && termux-reload-settings"
                SelectionContainer {
                    Text(
                        command,
                        fontFamily = FontFamily.Monospace,
                        fontSize = 11.sp,
                        color = Color(0xFF7CE38B),
                        modifier = Modifier
                            .fillMaxWidth()
                            .background(Color(0xFF050A07), RoundedCornerShape(6.dp))
                            .padding(8.dp),
                    )
                }
                OutlinedButton(onClick = vm::openTermux) { Text("打开 Termux") }
                Text(
                    "之后回到本 App，选择内核并点「启动 QEMU」。脚本会自动安装对应架构的 QEMU，并通过 127.0.0.1 传递内核和串口数据。",
                    style = MaterialTheme.typography.bodySmall,
                )
            }
        },
    )
}

@Composable
private fun SetupStep(done: Boolean, title: String, detail: String, action: (@Composable () -> Unit)?) {
    Row(verticalAlignment = Alignment.CenterVertically) {
        Column(Modifier.weight(1f)) {
            Text(
                (if (done) "✓ " else "") + title,
                fontWeight = FontWeight.SemiBold,
                style = MaterialTheme.typography.bodyMedium,
            )
            Text(detail, style = MaterialTheme.typography.bodySmall)
        }
        if (action != null) action()
    }
}
