package com.vcp.mobile.service

import android.app.Activity
import android.app.Notification
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.RemoteInput
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.os.Build
import android.os.Bundle
import android.provider.Settings
import android.service.notification.NotificationListenerService
import android.service.notification.StatusBarNotification
import android.util.Log
import app.tauri.annotation.InvokeArg
import app.tauri.plugin.JSArray
import app.tauri.plugin.JSObject
import org.json.JSONObject

class VcpNotificationListenerService : NotificationListenerService() {
    companion object {
        private const val TAG = "VcpNotificationListener"
        private const val MAX_NOTIFICATIONS_LIMIT = 50

        @Volatile
        var instance: VcpNotificationListenerService? = null
            private set

        fun isEnabledInSettings(context: Context): Boolean {
            val component = ComponentName(context, VcpNotificationListenerService::class.java)
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O_MR1) {
                val nm = context.getSystemService(NotificationManager::class.java)
                if (nm != null) {
                    return runCatching { nm.isNotificationListenerAccessGranted(component) }
                        .getOrDefault(false)
                }
            }
            val granted = runCatching {
                Settings.Secure.getString(context.contentResolver, "enabled_notification_listeners")
            }.getOrNull() ?: return false
            return granted.split(':').any { ComponentName.unflattenFromString(it.trim()) == component }
        }

        fun getStatus(context: Context): JSObject {
            return JSObject().apply {
                put("enabled", isEnabledInSettings(context))
                put("connected", instance != null)
            }
        }

        fun openSettings(activity: Activity) {
            val intent = Intent(Settings.ACTION_NOTIFICATION_LISTENER_SETTINGS).apply {
                addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
            }
            activity.startActivity(intent)
        }

        private fun requireConnectedService(): VcpNotificationListenerService {
            return instance ?: throw IllegalStateException(
                "permission_denied: 通知监听服务尚未启用或未连接，请在系统设置中授予「VCP 连接守护助手」通知使用权"
            )
        }

        private fun findReplyAction(notification: Notification?): Notification.Action? {
            val actions = notification?.actions ?: return null
            return actions.firstOrNull { action ->
                action.actionIntent != null &&
                    !action.remoteInputs.isNullOrEmpty() &&
                    action.remoteInputs.any { input ->
                        input.allowFreeFormInput || !input.choices.isNullOrEmpty()
                    }
            }
        }

        fun listActiveNotificationsSnapshot(limit: Int = MAX_NOTIFICATIONS_LIMIT): JSObject {
            val service = requireConnectedService()
            val boundedLimit = limit.coerceIn(1, MAX_NOTIFICATIONS_LIMIT)
            val allActive = service.activeNotifications ?: emptyArray()
            val sorted = allActive.sortedByDescending { it.postTime }

            val items = JSArray()
            for (sbn in sorted.take(boundedLimit)) {
                val notification = sbn.notification
                val extras = notification?.extras
                val title = extras?.getCharSequence(Notification.EXTRA_TITLE)?.toString()
                val text = extras?.getCharSequence(Notification.EXTRA_TEXT)?.toString()
                    ?: extras?.getCharSequence(Notification.EXTRA_BIG_TEXT)?.toString()
                val subText = extras?.getCharSequence(Notification.EXTRA_SUB_TEXT)?.toString()
                val canReply = findReplyAction(notification) != null

                val obj = JSObject().apply {
                    put("key", sbn.key)
                    put("packageName", sbn.packageName)
                    put("title", title ?: JSONObject.NULL)
                    put("text", text ?: JSONObject.NULL)
                    put("subText", subText ?: JSONObject.NULL)
                    put("postTime", sbn.postTime)
                    put("ongoing", sbn.isOngoing)
                    put("clearable", sbn.isClearable)
                    put("canReply", canReply)
                }
                items.put(obj)
            }

            return JSObject().apply {
                put("count", items.length())
                put("totalActive", allActive.size)
                put("notifications", items)
            }
        }

        fun dismissNotificationByKey(key: String): JSObject {
            val cleanKey = key.trim()
            if (cleanKey.isEmpty()) {
                throw IllegalArgumentException("invalid_request: 通知 key 不能为空")
            }
            val service = requireConnectedService()
            service.cancelNotification(cleanKey)
            return JSObject().apply {
                put("dismissed", true)
                put("key", cleanKey)
            }
        }

        fun replyToNotification(key: String, replyText: String): JSObject {
            val cleanKey = key.trim()
            if (cleanKey.isEmpty()) {
                throw IllegalArgumentException("invalid_request: 通知 key 不能为空")
            }
            if (replyText.isBlank()) {
                throw IllegalArgumentException("invalid_request: 回复内容 replyText 不能为空")
            }
            val service = requireConnectedService()
            val allActive = service.activeNotifications ?: emptyArray()
            val sbn = allActive.firstOrNull { it.key == cleanKey }
                ?: throw IllegalStateException("未找到 key 对应的活跃通知（可能已被清除）")
            val replyAction = findReplyAction(sbn.notification)
                ?: throw IllegalStateException("该通知不支持快捷回复 (RemoteInput)")

            val remoteInputs = replyAction.remoteInputs
            val fillInIntent = Intent().apply {
                addFlags(Intent.FLAG_RECEIVER_FOREGROUND)
            }
            val resultsBundle = Bundle()
            for (input in remoteInputs) {
                resultsBundle.putCharSequence(input.resultKey, replyText)
            }
            RemoteInput.addResultsToIntent(remoteInputs, fillInIntent, resultsBundle)

            try {
                replyAction.actionIntent.send(service.applicationContext, 0, fillInIntent)
            } catch (error: PendingIntent.CanceledException) {
                throw IllegalStateException("快捷回复意图已失效: ${error.message}")
            }

            return JSObject().apply {
                put("replied", true)
                put("key", cleanKey)
                put("packageName", sbn.packageName)
                put("actionTitle", replyAction.title?.toString() ?: JSONObject.NULL)
            }
        }
    }

    override fun onListenerConnected() {
        super.onListenerConnected()
        instance = this
        Log.i(TAG, "Notification Listener connected.")
    }

    override fun onListenerDisconnected() {
        if (instance === this) {
            instance = null
        }
        super.onListenerDisconnected()
        Log.i(TAG, "Notification Listener disconnected.")
    }

    override fun onUnbind(intent: Intent?): Boolean {
        if (instance === this) {
            instance = null
        }
        return super.onUnbind(intent)
    }

    override fun onDestroy() {
        if (instance === this) {
            instance = null
        }
        super.onDestroy()
    }

    override fun onNotificationPosted(sbn: StatusBarNotification?) {
        // On-demand pull only: do nothing passively to protect user privacy.
    }

    override fun onNotificationRemoved(sbn: StatusBarNotification?) {
        // Do nothing
    }
}

@InvokeArg
class ListNotificationsArgs {
    var limit: Int? = 30
}

@InvokeArg
class DismissNotificationArgs {
    lateinit var key: String
}

@InvokeArg
class ReplyNotificationArgs {
    lateinit var key: String
    lateinit var replyText: String
}
