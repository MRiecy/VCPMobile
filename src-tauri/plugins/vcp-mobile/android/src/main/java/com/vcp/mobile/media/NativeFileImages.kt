package com.vcp.mobile.media

import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.ColorSpace
import android.graphics.ImageDecoder
import android.graphics.Matrix
import android.graphics.pdf.PdfRenderer
import android.media.ExifInterface
import android.media.MediaMetadataRetriever
import android.os.Build
import android.os.ParcelFileDescriptor
import app.tauri.annotation.InvokeArg
import app.tauri.plugin.JSArray
import app.tauri.plugin.JSObject
import java.io.File
import kotlin.math.floor
import kotlin.math.max
import kotlin.math.min
import kotlin.math.sqrt

@InvokeArg
class DeriveImageArgs {
    lateinit var sourcePath: String
    lateinit var outputPath: String
    var maxDimension: Int = 2048
    var maxPixels: Long = 4_194_304
    var maxBytes: Long = 8 * 1024 * 1024
    var quality: Double = 0.82
    var preserveAlpha: Boolean = true
}

@InvokeArg
class ExtractVideoThumbnailArgs {
    lateinit var sourcePath: String
    lateinit var outputPath: String
    var maxDimension: Int = 512
    var maxBytes: Long = 1024 * 1024
    var quality: Double = 0.82
}

@InvokeArg
class RenderPdfPagesArgs {
    lateinit var sourcePath: String
    lateinit var outputDir: String
    var pageIndices: IntArray = IntArray(0)
    var maxDimension: Int = 1280
    var maxBytesPerPage: Long = 1024 * 1024
    var quality: Double = 0.80
}

/** Shared serial decode owner for avatar work and Rust-requested derivatives. */
internal object NativeFileImages {
    private fun computeTargetSize(srcWidth: Int, srcHeight: Int, args: DeriveImageArgs): Pair<Int, Int> {
        require(srcWidth in 1..1_000_000 && srcHeight in 1..1_000_000) { "image_decode: invalid source dimensions" }
        val scale = min(
            1.0,
            min(
                args.maxDimension.toDouble() / max(srcWidth, srcHeight),
                sqrt(args.maxPixels.toDouble() / (srcWidth.toDouble() * srcHeight)),
            ),
        )
        return max(1, floor(srcWidth * scale).toInt()) to max(1, floor(srcHeight * scale).toInt())
    }

    private fun decodeBoundedBitmap(args: DeriveImageArgs): Pair<Bitmap, Boolean> {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.P) {
            val source = ImageDecoder.createSource(File(args.sourcePath))
            val decoded = ImageDecoder.decodeBitmap(source) { decoder, info, _ ->
                val (targetW, targetH) = computeTargetSize(info.size.width, info.size.height, args)
                decoder.setTargetSize(targetW, targetH)
                decoder.allocator = ImageDecoder.ALLOCATOR_SOFTWARE
                decoder.setTargetColorSpace(ColorSpace.get(ColorSpace.Named.SRGB))
            }
            return decoded to false
        }

        val bounds = BitmapFactory.Options().apply { inJustDecodeBounds = true }
        BitmapFactory.decodeFile(args.sourcePath, bounds)
        val (width, height) = computeTargetSize(bounds.outWidth, bounds.outHeight, args)
        var sample = 1
        // Pick a sample that bounds the decoder itself; don't decode a larger
        // bitmap and hope a later resize makes its peak allocation disappear.
        while ((bounds.outWidth.toLong() + sample - 1) / sample > width || (bounds.outHeight.toLong() + sample - 1) / sample > height) sample *= 2
        val options = BitmapFactory.Options().apply {
            inSampleSize = sample
            inPreferredConfig = Bitmap.Config.ARGB_8888
            inPreferredColorSpace = ColorSpace.get(ColorSpace.Named.SRGB)
        }
        val decoded = BitmapFactory.decodeFile(args.sourcePath, options) ?: error("image_decode: bounded decode failed")
        return decoded to true
    }

    @Synchronized
    fun derive(args: DeriveImageArgs): JSObject {
        require(args.maxDimension in 1..8192 && args.maxPixels in 1..33_554_432 && args.maxBytes > 0) { "image_budget: invalid dimensions" }
        val (decoded, needsExifMatrix) = decodeBoundedBitmap(args)
        var transformed: Bitmap? = null
        var destination: File? = null
        var completed = false
        try {
            require(decoded.width.toLong() * decoded.height <= args.maxPixels) { "image_budget: decoded image exceeds pixel budget" }
            val normalized = if (needsExifMatrix) {
                val orientation = try { ExifInterface(args.sourcePath).getAttributeInt(ExifInterface.TAG_ORIENTATION, ExifInterface.ORIENTATION_NORMAL) } catch (_: Exception) { ExifInterface.ORIENTATION_NORMAL }
                val matrix = Matrix().apply {
                    when (orientation) {
                        ExifInterface.ORIENTATION_FLIP_HORIZONTAL -> setScale(-1f, 1f)
                        ExifInterface.ORIENTATION_ROTATE_180 -> setRotate(180f)
                        ExifInterface.ORIENTATION_FLIP_VERTICAL -> setScale(1f, -1f)
                        ExifInterface.ORIENTATION_TRANSPOSE -> { setRotate(90f); postScale(-1f, 1f) }
                        ExifInterface.ORIENTATION_ROTATE_90 -> setRotate(90f)
                        ExifInterface.ORIENTATION_TRANSVERSE -> { setRotate(-90f); postScale(-1f, 1f) }
                        ExifInterface.ORIENTATION_ROTATE_270 -> setRotate(-90f)
                    }
                }
                if (matrix.isIdentity) decoded else Bitmap.createBitmap(decoded, 0, 0, decoded.width, decoded.height, matrix, true).also { transformed = it }
            } else {
                decoded
            }
            if (Build.VERSION.SDK_INT >= 34) normalized.setGainmap(null)
            val png = args.preserveAlpha && normalized.hasAlpha()
            val result = File(args.outputPath + if (png) ".png" else ".jpg")
            destination = result
            check(result.parentFile?.let { it.isDirectory || it.mkdirs() } == true) { "image_write: output directory unavailable" }
            result.outputStream().use { stream ->
                check(normalized.compress(if (png) Bitmap.CompressFormat.PNG else Bitmap.CompressFormat.JPEG, (args.quality.coerceIn(0.1, 1.0) * 100).toInt(), stream)) { "image_encode: compression failed" }
            }
            require(result.length() in 1..args.maxBytes) { "image_too_large: encoded derivative exceeds byte budget" }
            completed = true
            return JSObject().apply {
                put("path", result.absolutePath); put("mime", if (png) "image/png" else "image/jpeg")
                put("size", result.length()); put("width", normalized.width); put("height", normalized.height)
            }
        } finally {
            transformed?.takeIf { it !== decoded }?.recycle()
            decoded.recycle()
            if (!completed) destination?.delete()
        }
    }

    @Synchronized
    fun extractVideoThumbnail(args: ExtractVideoThumbnailArgs): JSObject {
        require(args.maxDimension in 1..8192 && args.maxBytes > 0) { "video_thumb_budget: invalid dimensions or bytes" }
        val retriever = MediaMetadataRetriever()
        var frame: Bitmap? = null
        var scaled: Bitmap? = null
        var destination: File? = null
        var tempFile: File? = null
        var completed = false
        try {
            retriever.setDataSource(args.sourcePath)
            frame = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O_MR1) {
                retriever.getScaledFrameAtTime(0L, MediaMetadataRetriever.OPTION_CLOSEST_SYNC, args.maxDimension, args.maxDimension)
                    ?: retriever.getScaledFrameAtTime(-1L, MediaMetadataRetriever.OPTION_CLOSEST_SYNC, args.maxDimension, args.maxDimension)
            } else {
                retriever.getFrameAtTime(0L, MediaMetadataRetriever.OPTION_CLOSEST_SYNC)
                    ?: retriever.getFrameAtTime(-1L, MediaMetadataRetriever.OPTION_CLOSEST_SYNC)
            }
            val raw = frame ?: error("video_thumb_decode: no video frame available")
            val longest = max(raw.width, raw.height)
            val outputBitmap = if (longest > args.maxDimension) {
                val scale = args.maxDimension.toDouble() / longest
                val targetW = max(1, floor(raw.width * scale).toInt())
                val targetH = max(1, floor(raw.height * scale).toInt())
                Bitmap.createScaledBitmap(raw, targetW, targetH, true).also { scaled = it }
            } else {
                raw
            }
            val result = File("${args.outputPath}.jpg")
            destination = result
            val parent = result.parentFile
            check(parent != null && (parent.isDirectory || parent.mkdirs())) { "video_thumb_write: output directory unavailable" }
            val temp = File(parent, ".${result.name}.${java.util.UUID.randomUUID()}.tmp").also { tempFile = it }
            val baseQuality = (args.quality.coerceIn(0.1, 1.0) * 100).toInt()
            val qualities = listOf(baseQuality, 70, 55, 40).filter { it <= baseQuality }.distinct()
            var written = false
            for (q in qualities) {
                temp.outputStream().use { stream ->
                    check(outputBitmap.compress(Bitmap.CompressFormat.JPEG, q, stream)) { "video_thumb_encode: compression failed" }
                }
                if (temp.length() in 1..args.maxBytes) {
                    written = true
                    break
                }
            }
            require(written) { "video_thumb_too_large: encoded thumbnail exceeds byte budget" }
            if (!temp.renameTo(result)) {
                temp.copyTo(result, overwrite = true)
                temp.delete()
            }
            temp.delete()
            require(result.length() in 1..args.maxBytes) { "video_thumb_too_large: encoded thumbnail exceeds byte budget" }
            completed = true
            return JSObject().apply {
                put("path", result.absolutePath)
                put("mime", "image/jpeg")
                put("size", result.length())
                put("width", outputBitmap.width)
                put("height", outputBitmap.height)
            }
        } finally {
            runCatching { retriever.release() }
            scaled?.takeIf { it !== frame }?.recycle()
            frame?.recycle()
            tempFile?.delete()
            if (!completed) destination?.delete()
        }
    }

    @Synchronized
    fun renderPdfPages(args: RenderPdfPagesArgs): JSObject {
        require(args.maxDimension in 1..4096 && args.maxBytesPerPage > 0) {
            "pdf_render_budget: invalid dimensions or bytes"
        }
        val sourceFile = File(args.sourcePath)
        require(sourceFile.isFile) { "pdf_render_open: source file missing" }
        val outDir = File(args.outputDir)
        check(outDir.isDirectory || outDir.mkdirs()) { "pdf_render_write: output directory unavailable" }

        val pfd = ParcelFileDescriptor.open(sourceFile, ParcelFileDescriptor.MODE_READ_ONLY)
        val renderedPages = JSArray()
        val failedPages = JSObject()
        pfd.use { descriptor ->
            PdfRenderer(descriptor).use { renderer ->
                val pageCount = renderer.pageCount
                val baseQuality = (args.quality.coerceIn(0.1, 1.0) * 100).toInt()
                val qualities = listOf(baseQuality, 68).filter { it <= baseQuality }.distinct()
                val dimensions = buildList {
                    add(args.maxDimension)
                    if (args.maxDimension > 960) add(960)
                }
                val seen = HashSet<Int>()

                for (pageIndex in args.pageIndices) {
                    if (pageIndex < 0 || pageIndex >= pageCount || !seen.add(pageIndex)) {
                        continue
                    }
                    var tempFile: File? = null
                    var targetFile: File? = null
                    var completed = false
                    try {
                        renderer.openPage(pageIndex).use { page ->
                            val srcW = max(1, page.width)
                            val srcH = max(1, page.height)
                            val result = File(outDir, "page_${pageIndex + 1}.jpg").also { targetFile = it }
                            val temp = File(outDir, ".${result.name}.${java.util.UUID.randomUUID()}.tmp").also { tempFile = it }
                            var written = false
                            var finalW = 0
                            var finalH = 0

                            for (dim in dimensions) {
                                val scale = min(3.0, dim.toDouble() / max(srcW, srcH))
                                val targetW = max(1, floor(srcW * scale).toInt())
                                val targetH = max(1, floor(srcH * scale).toInt())
                                var renderedBitmap: Bitmap? = null
                                try {
                                    renderedBitmap = Bitmap.createBitmap(targetW, targetH, Bitmap.Config.ARGB_8888)
                                    Canvas(renderedBitmap).drawColor(Color.WHITE)
                                    page.render(renderedBitmap, null, null, PdfRenderer.Page.RENDER_MODE_FOR_DISPLAY)

                                    for (q in qualities) {
                                        temp.outputStream().use { stream ->
                                            check(renderedBitmap.compress(Bitmap.CompressFormat.JPEG, q, stream)) {
                                                "pdf_render_encode: compression failed"
                                            }
                                        }
                                        if (temp.length() in 1..args.maxBytesPerPage) {
                                            written = true
                                            finalW = targetW
                                            finalH = targetH
                                            break
                                        }
                                    }
                                } finally {
                                    renderedBitmap?.recycle()
                                }
                                if (written) break
                            }

                            if (!written) {
                                failedPages.put(pageIndex.toString(), "单页图像在 960px 降采样后仍超过字节预算")
                                return@use
                            }
                            if (!temp.renameTo(result)) {
                                temp.copyTo(result, overwrite = true)
                                temp.delete()
                            }
                            temp.delete()
                            require(result.length() in 1..args.maxBytesPerPage) {
                                "pdf_render_too_large: page ${pageIndex + 1} exceeds byte budget"
                            }
                            completed = true
                            renderedPages.put(JSObject().apply {
                                put("pageIndex", pageIndex)
                                put("path", result.absolutePath)
                                put("mime", "image/jpeg")
                                put("size", result.length())
                                put("width", finalW)
                                put("height", finalH)
                            })
                        }
                    } catch (error: Throwable) {
                        failedPages.put(pageIndex.toString(), error.message ?: "pdf_render_page_failed")
                    } finally {
                        tempFile?.delete()
                        if (!completed) targetFile?.delete()
                    }
                }
            }
        }
        return JSObject().apply {
            put("pages", renderedPages)
            put("failedPages", failedPages)
        }
    }
}
