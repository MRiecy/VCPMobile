package com.vcp.mobile.sharing

import android.app.Activity
import android.content.Intent
import android.os.Looper
import android.webkit.WebView
import io.mockk.*
import org.junit.After
import org.junit.Assert.*
import org.junit.Before
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import org.robolectric.annotation.LooperMode
import java.io.File
import java.util.UUID
import java.util.concurrent.ExecutorService
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import java.util.concurrent.CountDownLatch

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [28])
@LooperMode(LooperMode.Mode.PAUSED)
class ShareIntentLifecycleTest {
    class ShareActivity : Activity() {
        lateinit var shareCache: File
        override fun getCacheDir(): File = if (::shareCache.isInitialized) shareCache else super.getCacheDir()
    }

    @get:Rule val temporary = TemporaryFolder(File("build").apply { mkdirs() })
    private lateinit var executor: ExecutorService
    private lateinit var activity: ShareActivity
    private lateinit var handler: ShareIntentHandler
    private val scripts = mutableListOf<String>()

    @Before fun setUp() {
        activity = Robolectric.buildActivity(ShareActivity::class.java).create().get().apply {
            shareCache = temporary.newFolder("cache")
        }
        val webView = mockk<WebView>(relaxed = true)
        every { webView.evaluateJavascript(capture(scripts), any()) } just Runs
        executor = Executors.newSingleThreadExecutor()
        handler = ShareIntentHandler(activity, executor) { webView }
        drain()
    }

    @After fun tearDown() {
        handler.destroy()
        executor.shutdownNow()
        shadowOf(Looper.getMainLooper()).idle()
        unmockkAll()
    }

    private fun textIntent(text: String) = Intent(Intent.ACTION_SEND).apply {
        type = "text/plain"
        putExtra(Intent.EXTRA_TEXT, text)
    }

    private fun drain() { executor.submit { }.get(5, TimeUnit.SECONDS) }

    @Test fun displayNameSanitizationCopyBudgetAndStagingPathIsolation() {
        assertEquals("报告 2026.pdf", sanitizeSharedFileName("../../报告 2026.pdf"))
        assertEquals("photo.jpg", sanitizeSharedFileName("folder\\photo.jpg"))
        assertEquals("shared_file", sanitizeSharedFileName(".."))
        assertFalse(sanitizeSharedFileName("bad\u0000name.txt").contains('\u0000'))

        val budget = ShareCopyBudget(maxFileBytes = 4, maxTotalBytes = 8, globalDeadlineNanos = 100, perFileNanos = 50)
        budget.startFile(4, nowNanos = 0)
        budget.consume(4, nowNanos = 40)
        assertTrue(runCatching { budget.consume(1, nowNanos = 41) }.isFailure)
        assertTrue(runCatching { budget.startFile(5, nowNanos = 42) }.isFailure)
        val deadline = ShareCopyBudget(maxFileBytes = 8, maxTotalBytes = 8, globalDeadlineNanos = 100, perFileNanos = 50)
        deadline.startFile(-1, nowNanos = 0)
        assertTrue(runCatching { deadline.consume(1, nowNanos = 51) }.isFailure)

        val owner = UUID.randomUUID().toString()
        val firstTicket = UUID.randomUUID().toString()
        val secondTicket = UUID.randomUUID().toString()
        val hash = "a".repeat(64)
        val displayName = "汉".repeat(60) + ".pdf"
        val source = shareSourceStagingName(owner, firstTicket)
        val firstUpload = shareUploadStagingName(owner, firstTicket, hash)
        val secondUpload = shareUploadStagingName(owner, secondTicket, hash)
        assertTrue(source.toByteArray(Charsets.UTF_8).size < 255 && source.all { it.code < 128 })
        assertTrue(firstUpload.toByteArray(Charsets.UTF_8).size < 255 && !firstUpload.contains(displayName))
        assertNotEquals(firstUpload, secondUpload)
        assertNotEquals(
            shareUploadStagingStem(owner, firstTicket, hash),
            shareUploadStagingStem(owner, secondTicket, hash),
        )
    }

    @Test fun latestSharePayloadOwnershipClearAndAcknowledge() {
        val payload = LatestSharePayload<String>()
        val first = payload.begin()
        assertTrue(payload.publish(first, "receiving"))
        val receiving = requireNotNull(payload.peek())
        assertTrue(payload.publish(first, "ready"))
        val ready = requireNotNull(payload.peek())
        assertFalse(payload.acknowledge(first, receiving.revision))
        assertEquals(ready, payload.peek())
        assertTrue(payload.acknowledge(first, ready.revision))
        assertNull(payload.peek())
        assertTrue(payload.isCurrent(first))

        val second = payload.begin()
        assertFalse(payload.publish(first, "late-first"))
        assertTrue(payload.publish(second, "second"))
        assertFalse(payload.acknowledge(first, ready.revision))
        assertEquals("second", payload.peek()?.value)

        payload.clear()
        assertFalse(payload.isCurrent(second))
        assertFalse(payload.publish(second, "late-second"))
        assertNull(payload.peek())
    }

    @Test fun initialIntentReattachmentAndNewIntentPrecedence() {
        val intent = textIntent("same initial contents")
        handler.handleInitialIntent(intent)
        val owner = handler.currentOwnerId()
        drain()
        shadowOf(Looper.getMainLooper()).idle()
        val delivered = scripts.size

        handler.handleInitialIntent(intent)
        drain()
        shadowOf(Looper.getMainLooper()).idle()
        assertEquals(owner, handler.currentOwnerId())
        assertEquals(delivered, scripts.size)

        // A real second share of the same content remains a distinct user action and blocks older initial replay.
        handler.handleShareIntent(textIntent("new contents"))
        val newOwner = handler.currentOwnerId()
        assertNotEquals(owner, newOwner)
        handler.handleInitialIntent(textIntent("old contents"))
        drain()
        shadowOf(Looper.getMainLooper()).idle()
        assertEquals(newOwner, handler.currentOwnerId())
        assertEquals("new contents", handler.readPendingPayload()?.getString("text"))
    }

    @Test fun destroyAndRejectedExtractionSettleWithoutStrandingState() {
        handler.handleShareIntent(textIntent("late contents"))
        val owner = requireNotNull(handler.currentOwnerId())
        drain()
        val delivered = scripts.size
        handler.destroy()
        shadowOf(Looper.getMainLooper()).idle()
        assertFalse(handler.isCurrentOwner(owner))
        assertNull(handler.currentOwnerId())
        assertEquals(delivered, scripts.size)
        handler.handleShareIntent(textIntent("after destruction"))
        assertNull(handler.currentOwnerId())

        val closedExecutor = Executors.newSingleThreadExecutor().apply { shutdownNow() }
        val rejectedScripts = mutableListOf<String>()
        val webView = mockk<WebView>(relaxed = true)
        every { webView.evaluateJavascript(capture(rejectedScripts), any()) } just Runs
        val failingHandler = ShareIntentHandler(activity, closedExecutor) { webView }
        try {
            failingHandler.handleShareIntent(textIntent("cannot queue"))
            assertEquals(2, rejectedScripts.size)
            assertEquals("failed", failingHandler.readPendingPayload()?.getString("state"))
        } finally {
            failingHandler.destroy()
        }
    }

    @Test fun ignoredColdStartNotificationsDoNotConsumeTheReadyPayload() {
        handler.handleShareIntent(textIntent("cold start"))
        val receiving = requireNotNull(handler.readPendingPayload())
        drain()
        shadowOf(Looper.getMainLooper()).idle()
        val ready = requireNotNull(handler.readPendingPayload())
        assertEquals("ready", ready.getString("state"))
        assertEquals("cold start", ready.getString("text"))
        handler.acknowledgePayload(AcknowledgeSharePayloadArgs().apply {
            ownerId = receiving.getString("intentId")
            payloadRevision = receiving.getLong("payloadRevision")
        })
        assertEquals(ready.toString(), handler.readPendingPayload()?.toString())
        handler.acknowledgePayload(AcknowledgeSharePayloadArgs().apply {
            ownerId = ready.getString("intentId")
            payloadRevision = ready.getLong("payloadRevision")
            settled = true
        })
        assertNull(handler.readPendingPayload())
        assertTrue(handler.isCurrentOwner(ready.getString("intentId")))
    }

    @Test fun delayedOlderInitializationCannotEraseTheReplacementHandlersStaging() {
        val otherActivity = Robolectric.buildActivity(ShareActivity::class.java).create().get().apply {
            shareCache = temporary.newFolder("interleaved-cache")
        }
        val olderExecutor = Executors.newSingleThreadExecutor()
        val newerExecutor = Executors.newSingleThreadExecutor()
        val entered = CountDownLatch(1)
        val release = CountDownLatch(1)
        olderExecutor.execute {
            entered.countDown()
            release.await()
        }
        assertTrue(entered.await(5, TimeUnit.SECONDS))
        val older = ShareIntentHandler(otherActivity, olderExecutor) { null }
        val newer = ShareIntentHandler(otherActivity, newerExecutor) { null }
        try {
            newerExecutor.submit { }.get(5, TimeUnit.SECONDS)
            val shared = File(otherActivity.cacheDir, "shared").apply { mkdirs() }
            val current = File(shared, "new-owner-staging").apply { writeText("current contents") }
            release.countDown()
            olderExecutor.submit { }.get(5, TimeUnit.SECONDS)
            assertEquals("current contents", current.readText())
        } finally {
            release.countDown()
            older.destroy()
            newer.destroy()
            olderExecutor.shutdownNow()
            newerExecutor.shutdownNow()
        }
    }
}
