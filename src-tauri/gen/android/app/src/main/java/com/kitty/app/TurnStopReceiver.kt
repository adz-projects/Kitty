package com.kitty.app

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent

/**
 * The Stop button on the "working" notification ([TurnService]). Rust knows what
 * is running and ends it; the notification goes when it has.
 */
class TurnStopReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent) {
        TurnService.stopping(context)
        // Nobody to tell: whatever was running is gone, so only the
        // notification is left to stop.
        if (!KittyPlugin.requestStop()) TurnService.stop(context)
    }
}
