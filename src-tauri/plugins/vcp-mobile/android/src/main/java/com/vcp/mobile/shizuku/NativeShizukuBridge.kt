package com.vcp.mobile.shizuku

import android.app.Activity
import android.content.Context
import android.content.Intent
import android.content.pm.PackageInfo
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.os.IBinder
import android.provider.Settings
import android.util.Log
import app.tauri.annotation.InvokeArg
import app.tauri.plugin.Invoke
import app.tauri.plugin.JSObject
import com.vcp.mobile.runtime.deliverError
import com.vcp.mobile.runtime.deliverResult
import org.json.JSONObject
import java.io.ByteArrayOutputStream
import java.io.File
import java.io.InputStream
import java.nio.charset.StandardCharsets
import java.util.concurrent.ArrayBlockingQueue
import java.util.concurrent.RejectedExecutionException
import java.util.concurrent.ThreadPoolExecutor
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean

internal class NativeShizukuBridge(private val activity: Activity) {

    companion object {
        private const val TAG = "NativeShizukuBridge"
        const val SHIZUKU_PACKAGE = "moe.shizuku.privileged.api"
        private const val SHIZUKU_PROVIDER_AUTHORITY = "moe.shizuku.privileged.api.shizuku"
        private const val SHIZUKU_BINDER_KEY = "moe.shizuku.privileged.api.intent.extra.BINDER"
        private const val MAX_OUTPUT_BYTES = 256 * 1024
        private const val DEFAULT_TIMEOUT_MS = 15_000L
        private const val MIN_TIMEOUT_MS = 500L
        private const val MAX_TIMEOUT_MS = 60_000L
    }

    private val destroying = AtomicBoolean(false)
    private val executor = ThreadPoolExecutor(
        1,
        1,
        0L,
        TimeUnit.MILLISECONDS,
        ArrayBlockingQueue(16),
        { runnable -> Thread(runnable, "vcp-shizuku-bridge") },
        ThreadPoolExecutor.AbortPolicy(),
    )

    fun submit(invoke: Invoke, operation: String, block: () -> Unit) {
        if (destroying.get()) {
            invoke.deliverError("$operation unavailable: plugin is shutting down")
            return
        }
        try {
            executor.execute {
                if (destroying.get()) {
                    invoke.deliverError("$operation unavailable: plugin was destroyed")
                    return@execute
                }
                try {
                    block()
                } catch (error: Throwable) {
                    Log.e(TAG, "$operation failed", error)
                    invoke.deliverError(error.message ?: "$operation failed")
                }
            }
        } catch (_: RejectedExecutionException) {
            invoke.deliverError("$operation unavailable: Shizuku queue is full")
        }
    }

    private fun queryShizukuPackage(context: Context): PackageInfo? {
        return try {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                context.packageManager.getPackageInfo(
                    SHIZUKU_PACKAGE,
                    PackageManager.PackageInfoFlags.of(0),
                )
            } else {
                @Suppress("DEPRECATION")
                context.packageManager.getPackageInfo(SHIZUKU_PACKAGE, 0)
            }
        } catch (_: PackageManager.NameNotFoundException) {
            null
        } catch (error: Throwable) {
            Log.w(TAG, "Unable to query Shizuku package", error)
            null
        }
    }

    @Suppress("DEPRECATION")
    private fun probeShizukuBinderAlive(context: Context): Boolean {
        return try {
            val provider = context.packageManager.resolveContentProvider(SHIZUKU_PROVIDER_AUTHORITY, 0)
                ?: return false
            if (!provider.exported) return false
            val reply = context.contentResolver.call(
                Uri.parse("content://$SHIZUKU_PROVIDER_AUTHORITY"),
                "getBinder",
                null,
                Bundle(),
            ) ?: return false
            val binder: IBinder? = reply.getBinder(SHIZUKU_BINDER_KEY)
            binder != null && binder.isBinderAlive && binder.pingBinder()
        } catch (_: Throwable) {
            false
        }
    }

    private fun locateRishBridge(context: Context): File? {
        val candidates = listOf(
            File(context.filesDir, "shizuku/rish"),
            File(context.filesDir, "vcp-cli/bin/rish"),
            File(context.filesDir, "bin/rish"),
            File("/data/local/tmp/rish"),
        )
        for (file in candidates) {
            if (file.isFile && file.canRead()) {
                if (!file.canExecute() && file.absolutePath.startsWith(context.filesDir.absolutePath)) {
                    runCatching { file.setExecutable(true, true) }
                }
                return file
            }
        }
        return null
    }

    fun getStatusSnapshot(context: Context = activity.applicationContext): JSObject {
        val pkgInfo = queryShizukuPackage(context)
        val installed = pkgInfo != null
        val daemonRunning = if (installed) probeShizukuBinderAlive(context) else false
        val bridgeFile = locateRishBridge(context)
        val available = installed && bridgeFile != null && (daemonRunning || bridgeFile.canRead())

        val reason = when {
            !installed -> "设备未安装 Shizuku (moe.shizuku.privileged.api)"
            bridgeFile == null && daemonRunning ->
                "Shizuku 服务正在运行，但应用沙箱内尚未部署 rish 桥接脚本 (files/shizuku/rish)"
            bridgeFile == null ->
                "Shizuku 已安装，但后台服务未激活且未部署 rish 桥接脚本 (files/shizuku/rish)"
            !daemonRunning ->
                "已找到 rish 桥接脚本 (${bridgeFile.name})，若执行失败请先在 Shizuku 应用内启动无线调试服务并授权"
            else -> "Shizuku 服务与 rish 桥接脚本已就绪"
        }

        return JSObject().apply {
            put("installed", installed)
            put("versionName", pkgInfo?.versionName ?: JSONObject.NULL)
            put("daemonRunning", daemonRunning)
            put("bridgePath", bridgeFile?.absolutePath ?: JSONObject.NULL)
            put("available", available)
            put("reason", reason)
        }
    }

    fun openShizukuOrSettings() {
        val launchIntent = activity.packageManager.getLaunchIntentForPackage(SHIZUKU_PACKAGE)
        if (launchIntent != null) {
            launchIntent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
            activity.startActivity(launchIntent)
            return
        }
        val settingsIntent = Intent(Settings.ACTION_APPLICATION_DETAILS_SETTINGS).apply {
            data = Uri.parse("package:${activity.packageName}")
            addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        }
        activity.startActivity(settingsIntent)
    }

    private data class BoundedStreamResult(val text: String, val truncated: Boolean)

    private fun drainBounded(stream: InputStream): BoundedStreamResult {
        val buffer = ByteArray(4096)
        val out = ByteArrayOutputStream()
        var truncated = false
        while (true) {
            val read = stream.read(buffer)
            if (read <= 0) break
            val remaining = MAX_OUTPUT_BYTES - out.size()
            if (remaining > 0) {
                val toWrite = minOf(read, remaining)
                out.write(buffer, 0, toWrite)
                if (toWrite < read) truncated = true
            } else {
                truncated = true
            }
        }
        return BoundedStreamResult(String(out.toByteArray(), StandardCharsets.UTF_8), truncated)
    }

    fun executeCommand(command: String, requestedTimeoutMs: Long?): JSObject {
        val trimmed = command.trim()
        if (trimmed.isEmpty()) {
            throw IllegalArgumentException("invalid_request: Shizuku 执行命令不能为空")
        }
        if (trimmed.toByteArray(StandardCharsets.UTF_8).size > 32 * 1024) {
            throw IllegalArgumentException("invalid_request: Shizuku 命令长度超过 32 KiB 上限")
        }

        val context = activity.applicationContext
        val pkgInfo = queryShizukuPackage(context)
            ?: throw IllegalStateException("permission_denied: 设备未安装 Shizuku (moe.shizuku.privileged.api)")
        val rishFile = locateRishBridge(context)
            ?: throw IllegalStateException(
                "permission_denied: Shizuku (${pkgInfo.versionName ?: "installed"}) 已安装，但未找到 rish 桥接脚本，请将 Shizuku 导出的 rish 部署至 ${File(context.filesDir, "shizuku/rish").absolutePath}"
            )

        val timeoutMs = (requestedTimeoutMs ?: DEFAULT_TIMEOUT_MS).coerceIn(MIN_TIMEOUT_MS, MAX_TIMEOUT_MS)
        val processBuilder = ProcessBuilder("/system/bin/sh", rishFile.absolutePath, "-c", trimmed).apply {
            directory(context.filesDir)
            environment()["RISH_APPLICATION_ID"] = context.packageName
        }

        val process = processBuilder.start()
        runCatching { process.outputStream.close() }

        var stdoutResult = BoundedStreamResult("", false)
        var stderrResult = BoundedStreamResult("", false)

        val stdoutThread = Thread({
            runCatching { stdoutResult = drainBounded(process.inputStream) }
        }, "vcp-shizuku-stdout")
        val stderrThread = Thread({
            runCatching { stderrResult = drainBounded(process.errorStream) }
        }, "vcp-shizuku-stderr")

        stdoutThread.start()
        stderrThread.start()

        val finishedInTime = process.waitFor(timeoutMs, TimeUnit.MILLISECONDS)
        if (!finishedInTime) {
            process.destroyForcibly()
            runCatching { process.waitFor(500, TimeUnit.MILLISECONDS) }
        }

        runCatching { stdoutThread.join(1_000) }
        runCatching { stderrThread.join(1_000) }

        val exitCode = if (finishedInTime) process.exitValue() else -1
        return JSObject().apply {
            put("ok", finishedInTime && exitCode == 0)
            put("exitCode", exitCode)
            put("stdout", stdoutResult.text)
            put("stderr", stderrResult.text)
            put("timedOut", !finishedInTime)
            put("truncated", stdoutResult.truncated || stderrResult.truncated)
        }
    }

    fun checkStatus(invoke: Invoke) {
        submit(invoke, "getShizukuStatus") {
            invoke.deliverResult(getStatusSnapshot())
        }
    }

    fun exec(invoke: Invoke) {
        val args = try {
            invoke.parseArgs(ShizukuExecArgs::class.java)
        } catch (error: Exception) {
            invoke.deliverError("invalid_request: ${error.message}")
            return
        }
        submit(invoke, "execShizukuCommand") {
            invoke.deliverResult(executeCommand(args.command, args.timeoutMs))
        }
    }

    fun destroy() {
        destroying.set(true)
        executor.shutdownNow()
    }
}

@InvokeArg
class ShizukuExecArgs {
    lateinit var command: String
    var timeoutMs: Long? = 15_000L
}
