package dev.lankuu.app

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Intent
import android.net.Uri
import android.os.IBinder
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicBoolean

/** Keeps outbound transfers alive when the activity is backgrounded or closed. */
class OutgoingTransferService : Service() {
    private data class Job(
        val host: String,
        val port: Int,
        val token: String,
        val text: String?,
        val uris: List<Uri>,
        var nextUriIndex: Int = 0,
    )
    private val executor = Executors.newSingleThreadExecutor()
    private val busy = AtomicBoolean(false)
    @Volatile private var pending: Job? = null
    @Volatile private var cancelled = false

    override fun onCreate() {
        super.onCreate()
        getSystemService(NotificationManager::class.java).createNotificationChannel(
            NotificationChannel(CHANNEL, "Outgoing transfers", NotificationManager.IMPORTANCE_LOW),
        )
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        when (intent?.action) {
            ACTION_CANCEL -> { cancelled = true; stopSelf() }
            ACTION_RETRY -> pending?.let(::start)
            ACTION_SEND_TEXT, ACTION_SEND_FILES -> parse(intent)?.let { pending = it; start(it) }
        }
        return START_NOT_STICKY
    }

    private fun parse(intent: Intent): Job? {
        val host = intent.getStringExtra(EXTRA_HOST) ?: return null
        val token = intent.getStringExtra(EXTRA_TOKEN) ?: return null
        val uris = intent.getStringArrayListExtra(EXTRA_URIS).orEmpty().map(Uri::parse)
        return Job(host, intent.getIntExtra(EXTRA_PORT, LanKuuProtocol.transferPort), token,
            intent.getStringExtra(EXTRA_TEXT), uris)
    }

    private fun start(job: Job) {
        if (!busy.compareAndSet(false, true)) return
        cancelled = false
        startForeground(NOTIFICATION_ID, notification("Preparing transfer…", 0, true, false))
        executor.execute {
            val result = runCatching { runWithReconnect(job) }
            busy.set(false)
            result.onSuccess {
                pending = null
                publish(STATE_COMPLETE, "Transfer complete", 100)
                stopForeground(STOP_FOREGROUND_DETACH)
                stopSelf()
            }.onFailure { error ->
                publish(STATE_FAILED, error.message ?: "Transfer failed", -1)
                getSystemService(NotificationManager::class.java).notify(
                    NOTIFICATION_ID, notification("Transfer paused · tap Resume", 0, false, true),
                )
            }
        }
    }

    private fun runWithReconnect(job: Job) {
        val sender = LanKuuSender(contentResolver)
        if (job.text != null) {
            runCurrentWithReconnect { progress ->
                sender.sendText(job.host, job.port, job.token, job.text, progress)
            }
            return
        }

        while (job.nextUriIndex < job.uris.size) {
            val currentIndex = job.nextUriIndex
            val uri = job.uris[currentIndex]
            publish(STATE_RUNNING, "Sending file ${currentIndex + 1} of ${job.uris.size}", 0)
            runCurrentWithReconnect { progress ->
                sender.sendFile(job.host, job.port, job.token, uri, progress)
            }
            // Advance only after the receiver has acknowledged this exact file.
            // A retry or a manual Resume now starts at the failed file, never at
            // the first completed file in the batch.
            job.nextUriIndex += 1
        }
    }

    private fun runCurrentWithReconnect(sendCurrent: ((Long, Long) -> Unit) -> Unit) {
        var last: Throwable? = null
        repeat(3) { attempt ->
            if (cancelled) error("Transfer cancelled")
            try {
                sendCurrent(::publishProgress)
                return
            }
            catch (error: Throwable) {
                last = error
                if (attempt < 2) {
                    publish(STATE_RECONNECTING, "Connection lost · reconnecting…", -1)
                    Thread.sleep(1_000L shl attempt)
                }
            }
        }
        throw last ?: IllegalStateException("Transfer failed")
    }

    private fun publishProgress(sent: Long, total: Long) {
            if (cancelled) error("Transfer cancelled")
            val percent = if (total == 0L) 100 else ((sent * 100) / total).toInt()
            publish(STATE_RUNNING, "Sending · $percent%", percent)
    }

    private fun publish(state: String, message: String, progress: Int) {
        sendBroadcast(Intent(ACTION_EVENT).setPackage(packageName)
            .putExtra(EXTRA_STATE, state).putExtra(EXTRA_MESSAGE, message).putExtra(EXTRA_PROGRESS, progress))
        if (state == STATE_RUNNING || state == STATE_RECONNECTING) {
            getSystemService(NotificationManager::class.java).notify(
                NOTIFICATION_ID, notification(message, progress.coerceAtLeast(0), progress < 0, false),
            )
        }
    }

    private fun notification(text: String, progress: Int, indeterminate: Boolean, retry: Boolean): Notification {
        val builder = Notification.Builder(this, CHANNEL).setSmallIcon(R.drawable.ic_launcher)
            .setContentTitle("LanKuu transfer").setContentText(text).setOngoing(!retry)
            .setProgress(100, progress, indeterminate)
        val action = Intent(this, OutgoingTransferService::class.java).setAction(if (retry) ACTION_RETRY else ACTION_CANCEL)
        val pendingIntent = PendingIntent.getService(this, if (retry) 2 else 1, action,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE)
        return builder.addAction(0, if (retry) "Resume" else "Cancel", pendingIntent).build()
    }

    override fun onDestroy() { cancelled = true; executor.shutdownNow(); super.onDestroy() }
    override fun onBind(intent: Intent?): IBinder? = null

    companion object {
        const val ACTION_SEND_TEXT = "dev.lankuu.app.SEND_TEXT"
        const val ACTION_SEND_FILES = "dev.lankuu.app.SEND_FILES"
        const val ACTION_RETRY = "dev.lankuu.app.RETRY_TRANSFER"
        const val ACTION_CANCEL = "dev.lankuu.app.CANCEL_TRANSFER"
        const val ACTION_EVENT = "dev.lankuu.app.TRANSFER_EVENT"
        const val EXTRA_HOST = "host"; const val EXTRA_PORT = "port"; const val EXTRA_TOKEN = "token"
        const val EXTRA_TEXT = "text"; const val EXTRA_URIS = "uris"; const val EXTRA_STATE = "state"
        const val EXTRA_MESSAGE = "message"; const val EXTRA_PROGRESS = "progress"
        const val STATE_RUNNING = "running"; const val STATE_RECONNECTING = "reconnecting"
        const val STATE_FAILED = "failed"; const val STATE_COMPLETE = "complete"
        private const val CHANNEL = "lankuu_outgoing_transfer"; private const val NOTIFICATION_ID = 45_457
    }
}
