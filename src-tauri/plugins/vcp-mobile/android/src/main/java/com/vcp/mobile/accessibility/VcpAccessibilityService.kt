package com.vcp.mobile.accessibility

import android.accessibilityservice.AccessibilityService
import android.accessibilityservice.AccessibilityServiceInfo
import android.accessibilityservice.GestureDescription
import android.app.Activity
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.graphics.Path
import android.graphics.Rect
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.provider.Settings
import android.util.Log
import android.view.accessibility.AccessibilityEvent
import android.view.accessibility.AccessibilityManager
import android.view.accessibility.AccessibilityNodeInfo
import app.tauri.annotation.InvokeArg
import app.tauri.plugin.JSArray
import app.tauri.plugin.JSObject
import org.json.JSONObject
import java.util.Collections
import java.util.IdentityHashMap
import java.util.Locale
import java.util.concurrent.atomic.AtomicBoolean

class VcpAccessibilityService : AccessibilityService() {

    companion object {
        private const val TAG = "VcpAccessibility"
        private const val MAX_ALLOWED_DEPTH = 20
        private const val MAX_ALLOWED_NODES = 500
        private const val MAX_SEARCH_VISITED_NODES = 2_500

        @Volatile
        var instance: VcpAccessibilityService? = null
            private set

        fun isEnabledInSettings(context: Context): Boolean {
            val expectedComponent = ComponentName(context, VcpAccessibilityService::class.java)
            runCatching {
                val manager = context.getSystemService(Context.ACCESSIBILITY_SERVICE) as? AccessibilityManager
                val enabledList = manager?.getEnabledAccessibilityServiceList(AccessibilityServiceInfo.FEEDBACK_ALL_MASK)
                if (enabledList != null) {
                    val found = enabledList.any { info ->
                        val si = info.resolveInfo?.serviceInfo
                        si != null && si.packageName == context.packageName &&
                            (si.name == VcpAccessibilityService::class.java.name ||
                                si.name == ".accessibility.VcpAccessibilityService")
                    }
                    if (found) return true
                }
            }
            val raw = runCatching {
                Settings.Secure.getString(
                    context.contentResolver,
                    Settings.Secure.ENABLED_ACCESSIBILITY_SERVICES,
                )
            }.getOrNull() ?: return false
            return raw.split(':').any { entry ->
                ComponentName.unflattenFromString(entry.trim()) == expectedComponent
            }
        }

        fun getStatus(context: Context): JSObject {
            val enabled = isEnabledInSettings(context)
            val connected = instance != null
            return JSObject().apply {
                put("enabled", enabled)
                put("connected", connected)
            }
        }

        fun openSettings(activity: Activity) {
            val intent = Intent(Settings.ACTION_ACCESSIBILITY_SETTINGS).apply {
                addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
            }
            activity.startActivity(intent)
        }

        @Suppress("DEPRECATION")
        private fun recycleAllSafely(nodes: Iterable<AccessibilityNodeInfo>) {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) return
            for (node in nodes) {
                runCatching { node.recycle() }
            }
        }

        private fun requireConnectedService(): VcpAccessibilityService {
            return instance ?: throw IllegalStateException(
                "permission_denied: 无障碍服务尚未启用或未连接，请在系统无障碍设置中开启「VCP 无障碍自动化助手」"
            )
        }

        fun dumpTree(maxDepth: Int, maxNodes: Int, interactiveOnly: Boolean): JSObject {
            val service = requireConnectedService()
            val boundedDepth = maxDepth.coerceIn(1, MAX_ALLOWED_DEPTH)
            val boundedNodes = maxNodes.coerceIn(1, MAX_ALLOWED_NODES)
            val allocated = Collections.newSetFromMap(IdentityHashMap<AccessibilityNodeInfo, Boolean>())

            try {
                val root = service.rootInActiveWindow
                if (root == null) {
                    return JSObject().apply {
                        put("packageName", JSONObject.NULL)
                        put("nodeCount", 0)
                        put("truncated", false)
                        put("nodes", JSArray())
                    }
                }
                allocated.add(root)

                val rootPackage = root.packageName?.toString()
                var traversalIndex = 0
                var emittedNodes = 0
                var truncated = false
                val rect = Rect()

                fun isNodeInteractive(node: AccessibilityNodeInfo): Boolean {
                    return node.isClickable ||
                        node.isLongClickable ||
                        node.isEditable ||
                        node.isScrollable ||
                        node.isCheckable ||
                        node.isFocusable
                }

                fun collectNodes(node: AccessibilityNodeInfo, depth: Int): List<JSObject> {
                    if (emittedNodes >= boundedNodes) {
                        truncated = true
                        return emptyList()
                    }
                    val currentIndex = traversalIndex++
                    val includeSelf = !interactiveOnly || isNodeInteractive(node)

                    if (includeSelf) {
                        emittedNodes++
                    }

                    val childResults = ArrayList<JSObject>()
                    if (depth < boundedDepth) {
                        val childCount = node.childCount
                        for (i in 0 until childCount) {
                            if (emittedNodes >= boundedNodes) {
                                truncated = true
                                break
                            }
                            val child = runCatching { node.getChild(i) }.getOrNull() ?: continue
                            allocated.add(child)
                            childResults.addAll(collectNodes(child, depth + 1))
                        }
                    } else if (node.childCount > 0) {
                        truncated = true
                    }

                    if (!includeSelf) {
                        return childResults
                    }

                    node.getBoundsInScreen(rect)
                    val boundsObj = JSObject().apply {
                        put("left", rect.left)
                        put("top", rect.top)
                        put("right", rect.right)
                        put("bottom", rect.bottom)
                    }
                    val childrenArr = JSArray()
                    for (item in childResults) {
                        childrenArr.put(item)
                    }

                    val nodeObj = JSObject().apply {
                        put("index", currentIndex)
                        put("viewId", node.viewIdResourceName ?: JSONObject.NULL)
                        put("className", node.className?.toString() ?: JSONObject.NULL)
                        put("text", node.text?.toString() ?: JSONObject.NULL)
                        put("contentDescription", node.contentDescription?.toString() ?: JSONObject.NULL)
                        put("bounds", boundsObj)
                        put("clickable", node.isClickable)
                        put("editable", node.isEditable)
                        put("scrollable", node.isScrollable)
                        put("checked", node.isChecked)
                        put("focused", node.isFocused)
                        put("children", childrenArr)
                    }
                    return listOf(nodeObj)
                }

                val topNodes = collectNodes(root, 0)
                val nodesArray = JSArray()
                for (item in topNodes) {
                    nodesArray.put(item)
                }

                return JSObject().apply {
                    put("packageName", rootPackage ?: JSONObject.NULL)
                    put("nodeCount", emittedNodes)
                    put("truncated", truncated)
                    put("nodes", nodesArray)
                }
            } finally {
                recycleAllSafely(allocated)
            }
        }

        fun performNodeAction(
            viewId: String?,
            text: String?,
            index: Int?,
            action: String,
            argumentText: String?,
        ): JSObject {
            val service = requireConnectedService()
            val normalizedAction = action.trim().lowercase(Locale.ROOT)

            val globalActionCode = when (normalizedAction) {
                "back" -> GLOBAL_ACTION_BACK
                "home" -> GLOBAL_ACTION_HOME
                "recents" -> GLOBAL_ACTION_RECENTS
                "notifications" -> GLOBAL_ACTION_NOTIFICATIONS
                "quick_settings" -> GLOBAL_ACTION_QUICK_SETTINGS
                else -> null
            }

            if (globalActionCode != null) {
                val ok = service.performGlobalAction(globalActionCode)
                return JSObject().apply {
                    put("performed", ok)
                    put("action", normalizedAction)
                    put("global", true)
                }
            }

            val cleanViewId = viewId?.trim()?.takeIf { it.isNotEmpty() }
            val cleanText = text?.trim()?.takeIf { it.isNotEmpty() }
            if (cleanViewId == null && cleanText == null && index == null) {
                throw IllegalArgumentException("invalid_request: 非全局动作必须至少提供 selector.viewId、selector.text 或 selector.index 之一")
            }

            val allocated = Collections.newSetFromMap(IdentityHashMap<AccessibilityNodeInfo, Boolean>())
            try {
                val root = service.rootInActiveWindow
                    ?: throw IllegalStateException("当前活跃窗口不存在可操作的无障碍控件根节点")
                allocated.add(root)

                var traversalIndex = 0
                var exactMatch: AccessibilityNodeInfo? = null
                var exactMatchIndex = -1
                var partialTextMatch: AccessibilityNodeInfo? = null
                var partialTextMatchIndex = -1

                fun matchesViewId(node: AccessibilityNodeInfo, targetId: String): Boolean {
                    val actual = node.viewIdResourceName ?: return false
                    return actual == targetId || actual.endsWith(":id/$targetId")
                }

                fun search(node: AccessibilityNodeInfo) {
                    if (exactMatch != null || traversalIndex >= MAX_SEARCH_VISITED_NODES) return
                    val currentIndex = traversalIndex++

                    val idOk = cleanViewId == null || matchesViewId(node, cleanViewId)
                    val indexOk = index == null || currentIndex == index
                    if (idOk && indexOk) {
                        if (cleanText == null) {
                            exactMatch = node
                            exactMatchIndex = currentIndex
                            return
                        } else {
                            val nodeText = node.text?.toString()
                            val nodeDesc = node.contentDescription?.toString()
                            if (nodeText == cleanText || nodeDesc == cleanText) {
                                exactMatch = node
                                exactMatchIndex = currentIndex
                                return
                            }
                            if (partialTextMatch == null && (
                                    nodeText?.contains(cleanText, ignoreCase = true) == true ||
                                        nodeDesc?.contains(cleanText, ignoreCase = true) == true
                                )
                            ) {
                                partialTextMatch = node
                                partialTextMatchIndex = currentIndex
                            }
                        }
                    }

                    val count = node.childCount
                    for (i in 0 until count) {
                        if (exactMatch != null || traversalIndex >= MAX_SEARCH_VISITED_NODES) break
                        val child = runCatching { node.getChild(i) }.getOrNull() ?: continue
                        allocated.add(child)
                        search(child)
                    }
                }

                search(root)
                val target = exactMatch ?: partialTextMatch
                    ?: throw IllegalStateException("未找到匹配 selector 的无障碍节点")
                val matchedIdx = if (exactMatch != null) exactMatchIndex else partialTextMatchIndex

                fun resolveActionTarget(
                    start: AccessibilityNodeInfo,
                    predicate: (AccessibilityNodeInfo) -> Boolean,
                ): AccessibilityNodeInfo {
                    if (predicate(start)) return start
                    var cursor: AccessibilityNodeInfo? = start
                    for (hop in 0 until 4) {
                        val parent = runCatching { cursor?.parent }.getOrNull() ?: break
                        allocated.add(parent)
                        if (predicate(parent)) return parent
                        cursor = parent
                    }
                    return start
                }

                val performed = when (normalizedAction) {
                    "click" -> {
                        val receiver = resolveActionTarget(target) { it.isClickable }
                        receiver.performAction(AccessibilityNodeInfo.ACTION_CLICK)
                    }
                    "long_click" -> {
                        val receiver = resolveActionTarget(target) { it.isLongClickable }
                        receiver.performAction(AccessibilityNodeInfo.ACTION_LONG_CLICK)
                    }
                    "set_text" -> {
                        val receiver = resolveActionTarget(target) { it.isEditable }
                        val args = Bundle().apply {
                            putCharSequence(
                                AccessibilityNodeInfo.ACTION_ARGUMENT_SET_TEXT_CHARSEQUENCE,
                                argumentText ?: "",
                            )
                        }
                        receiver.performAction(AccessibilityNodeInfo.ACTION_SET_TEXT, args)
                    }
                    "scroll_forward" -> {
                        val receiver = resolveActionTarget(target) { it.isScrollable }
                        receiver.performAction(AccessibilityNodeInfo.ACTION_SCROLL_FORWARD)
                    }
                    "scroll_backward" -> {
                        val receiver = resolveActionTarget(target) { it.isScrollable }
                        receiver.performAction(AccessibilityNodeInfo.ACTION_SCROLL_BACKWARD)
                    }
                    "focus" -> {
                        target.performAction(AccessibilityNodeInfo.ACTION_FOCUS) ||
                            target.performAction(AccessibilityNodeInfo.ACTION_ACCESSIBILITY_FOCUS)
                    }
                    else -> throw IllegalArgumentException("invalid_request: 不支持的无障碍动作 '$action'")
                }

                return JSObject().apply {
                    put("performed", performed)
                    put("action", normalizedAction)
                    put("global", false)
                    put("matchedIndex", matchedIdx)
                    put("matchedViewId", target.viewIdResourceName ?: JSONObject.NULL)
                    put("matchedClassName", target.className?.toString() ?: JSONObject.NULL)
                    put("matchedText", target.text?.toString() ?: target.contentDescription?.toString() ?: JSONObject.NULL)
                }
            } finally {
                recycleAllSafely(allocated)
            }
        }

        fun dispatchGestureAction(
            kind: String,
            x: Float,
            y: Float,
            endX: Float?,
            endY: Float?,
            durationMs: Long,
            completion: (Result<JSObject>) -> Unit,
        ) {
            val finished = AtomicBoolean(false)
            fun completeOnce(res: Result<JSObject>) {
                if (finished.compareAndSet(false, true)) {
                    completion(res)
                }
            }

            try {
                val service = requireConnectedService()
                if (!x.isFinite() || !y.isFinite() || x < 0f || y < 0f) {
                    throw IllegalArgumentException("invalid_request: 手势起点坐标 (x, y) 必须为非负有限数值")
                }

                val normalizedKind = kind.trim().lowercase(Locale.ROOT)
                val path = Path()
                val effectiveDuration: Long

                when (normalizedKind) {
                    "tap" -> {
                        path.moveTo(x, y)
                        effectiveDuration = (if (durationMs <= 0L) 60L else durationMs).coerceIn(10L, 500L)
                    }
                    "swipe" -> {
                        val targetX = endX ?: throw IllegalArgumentException("invalid_request: swipe 手势必须提供 endX")
                        val targetY = endY ?: throw IllegalArgumentException("invalid_request: swipe 手势必须提供 endY")
                        if (!targetX.isFinite() || !targetY.isFinite() || targetX < 0f || targetY < 0f) {
                            throw IllegalArgumentException("invalid_request: 手势终点坐标 (endX, endY) 必须为非负有限数值")
                        }
                        path.moveTo(x, y)
                        path.lineTo(targetX, targetY)
                        effectiveDuration = (if (durationMs <= 0L) 300L else durationMs).coerceIn(50L, 10_000L)
                    }
                    else -> throw IllegalArgumentException("invalid_request: 不支持的手势类型 '$kind'（支持 tap | swipe）")
                }

                val stroke = GestureDescription.StrokeDescription(path, 0L, effectiveDuration)
                val gesture = GestureDescription.Builder().addStroke(stroke).build()
                val mainHandler = Handler(Looper.getMainLooper())

                val accepted = service.dispatchGesture(
                    gesture,
                    object : GestureResultCallback() {
                        override fun onCompleted(gestureDescription: GestureDescription?) {
                            completeOnce(
                                Result.success(
                                    JSObject().apply {
                                        put("completed", true)
                                        put("cancelled", false)
                                        put("kind", normalizedKind)
                                        put("durationMs", effectiveDuration)
                                    }
                                )
                            )
                        }

                        override fun onCancelled(gestureDescription: GestureDescription?) {
                            completeOnce(
                                Result.success(
                                    JSObject().apply {
                                        put("completed", false)
                                        put("cancelled", true)
                                        put("kind", normalizedKind)
                                        put("durationMs", effectiveDuration)
                                    }
                                )
                            )
                        }
                    },
                    mainHandler,
                )

                if (!accepted) {
                    completeOnce(
                        Result.failure(IllegalStateException("系统拒绝分发无障碍手势（可能屏幕已锁定或存在手势冲突）"))
                    )
                }
            } catch (error: Throwable) {
                completeOnce(Result.failure(error))
            }
        }
    }

    override fun onServiceConnected() {
        super.onServiceConnected()
        instance = this
        Log.i(TAG, "VcpAccessibilityService connected.")
    }

    override fun onAccessibilityEvent(event: AccessibilityEvent?) {
        // On-demand pull architecture: no background event recording to protect privacy & battery.
    }

    override fun onInterrupt() {
        Log.w(TAG, "VcpAccessibilityService interrupted.")
    }

    override fun onUnbind(intent: Intent?): Boolean {
        if (instance === this) {
            instance = null
        }
        Log.i(TAG, "VcpAccessibilityService unbound.")
        return super.onUnbind(intent)
    }

    override fun onDestroy() {
        if (instance === this) {
            instance = null
        }
        super.onDestroy()
    }
}

@InvokeArg
class AccessibilityDumpArgs {
    var maxDepth: Int? = 12
    var maxNodes: Int? = 200
    var interactiveOnly: Boolean? = false
}

@InvokeArg
class AccessibilitySelectorArg {
    var viewId: String? = null
    var text: String? = null
    var index: Int? = null
}

@InvokeArg
class AccessibilityActionArgs {
    var selector: AccessibilitySelectorArg? = null
    lateinit var action: String
    var argumentText: String? = null
}

@InvokeArg
class AccessibilityGestureArgs {
    lateinit var kind: String
    var x: Float = 0f
    var y: Float = 0f
    var endX: Float? = null
    var endY: Float? = null
    var durationMs: Long? = 0L
}
