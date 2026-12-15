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

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.os.IBinder
import android.os.PowerManager
import androidx.core.app.NotificationCompat
import androidx.core.app.ServiceCompat
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.flow.collectLatest
import kotlinx.coroutines.launch

/**
 * Keeps the QEMU child process alive while the app is in the background.
 *
 * The emulator is a long-running CPU-bound child; without a foreground service
 * Android would freeze or kill it as soon as the activity is not visible. The
 * service only hosts lifecycle and the wake lock — [QemuEngine] owns the
 * process itself so the activity can observe it without binding.
 */
class QemuService : Service() {

    companion object {
        private const val CHANNEL_ID = "qemu"
        private const val NOTIFICATION_ID = 1
        private const val ACTION_START = "com.blueos.bluekernel.qemu.action.START"
        private const val EXTRA_IMAGE = "image"
        private const val EXTRA_DISK = "disk"
        private const val EXTRA_CORES = "cores"

        fun start(context: Context, imagePath: String, diskPath: String, cores: Int) {
            val intent = Intent(context, QemuService::class.java).apply {
                action = ACTION_START
                putExtra(EXTRA_IMAGE, imagePath)
                putExtra(EXTRA_DISK, diskPath)
                putExtra(EXTRA_CORES, cores)
            }
            androidx.core.content.ContextCompat.startForegroundService(context, intent)
        }
    }

    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)
    private var wakeLock: PowerManager.WakeLock? = null
    private var sawRunning = false

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onCreate() {
        super.onCreate()
        createChannel()
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (intent?.action != ACTION_START) {
            stopSelf()
            return START_NOT_STICKY
        }

        ServiceCompat.startForeground(
            this,
            NOTIFICATION_ID,
            buildNotification("正在启动 QEMU…"),
            ServiceInfo.FOREGROUND_SERVICE_TYPE_SPECIAL_USE,
        )
        acquireWakeLock()

        val image = intent.getStringExtra(EXTRA_IMAGE)
        val disk = intent.getStringExtra(EXTRA_DISK)
        val cores = intent.getIntExtra(EXTRA_CORES, Machine.AARCH64.defaultCores)
        if (image == null || disk == null) {
            stopSelf()
            return START_NOT_STICKY
        }
        QemuEngine.start(this, image, disk, cores)

        scope.launch {
            QemuEngine.state.collectLatest { state ->
                if (state.running) {
                    sawRunning = true
                    updateNotification("BlueKernel 正在运行 · ${state.machine?.label ?: ""}")
                }
                if (state.error != null || (sawRunning && !state.running)) {
                    stopSelf()
                }
            }
        }
        return START_NOT_STICKY
    }

    override fun onDestroy() {
        scope.cancel()
        wakeLock?.let { if (it.isHeld) it.release() }
        wakeLock = null
        if (QemuEngine.state.value.running) {
            QemuEngine.stop()
        }
        super.onDestroy()
    }

    private fun acquireWakeLock() {
        if (wakeLock != null) return
        val power = getSystemService(Context.POWER_SERVICE) as PowerManager
        wakeLock = power.newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "bluekernel:qemu").apply {
            setReferenceCounted(false)
            acquire()
        }
    }

    private fun createChannel() {
        val manager = getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
        manager.createNotificationChannel(
            NotificationChannel(CHANNEL_ID, "QEMU 运行状态", NotificationManager.IMPORTANCE_LOW)
        )
    }

    private fun buildNotification(text: String): Notification {
        val open = PendingIntent.getActivity(
            this,
            0,
            Intent(this, MainActivity::class.java),
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
        )
        return NotificationCompat.Builder(this, CHANNEL_ID)
            .setSmallIcon(R.drawable.ic_launcher_foreground)
            .setContentTitle("BlueKernel QEMU")
            .setContentText(text)
            .setOngoing(true)
            .setContentIntent(open)
            .build()
    }

    private fun updateNotification(text: String) {
        val manager = getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
        manager.notify(NOTIFICATION_ID, buildNotification(text))
    }
}
