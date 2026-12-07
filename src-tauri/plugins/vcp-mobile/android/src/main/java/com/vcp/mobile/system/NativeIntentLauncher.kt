package com.vcp.mobile.system

import android.app.Activity
import android.content.Intent
import android.net.Uri
import android.os.Build
import android.provider.Settings
import app.tauri.annotation.InvokeArg
import app.tauri.plugin.JSArray
import app.tauri.plugin.JSObject
import com.vcp.mobile.accessibility.VcpAccessibilityService
import com.vcp.mobile.service.VcpNotificationListenerService
import com.vcp.mobile.shizuku.NativeShizukuBridge
import org.json.JSONObject
import java.util.Locale

internal class NativeIntentLauncher(private val activity: Activity) {

    fun getAndroidDeviceInfo(): JSObject {
        val abis = JSArray()
        Build.SUPPORTED_ABIS?.forEach { abis.put(it) }
        return JSObject().apply {
            put("brand", Build.BRAND ?: "")
            put("manufacturer", Build.MANUFACTURER ?: "")
            put("model", Build.MODEL ?: "")
            put("device", Build.DEVICE ?: "")
            put("release", Build.VERSION.RELEASE ?: "")
            put("sdkInt", Build.VERSION.SDK_INT)
            put("abi", Build.SUPPORTED_ABIS?.firstOrNull() ?: "arm64-v8a")
            put("supportedAbis", abis)
        }
    }

    fun openUrl(rawUrl: String): JSObject {
        val trimmed = rawUrl.trim()
        if (trimmed.isEmpty()) {
            throw IllegalArgumentException("invalid_request: url 不能为空")
        }
        val uri = Uri.parse(trimmed)
        val scheme = uri.scheme?.lowercase(Locale.ROOT)
            ?: throw IllegalArgumentException("invalid_request: url 必须包含协议头 (例如 https:// 或自定义 DeepLink)")
        if (scheme == "file" || scheme == "content" || scheme == "javascript") {
            throw IllegalArgumentException("invalid_request: 禁止通过 open_url 直接暴露 '$scheme:' 协议")
        }

        val intent = Intent(Intent.ACTION_VIEW, uri).apply {
            addCategory(Intent.CATEGORY_BROWSABLE)
            addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        }
        activity.startActivity(intent)

        return JSObject().apply {
            put("opened", true)
            put("url", trimmed)
            put("scheme", scheme)
        }
    }

    @Suppress("DEPRECATION")
    fun launchApp(rawPackageName: String): JSObject {
        val pkg = rawPackageName.trim()
        if (pkg.isEmpty()) {
            throw IllegalArgumentException("invalid_request: packageName 不能为空")
        }
        val pm = activity.packageManager
        val intent = pm.getLaunchIntentForPackage(pkg) ?: run {
            val fallback = Intent(Intent.ACTION_MAIN).apply {
                addCategory(Intent.CATEGORY_LAUNCHER)
                setPackage(pkg)
            }
            val resolved = pm.queryIntentActivities(fallback, 0).firstOrNull()
                ?: throw IllegalStateException("未找到包名为 '$pkg' 的可启动应用入口")
            fallback.apply {
                setClassName(resolved.activityInfo.packageName, resolved.activityInfo.name)
            }
        }
        intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        activity.startActivity(intent)

        return JSObject().apply {
            put("launched", true)
            put("packageName", pkg)
        }
    }

    fun launchCustomIntent(
        action: String,
        dataUri: String?,
        packageName: String?,
        mimeType: String?,
        extrasJson: String?,
    ): JSObject {
        val cleanAction = action.trim()
        if (cleanAction.isEmpty()) {
            throw IllegalArgumentException("invalid_request: action 不能为空")
        }
        val intent = Intent(cleanAction).apply {
            addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        }
        val parsedUri = dataUri?.trim()?.takeIf { it.isNotEmpty() }?.let { raw ->
            val u = Uri.parse(raw)
            val scheme = u.scheme?.lowercase(Locale.ROOT)
            if (scheme == "file" || scheme == "javascript") {
                throw IllegalArgumentException("invalid_request: 禁止在自定义 Intent 中使用 '$scheme:' URI")
            }
            u
        }
        val cleanMime = mimeType?.trim()?.takeIf { it.isNotEmpty() }
        when {
            parsedUri != null && cleanMime != null -> intent.setDataAndType(parsedUri, cleanMime)
            parsedUri != null -> intent.data = parsedUri
            cleanMime != null -> intent.type = cleanMime
        }
        packageName?.trim()?.takeIf { it.isNotEmpty() }?.let { pkg ->
            if (pkg == activity.packageName) {
                throw IllegalArgumentException("invalid_request: 禁止通过外部 Intent 发射器定向调用宿主私有组件")
            }
            intent.setPackage(pkg)
        }

        if (!extrasJson.isNullOrBlank()) {
            val json = JSONObject(extrasJson)
            val keys = json.keys()
            while (keys.hasNext()) {
                val key = keys.next()
                when (val value = json.opt(key)) {
                    null, JSONObject.NULL -> {}
                    is Boolean -> intent.putExtra(key, value)
                    is Int -> intent.putExtra(key, value)
                    is Long -> intent.putExtra(key, value)
                    is Double -> intent.putExtra(key, value)
                    is String -> intent.putExtra(key, value)
                    else -> intent.putExtra(key, value.toString())
                }
            }
        }

        activity.startActivity(intent)
        return JSObject().apply {
            put("launched", true)
            put("action", cleanAction)
        }
    }

    fun openTakeoverSettings(
        target: String,
        shizukuBridge: NativeShizukuBridge,
        launchRootManager: () -> Boolean,
    ): JSObject {
        val normalized = target.trim().lowercase(Locale.ROOT)
        when (normalized) {
            "accessibility" -> VcpAccessibilityService.openSettings(activity)
            "notifications", "notification_listener", "notificationlistener" ->
                VcpNotificationListenerService.openSettings(activity)
            "shizuku" -> shizukuBridge.openShizukuOrSettings()
            "root" -> {
                if (!launchRootManager()) {
                    openAppDetailsSettings()
                }
            }
            "app", "app_details", "appdetails" -> openAppDetailsSettings()
            else -> throw IllegalArgumentException("invalid_request: 未知的 Android 接管设置目标 '$target'")
        }
        return JSObject().apply {
            put("opened", true)
            put("target", normalized)
        }
    }

    private fun openAppDetailsSettings() {
        val intent = Intent(Settings.ACTION_APPLICATION_DETAILS_SETTINGS).apply {
            data = Uri.parse("package:${activity.packageName}")
            addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        }
        activity.startActivity(intent)
    }
}

@InvokeArg
class OpenUrlIntentArgs {
    lateinit var url: String
}

@InvokeArg
class LaunchAppIntentArgs {
    lateinit var packageName: String
}

@InvokeArg
class CustomIntentArgs {
    lateinit var action: String
    var dataUri: String? = null
    var packageName: String? = null
    var mimeType: String? = null
    var extrasJson: String? = null
}

@InvokeArg
class OpenTakeoverSettingsArgs {
    lateinit var target: String
}
