package com.blueos.bluekernel.qemu

import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri

/**
 * Integration with Termux's RUN_COMMAND service.
 *
 * Termux must have allow-external-apps=true in ~/.termux/termux.properties and
 * the caller must be granted com.termux.permission.RUN_COMMAND (Termux shows
 * it under App info -> Permissions -> Additional permissions).
 */
object TermuxLauncher {
    const val PKG = "com.termux"
    private const val SERVICE = "com.termux.app.RunCommandService"
    private const val ACTION = "com.termux.RUN_COMMAND"
    private const val EXTRA_PATH = "com.termux.RUN_COMMAND_PATH"
    private const val EXTRA_ARGS = "com.termux.RUN_COMMAND_ARGUMENTS"
    private const val EXTRA_WORKDIR = "com.termux.RUN_COMMAND_WORKDIR"
    private const val EXTRA_BACKGROUND = "com.termux.RUN_COMMAND_BACKGROUND"
    private const val EXTRA_STDIN = "com.termux.RUN_COMMAND_STDIN"
    private const val EXTRA_LABEL = "com.termux.RUN_COMMAND_COMMAND_LABEL"

    private const val HOME = "/data/data/com.termux/files/home"
    private const val PREFIX = "/data/data/com.termux/files/usr"

    fun isInstalled(context: Context): Boolean = runCatching {
        context.packageManager.getPackageInfo(PKG, 0)
        true
    }.getOrDefault(false)

    fun canRunCommands(context: Context): Boolean =
        context.checkSelfPermission("com.termux.permission.RUN_COMMAND") ==
            android.content.pm.PackageManager.PERMISSION_GRANTED

    fun openTermux(context: Context) {
        val intent = context.packageManager.getLaunchIntentForPackage(PKG)
        if (intent != null) {
            intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
            context.startActivity(intent)
        } else {
            openInstall(context)
        }
    }

    fun openPermissionSettings(context: Context) {
        val intent = Intent(android.provider.Settings.ACTION_APPLICATION_DETAILS_SETTINGS).apply {
            data = Uri.parse("package:${context.packageName}")
            addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        }
        context.startActivity(intent)
    }

    fun openInstall(context: Context) {
        val intent = Intent(Intent.ACTION_VIEW, Uri.parse("https://f-droid.org/packages/$PKG/")).apply {
            addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        }
        runCatching { context.startActivity(intent) }
    }

    /**
     * Asks Termux to run [script] through `bash -s`, passing it on stdin.
     *
     * This is important: Termux cannot read files under our app's private
     * data directory. Passing the script via EXTRA_STDIN avoids any shared
     * storage or world-readable bootstrap file. Requires Termux >= 0.109,
     * which all current F-Droid builds satisfy.
     */
    fun runScript(context: Context, script: String) {
        val intent = Intent(ACTION).apply {
            setClassName(PKG, SERVICE)
            putExtra(EXTRA_PATH, "$PREFIX/bin/bash")
            putExtra(EXTRA_ARGS, arrayOf("-s"))
            putExtra(EXTRA_STDIN, script)
            putExtra(EXTRA_WORKDIR, HOME)
            putExtra(EXTRA_BACKGROUND, false)
            putExtra(EXTRA_LABEL, "BlueKernel QEMU")
            addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        }
        // The caller is the foreground activity, so startService is allowed.
        // Do not use startForegroundService: we do not own Termux's service
        // lifecycle and cannot satisfy its startForeground() contract.
        context.startService(intent)
    }
}
