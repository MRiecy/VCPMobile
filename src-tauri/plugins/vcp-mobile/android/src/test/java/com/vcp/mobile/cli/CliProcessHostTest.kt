package com.vcp.mobile.cli

import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test
import java.io.ByteArrayInputStream
import java.io.Closeable
import java.io.File
import java.io.PipedInputStream
import java.io.PipedOutputStream
import java.nio.file.Files
import java.security.MessageDigest
import java.util.concurrent.atomic.AtomicReference

class CliProcessHostTest {
    @Test
    fun handshakePidProcStatWorkspaceAndLaunchIdentity() {
        assertEquals(null, parseHandshakePidSnapshot(byteArrayOf()))
        assertEquals(null, parseHandshakePidSnapshot("4242".toByteArray()))
        assertEquals(4242, parseHandshakePidSnapshot("4242\n".toByteArray()))
        listOf("\n", "1\n", "not-a-pid\n", "4242\nextra\n", "999999999999999999999\n").forEach { snapshot ->
            val error = assertThrows(IllegalArgumentException::class.java) {
                parseHandshakePidSnapshot(snapshot.toByteArray())
            }
            assertEquals("invalid process identity handshake", error.message)
        }

        val tail = listOf(
            "S", "1", "4242", "4242", "0", "0", "0", "0", "0", "0",
            "0", "0", "0", "0", "0", "0", "0", "0", "0", "987654321",
        )
        val identity = parseProcStat("4242 (bash worker (cli)) ${tail.joinToString(" ")}", uid = 10555)
        assertEquals(4242, identity.pid)
        assertEquals(4242, identity.pgid)
        assertEquals(987654321L, identity.startTimeTicks)
        assertEquals(10555, identity.uid)

        assertEquals("/workspace", validateGuestCwd("/workspace"))
        assertEquals("/workspace/topic", validateGuestCwd("/workspace/topic"))
        assertThrows(IllegalArgumentException::class.java) { validateGuestCwd("/") }
        assertThrows(IllegalArgumentException::class.java) { validateGuestCwd("/workspace/../root") }
        assertThrows(IllegalArgumentException::class.java) { validateGuestCwd("/workspace//topic") }

        fun launchArgs(session: String?) = StartCliProcessArgs().apply {
            operationId = "request"; jobId = "job"; attemptId = "attempt"; runtimeGeneration = 1
            command = "printenv VCP_CLI_SESSION_ID"; rootfsPath = "/app/rootfs/base"; cwd = "/workspace"
            artifactMaxBytes = 1024; backgroundLease = true; timeoutMs = 30_000; displayLabel = "session"
            sessionId = session
        }
        val first = launchArgs("session-a")
        val retry = launchArgs("session-a").apply { operationId = "retry" }
        val prootArgs = buildProotArguments("/proot", first.rootfsPath, "/workspace", "/home", first.cwd, first.command, first.sessionId)
        assertTrue(prootArgs.contains("VCP_CLI_SESSION_ID=session-a"))
        assertTrue(prootArgs.contains("/home:/root"))
        assertEquals(fingerprint(first), fingerprint(retry))
        assertNotEquals(fingerprint(first), fingerprint(launchArgs("session-b")))
        assertNotEquals(fingerprint(first), fingerprint(launchArgs(null)))
    }

    @Test
    fun nativeExecutableVerifierRejectsIdentityAndPathSubstitution() {
        val nativeDirectory = Files.createTempDirectory("vcp-cli-native-test").toFile()
        val siblingDirectory = Files.createTempDirectory("vcp-cli-native-sibling").toFile()
        val bytes = "frozen-apk-native-elf".toByteArray()
        val expectedHash = sha256Hex(bytes)
        val candidate = File(nativeDirectory, "libvcp_proot_loader.so")
        try {
            candidate.writeBytes(bytes)
            candidate.setExecutable(true, true)
            assertEquals(
                candidate.canonicalFile,
                verifyNativeExecutable(
                    nativeDirectory,
                    candidate.name,
                    bytes.size.toLong(),
                    expectedHash,
                ),
            )

            assertThrows(IllegalArgumentException::class.java) {
                verifyNativeExecutable(nativeDirectory, candidate.name, bytes.size.toLong(), "0".repeat(64))
            }
            assertThrows(IllegalArgumentException::class.java) {
                verifyNativeExecutable(nativeDirectory, candidate.name, bytes.size.toLong() + 1, expectedHash)
            }

            candidate.delete()
            candidate.mkdir()
            assertThrows(IllegalArgumentException::class.java) {
                verifyNativeExecutable(nativeDirectory, candidate.name, 0, expectedHash)
            }
            candidate.delete()

            val sibling = File(siblingDirectory, candidate.name).apply {
                writeBytes(bytes)
                setExecutable(true, true)
            }
            Files.createSymbolicLink(candidate.toPath(), sibling.toPath())
            assertThrows(IllegalArgumentException::class.java) {
                verifyNativeExecutable(nativeDirectory, candidate.name, bytes.size.toLong(), expectedHash)
            }
            candidate.delete()

            assertThrows(IllegalArgumentException::class.java) {
                verifyNativeExecutable(
                    nativeDirectory,
                    "../${siblingDirectory.name}/${candidate.name}",
                    bytes.size.toLong(),
                    expectedHash,
                )
            }
        } finally {
            nativeDirectory.deleteRecursively()
            siblingDirectory.deleteRecursively()
        }
    }

    @Test
    fun verifiedAssetCopyIsAtomicAndFailClosed() {
        val root = Files.createTempDirectory("vcp-cli-asset-test").toFile()
        val destination = File(root, "rootfs.tar.zst")
        val old = "old-archive".toByteArray()
        val replacement = "new-runtime-archive".toByteArray()
        destination.writeBytes(old)
        val digest = MessageDigest.getInstance("SHA-256").digest(replacement)
            .joinToString("") { "%02x".format(it) }
        var syncedParent: File? = null
        try {
            assertThrows(IllegalArgumentException::class.java) {
                copyVerifiedStreamAtomically(
                    openInput = { ByteArrayInputStream(replacement) },
                    destination = destination,
                    expectedBytes = replacement.size.toLong(),
                    expectedSha256 = "0".repeat(64),
                )
            }
            assertArrayEquals(old, destination.readBytes())
            assertTrue(root.listFiles().orEmpty().none { it.name.contains(".install-") })

            copyVerifiedStreamAtomically(
                openInput = { ByteArrayInputStream(replacement) },
                destination = destination,
                expectedBytes = replacement.size.toLong(),
                expectedSha256 = digest,
                syncParent = { syncedParent = it },
            )
            assertArrayEquals(replacement, destination.readBytes())
            assertEquals(root.canonicalFile, syncedParent?.canonicalFile)
        } finally {
            root.deleteRecursively()
        }
    }

    @Test
    fun boundedPipesDrainToEofAfterTheSharedArtifactBudgetIsExhausted() {
        val root = Files.createTempDirectory("vcp-cli-drain-test").toFile()
        val stdout = File(root, "stdout")
        val stderr = File(root, "stderr")
        val budget = ArtifactBudget(7, stdout, stderr)
        val stdoutInput = PipedInputStream(1024)
        val stderrInput = PipedInputStream(1024)
        val stdoutPipe = PipedOutputStream(stdoutInput)
        val stderrPipe = PipedOutputStream(stderrInput)
        val failure = AtomicReference<Throwable?>(null)
        val readers = listOf(
            budget.startDrainThread("test-cli-stdout", stdoutInput, ArtifactStream.STDOUT),
            budget.startDrainThread("test-cli-stderr", stderrInput, ArtifactStream.STDERR),
        )
        val writers = listOf(stdoutPipe, stderrPipe).mapIndexed { index, pipe ->
            Thread({
                try {
                    pipe.use { it.write(ByteArray(64 * 1024) { (index + 1).toByte() }) }
                } catch (error: Throwable) {
                    failure.compareAndSet(null, error)
                }
            }, "test-cli-producer-$index").apply { isDaemon = true }
        }
        try {
            writers.forEach { it.start() }
            writers.forEach { it.join(5_000) }
            readers.forEach { it.join(5_000) }

            assertFalse("A full artifact budget must not block a child pipe", writers.any { it.isAlive })
            assertFalse("Readers must reach EOF before Host terminal publication", readers.any { it.isAlive })
            assertNull(failure.get())
            assertEquals(7L, budget.stdoutBytes.get() + budget.stderrBytes.get())
            assertEquals(7L, stdout.length() + stderr.length())
            assertTrue(budget.stdoutTruncated.get())
            assertTrue(budget.stderrTruncated.get())
        } finally {
            listOf<Closeable>(stdoutPipe, stderrPipe, stdoutInput, stderrInput).forEach { runCatching { it.close() } }
            writers.forEach { it.join(1_000) }
            readers.forEach { it.join(1_000) }
            budget.closeAll()
            root.deleteRecursively()
        }
    }
}
