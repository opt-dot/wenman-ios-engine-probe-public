import CoreImage
import CryptoKit
import Foundation
import ImageIO
import UIKit

enum MusicArtworkPriority {
    case high
    case normal
    case low
}

/// 音乐封面统一缓存层。
///
/// 旧实现只有内存 NSCache + 串行解码，曲库快速滚动时 512 变体会把 96MB 内存
/// 缓存反复挤爆，回到前面又要重新解码 base64 / 大图。这里把封面处理拆成三层：
/// 1. 内存图（NSCache，按显示尺寸 bucket 存解码后的 UIImage）；
/// 2. 持久化磁盘变体（128 / 256 / 384 / 512 / 1024，按封面内容 hash 分目录）；
/// 3. 原始封面（coverThumb base64 或本地原图），只在变体不存在时解码一次。
/// 同一个 key 的并发请求会合并成一个 Task；当前播放页/目标封面走高优先级队列，
/// 曲库缩略图走低优先级队列，互不阻塞。
final class MusicArtworkLoader {
    static let shared = MusicArtworkLoader()

    /// 预生成的尺寸档位。请求 300px 会落到 384px 档位，避免为每个显示尺寸
    /// 各存一份几乎一样的文件。
    static let variantPixels: [Int] = [128, 256, 384, 512, 1024]

    private let cache = NSCache<NSString, UIImage>()
    private let backdropCache = NSCache<NSString, UIImage>()
    private let highQueue = DispatchQueue(
        label: "com.wenman.music.artwork.high",
        qos: .userInitiated,
        attributes: .concurrent
    )
    private let lowQueue = DispatchQueue(
        label: "com.wenman.music.artwork.low",
        qos: .utility,
        attributes: .concurrent
    )
    private let stateLock = NSLock()
    private var inFlight: [String: Task<UIImage?, Never>] = [:]
    private var sourceIDMemo: [String: String] = [:]
    private var backfilledSources = Set<String>()
    private var didPruneDisk = false
    private let ciContext = CIContext()
    private let diskBudgetBytes: Int64 = 320 * 1024 * 1024
    private let diskMaxAge: TimeInterval = 60 * 24 * 60 * 60

    private init() {
        cache.countLimit = 600
        // 曲库 231 首 × 384px RGBA ≈ 136MB，这里给 144MB，让常用曲库能整库留在
        // 内存里；极端情况下才逐出，逐出后磁盘变体也能立刻补上。
        cache.totalCostLimit = 144 * 1024 * 1024
        backdropCache.countLimit = 12
        backdropCache.totalCostLimit = 12 * 1024 * 1024
    }

    // MARK: - 路径与 key

    private var variantsRoot: URL {
        let manager = FileManager.default
        let base = manager.urls(for: .applicationSupportDirectory, in: .userDomainMask).first
            ?? manager.temporaryDirectory
        let directory = base
            .appendingPathComponent("WenmanMusic", isDirectory: true)
            .appendingPathComponent("ArtworkVariants", isDirectory: true)
        if !manager.fileExists(atPath: directory.path) {
            try? manager.createDirectory(at: directory, withIntermediateDirectories: true)
        }
        return directory
    }

    private static func bucket(for maxPixel: Int) -> Int {
        let requested = max(maxPixel, 64)
        return variantPixels.first(where: { $0 >= requested }) ?? (variantPixels.last ?? 1024)
    }

    private func hashed(_ value: String) -> String {
        let digest = SHA256.hash(data: Data(value.utf8))
        return digest.prefix(16).map { String(format: "%02x", $0) }.joined()
    }

    /// 供内存缓存 / 并发去重使用的轻量 key，不读取封面内容本身。
    private func displayBaseKey(coverThumb: String?, localURL: URL?) -> String? {
        if let coverThumb, !coverThumb.isEmpty {
            return "data:\(coverThumb.count):\(coverThumb.prefix(64)):\(coverThumb.suffix(48))"
        }
        if let localURL {
            let attrs = try? FileManager.default.attributesOfItem(atPath: localURL.path)
            let size = (attrs?[.size] as? NSNumber)?.int64Value ?? 0
            let mtime = (attrs?[.modificationDate] as? Date)?.timeIntervalSince1970 ?? 0
            return "file:\(localURL.path):\(size):\(Int64(mtime))"
        }
        return nil
    }

    /// 内容 hash：coverThumb 按完整字符串，本地文件按路径 + 大小 + 修改时间。
    /// 封面被替换时（哪怕文件路径不变）hash 也会变化，旧变体自然失效。
    private func sourceIdentity(coverThumb: String?, localURL: URL?) -> String? {
        let input: String
        if let coverThumb, !coverThumb.isEmpty {
            input = "data:" + coverThumb
        } else if let localURL {
            guard let base = displayBaseKey(coverThumb: nil, localURL: localURL) else { return nil }
            input = base
        } else {
            return nil
        }
        stateLock.lock()
        if let memo = sourceIDMemo[input] {
            stateLock.unlock()
            return memo
        }
        stateLock.unlock()
        let value = hashed(input)
        stateLock.lock()
        if sourceIDMemo.count > 4096 { sourceIDMemo.removeAll(keepingCapacity: true) }
        sourceIDMemo[input] = value
        stateLock.unlock()
        return value
    }

    private func variantDirectory(sourceID: String) -> URL {
        variantsRoot.appendingPathComponent(sourceID, isDirectory: true)
    }

    private func variantURL(sourceID: String, bucket: Int) -> URL {
        variantDirectory(sourceID: sourceID).appendingPathComponent("\(bucket).jpg")
    }

    private func backdropURL(sourceID: String) -> URL {
        variantDirectory(sourceID: sourceID).appendingPathComponent("backdrop.jpg")
    }

    private func cacheKey(base: String, bucket: Int) -> NSString {
        "\(base):\(bucket)" as NSString
    }

    private func backdropKey(base: String) -> NSString {
        "backdrop:\(base)" as NSString
    }

    // MARK: - 公开读取 API

    /// 同步只查内存缓存（可在 View.init 里调用，不碰磁盘）。
    func cachedImage(
        coverThumb: String?,
        localURL: URL?,
        maxPixel: Int = 512
    ) -> UIImage? {
        guard let base = displayBaseKey(coverThumb: coverThumb, localURL: localURL) else {
            return nil
        }
        return cache.object(forKey: cacheKey(base: base, bucket: Self.bucket(for: maxPixel)))
    }

    func load(
        coverThumb: String?,
        localURL: URL?,
        maxPixel: Int = 512,
        priority: MusicArtworkPriority = .normal
    ) async -> UIImage? {
        guard let base = displayBaseKey(coverThumb: coverThumb, localURL: localURL) else {
            return nil
        }
        let bucket = Self.bucket(for: maxPixel)
        let key = cacheKey(base: base, bucket: bucket)
        if let cached = cache.object(forKey: key) {
            return cached
        }

        stateLock.lock()
        if let existing = inFlight[key as String] {
            stateLock.unlock()
            return await existing.value
        }
        let task = Task<UIImage?, Never>(priority: priority.taskPriority) { [weak self] in
            guard let self else { return nil }
            let image = await self.performLoad(
                coverThumb: coverThumb,
                localURL: localURL,
                base: base,
                bucket: bucket,
                priority: priority
            )
            if let image {
                self.cache.setObject(image, forKey: key, cost: self.cacheCost(of: image))
            }
            return image
        }
        inFlight[key as String] = task
        stateLock.unlock()

        let image = await task.value
        stateLock.lock()
        inFlight.removeValue(forKey: key as String)
        stateLock.unlock()
        return image
    }

    /// 仅做后台预热，不关心返回值；同一 key 的并发请求由 load 合并。
    func prefetch(
        coverThumb: String?,
        localURL: URL?,
        maxPixel: Int,
        priority: MusicArtworkPriority = .normal
    ) {
        if cachedImage(coverThumb: coverThumb, localURL: localURL, maxPixel: maxPixel) != nil {
            return
        }
        Task(priority: priority.taskPriority) { [weak self] in
            _ = await self?.load(
                coverThumb: coverThumb,
                localURL: localURL,
                maxPixel: maxPixel,
                priority: priority
            )
        }
    }

    func cachedBackdrop(coverThumb: String?, localURL: URL?) -> UIImage? {
        guard let base = displayBaseKey(coverThumb: coverThumb, localURL: localURL) else {
            return nil
        }
        return backdropCache.object(forKey: backdropKey(base: base))
    }

    func loadBackdrop(
        coverThumb: String?,
        localURL: URL?,
        priority: MusicArtworkPriority = .normal
    ) async -> UIImage? {
        guard let base = displayBaseKey(coverThumb: coverThumb, localURL: localURL) else {
            return nil
        }
        let key = backdropKey(base: base)
        if let cached = backdropCache.object(forKey: key) {
            return cached
        }
        let lockKey = "backdrop-task:\(base)"
        stateLock.lock()
        if let existing = inFlight[lockKey] {
            stateLock.unlock()
            return await existing.value
        }
        let task = Task<UIImage?, Never>(priority: priority.taskPriority) { [weak self] in
            guard let self else { return nil }
            let image = await self.performLoadBackdrop(
                coverThumb: coverThumb,
                localURL: localURL,
                base: base,
                priority: priority
            )
            if let image {
                self.backdropCache.setObject(image, forKey: key, cost: self.cacheCost(of: image))
            }
            return image
        }
        inFlight[lockKey] = task
        stateLock.unlock()
        let image = await task.value
        stateLock.lock()
        inFlight.removeValue(forKey: lockKey)
        stateLock.unlock()
        return image
    }

    func prefetchBackdrop(
        coverThumb: String?,
        localURL: URL?,
        priority: MusicArtworkPriority = .normal
    ) {
        if cachedBackdrop(coverThumb: coverThumb, localURL: localURL) != nil { return }
        Task(priority: priority.taskPriority) { [weak self] in
            _ = await self?.loadBackdrop(
                coverThumb: coverThumb,
                localURL: localURL,
                priority: priority
            )
        }
    }

    // MARK: - 入库 / 维护管线

    /// 新导入或下载的封面立即生成全部档位；本地文件路径和 coverThumb 都支持。
    func prepareAllVariants(coverThumb: String?, localURL: URL?) async {
        guard let sourceID = sourceIdentity(coverThumb: coverThumb, localURL: localURL) else { return }
        let buckets = Self.variantPixels
        let directory = variantDirectory(sourceID: sourceID)
        await withCheckedContinuation { (continuation: CheckedContinuation<Void, Never>) in
            lowQueue.async { [weak self] in
                guard let self else {
                    continuation.resume()
                    return
                }
                try? FileManager.default.createDirectory(
                    at: directory,
                    withIntermediateDirectories: true
                )
                var missing: [Int] = []
                for bucket in buckets {
                    if !FileManager.default.fileExists(
                        atPath: self.variantURL(sourceID: sourceID, bucket: bucket).path
                    ) {
                        missing.append(bucket)
                    }
                }
                for bucket in missing {
                    guard let image = self.decodeSource(
                        coverThumb: coverThumb,
                        localURL: localURL,
                        maxPixel: bucket
                    ), let data = image.jpegData(compressionQuality: 0.88) else {
                        continue
                    }
                    let url = self.variantURL(sourceID: sourceID, bucket: bucket)
                    try? data.write(to: url, options: .atomic)
                }
                // 顺手把模糊背景也算好，播放页首次打开时无需再等。
                let backdropFile = self.backdropURL(sourceID: sourceID)
                if !FileManager.default.fileExists(atPath: backdropFile.path) {
                    let sourceImage = self.decodeSource(
                        coverThumb: coverThumb,
                        localURL: localURL,
                        maxPixel: 512
                    )
                    if let backdrop = sourceImage.flatMap({ self.makeBlurredBackdrop(from: $0) }),
                        let data = backdrop.jpegData(compressionQuality: 0.82)
                    {
                        try? data.write(to: backdropFile, options: .atomic)
                    }
                }
                continuation.resume()
            }
        }
    }

    /// 曲库加载后低频回填现有封面：256/384/512 三档即可覆盖列表、网格与专辑。
    /// 1024 留给播放页按需生成，避免启动时一次性解码 231 张大图。
    func startBackfill(tracks: [MusicTrack]) {
        var sources: [(String?, URL?, String)] = []
        var seen = Set<String>()
        for track in tracks {
            guard let base = displayBaseKey(
                coverThumb: track.coverThumb,
                localURL: track.localArtworkURL
            ) else { continue }
            guard seen.insert(base).inserted else { continue }
            sources.append((track.coverThumb, track.localArtworkURL, base))
        }
        guard !sources.isEmpty else { return }

        let pending: [(String?, URL?, String)] = {
            stateLock.lock()
            defer { stateLock.unlock() }
            var result: [(String?, URL?, String)] = []
            for source in sources where !backfilledSources.contains(source.2) {
                backfilledSources.insert(source.2)
                result.append(source)
            }
            return result
        }()
        guard !pending.isEmpty else { return }

        Task(priority: .utility) { [weak self] in
            guard let self else { return }
            await self.pruneDiskCacheIfNeeded()
            for source in pending {
                if Task.isCancelled { break }
                guard let sourceID = self.sourceIdentity(coverThumb: source.0, localURL: source.1) else {
                    continue
                }
                for bucket in [256, 384, 512] {
                    if Task.isCancelled { break }
                    let url = self.variantURL(sourceID: sourceID, bucket: bucket)
                    if FileManager.default.fileExists(atPath: url.path) { continue }
                    let image: UIImage? = await withCheckedContinuation { continuation in
                        self.lowQueue.async {
                            continuation.resume(
                                returning: self.decodeSource(
                                    coverThumb: source.0,
                                    localURL: source.1,
                                    maxPixel: bucket
                                )
                            )
                        }
                    }
                    if let data = image?.jpegData(compressionQuality: 0.88) {
                        try? FileManager.default.createDirectory(
                            at: url.deletingLastPathComponent(),
                            withIntermediateDirectories: true
                        )
                        try? data.write(to: url, options: .atomic)
                    }
                }
            }
        }
    }

    /// 删除本地曲目/换封面时调用（在删除原文件之前调用，才能算出旧 hash）。
    func invalidate(localURL: URL, coverThumb: String? = nil) {
        guard let sourceID = sourceIdentity(coverThumb: coverThumb, localURL: localURL) else { return }
        try? FileManager.default.removeItem(at: variantDirectory(sourceID: sourceID))
        if let base = displayBaseKey(coverThumb: coverThumb, localURL: localURL) {
            for bucket in Self.variantPixels {
                cache.removeObject(forKey: cacheKey(base: base, bucket: bucket))
            }
            backdropCache.removeObject(forKey: backdropKey(base: base))
        }
    }

    func invalidate(coverThumb: String?) {
        guard let coverThumb, !coverThumb.isEmpty,
            let base = displayBaseKey(coverThumb: coverThumb, localURL: nil),
            let sourceID = sourceIdentity(coverThumb: coverThumb, localURL: nil)
        else { return }
        try? FileManager.default.removeItem(at: variantDirectory(sourceID: sourceID))
        for bucket in Self.variantPixels {
            cache.removeObject(forKey: cacheKey(base: base, bucket: bucket))
        }
        backdropCache.removeObject(forKey: backdropKey(base: base))
    }

    private func pruneDiskCacheIfNeeded() async {
        stateLock.lock()
        if didPruneDisk {
            stateLock.unlock()
            return
        }
        didPruneDisk = true
        stateLock.unlock()

        let root = variantsRoot
        let manager = FileManager.default
        await withCheckedContinuation { (continuation: CheckedContinuation<Void, Never>) in
            lowQueue.async { [weak self] in
                guard let self else {
                    continuation.resume()
                    return
                }
                let keys: [URLResourceKey] = [.isRegularFileKey, .contentAccessDateKey, .contentModificationDateKey, .fileSizeKey]
                guard let enumerator = manager.enumerator(
                    at: root,
                    includingPropertiesForKeys: keys,
                    options: [.skipsHiddenFiles],
                    errorHandler: nil
                ) else {
                    continuation.resume()
                    return
                }
                var files: [(url: URL, date: Date, size: Int64)] = []
                var directorySizes: [URL: Int64] = [:]
                var total: Int64 = 0
                let now = Date()
                for case let url as URL in enumerator {
                    guard let values = try? url.resourceValues(forKeys: Set(keys)),
                        values.isRegularFile == true
                    else { continue }
                    let date = values.contentAccessDate ?? values.contentModificationDate ?? now
                    let size = Int64(values.fileSize ?? 0)
                    files.append((url, date, size))
                    total += size
                    directorySizes[url.deletingLastPathComponent(), default: 0] += size
                }
                var removed: Set<URL> = []
                for file in files where now.timeIntervalSince(file.date) > self.diskMaxAge {
                    try? manager.removeItem(at: file.url)
                    total -= file.size
                    removed.insert(file.url)
                }
                if total > self.diskBudgetBytes {
                    for file in files.sorted(by: { $0.date < $1.date }) where total > self.diskBudgetBytes {
                        guard !removed.contains(file.url) else { continue }
                        try? manager.removeItem(at: file.url)
                        total -= file.size
                        removed.insert(file.url)
                    }
                }
                // 清掉已经空了的 hash 目录。
                if let dirs = try? manager.contentsOfDirectory(
                    at: root,
                    includingPropertiesForKeys: [.isDirectoryKey],
                    options: [.skipsHiddenFiles]
                ) {
                    for dir in dirs {
                        let contents = (try? manager.contentsOfDirectory(atPath: dir.path)) ?? []
                        if contents.isEmpty {
                            try? manager.removeItem(at: dir)
                        }
                    }
                }
                continuation.resume()
            }
        }
    }

    // MARK: - 实际解码

    private func performLoad(
        coverThumb: String?,
        localURL: URL?,
        base: String,
        bucket: Int,
        priority: MusicArtworkPriority
    ) async -> UIImage? {
        guard let sourceID = sourceIdentity(coverThumb: coverThumb, localURL: localURL) else {
            return nil
        }
        let diskURL = variantURL(sourceID: sourceID, bucket: bucket)
        let queue = priority == .low ? lowQueue : highQueue
        return await withCheckedContinuation { (continuation: CheckedContinuation<UIImage?, Never>) in
            queue.async { [weak self] in
                guard let self else {
                    continuation.resume(returning: nil)
                    return
                }
                if let diskImage = UIImage(contentsOfFile: diskURL.path) {
                    // 触摸访问时间，供磁盘 LRU 清理参考。
                    try? FileManager.default.setAttributes(
                        [.modificationDate: Date()],
                        ofItemAtPath: diskURL.path
                    )
                    continuation.resume(returning: diskImage)
                    return
                }
                guard let decoded = self.decodeSource(
                    coverThumb: coverThumb,
                    localURL: localURL,
                    maxPixel: bucket
                ) else {
                    continuation.resume(returning: nil)
                    return
                }
                if let data = decoded.jpegData(compressionQuality: 0.88) {
                    try? FileManager.default.createDirectory(
                        at: diskURL.deletingLastPathComponent(),
                        withIntermediateDirectories: true
                    )
                    try? data.write(to: diskURL, options: .atomic)
                }
                continuation.resume(returning: decoded)
            }
        }
    }

    private func performLoadBackdrop(
        coverThumb: String?,
        localURL: URL?,
        base: String,
        priority: MusicArtworkPriority
    ) async -> UIImage? {
        guard let sourceID = sourceIdentity(coverThumb: coverThumb, localURL: localURL) else {
            return nil
        }
        let diskURL = backdropURL(sourceID: sourceID)
        if let diskImage = UIImage(contentsOfFile: diskURL.path) {
            try? FileManager.default.setAttributes(
                [.modificationDate: Date()],
                ofItemAtPath: diskURL.path
            )
            return diskImage
        }
        guard let source = await load(
            coverThumb: coverThumb,
            localURL: localURL,
            maxPixel: 512,
            priority: priority
        ) else {
            return nil
        }
        let rendered = makeBlurredBackdrop(from: source)
        if let rendered, let data = rendered.jpegData(compressionQuality: 0.82) {
            try? FileManager.default.createDirectory(
                at: diskURL.deletingLastPathComponent(),
                withIntermediateDirectories: true
            )
            try? data.write(to: diskURL, options: .atomic)
        }
        return rendered
    }

    private func cacheCost(of image: UIImage) -> Int {
        if let cgImage = image.cgImage {
            return cgImage.bytesPerRow * cgImage.height
        }
        return Int(image.size.width * image.size.height * image.scale * image.scale * 4)
    }

    private func decodeSource(
        coverThumb: String?,
        localURL: URL?,
        maxPixel: Int
    ) -> UIImage? {
        if let coverThumb, !coverThumb.isEmpty {
            var payload = coverThumb
            if let comma = payload.firstIndex(of: ",") {
                payload = String(payload[payload.index(after: comma)...])
            }
            guard let data = Data(base64Encoded: payload, options: .ignoreUnknownCharacters)
            else { return nil }
            return Self.downsampledImage(data: data, maxPixel: maxPixel)
        }
        if let localURL {
            return Self.downsampledImage(url: localURL, maxPixel: maxPixel)
        }
        return nil
    }

    private static func downsampledImage(data: Data, maxPixel: Int) -> UIImage? {
        guard let source = CGImageSourceCreateWithData(data as CFData, nil) else {
            return UIImage(data: data)
        }
        return thumbnail(from: source, maxPixel: maxPixel) ?? UIImage(data: data)
    }

    private static func downsampledImage(url: URL, maxPixel: Int) -> UIImage? {
        guard let source = CGImageSourceCreateWithURL(url as CFURL, nil) else {
            return UIImage(contentsOfFile: url.path)
        }
        return thumbnail(from: source, maxPixel: maxPixel)
            ?? UIImage(contentsOfFile: url.path)
    }

    private static func thumbnail(from source: CGImageSource, maxPixel: Int) -> UIImage? {
        let options: [CFString: Any] = [
            kCGImageSourceCreateThumbnailFromImageAlways: true,
            kCGImageSourceCreateThumbnailWithTransform: true,
            kCGImageSourceShouldCacheImmediately: true,
            kCGImageSourceThumbnailMaxPixelSize: maxPixel,
        ]
        guard let image = CGImageSourceCreateThumbnailAtIndex(
            source,
            0,
            options as CFDictionary
        ) else { return nil }
        return UIImage(cgImage: image)
    }

    private func makeBlurredBackdrop(from image: UIImage) -> UIImage? {
        // 与播放页现行视觉一致：先等比铺满，再放大 1.3 倍、做 58pt 的模糊。
        // 这里在 160×346 的小图上预渲染等价的模糊，显示时再放大到全屏，
        // 避免 SwiftUI 在每一帧对全屏大图做实时高斯模糊。
        let targetSize = CGSize(width: 160, height: 346)
        let visualScale: CGFloat = 1.3
        let format = UIGraphicsImageRendererFormat()
        format.scale = 1
        format.opaque = true
        let rendered = UIGraphicsImageRenderer(size: targetSize, format: format).image { _ in
            guard image.size.width > 0, image.size.height > 0 else { return }
            let scale = max(
                targetSize.width / image.size.width,
                targetSize.height / image.size.height
            ) * visualScale
            let drawSize = CGSize(
                width: image.size.width * scale,
                height: image.size.height * scale
            )
            let origin = CGPoint(
                x: (targetSize.width - drawSize.width) / 2,
                y: (targetSize.height - drawSize.height) / 2
            )
            image.draw(in: CGRect(origin: origin, size: drawSize))
        }
        guard let input = CIImage(image: rendered),
            let blur = CIFilter(name: "CIGaussianBlur")
        else {
            return rendered
        }
        let extent = input.extent
        blur.setValue(input.clampedToExtent(), forKey: kCIInputImageKey)
        blur.setValue(32.0, forKey: kCIInputRadiusKey)
        guard let output = blur.outputImage?.cropped(to: extent),
            let cgImage = ciContext.createCGImage(output, from: extent)
        else {
            return rendered
        }
        return UIImage(cgImage: cgImage)
    }
}

private extension MusicArtworkPriority {
    var taskPriority: TaskPriority {
        switch self {
        case .high: return .userInitiated
        case .normal: return .utility
        case .low: return .background
        }
    }
}
