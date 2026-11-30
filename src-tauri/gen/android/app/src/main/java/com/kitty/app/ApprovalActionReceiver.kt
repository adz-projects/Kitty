package com.kitty.app

import android.app.NotificationManager
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent

/**
 * Handles inline "Allow" / "Deny" buttons on tool-approval notifications.
 */
class ApprovalActionReceiver : BroadcastReceiver() {

    override fun onReceive(context: Context, intent: Intent) {
        val actionId = intent.getStringExtra(EXTRA_ACTION_ID) ?: return
        val decision = intent.getStringExtra(EXTRA_DECISION) ?: return
        val sessionId = intent.getStringExtra(EXTRA_SESSION_ID)
        val notificationId = intent.getIntExtra(EXTRA_NOTIFICATION_ID, -1)

        if (notificationId >= 0) {
            val manager =
                context.getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
            manager.cancel(notificationId)
        }

        KittyPlugin.enqueueApprovalDecision(actionId, sessionId, decision)
    }

    companion object {
        const val EXTRA_ACTION_ID = "com.kitty.app.APPROVAL_ACTION_ID"
        const val EXTRA_SESSION_ID = "com.kitty.app.APPROVAL_SESSION_ID"
        const val EXTRA_DECISION = "com.kitty.app.APPROVAL_DECISION"
        const val EXTRA_NOTIFICATION_ID = "com.kitty.app.APPROVAL_NOTIFICATION_ID"
    }
}
