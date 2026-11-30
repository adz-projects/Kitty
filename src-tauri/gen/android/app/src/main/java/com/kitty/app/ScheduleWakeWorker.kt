package com.kitty.app

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import androidx.work.Worker
import androidx.work.WorkerParameters

/**
 * Fires near the earliest enabled scheduled task's due time (`syncScheduleWake`).
 *
 * - If Kitty's embedded engine is already alive in this process, briefly ensure
 *   [TurnService] is awake so the engine scheduler executes without Doze throttling.
 * - If WorkManager cold-started this Worker without an Activity/engine running,
 *   post a tap-to-open notification instead of spinning up a competing second
 *   daemon instance on the same SQLite DB; opening Kitty triggers BigTiny's
 *   built-in startup catch-up scheduler immediately.
 */
class ScheduleWakeWorker(
    context: Context,
    params: WorkerParameters
) : Worker(context, params) {

    override fun doWork(): Result {
        val taskName = inputData.getString("taskName")?.trim().orEmpty()
        if (KittyPlugin.isAppAlive()) {
            try {
                TurnService.start(applicationContext)
            } catch (_: Exception) {
                // Best-effort wake while already running.
            }
            return Result.success()
        }

        postDueNotification(taskName)
        return Result.success()
    }

    private fun postDueNotification(taskName: String) {
        val manager =
            applicationContext.getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
        if (manager.getNotificationChannel(CHANNEL_SCHEDULE) == null) {
            val channel = NotificationChannel(
                CHANNEL_SCHEDULE,
                "Scheduled tasks",
                NotificationManager.IMPORTANCE_DEFAULT
            ).apply {
                description = "Reminders when a scheduled task is due while Kitty is closed."
            }
            manager.createNotificationChannel(channel)
        }

        val openIntent = Intent(applicationContext, MainActivity::class.java).apply {
            flags = Intent.FLAG_ACTIVITY_NEW_TASK or
                Intent.FLAG_ACTIVITY_SINGLE_TOP or
                Intent.FLAG_ACTIVITY_CLEAR_TOP
        }
        val tapPending = PendingIntent.getActivity(
            applicationContext,
            NOTIFICATION_ID,
            openIntent,
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT
        )

        val label = if (taskName.isNotEmpty()) "\"$taskName\"" else "A scheduled task"
        val body = "$label is ready to run. Tap to open Kitty."
        val notification = Notification.Builder(applicationContext, CHANNEL_SCHEDULE)
            .setContentTitle("Scheduled task due")
            .setContentText(body)
            .setStyle(Notification.BigTextStyle().bigText(body))
            .setSmallIcon(R.drawable.ic_stat_activity)
            .setContentIntent(tapPending)
            .setAutoCancel(true)
            .build()
        manager.notify(NOTIFICATION_ID, notification)
    }

    companion object {
        const val CHANNEL_SCHEDULE = "kitty_schedule"
        private const val NOTIFICATION_ID = 4205
    }
}
