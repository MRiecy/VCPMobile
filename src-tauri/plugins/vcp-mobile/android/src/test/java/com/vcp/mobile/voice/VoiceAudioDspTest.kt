package com.vcp.mobile.voice

import java.io.ByteArrayInputStream
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import kotlin.math.PI
import kotlin.math.sin
import kotlin.math.sqrt
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class VoiceAudioDspTest {
    private fun resample(input: ShortArray, rate: Int, chunk: Int): FloatArray {
        val converter = VoiceFrameResampler(rate)
        val frames = mutableListOf<FloatArray>()
        var offset = 0
        while (offset < input.size) {
            val end = minOf(input.size, offset + chunk)
            converter.push(input.copyOfRange(offset, end), end - offset) { frames.add(it.copyOf()) }
            offset = end
        }
        return frames.flatMap { it.asIterable() }.toFloatArray()
    }

    @Test fun frameResamplerIsChunkIndependentAndSealsPartialTail() {
        val signal = ShortArray(44_100) { (12_000 * sin(2 * PI * 997 * it / 44_100)).toInt().toShort() }
        val contiguous = resample(signal, 44_100, signal.size)
        val fragmented = resample(signal, 44_100, 137)
        assertArrayEquals(contiguous, fragmented, 0f)
        assertEquals(31 * 512, fragmented.size)
        assertTrue(fragmented.all { it.isFinite() && it in -1f..1f })

        val native16k = ShortArray(1_537) { (it - 700).toShort() }
        val passthrough = resample(native16k, 16_000, 97)
        assertEquals(1_536, passthrough.size)
        passthrough.forEachIndexed { index, sample -> assertEquals(native16k[index] / 32768f, sample, 0f) }

        for (rate in listOf(8_000, 16_000, 44_100, 48_000)) {
            val input = ShortArray(rate / 3 + 7) { (it % 8_000 - 4_000).toShort() }
            val converter = VoiceFrameResampler(rate)
            val output = mutableListOf<Float>()
            converter.push(input, input.size) { output.addAll(it.asIterable()) }
            val partial = converter.finish { output.addAll(it.asIterable()) }
            output.addAll(partial.asIterable())
            assertEquals(input.size.toLong() * 16_000 / rate, output.size.toLong())
            assertTrue(partial.size < 512)
            assertTrue(converter.finish {}.isEmpty())
        }
    }

    @Test fun downsamplingRejectsOutOfBandEnergyInsteadOfAliasingItIntoSpeech() {
        fun tone(frequency: Int) = ShortArray(48_000) { (20_000 * sin(2 * PI * frequency * it / 48_000)).toInt().toShort() }
        fun rms(samples: FloatArray): Double = sqrt(samples.drop(512).sumOf { it.toDouble() * it } / (samples.size - 512))
        val speechBand = rms(resample(tone(1_000), 48_000, 480))
        val outsideBand = rms(resample(tone(12_000), 48_000, 480))
        assertTrue(speechBand > 0.35)
        assertTrue(outsideBand < speechBand * 0.05)
    }

    @Test fun meterIsSilentForZeroPcmAndTracksDifferentRealFrequencyBands() {
        val meter = VoiceAudioMeter()
        val silence = meter.measure(FloatArray(512))
        assertEquals(0.0, silence.level, 0.0)
        assertTrue(silence.bands.all { it == 0.0 })
        fun peak(frequency: Int): Int {
            val reading = meter.measure(FloatArray(512) { (0.3 * sin(2 * PI * frequency * it / 16_000)).toFloat() })
            assertTrue(reading.level > 0)
            return reading.bands.indices.maxBy { reading.bands[it] }
        }
        assertTrue(peak(1_000) in 16..18)
        assertTrue(peak(3_000) in 24..26)
    }

    @Test fun voiceAssetReaderRejectsBytesBeyondItsBound() {
        assertTrue(runCatching { readBoundedVoiceAsset(ByteArrayInputStream(ByteArray(65)), 64) }.isFailure)
    }

    @Test fun playbackQueueBackpressureRingWrapAndSegmentBoundaries() {
        val bounded = VoicePlaybackQueue(capacityFrames = 1, startupFrames = 1)
        val accepted = mutableListOf<String>()
        bounded.append(shortArrayOf(1)) { accepted.add("first:$it") }
        bounded.append(shortArrayOf(2)) { accepted.add("second:$it") }
        bounded.append(shortArrayOf(3)) { accepted.add("third:$it") }
        assertEquals(listOf("first:null", "third:voice_playback_backpressure"), accepted)
        assertArrayEquals(shortArrayOf(1), bounded.take().samples)
        assertEquals(listOf("first:null", "third:voice_playback_backpressure", "second:null"), accepted)
        bounded.seal()
        assertArrayEquals(shortArrayOf(2), bounded.take().samples)
        assertTrue(bounded.take().finished)

        val ring = VoicePlaybackQueue(capacityFrames = 8, startupFrames = 3)
        val admitted = mutableListOf<String>()
        ring.append(shortArrayOf(1, 2, 3, 4, 5, 6)) { admitted.add("a:$it") }
        ring.append(shortArrayOf(7, 8, 9, 10)) { admitted.add("b:$it") }
        assertEquals(listOf("a:null"), admitted)
        assertArrayEquals(shortArrayOf(1, 2, 3, 4, 5, 6), ring.take().samples)
        assertEquals(listOf("a:null", "b:null"), admitted)
        ring.endSegment()
        ring.append(shortArrayOf(11, 12)) { assertNull(it) }
        val boundary = ring.take()
        assertArrayEquals(shortArrayOf(7, 8, 9, 10), boundary.samples)
        assertTrue(boundary.segmentEnd)
        ring.seal()
        val last = ring.take()
        assertArrayEquals(shortArrayOf(11, 12), last.samples)
        assertTrue(last.finished)
    }

    @Test fun playbackQueueCancellationSettlesPendingAppendAndWakesConsumer() {
        val queue = VoicePlaybackQueue(capacityFrames = 1, startupFrames = 1)
        val pending = mutableListOf<String?>()
        queue.append(shortArrayOf(1)) {}
        queue.append(shortArrayOf(2)) { pending.add(it) }
        queue.cancel("cancelled:test")
        queue.cancel("cancelled:again")
        assertEquals(listOf("cancelled:test"), pending)
        assertTrue(runCatching { queue.take() }.exceptionOrNull()?.message == "cancelled:test")

        val empty = VoicePlaybackQueue(startupFrames = 5_760)
        val worker = Executors.newSingleThreadExecutor()
        try {
            val read = worker.submit<String> { runCatching { empty.take() }.exceptionOrNull()?.message.orEmpty() }
            empty.cancel("cancelled:empty")
            assertEquals("cancelled:empty", read.get(2, TimeUnit.SECONDS))
        } finally { worker.shutdownNow() }
    }

    private fun convertSco(input: ShortArray, chunk: Int): ShortArray {
        val resampler = VoiceLegacyScoResampler()
        val output = mutableListOf<Short>()
        var position = 0
        while (position < input.size) {
            val end = minOf(position + chunk, input.size)
            output.addAll(resampler.process(input.copyOfRange(position, end)).asIterable())
            position = end
        }
        output.addAll(resampler.finish().asIterable())
        return output.toShortArray()
    }

    @Test fun legacyScoResamplerPreservesChunkAndRangeContinuity() {
        val pcm = ShortArray(2_401) { (12_000 * sin(2 * PI * 997 * it / 24_000)).toInt().toShort() }
        val contiguous = convertSco(pcm, pcm.size)
        val fragmented = convertSco(pcm, 137)
        assertArrayEquals(contiguous, fragmented)

        val padded = ShortArray(pcm.size + 18) { Short.MAX_VALUE }
        pcm.copyInto(padded, 7)
        val resampler = VoiceLegacyScoResampler()
        val ranged = mutableListOf<Short>()
        var position = 0
        while (position < pcm.size) {
            val count = minOf(137, pcm.size - position)
            ranged.addAll(resampler.process(padded, 7 + position, count).asIterable())
            position += count
        }
        ranged.addAll(resampler.finish().asIterable())
        assertArrayEquals(contiguous, ranged.toShortArray())
    }

    @Test fun legacyScoDownsamplingFiltersFrequenciesAboveItsNyquistLimit() {
        fun tone(frequency: Int) = ShortArray(24_000) { (20_000 * sin(2 * PI * frequency * it / 24_000)).toInt().toShort() }
        fun rms(samples: ShortArray) = sqrt(samples.drop(512).sumOf { it.toDouble() * it } / (samples.size - 512))
        val low = rms(convertSco(tone(1_000), 511))
        val high = rms(convertSco(tone(10_000), 511))
        assertTrue(low > 12_000)
        assertTrue(high < low * 0.05)
    }
}
