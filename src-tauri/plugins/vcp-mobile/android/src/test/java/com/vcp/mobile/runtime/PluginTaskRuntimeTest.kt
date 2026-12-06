package com.vcp.mobile.runtime

import app.tauri.plugin.Invoke
import com.fasterxml.jackson.databind.ObjectMapper
import io.mockk.mockk
import io.mockk.verify
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config
import java.util.concurrent.CountDownLatch
import java.util.concurrent.RejectedExecutionException
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [28])
class PluginTaskRuntimeTest {
    @Test
    fun shutdownRejectsQueuedInvokeOnceWithoutExecutingItsWork() {
        val runtime = PluginTaskRuntime()
        val entered = CountDownLatch(1)
        val release = CountDownLatch(1)
        val executed = AtomicBoolean(false)
        val invoke = mockk<Invoke>(relaxed = true)
        try {
            runtime.domains.fileIoExecutor.execute {
                entered.countDown()
                try { release.await(5, TimeUnit.SECONDS) } catch (_: InterruptedException) {}
            }
            assertTrue(entered.await(5, TimeUnit.SECONDS))
            runtime.execute(runtime.domains.fileIoExecutor, invoke, "export") { executed.set(true) }
            runtime.beginDestroy()
            val lateInvoke = mockk<Invoke>(relaxed = true)
            runtime.execute(runtime.domains.fileIoExecutor, lateInvoke, "export") { executed.set(true) }
            verify(exactly = 1) { lateInvoke.reject("export unavailable: plugin is shutting down") }

            runtime.shutdown()
            runtime.shutdown()
            verify(exactly = 1) { invoke.reject("export unavailable: plugin was destroyed") }
            assertFalse(executed.get())
        } finally {
            release.countDown()
            runtime.beginDestroy()
            runtime.shutdown()
        }
    }

    @Test
    fun failedFirstResponseDoesNotStrandLaterQueuedInvokesDuringShutdown() {
        val runtime = PluginTaskRuntime()
        val entered = CountDownLatch(1)
        val release = CountDownLatch(1)
        val delivered = mutableListOf<Long>()
        runtime.domains.fileIoExecutor.execute {
            entered.countDown()
            try { release.await() } catch (_: InterruptedException) { }
        }
        try {
            assertTrue(entered.await(5, TimeUnit.SECONDS))
            val first = Invoke(1, "first", 1, 11, { callback, _ ->
                delivered += callback
                throw IllegalStateException("WebView response channel is closed")
            }, "{}", ObjectMapper())
            val second = Invoke(2, "second", 2, 12, { callback, _ -> delivered += callback }, "{}", ObjectMapper())
            runtime.execute(runtime.domains.fileIoExecutor, first, "first") { error("Queued work must not run") }
            runtime.execute(runtime.domains.fileIoExecutor, second, "second") { error("Queued work must not run") }

            runtime.beginDestroy()
            runtime.shutdown()
            assertEquals(listOf(11L, 12L), delivered)
            runtime.shutdown()
            assertEquals(listOf(11L, 12L), delivered)
        } finally {
            release.countDown()
            runtime.shutdown()
        }
    }

    @Test
    fun blockedOomGuardAndRootCommandDoNotStarveSerialFileIo() {
        val domains = PluginExecutorDomains(fileThreadCount = 1, rootQueueCapacity = 1, fileQueueCapacity = 2)
        val releaseBlockers = CountDownLatch(1)
        val guardStarted = CountDownLatch(1)
        val rootStarted = CountDownLatch(1)
        val firstFileStarted = CountDownLatch(1)
        val releaseFirstFile = CountDownLatch(1)
        val secondFileCompleted = CountDownLatch(1)
        try {
            domains.oomScheduler.execute { guardStarted.countDown(); releaseBlockers.await() }
            domains.rootExecutor.execute { rootStarted.countDown(); releaseBlockers.await() }
            domains.fileIoExecutor.execute { firstFileStarted.countDown(); releaseFirstFile.await() }
            domains.fileIoExecutor.execute { secondFileCompleted.countDown() }

            assertTrue(guardStarted.await(1, TimeUnit.SECONDS))
            assertTrue(rootStarted.await(1, TimeUnit.SECONDS))
            assertTrue(firstFileStarted.await(1, TimeUnit.SECONDS))
            assertFalse(secondFileCompleted.await(100, TimeUnit.MILLISECONDS))
            releaseFirstFile.countDown()
            assertTrue(secondFileCompleted.await(1, TimeUnit.SECONDS))
        } finally {
            releaseFirstFile.countDown()
            releaseBlockers.countDown()
            domains.shutdownNow()
        }
    }

    @Test(expected = RejectedExecutionException::class)
    fun boundedFileQueueRejectsInsteadOfGrowingWithoutLimit() {
        val domains = PluginExecutorDomains(fileThreadCount = 1, rootQueueCapacity = 1, fileQueueCapacity = 1)
        val releaseBlocker = CountDownLatch(1)
        val running = CountDownLatch(1)
        try {
            domains.fileIoExecutor.execute { running.countDown(); releaseBlocker.await() }
            assertTrue(running.await(1, TimeUnit.SECONDS))
            domains.fileIoExecutor.execute { }
            domains.fileIoExecutor.execute { }
        } finally {
            releaseBlocker.countDown()
            domains.shutdownNow()
        }
    }
}
