package com.vcp.mobile.files

import app.tauri.plugin.Invoke
import io.mockk.every
import io.mockk.mockk
import io.mockk.verify
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder
import java.io.ByteArrayInputStream
import java.io.ByteArrayOutputStream
import java.io.IOException
import java.io.InputStream
import java.io.OutputStream
import java.nio.ByteBuffer

class FileExportTest {
    @get:Rule
    val temporaryFolder = TemporaryFolder(java.io.File("build").apply { mkdirs() })

    private fun fileTypeBox(major: String, vararg compatible: String): ByteArray {
        val bytes = ByteBuffer.allocate(16 + compatible.size * 4)
        bytes.putInt(bytes.capacity()).put("ftyp".toByteArray(Charsets.US_ASCII))
            .put(major.toByteArray(Charsets.US_ASCII)).putInt(0)
        compatible.forEach { bytes.put(it.toByteArray(Charsets.US_ASCII)) }
        return bytes.array()
    }

    @Test
    fun bmffSniffingHandlesValidBrandsExtendedSizeAndRejectsTruncated() {
        assertEquals("image/heic", sniffBmffImageMime(fileTypeBox("heic", "mif1")))
        assertEquals("image/heic", sniffBmffImageMime(fileTypeBox("mif1", "heix")))
        assertEquals("image/heif", sniffBmffImageMime(fileTypeBox("mif1")))
        assertEquals("image/avif", sniffBmffImageMime(fileTypeBox("mif1", "avif")))
        assertEquals("image/heic-sequence", sniffBmffImageMime(fileTypeBox("hevc", "msf1")))

        val avif = fileTypeBox("avif", "mif1")
        assertNull(sniffBmffImageMime(avif.copyOf(avif.size - 1)))
        assertNull(sniffBmffImageMime(fileTypeBox("mp42") + "avif".toByteArray()))
        assertNull(sniffBmffImageMime("ftypavif is only text".toByteArray()))
        val invalid = avif.copyOf()
        ByteBuffer.wrap(invalid).putInt(Int.MAX_VALUE)
        assertNull(sniffBmffImageMime(invalid))

        val extended = ByteBuffer.allocate(28)
            .putInt(1).put("ftyp".toByteArray()).putLong(28)
            .put("mif1".toByteArray()).put("avif".toByteArray()).put("heic".toByteArray())
            .array()
        assertEquals("image/heic", sniffBmffImageMime(extended))
    }

    @Test
    fun copyExportStreamHandlesShortReadsAndStopsAtBudget() {
        val expected = ByteArray(150_003) { (it % 251).toByte() }
        val shortInput = object : ByteArrayInputStream(expected) {
            override fun read(buffer: ByteArray, offset: Int, length: Int): Int =
                super.read(buffer, offset, minOf(length, 7))
        }
        val shortOutput = ByteArrayOutputStream()
        assertEquals(expected.size.toLong(), copyExportStream(shortInput, shortOutput, expected.size.toLong()))
        assertArrayEquals(expected, shortOutput.toByteArray())

        var readBytes = 0L
        var writtenBytes = 0L
        val limit = 100_000L
        val unbounded = object : InputStream() {
            override fun read(): Int = error("copy should use its fixed buffer")
            override fun read(buffer: ByteArray, offset: Int, length: Int): Int {
                assertTrue(length <= 64 * 1024)
                readBytes += length
                return length
            }
        }
        val sink = object : OutputStream() {
            override fun write(value: Int) = error("copy should write blocks")
            override fun write(buffer: ByteArray, offset: Int, length: Int) { writtenBytes += length }
        }
        val error = runCatching { copyExportStream(unbounded, sink, limit) }.exceptionOrNull()
        assertTrue(error is IllegalArgumentException)
        assertTrue(writtenBytes <= limit)
        assertTrue(readBytes <= limit + 64 * 1024)
    }

    @Test
    fun legacyExportWritePreservesExistingFileAndRollsBackOnFailureOrOverflow() {
        val directory = temporaryFolder.newFolder("downloads")
        val existing = directory.resolve("report.txt").apply { writeText("keep original") }
        val failure = IOException("source disconnected")
        val thrown = runCatching {
            writeLegacyExportFile(directory, "report.txt") { output ->
                output.write("partial".toByteArray())
                throw failure
            }
        }.exceptionOrNull()
        assertTrue(thrown === failure)
        assertEquals("keep original", existing.readText())
        assertFalse(directory.resolve("report_1.txt").exists())

        val (saved, size) = writeLegacyExportFile(directory, "report.txt") {
            copyExportStream(ByteArrayInputStream(byteArrayOf(1, 2, 3)), it, 3)
        }
        assertEquals("report_1.txt", saved.name)
        assertEquals(3L, size)
        assertArrayEquals(byteArrayOf(1, 2, 3), saved.readBytes())

        val overflowDir = temporaryFolder.newFolder("overflow")
        val overflowError = runCatching {
            writeLegacyExportFile(overflowDir, "attachment.bin") {
                copyExportStream(ByteArrayInputStream(ByteArray(70_000)), it, 65_536)
            }
        }.exceptionOrNull()
        assertTrue(overflowError is IllegalArgumentException)
        assertEquals(0, overflowDir.listFiles()!!.size)
    }

    @Test
    fun cancellationArrivingWithEofRollsBackTheReservedFile() {
        val directory = temporaryFolder.newFolder("cancelled-at-eof")
        val input = object : ByteArrayInputStream(byteArrayOf(1, 2, 3)) {
            override fun read(buffer: ByteArray, offset: Int, length: Int): Int {
                val count = super.read(buffer, offset, length)
                if (count == -1) Thread.currentThread().interrupt()
                return count
            }
        }
        try {
            val error = runCatching {
                writeLegacyExportFile(directory, "attachment.bin") { copyExportStream(input, it, 3) }
            }.exceptionOrNull()
            assertTrue(error is java.io.InterruptedIOException)
            assertEquals(0, directory.listFiles()!!.size)
        } finally {
            Thread.interrupted()
        }
    }

    @Test
    fun legacyWritePermissionWaitSettlesOnceAcrossGrantDenyLaunchFailureAndDestroy() {
        val granted = LegacyWritePermissionWait()
        val okInvoke = mockk<Invoke>(relaxed = true)
        var saves = 0
        granted.request(okInvoke, { saves += 1 }) { }
        granted.complete(okInvoke, true)
        granted.destroy()
        granted.complete(okInvoke, true)
        assertEquals(1, saves)
        verify(exactly = 0) { okInvoke.reject(any<String>()) }

        val denied = LegacyWritePermissionWait()
        val deniedInvoke = mockk<Invoke>(relaxed = true)
        denied.request(deniedInvoke, { saves += 1 }) { }
        denied.complete(deniedInvoke, false)
        denied.destroy()
        verify(exactly = 1) { deniedInvoke.reject("保存文件需要储存空间权限") }

        val destroyed = LegacyWritePermissionWait()
        val destroyedInvoke = mockk<Invoke>(relaxed = true)
        destroyed.request(destroyedInvoke, { saves += 1 }) { }
        every { destroyedInvoke.reject(any<String>()) } throws IllegalStateException("WebView is gone")
        destroyed.destroy()
        destroyed.complete(destroyedInvoke, true)
        destroyed.destroy()
        verify(exactly = 1) { destroyedInvoke.reject(any<String>()) }

        val failedLaunch = LegacyWritePermissionWait()
        val launchInvoke = mockk<Invoke>(relaxed = true)
        failedLaunch.request(launchInvoke, { saves += 1 }) { throw IllegalStateException("activity unavailable") }
        failedLaunch.complete(launchInvoke, true)
        verify(exactly = 1) { launchInvoke.reject("无法申请储存空间权限: activity unavailable") }
        assertEquals(1, saves)
    }

    @Test
    fun legacyWritePermissionWaitRejectsConcurrentExportWithoutEvictingWaiter() {
        val pending = LegacyWritePermissionWait()
        val gallery = mockk<Invoke>(relaxed = true)
        val download = mockk<Invoke>(relaxed = true)
        var gallerySaves = 0
        var downloadSaves = 0
        pending.request(gallery, { gallerySaves += 1 }) { }
        pending.request(download, { downloadSaves += 1 }) { error("must not request twice") }

        pending.complete(download, true)
        pending.complete(gallery, true)
        pending.complete(gallery, true)

        assertEquals(1, gallerySaves)
        assertEquals(0, downloadSaves)
        verify(exactly = 1) { download.reject("已有文件保存正在等待储存空间权限") }
        verify(exactly = 0) { gallery.reject(any<String>()) }
    }
}
