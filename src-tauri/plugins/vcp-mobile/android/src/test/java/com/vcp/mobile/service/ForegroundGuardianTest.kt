package com.vcp.mobile.service

import android.app.Activity
import android.app.Application
import android.content.Context
import android.os.Looper
import android.view.WindowManager
import androidx.test.core.app.ApplicationProvider
import com.vcp.mobile.ScreenKeepOnArbiter
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import java.util.concurrent.TimeUnit

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [28])
class ForegroundGuardianTest {
    private val context: Context = ApplicationProvider.getApplicationContext()

    @After
    fun tearDown() {
        ForegroundGuardian.setScreenStateListener(null)
        ForegroundGuardian.setCliLeaseLossListener(null)
        ForegroundGuardian.releaseAllLocks()
    }

    @Test
    fun acquireUpdatePriorityAndReleaseDeactivatesOnLastConsumer() {
        ForegroundGuardian.acquire(
            context, "distributed", ForegroundGuardian.PRIORITY_DISTRIBUTED, "distributed", false, 0,
        )
        val nextStartedService = shadowOf(context.applicationContext as Application).nextStartedService
        assertEquals(StreamKeepaliveService::class.java.name, nextStartedService.component?.className)
        assertTrue(ForegroundGuardian.isActive)
        assertFalse(ForegroundGuardian.isScreenKeepOnRequired)

        ForegroundGuardian.acquire(
            context, "sync", ForegroundGuardian.PRIORITY_SYNC, "[数据同步]", true, 0,
        )
        assertTrue(ForegroundGuardian.isScreenKeepOnRequired)
        assertEquals("[数据同步]", ForegroundGuardian.getNotificationLabel())

        // Re-acquiring the same tag updates in place rather than duplicating.
        ForegroundGuardian.acquire(
            context, "sync", ForegroundGuardian.PRIORITY_PRERENDER, "[预渲染重建]", true, 0,
        )
        assertEquals("[预渲染重建]", ForegroundGuardian.getNotificationLabel())

        ForegroundGuardian.release(context, "missing")
        ForegroundGuardian.release(context, "sync")
        assertTrue(ForegroundGuardian.isActive)
        assertFalse(ForegroundGuardian.isScreenKeepOnRequired)

        ForegroundGuardian.release(context, "distributed")
        assertFalse(ForegroundGuardian.isActive)
        assertEquals("VCP 正在后台运行", ForegroundGuardian.getNotificationLabel())
    }

    @Test
    fun cliLeaseIsGenerationFencedAndSurvivesStoppingStreamingConsumers() {
        val target = ForegroundGuardian.CliNotificationTarget(
            jobId = "job-1",
            attemptId = "attempt-1",
            runtimeGeneration = 7,
            displayLabel = "bounded job",
        )
        val cliGeneration = ForegroundGuardian.acquire(
            context = context,
            tag = "cli:job-1:attempt-1",
            priority = ForegroundGuardian.PRIORITY_CLI,
            label = target.displayLabel,
            screenKeepOn = false,
            timeoutMs = 60_000,
            needsCpu = true,
            needsNetwork = false,
            kind = ForegroundGuardian.ConsumerKind.CLI_JOB,
            cliTarget = target,
        )
        ForegroundGuardian.acquire(
            context,
            "stream:Nova",
            ForegroundGuardian.PRIORITY_STREAM,
            "Nova",
            false,
            60_000,
        )

        ForegroundGuardian.release(context, "cli:job-1:attempt-1", cliGeneration + 1)
        assertEquals(listOf("cli:job-1:attempt-1" to target), ForegroundGuardian.activeCliTargets())

        ForegroundGuardian.releaseNonCliConsumers(context)
        assertTrue(ForegroundGuardian.isActive)
        assertEquals(listOf("cli:job-1:attempt-1" to target), ForegroundGuardian.activeCliTargets())

        ForegroundGuardian.release(context, "cli:job-1:attempt-1", cliGeneration)
        assertFalse(ForegroundGuardian.isActive)

        val base = cliNotificationId(target)
        val allocated = allocateCliNotificationId(target, setOf(base))
        assertTrue(allocated != base)
        assertEquals(0x43000000, allocated and 0xff000000.toInt())
    }

    @Test
    fun unexpectedForegroundServiceLossReportsOnlyExactCliTargets() {
        val target = ForegroundGuardian.CliNotificationTarget("job-1", "attempt-1", 9, "job")
        var affected: List<ForegroundGuardian.CliNotificationTarget>? = null
        ForegroundGuardian.setCliLeaseLossListener { affected = it }
        val generation = ForegroundGuardian.acquire(
            context,
            "cli:job-1:attempt-1",
            ForegroundGuardian.PRIORITY_CLI,
            "job",
            false,
            60_000,
            true,
            false,
            ForegroundGuardian.ConsumerKind.CLI_JOB,
            target,
        )

        ForegroundGuardian.onServiceDestroyed(context, generation)
        shadowOf(Looper.getMainLooper()).idle()

        assertEquals(listOf(target), affected)
        assertFalse(ForegroundGuardian.isActive)
    }

    @Test
    fun independentLeasesAndTimeoutReleaseNotifyScreenOwnerWithoutAffectingPeers() {
        var keepScreenOn: Boolean? = null
        ForegroundGuardian.setScreenStateListener { keepScreenOn = it }

        val first = ForegroundGuardian.acquire(
            context, "stream:201", ForegroundGuardian.PRIORITY_STREAM, "Nova", true, 1,
        )
        ForegroundGuardian.onServiceReady(first)
        assertEquals(true, keepScreenOn)
        shadowOf(Looper.getMainLooper()).idleFor(2, TimeUnit.MILLISECONDS)
        assertFalse(ForegroundGuardian.isActive)
        assertEquals(false, keepScreenOn)

        val second = ForegroundGuardian.acquire(
            context, "stream:202", ForegroundGuardian.PRIORITY_STREAM, "Nova", false, 0,
        )
        val third = ForegroundGuardian.acquire(
            context, "stream:203", ForegroundGuardian.PRIORITY_STREAM, "Nova", false, 0,
        )
        ForegroundGuardian.onServiceReady(second)
        ForegroundGuardian.onServiceReady(third)

        // Late release of expired or already-released tags cannot stop active peers.
        ForegroundGuardian.release(context, "stream:201")
        ForegroundGuardian.release(context, "stream:202")
        ForegroundGuardian.release(context, "stream:202")
        assertTrue(ForegroundGuardian.isActive)

        ForegroundGuardian.release(context, "stream:203")
        assertFalse(ForegroundGuardian.isActive)
    }

    @Test
    fun foregroundStartFailureRollsBackOnlyFailedGenerationAndIgnoresStaleDestroy() {
        val originalGeneration = ForegroundGuardian.acquire(
            context, "stream:Nova", ForegroundGuardian.PRIORITY_STREAM, "old", false, 0,
        )
        ForegroundGuardian.onServiceReady(originalGeneration)
        val failedGeneration = ForegroundGuardian.acquire(
            context, "stream:Nova", ForegroundGuardian.PRIORITY_STREAM, "new", true, 0,
        )
        val applicationShadow = shadowOf(context.applicationContext as Application)
        while (applicationShadow.nextStartedService != null) {
            // Drain starts issued by the two acquire calls.
        }

        ForegroundGuardian.onServiceStartFailed(context, failedGeneration, "denied")
        assertTrue(ForegroundGuardian.isActive)
        assertFalse(ForegroundGuardian.isScreenKeepOnRequired)
        assertEquals("old", ForegroundGuardian.getNotificationLabel())

        ForegroundGuardian.onServiceDestroyed(context, failedGeneration)
        val recoveryIntent = applicationShadow.nextStartedService
        assertEquals(StreamKeepaliveService::class.java.name, recoveryIntent.component?.className)
        assertTrue(
            recoveryIntent.getLongExtra(StreamKeepaliveService.EXTRA_GENERATION, 0L) > failedGeneration,
        )
        ForegroundGuardian.onServiceDestroyed(context, originalGeneration)
        assertTrue(ForegroundGuardian.isActive)
    }

    @Test
    fun readinessCallbackCompletesOnlyAfterServiceAck() {
        val generation = ForegroundGuardian.acquire(
            context, "stream:Nova", ForegroundGuardian.PRIORITY_STREAM, "Nova", false, 0,
        )
        var ready: Boolean? = null
        ForegroundGuardian.awaitServiceReadiness(context, generation) { success, _ ->
            ready = success
        }
        assertEquals(null, ready)

        ForegroundGuardian.onServiceReady(generation)
        shadowOf(Looper.getMainLooper()).idle()

        assertEquals(true, ready)
    }

    @Test
    fun screenKeepOnFlagUsesManualOrGuardianOwnership() {
        val controller = Robolectric.buildActivity(Activity::class.java).setup()
        val testActivity = controller.get()
        val keepScreenOn = WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON

        try {
            ScreenKeepOnArbiter.setAppInForeground(testActivity, true)
            ScreenKeepOnArbiter.setManualRequested(testActivity, true)
            ScreenKeepOnArbiter.setGuardianRequested(testActivity, false)
            shadowOf(Looper.getMainLooper()).idle()
            assertTrue(testActivity.window.attributes.flags and keepScreenOn != 0)

            ScreenKeepOnArbiter.setGuardianRequested(testActivity, true)
            ScreenKeepOnArbiter.setManualRequested(testActivity, false)
            shadowOf(Looper.getMainLooper()).idle()
            assertTrue(testActivity.window.attributes.flags and keepScreenOn != 0)

            ScreenKeepOnArbiter.setGuardianRequested(testActivity, false)
            shadowOf(Looper.getMainLooper()).idle()
            assertFalse(testActivity.window.attributes.flags and keepScreenOn != 0)
        } finally {
            ScreenKeepOnArbiter.setManualRequested(testActivity, false)
            ScreenKeepOnArbiter.setGuardianRequested(testActivity, false)
            ScreenKeepOnArbiter.detach(testActivity)
            controller.pause().stop().destroy()
        }
    }
}
