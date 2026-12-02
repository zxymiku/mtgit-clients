package com.mtgit.client

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.os.Build
import android.os.IBinder
import androidx.core.app.NotificationCompat
import org.json.JSONObject
import java.io.BufferedReader
import java.io.InputStreamReader
import java.net.HttpURLConnection
import java.net.URL
import java.util.concurrent.atomic.AtomicInteger

class PushForegroundService : Service() {

    private val streamGeneration = AtomicInteger()
    private var workerThread: Thread? = null
    @Volatile private var connection: HttpURLConnection? = null
    private var currentUrl: String = ""
    private var currentToken: String = ""

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onCreate() {
        super.onCreate()
        ensureChannels()
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        val prefs = getSharedPreferences("mtgit_prefs", Context.MODE_PRIVATE)
        val url = intent?.getStringExtra("json_url") ?: prefs.getString("ntfy_json_url", "").orEmpty()
        val token = intent?.getStringExtra("token") ?: prefs.getString("ntfy_token", "").orEmpty()
        if (!isMtgitPushUrl(url) || token.isBlank()) {
            stopSelf()
            return START_NOT_STICKY
        }
        startForeground(1001, buildForegroundKeepaliveNotification())

        if (url != currentUrl || token != currentToken || workerThread?.isAlive != true) {
            currentUrl = url
            currentToken = token
            restartStreamLoop(url, token)
        }
        return START_STICKY
    }

    private fun restartStreamLoop(url: String, token: String) {
        val generation = streamGeneration.incrementAndGet()
        connection?.disconnect()
        workerThread?.interrupt()
        workerThread = Thread {
            while (streamGeneration.get() == generation && !Thread.currentThread().isInterrupted) {
                var conn: HttpURLConnection? = null
                try {
                    conn = (URL(url).openConnection() as HttpURLConnection).apply {
                        requestMethod = "GET"
                        instanceFollowRedirects = false
                        connectTimeout = 15000
                        readTimeout = 90000
                        setRequestProperty("Authorization", "Bearer $token")
                    }
                    if (streamGeneration.get() != generation) break
                    connection = conn
                    if (conn.responseCode == 200) {
                        BufferedReader(InputStreamReader(conn.inputStream, "UTF-8")).use { reader ->
                            while (streamGeneration.get() == generation) {
                                val raw = reader.readLine()?.trim() ?: break
                                if (raw.isNotEmpty() && streamGeneration.get() == generation) handleNtfyJsonLine(raw)
                            }
                        }
                    }
                } catch (_: Exception) {
                    // Silent reconnect after backoff
                } finally {
                    conn?.disconnect()
                    if (connection === conn) connection = null
                }
                try {
                    Thread.sleep(5000)
                } catch (_: InterruptedException) {
                    break
                }
            }
        }.apply { isDaemon = true; start() }
    }

    private fun handleNtfyJsonLine(raw: String) {
        try {
            val obj = JSONObject(raw)
            if (obj.optString("event") != "message") return
            val title = obj.optString("title", "MTGit 协同提醒")
            val body = obj.optString("message", "")
            val priority = obj.optInt("priority", 3)
            val clickUrl = obj.optString("click", "https://mtgit.zxymiku.top/")

            val channelId = when {
                priority >= 5 -> CHANNEL_URGENT
                priority == 4 -> CHANNEL_HIGH
                else -> CHANNEL_NORMAL
            }

            val openIntent = Intent(this, MainActivity::class.java).apply {
                flags = Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_SINGLE_TOP
                putExtra("target_url", clickUrl)
            }
            val pending = PendingIntent.getActivity(
                this,
                (System.currentTimeMillis() % 100000).toInt(),
                openIntent,
                PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE
            )

            val notif = NotificationCompat.Builder(this, channelId)
                .setSmallIcon(android.R.drawable.ic_dialog_info)
                .setContentTitle(title)
                .setContentText(body)
                .setStyle(NotificationCompat.BigTextStyle().bigText(body))
                .setAutoCancel(true)
                .setContentIntent(pending)
                .setPriority(if (priority >= 4) NotificationCompat.PRIORITY_HIGH else NotificationCompat.PRIORITY_DEFAULT)
                .build()

            val nm = getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
            nm.notify((System.currentTimeMillis() % Int.MAX_VALUE).toInt(), notif)
        } catch (_: Exception) {
            // ignore malformed JSON
        }
    }

    private fun buildForegroundKeepaliveNotification(): Notification {
        return NotificationCompat.Builder(this, CHANNEL_KEEPALIVE)
            .setSmallIcon(android.R.drawable.stat_notify_sync)
            .setContentTitle("MTGit 机械协同服务运行中")
            .setContentText("正在实时接收任务指派与组长催促提醒")
            .setOngoing(true)
            .setPriority(NotificationCompat.PRIORITY_MIN)
            .build()
    }

    private fun ensureChannels() {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.O) return
        val nm = getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
        nm.createNotificationChannel(
            NotificationChannel(CHANNEL_KEEPALIVE, "协同后台通知连接", NotificationManager.IMPORTANCE_MIN)
        )
        nm.createNotificationChannel(
            NotificationChannel(CHANNEL_NORMAL, "常规任务与进度提醒", NotificationManager.IMPORTANCE_DEFAULT)
        )
        nm.createNotificationChannel(
            NotificationChannel(CHANNEL_HIGH, "重要催促提醒", NotificationManager.IMPORTANCE_HIGH).apply {
                enableVibration(true)
            }
        )
        nm.createNotificationChannel(
            NotificationChannel(CHANNEL_URGENT, "紧急升级催促提醒", NotificationManager.IMPORTANCE_HIGH).apply {
                enableVibration(true)
                enableLights(true)
            }
        )
    }

    override fun onDestroy() {
        streamGeneration.incrementAndGet()
        connection?.disconnect()
        workerThread?.interrupt()
        super.onDestroy()
    }

    companion object {
        private const val CHANNEL_KEEPALIVE = "mtgit_keepalive"
        private const val CHANNEL_NORMAL = "mtgit_normal"
        private const val CHANNEL_HIGH = "mtgit_high"
        private const val CHANNEL_URGENT = "mtgit_urgent"

        fun start(context: Context, jsonUrl: String, token: String) {
            val intent = Intent(context, PushForegroundService::class.java).apply {
                putExtra("json_url", jsonUrl)
                putExtra("token", token)
            }
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                context.startForegroundService(intent)
            } else {
                context.startService(intent)
            }
        }
    }
}
