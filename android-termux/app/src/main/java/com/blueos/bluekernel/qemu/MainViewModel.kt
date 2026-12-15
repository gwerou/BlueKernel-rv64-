package com.blueos.bluekernel.qemu

import android.app.Application
import androidx.lifecycle.AndroidViewModel
import androidx.lifecycle.viewModelScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import java.io.File

data class UiState(
    val kernelName: String? = null,
    val info: ImageInfo? = null,
    val cores: Int = 8,
    val termuxInstalled: Boolean = false,
    val runPermission: Boolean = false,
    val busy: Boolean = false,
    val launching: Boolean = false,
    val connected: Boolean = false,
    val console: String = "",
    val status: String = "选择 BlueKernel shell ELF 开始",
    val message: String? = null,
    val showSetup: Boolean = false,
)

class MainViewModel(app: Application) : AndroidViewModel(app) {
    private val _ui = MutableStateFlow(UiState())
    val ui: StateFlow<UiState> = _ui.asStateFlow()

    private var fileServer: FileServer? = null
    private var consoleClient: QemuConsole? = null
    private var monitor: QemuMonitor? = null

    private val serialPort = 12345
    private val monitorPort = 12346
    private val maxConsole = 200_000

    init {
        refreshEnvironment()
        restoreKernel()
        val prefs = getApplication<Application>()
            .getSharedPreferences("bluekernel_setup", android.content.Context.MODE_PRIVATE)
        if (!prefs.getBoolean("intro_seen", false)) {
            _ui.update { it.copy(showSetup = true) }
        }
    }

    override fun onCleared() {
        consoleClient?.close()
        fileServer?.close()
        BridgeService.stop(getApplication())
        super.onCleared()
    }

    fun refreshEnvironment() {
        val context = getApplication<Application>()
        _ui.update {
            it.copy(
                termuxInstalled = TermuxLauncher.isInstalled(context),
                runPermission = TermuxLauncher.canRunCommands(context),
            )
        }
    }

    private fun restoreKernel() {
        val file = KernelStore.kernel(getApplication())
        if (!file.isFile) return
        val info = ImageInspector.inspect(file)
        _ui.update {
            it.copy(
                kernelName = file.name,
                info = info,
                cores = info?.machine?.defaultCores ?: it.cores,
                status = if (info != null) "已恢复内核：${info.machine.label}" else "上次的内核无法识别",
            )
        }
    }

    fun importKernel(uri: android.net.Uri) {
        val context = getApplication<Application>()
        viewModelScope.launch {
            _ui.update { it.copy(busy = true, message = null) }
            try {
                val name = KernelStore.importKernel(context, uri)
                val file = KernelStore.kernel(context)
                val info = ImageInspector.inspect(file)
                _ui.update {
                    it.copy(
                        busy = false,
                        kernelName = name,
                        info = info,
                        cores = info?.machine?.defaultCores ?: it.cores,
                        status = if (info == null) {
                            "无法识别：需要 RV64/AArch64 ELF64 或 arm64 Image"
                        } else {
                            "内核就绪：${info.machine.label} · 1 GiB RAM · 8 GiB 稀疏盘"
                        },
                    )
                }
            } catch (t: Throwable) {
                _ui.update { it.copy(busy = false, message = t.message ?: "导入失败") }
            }
        }
    }

    fun importFat(uri: android.net.Uri) {
        val context = getApplication<Application>()
        viewModelScope.launch {
            try {
                val name = KernelStore.importFat(context, uri)
                _ui.update { it.copy(message = "FAT 基础镜像已导入：$name") }
            } catch (t: Throwable) {
                _ui.update { it.copy(message = t.message ?: "FAT 导入失败") }
            }
        }
    }

    fun setCores(value: Int) = _ui.update { it.copy(cores = value.coerceIn(1, 32)) }
    fun clearMessage() = _ui.update { it.copy(message = null) }
    fun clearConsole() = _ui.update { it.copy(console = "") }
    fun toggleSetup(show: Boolean) {
        if (!show) {
            getApplication<Application>()
                .getSharedPreferences("bluekernel_setup", android.content.Context.MODE_PRIVATE)
                .edit().putBoolean("intro_seen", true).apply()
        }
        _ui.update { it.copy(showSetup = show) }
    }

    fun installTermux() = TermuxLauncher.openInstall(getApplication())
    fun openTermux() = TermuxLauncher.openTermux(getApplication())
    fun openPermissionSettings() = TermuxLauncher.openPermissionSettings(getApplication())

    /**
     * Full one-click flow:
     *  1. serve kernel/FAT over a random-token loopback HTTP URL;
     *  2. render the bootstrap script with ports and URLs;
     *  3. ask Termux to run it;
     *  4. connect the console client, which waits for QEMU to start.
     */
    fun launch(resetDisk: Boolean = false) {
        val context = getApplication<Application>()
        refreshEnvironment()
        val state = _ui.value
        val info = state.info
        if (info == null) {
            _ui.update { it.copy(message = "请先选择有效的 BlueKernel ELF") }
            return
        }
        if (!state.termuxInstalled) {
            _ui.update { it.copy(message = "请先安装 Termux（建议 F-Droid 版本）", showSetup = true) }
            return
        }
        if (!state.runPermission) {
            _ui.update {
                it.copy(
                    message = "请在应用信息 → 权限 → 其他权限中允许「运行 Termux 命令」，然后返回重试",
                    showSetup = true,
                )
            }
            TermuxLauncher.openPermissionSettings(context)
            return
        }

        viewModelScope.launch {
            _ui.update { it.copy(launching = true, status = "正在生成 Termux 启动脚本…") }
            try {
                val script = withContext(Dispatchers.IO) {
                    prepareBootstrap(context, info.machine, state.cores, resetDisk)
                }
                monitor = QemuMonitor(monitorPort)
                BridgeService.start(context)
                connectConsole()
                TermuxLauncher.runScript(context, script.readText())
                _ui.update {
                    it.copy(
                        launching = false,
                        status = "已请求 Termux 启动；首次运行会安装 QEMU，请留意 Termux 窗口",
                    )
                }
            } catch (t: Throwable) {
                _ui.update { it.copy(launching = false, message = t.message ?: "启动失败") }
            }
        }
    }

    private suspend fun prepareBootstrap(
        context: Application,
        machine: Machine,
        cores: Int,
        resetDisk: Boolean,
    ): File = withContext(Dispatchers.IO) {
        fileServer?.close()
        val kernel = KernelStore.kernel(context)
        val fat = KernelStore.fatBase(context)
        val files = buildMap {
            put("kernel.elf", kernel)
            if (fat.isFile) put("fat-base.img", fat)
        }
        val server = FileServer(files)
        fileServer = server

        val template = context.assets.open("termux-bootstrap.sh").bufferedReader().use { it.readText() }
        val fatStamp = if (fat.isFile) fat.length().toString() + "-" + fat.lastModified() else "none"
        val script = template
            .replace("@SERIAL_PORT@", serialPort.toString())
            .replace("@MONITOR_PORT@", monitorPort.toString())
            .replace("@ARCH@", machine.archArg)
            .replace("@CORES@", cores.toString())
            .replace("@RAM_MB@", GUEST_RAM_MB.toString())
            .replace("@KERNEL_URL@", server.url("kernel.elf"))
            .replace("@FAT_URL@", if (fat.isFile) server.url("fat-base.img") else "")
            .replace("@WANT_FAT@", if (fat.isFile) "1" else "0")
            .replace("@FAT_STAMP@", fatStamp)
            .replace("@RESET_DISK@", if (resetDisk) "1" else "0")

        val dir = File(context.filesDir, "bootstrap").apply { mkdirs() }
        File(dir, "run-bluekernel.sh").apply {
            writeText(script)
            setExecutable(true, false)
        }
    }

    private fun connectConsole() {
        consoleClient?.close()
        _ui.update { it.copy(console = it.console + "\n[App] 等待 QEMU 串口（127.0.0.1:$serialPort）…\n") }
        val client = QemuConsole(
            port = serialPort,
            onText = { chunk ->
                _ui.update { state ->
                    val combined = state.console + chunk
                    state.copy(
                        console = if (combined.length > maxConsole)
                            combined.substring(combined.length - maxConsole) else combined
                    )
                }
            },
            onState = { connected, error ->
                _ui.update {
                    it.copy(
                        connected = connected,
                        status = when {
                            connected -> "已连接 QEMU 串口"
                            error != null -> error
                            else -> it.status
                        },
                    )
                }
            },
        )
        consoleClient = client
        client.connect()
    }

    fun send(line: String) {
        if (line.isNotEmpty()) consoleClient?.send(line)
    }

    fun sendCtrlC() = consoleClient?.sendRaw("\u0003")
    fun sendTab() = consoleClient?.sendRaw("\t")

    fun stopGuest() {
        viewModelScope.launch(Dispatchers.IO) {
            monitor?.quit()
            withContext(Dispatchers.Main) {
                _ui.update { it.copy(connected = false, status = "已向 QEMU 发送 quit") }
            }
            BridgeService.stop(getApplication())
        }
    }

    fun restartConnection() {
        connectConsole()
    }
}
