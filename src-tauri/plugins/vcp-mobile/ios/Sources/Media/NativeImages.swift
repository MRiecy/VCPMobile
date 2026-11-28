import AVFoundation
import Foundation
import CoreGraphics
import ImageIO
import Photos
import Tauri
import UniformTypeIdentifiers

struct NativeDerivedImage: Encodable {
    let path: String
    let mime: String
    let size: UInt64
    let width: Int
    let height: Int
}
struct RenderedPdfPageInfo: Encodable {
    let pageIndex: Int
    let path: String
    let mime: String
    let size: UInt64
    let width: Int
    let height: Int
}
struct RenderedPdfPages: Encodable {
    let pages: [RenderedPdfPageInfo]
    let failedPages: [String: String]
}
private struct DeriveImageArgs: Decodable {
    let sourcePath: String; let outputPath: String
    let maxDimension: Int; let maxPixels: UInt64; let maxBytes: UInt64
    let quality: Double; let preserveAlpha: Bool
}
private struct ExtractVideoThumbnailArgs: Decodable {
    let sourcePath: String; let outputPath: String
    let maxDimension: Int; let maxBytes: UInt64
    let quality: Double
}
private struct RenderPdfPagesArgs: Decodable {
    let sourcePath: String; let outputDir: String
    let pageIndices: [Int]
    let maxDimension: Int; let maxBytesPerPage: UInt64
    let quality: Double
}
private struct SavePhotoArgs: Decodable { let imagePath: String; let fileName: String? }
private struct SavePhotoSourceArgs: Decodable { let sourceUrl: String; let fileName: String? }

enum NativeImages {
    static let queue = DispatchQueue(label: "com.vcp.avatar.image-io", qos: .userInitiated)
    private static let decodeLock = NSLock()
    private static var savingPhoto = false // image queue; Photos keeps one owned copy

    static func derive(source: URL, output: URL, dimension: Int, pixels: UInt64, bytes: UInt64, quality: Double, preserveAlpha: Bool) throws -> NativeDerivedImage {
        decodeLock.lock()
        defer { decodeLock.unlock() }
        return try autoreleasepool {
            guard dimension > 0, dimension <= 8192, pixels > 0, pixels <= 33_554_432, bytes > 0 else {
                throw NativeFileError.failure("image_budget: invalid dimensions or bytes")
            }
            guard let imageSource = CGImageSourceCreateWithURL(source as CFURL, [kCGImageSourceShouldCache: false] as CFDictionary) else {
                throw NativeFileError.failure("image_decode: unsupported image")
            }
            let index = CGImageSourceGetPrimaryImageIndex(imageSource)
            guard let properties = CGImageSourceCopyPropertiesAtIndex(imageSource, index, nil) as? [CFString: Any],
                  let width = properties[kCGImagePropertyPixelWidth] as? NSNumber,
                  let height = properties[kCGImagePropertyPixelHeight] as? NSNumber,
                  width.doubleValue > 0, height.doubleValue > 0,
                  width.doubleValue <= 1_000_000, height.doubleValue <= 1_000_000 else {
                throw NativeFileError.failure("image_metadata: invalid source dimensions")
            }
            let longest = max(width.doubleValue, height.doubleValue)
            let scale = min(1, min(Double(dimension) / longest, sqrt(Double(pixels) / (width.doubleValue * height.doubleValue))))
            let target = max(1, Int(floor(longest * scale)))
            let options: [CFString: Any] = [
                kCGImageSourceCreateThumbnailFromImageAlways: true,
                kCGImageSourceCreateThumbnailWithTransform: true,
                kCGImageSourceThumbnailMaxPixelSize: target,
                kCGImageSourceShouldCacheImmediately: true,
                kCGImageSourceShouldAllowFloat: false
            ]
            guard let thumbnail = CGImageSourceCreateThumbnailAtIndex(imageSource, index, options as CFDictionary),
                  UInt64(thumbnail.width) * UInt64(thumbnail.height) <= pixels else {
                throw NativeFileError.failure("image_decode: bounded thumbnail failed")
            }
            let hasAlpha = preserveAlpha && [.first, .last, .premultipliedFirst, .premultipliedLast, .alphaOnly].contains(thumbnail.alphaInfo)
            // Explicit 8-bit sRGB destination bounds app-owned buffers and makes
            // display/model derivatives SDR regardless of the source colour space.
            guard let space = CGColorSpace(name: CGColorSpace.sRGB),
                  let context = CGContext(data: nil, width: thumbnail.width, height: thumbnail.height,
                      bitsPerComponent: 8, bytesPerRow: 0, space: space,
                      bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue) else {
                throw NativeFileError.failure("image_memory: could not allocate bounded SDR buffer")
            }
            context.draw(thumbnail, in: CGRect(x: 0, y: 0, width: CGFloat(thumbnail.width), height: CGFloat(thumbnail.height)))
            guard let normalized = context.makeImage() else { throw NativeFileError.failure("image_decode: SDR conversion failed") }
            let type = hasAlpha ? UTType.png : UTType.jpeg
            let targetURL = output.appendingPathExtension(hasAlpha ? "png" : "jpg")
            try FileManager.default.createDirectory(at: targetURL.deletingLastPathComponent(), withIntermediateDirectories: true)
            var keep = false
            defer { if !keep { try? FileManager.default.removeItem(at: targetURL) } }
            guard let destination = CGImageDestinationCreateWithURL(targetURL as CFURL, type.identifier as CFString, 1, nil) else {
                throw NativeFileError.failure("image_encode: requested encoder unavailable")
            }
            CGImageDestinationAddImage(destination, normalized, [kCGImageDestinationLossyCompressionQuality: min(1, max(0.1, quality))] as CFDictionary)
            guard CGImageDestinationFinalize(destination) else { throw NativeFileError.failure("image_encode: could not finalize output") }
            let size = try targetURL.resourceValues(forKeys: [.fileSizeKey]).fileSize ?? 0
            guard size > 0, UInt64(size) <= bytes else { throw NativeFileError.failure("image_too_large: encoded derivative exceeds byte budget") }
            keep = true
            return NativeDerivedImage(path: targetURL.path, mime: hasAlpha ? "image/png" : "image/jpeg", size: UInt64(size), width: normalized.width, height: normalized.height)
        }
    }

    static func extractVideoThumbnail(source: URL, output: URL, dimension: Int, bytes: UInt64, quality: Double) throws -> NativeDerivedImage {
        decodeLock.lock()
        defer { decodeLock.unlock() }
        return try autoreleasepool {
            guard dimension > 0, dimension <= 8192, bytes > 0 else {
                throw NativeFileError.failure("video_thumb_budget: invalid dimensions or bytes")
            }
            let asset = AVURLAsset(url: source)
            let generator = AVAssetImageGenerator(asset: asset)
            generator.appliesPreferredTrackTransform = true
            generator.maximumSize = CGSize(width: dimension, height: dimension)
            let image: CGImage
            do {
                image = try generator.copyCGImage(at: .zero, actualTime: nil)
            } catch {
                generator.requestedTimeToleranceBefore = .positiveInfinity
                generator.requestedTimeToleranceAfter = .positiveInfinity
                image = try generator.copyCGImage(at: .zero, actualTime: nil)
            }
            let targetURL = output.appendingPathExtension("jpg")
            try FileManager.default.createDirectory(at: targetURL.deletingLastPathComponent(), withIntermediateDirectories: true)
            let tempURL = targetURL.deletingLastPathComponent().appendingPathComponent(".\(targetURL.lastPathComponent).\(UUID().uuidString).tmp")
            var keep = false
            defer {
                try? FileManager.default.removeItem(at: tempURL)
                if !keep { try? FileManager.default.removeItem(at: targetURL) }
            }
            let baseQuality = min(1, max(0.1, quality))
            let qualities = [baseQuality, 0.7, 0.55, 0.4].filter { $0 <= baseQuality }
            var finalSize = 0
            var written = false
            for q in qualities {
                try? FileManager.default.removeItem(at: tempURL)
                guard let destination = CGImageDestinationCreateWithURL(tempURL as CFURL, UTType.jpeg.identifier as CFString, 1, nil) else {
                    throw NativeFileError.failure("video_thumb_encode: requested encoder unavailable")
                }
                CGImageDestinationAddImage(destination, image, [kCGImageDestinationLossyCompressionQuality: q] as CFDictionary)
                guard CGImageDestinationFinalize(destination) else {
                    throw NativeFileError.failure("video_thumb_encode: could not finalize output")
                }
                let size = try tempURL.resourceValues(forKeys: [.fileSizeKey]).fileSize ?? 0
                if size > 0 && UInt64(size) <= bytes {
                    finalSize = size
                    written = true
                    break
                }
            }
            guard written else { throw NativeFileError.failure("video_thumb_too_large: encoded thumbnail exceeds byte budget") }
            if FileManager.default.fileExists(atPath: targetURL.path) {
                try FileManager.default.removeItem(at: targetURL)
            }
            try FileManager.default.moveItem(at: tempURL, to: targetURL)
            keep = true
            return NativeDerivedImage(path: targetURL.path, mime: "image/jpeg", size: UInt64(finalSize), width: image.width, height: image.height)
        }
    }

    static func renderPdfPages(source: URL, outputDir: URL, pageIndices: [Int], dimension: Int, bytesPerPage: UInt64, quality: Double) throws -> RenderedPdfPages {
        decodeLock.lock()
        defer { decodeLock.unlock() }
        return try autoreleasepool {
            guard dimension > 0, dimension <= 4096, bytesPerPage > 0 else {
                throw NativeFileError.failure("pdf_render_budget: invalid dimensions or bytes")
            }
            guard let document = CGPDFDocument(source as CFURL) else {
                throw NativeFileError.failure("pdf_render_open: unable to open PDF document")
            }
            if document.isEncrypted && !document.isUnlocked {
                throw NativeFileError.failure("pdf_render_encrypted: PDF requires unlock")
            }
            let totalPages = document.numberOfPages
            try FileManager.default.createDirectory(at: outputDir, withIntermediateDirectories: true)
            let baseQuality = min(1, max(0.1, quality))
            var qualities = [baseQuality]
            if baseQuality > 0.68 { qualities.append(0.68) }
            let dimensions = dimension > 960 ? [dimension, 960] : [dimension]
            var rendered = [RenderedPdfPageInfo]()
            var failedPages = [String: String]()
            var seen = Set<Int>()
            for pageIndex in pageIndices {
                guard pageIndex >= 0, pageIndex < totalPages, seen.insert(pageIndex).inserted else {
                    continue
                }
                autoreleasepool {
                    let targetURL = outputDir.appendingPathComponent("page_\(pageIndex + 1).jpg")
                    let tempURL = outputDir.appendingPathComponent(".\(targetURL.lastPathComponent).\(UUID().uuidString).tmp")
                    var keep = false
                    defer {
                        try? FileManager.default.removeItem(at: tempURL)
                        if !keep { try? FileManager.default.removeItem(at: targetURL) }
                    }
                    do {
                        guard let page = document.page(at: pageIndex + 1) else {
                            failedPages[String(pageIndex)] = "无法打开 PDF 页面"
                            return
                        }
                        let boxType: CGPDFBox = page.getBoxRect(.cropBox).isEmpty ? .mediaBox : .cropBox
                        let box = page.getBoxRect(boxType)
                        let rot = ((page.rotationAngle % 360) + 360) % 360
                        let rawW = max(1.0, Double(box.width))
                        let rawH = max(1.0, Double(box.height))
                        let srcW = (rot == 90 || rot == 270) ? rawH : rawW
                        let srcH = (rot == 90 || rot == 270) ? rawW : rawH

                        var finalSize = 0
                        var finalW = 0
                        var finalH = 0
                        var written = false

                        for dim in dimensions {
                            let scale = min(3.0, Double(dim) / max(srcW, srcH))
                            let targetW = max(1, Int(floor(srcW * scale)))
                            let targetH = max(1, Int(floor(srcH * scale)))
                            guard let colorSpace = CGColorSpace(name: CGColorSpace.sRGB),
                                  let context = CGContext(
                                      data: nil,
                                      width: targetW,
                                      height: targetH,
                                      bitsPerComponent: 8,
                                      bytesPerRow: 0,
                                      space: colorSpace,
                                      bitmapInfo: CGImageAlphaInfo.noneSkipLast.rawValue
                                  ) else {
                                throw NativeFileError.failure("pdf_render_context: unable to allocate bitmap")
                            }
                            context.setFillColor(red: 1, green: 1, blue: 1, alpha: 1)
                            context.fill(CGRect(x: 0, y: 0, width: targetW, height: targetH))
                            context.scaleBy(x: CGFloat(scale), y: CGFloat(scale))
                            let transform = page.getDrawingTransform(boxType, rect: CGRect(x: 0, y: 0, width: srcW, height: srcH), rotate: 0, preserveAspectRatio: true)
                            context.concatenate(transform)
                            context.drawPDFPage(page)
                            guard let image = context.makeImage() else {
                                throw NativeFileError.failure("pdf_render_bitmap: failed to rasterize page \(pageIndex)")
                            }
                            for q in qualities {
                                try? FileManager.default.removeItem(at: tempURL)
                                guard let destination = CGImageDestinationCreateWithURL(tempURL as CFURL, UTType.jpeg.identifier as CFString, 1, nil) else {
                                    throw NativeFileError.failure("pdf_render_encode: JPEG encoder unavailable")
                                }
                                CGImageDestinationAddImage(destination, image, [kCGImageDestinationLossyCompressionQuality: q] as CFDictionary)
                                guard CGImageDestinationFinalize(destination) else {
                                    throw NativeFileError.failure("pdf_render_encode: could not finalize JPEG")
                                }
                                let size = try tempURL.resourceValues(forKeys: [.fileSizeKey]).fileSize ?? 0
                                if size > 0 && UInt64(size) <= bytesPerPage {
                                    finalSize = size
                                    finalW = targetW
                                    finalH = targetH
                                    written = true
                                    break
                                }
                            }
                            if written { break }
                        }

                        guard written else {
                            failedPages[String(pageIndex)] = "单页图像在 960px 降采样后仍超过字节预算"
                            return
                        }
                        if FileManager.default.fileExists(atPath: targetURL.path) {
                            try FileManager.default.removeItem(at: targetURL)
                        }
                        try FileManager.default.moveItem(at: tempURL, to: targetURL)
                        keep = true
                        rendered.append(RenderedPdfPageInfo(pageIndex: pageIndex, path: targetURL.path, mime: "image/jpeg", size: UInt64(finalSize), width: finalW, height: finalH))
                    } catch {
                        failedPages[String(pageIndex)] = error.localizedDescription
                    }
                }
            }
            return RenderedPdfPages(pages: rendered, failedPages: failedPages)
        }
    }

    static func savePhoto(path: String, name: String?, invoke: Invoke) {
        let sourceURL = URL(fileURLWithPath: path)
        queue.async {
            guard !savingPhoto else { invoke.reject("busy: a photo save is still awaiting Photos"); return }
            savingPhoto = true
            let url = NativeFileIO.temporary(name ?? sourceURL.lastPathComponent)
            let cleanup = {
                queue.async {
                    try? FileManager.default.removeItem(at: url.deletingLastPathComponent())
                    savingPhoto = false
                }
            }
            do {
                let operation = NativeFileOperation(id: UUID().uuidString, invoke: invoke)
                // savePhoto always enters on the image queue. Joining the file
                // queue here puts creation after its process-start cleanup;
                // no new Photos copy can race removal of abandoned exports.
                _ = try NativeFileIO.queue.sync {
                    try NativeFileIO.copy(sourceURL, to: url, limit: 512 * 1024 * 1024, operation: operation)
                }
                let size = try url.resourceValues(forKeys: [.fileSizeKey]).fileSize ?? 0
                guard size > 0, size <= 512 * 1024 * 1024,
                      let source = CGImageSourceCreateWithURL(url as CFURL, [kCGImageSourceShouldCache: false] as CFDictionary),
                      let sourceType = CGImageSourceGetType(source), let type = UTType(sourceType as String) else {
                    throw NativeFileError.failure("photo_input: unreadable or unsupported image")
                }
                let displayName = NativeFileIO.leaf(name ?? url.lastPathComponent)
                let submit: (PHAuthorizationStatus) -> Void = { status in
                    guard status == .authorized || status == .limited else { cleanup(); invoke.reject("photo_permission: allow adding photos in Settings"); return }
                    var assetID = ""
                    PHPhotoLibrary.shared().performChanges({
                        let request = PHAssetCreationRequest.forAsset()
                        let options = PHAssetResourceCreationOptions()
                        options.shouldMoveFile = false
                        options.originalFilename = displayName
                        request.addResource(with: .photo, fileURL: url, options: options)
                        assetID = request.placeholderForCreatedAsset?.localIdentifier ?? ""
                    }, completionHandler: { success, error in
                        defer { cleanup() }
                        if success {
                            invoke.resolve(NativeFileSaveResult(uri: assetID, displayName: displayName, mimeType: type.preferredMIMEType ?? "application/octet-stream", size: UInt64(size)))
                        } else { invoke.reject("photo_save: \(error?.localizedDescription ?? "Photos rejected the resource")") }
                    })
                }
                DispatchQueue.main.async {
                    let status = PHPhotoLibrary.authorizationStatus(for: .addOnly)
                    if status == .notDetermined { PHPhotoLibrary.requestAuthorization(for: .addOnly, handler: submit) }
                    else { submit(status) }
                }
            } catch { cleanup(); invoke.reject(error.localizedDescription) }
        }
    }
}

extension VcpMobilePlugin {
    @objc public func deriveImage(_ invoke: Invoke) {
        do {
            let args = try invoke.parseArgs(DeriveImageArgs.self)
            NativeImages.queue.async {
                do { invoke.resolve(try NativeImages.derive(source: URL(fileURLWithPath: args.sourcePath), output: URL(fileURLWithPath: args.outputPath), dimension: args.maxDimension, pixels: args.maxPixels, bytes: args.maxBytes, quality: args.quality, preserveAlpha: args.preserveAlpha)) }
                catch { invoke.reject(error.localizedDescription) }
            }
        } catch { invoke.reject(error.localizedDescription) }
    }
    @objc public func extractVideoThumbnail(_ invoke: Invoke) {
        do {
            let args = try invoke.parseArgs(ExtractVideoThumbnailArgs.self)
            NativeImages.queue.async {
                do { invoke.resolve(try NativeImages.extractVideoThumbnail(source: URL(fileURLWithPath: args.sourcePath), output: URL(fileURLWithPath: args.outputPath), dimension: args.maxDimension, bytes: args.maxBytes, quality: args.quality)) }
                catch { invoke.reject(error.localizedDescription) }
            }
        } catch { invoke.reject(error.localizedDescription) }
    }
    @objc public func renderPdfPages(_ invoke: Invoke) {
        do {
            let args = try invoke.parseArgs(RenderPdfPagesArgs.self)
            NativeImages.queue.async {
                do { invoke.resolve(try NativeImages.renderPdfPages(source: URL(fileURLWithPath: args.sourcePath), outputDir: URL(fileURLWithPath: args.outputDir), pageIndices: args.pageIndices, dimension: args.maxDimension, bytesPerPage: args.maxBytesPerPage, quality: args.quality)) }
                catch { invoke.reject(error.localizedDescription) }
            }
        } catch { invoke.reject(error.localizedDescription) }
    }
    @objc public func saveImageFromPath(_ invoke: Invoke) {
        do { let args = try invoke.parseArgs(SavePhotoArgs.self); NativeImages.savePhoto(path: args.imagePath, name: args.fileName, invoke: invoke) }
        catch { invoke.reject(error.localizedDescription) }
    }
    @objc public func saveImageToGallery(_ invoke: Invoke) {
        do {
            let args = try invoke.parseArgs(SavePhotoSourceArgs.self)
            let path = args.sourceUrl.hasPrefix("file://") ? URL(string: args.sourceUrl)?.path : args.sourceUrl
            guard let path = path, path.hasPrefix("/") else { throw NativeFileError.failure("photo_input: prepare the image as a local export file first") }
            NativeImages.savePhoto(path: path, name: args.fileName, invoke: invoke)
        } catch { invoke.reject(error.localizedDescription) }
    }
}
