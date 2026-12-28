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

/// 封面来源目录：本地封面路径 → (size, mtime, baseKey, sourceID) 的内存缓存。
/// `MusicArtworkView.makeImageKey`、`cachedImage`、`load`、`prefetch` 都走这里，
/// 同一个文件只 stat 一次；删除/换封面时通过 `invalidate` 主动失效。
final class ArtworkSourceCatalog {
    struct Entry {
        let size: Int64
        let mtime: Int64
        let baseKey: String
    }

    static let shared = ArtworkSourceCatalog()

    private let lock = NSLock()
    private var entries: [String: Entry] = [:]
    private var sourceMemo: [String: String] = [:]

    private init() {}

    /// 本地封面文件条目；首次访问时 stat 一次，之后命中内存。
    func entry(for url: URL) -> Entry {
        let path = url.path
        lock.lock()
        if let hit = entries[path] {
            lock.unlock()
            return hit
        }
        lock.unlock()
        let attrs = try? FileManager.default.attributesOfItem(atPath: path)
        let size = (attrs?[.size] as? NSNumber)?.int64Value ?? 0
        let mtime = Int64((attrs?[.modificationDate] as? Date)?.timeIntervalSince1970 ?? 0)
        let entry = Entry(size: size, mtime: mtime, baseKey: "file:\(path):\(size):\(mtime)")
        lock.lock()
        if entries.count > 4096 {
            entries.removeAll(keepingCapacity: true)
        }
        entries[path] = entry
        lock.unlock()
        return entry
    }

    /// 文件被删除/替换/换封面时主动失效。
    func invalidate(url: URL) {
        lock.lock()
        entries.removeValue(forKey: url.path)
        lock.unlock()
    }

    func invalidateAll() {
        lock.lock()
        entries.removeAll(keepingCapacity: true)
        lock.unlock()
    }

    /// 轻量 key（coverThumb 走内容摘要片段，本地文件走目录条目，不重复 stat）。
    func baseKey(coverThumb: String?, localURL: URL?) -> String? {
        if let coverThumb, !coverThumb.isEmpty {
            return "data:\(coverThumb.count):\(coverThumb.prefix(64)):\(coverThumb.suffix(48))"
        }
        if let localURL {
            return entry(for: localURL).baseKey
        }
        return nil
    }

    private func sourceID(forInput input: String) -> String {
        lock.lock()
        if let memo = sourceMemo[input] {
            lock.unlock()
            return memo
        }
        lock.unlock()
        let digest = SHA256.hash(data: Data(input.utf8))
        let value = digest.prefix(16).map { String(format: "%02x", $0) }.joined()
        lock.lock()
        if sourceMemo.count > 4096 {
            sourceMemo.removeAll(keepingCapacity: true)
        }
        sourceMemo[input] = value
        lock.unlock()
        return value
    }

    /// 内容 hash：coverThumb 按完整字符串，本地文件按路径 + 大小 + 修改时间。
    /// 封面被替换时（哪怕文件路径不变）hash 也会变化，旧变体自然失效。
    func sourceIdentity(coverThumb: String?, localURL: URL?) -> String? {
        let input: String
        if let coverThumb, !coverThumb.isEmpty {
            input = "data:" + coverThumb
        } else if let localURL {
            input = entry(for: localURL).baseKey
        } else {
            return nil
        }
        return sourceID(forInput: input)
    }
}

/// 音乐封面统一缓存层。
///
/// 三层缓存：
/// 1. 解码图：按尺寸档位分 NSCache（128/256/384/512/1024 各自预算，互不挤出）；
/// 2. 编码 JPEG Data 内存缓存（避免解码图被逐出后重复读盘）；
/// 3. 持久化磁盘变体（128 / 256 / 384 / 512 / 1024 + backdrop，按封面内容 hash 分目录）。
/// 同一 (来源, 档位) 的并发请求合并成一个 Task，backfill 与 UI 加载共享 in-flight。
/// 解码队列有并发上限：high(.userInitiated)×2、normal(.utility)×2、low(.background)×1。
final class MusicArtworkLoader {
    static let shared = MusicArtworkLoader()

    /// 预生成的尺寸档位。请求 300px 会落到 384px 档位。
    static let variantPixels: [Int] = [128, 256, 384, 512, 1024]

    private let catalog = ArtworkSourceCatalog.shared
    private let bucketCaches: [Int: NSCache<NSString, UIImage>]
    private let fallbackCache = NSCache<NSString, UIImage>()
    private let dataCache = NSCache<NSString, NSData>()
    private let backdropCache = NSCache<NSString, UIImage>()
    private let highQueues: [DispatchQueue]
    private let normalQueues: [DispatchQueue]
    private let lowQueue: DispatchQueue
    private let stateLock = NSLock()
    private var inFlight: [String: (token: UUID, task: Task<UIImage?, Never>)] = [:]
    private var highQueueCursor = 0
    private var normalQueueCursor = 0
    private var backfilledSources = Set<String>()
    private var didPruneDisk = false
    private var prefetchGeneration = 0
    private let ciContext = CIContext()
    private let diskBudgetBytes: Int64 = 320 * 1024 * 1024
    private let diskMaxAge: TimeInterval = 60 * 24 * 60 * 60

    private init() {
        // 按尺寸档位分内存预算（MB）：384 网格图 120、256 列表/队列 44、512 24、
        // 1024 播放页大图 16、128 6；避免 1024/256 把已解码的 384 网格图挤掉。
        let budgets: [Int: Int] = [
            128: 6,
            256: 44,
            384: 120,
            512: 24,
            1024: 16,
        ]
        var caches: [Int: NSCache<NSString, UIImage>] = [:]
        for pixel in Self.variantPixels {
            let cache = NSCache<NSString, UIImage>()
            cache.totalCostLimit = (budgets[pixel] ?? 16) * 1024 * 1024
            caches[pixel] = cache
        }
        bucketCaches = caches
        dataCache.countLimit = 900
        dataCache.totalCostLimit = 32 * 1024 * 1024
        backdropCache.countLimit = 12
        backdropCache.totalCostLimit = 12 * 1024 * 1024
        highQueues = (0..<2).map {
            DispatchQueue(label: "com.wenman.music.artwork.high.\($0)", qos: .userInitiated)
        }
        normalQueues = (0..<2).map {
            DispatchQueue(label: "com.wenman.music.artwork.normal.\($0)", qos: .utility)
        }
        lowQueue = DispatchQueue(label: "com.wenman.music.artwork.low", qos: .background)
        NotificationCenter.default.addObserver(
            forName: UIApplication.didReceiveMemoryWarningNotification,
            object: nil,
            queue: nil
        ) { [weak self] _ in
            self?.handleMemoryWarning()
        }
    }

    private func handleMemoryWarning() {
        for cache in bucketCaches.values {
            cache.removeAllObjects()
        }
        dataCache.removeAllObjects()
        backdropCache.removeAllObjects()
        cancelPendingPrefetches()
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

    private func cache(for bucket: Int) -> NSCache<NSString, UIImage> {
        bucketCaches[bucket] ?? fallbackCache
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
        guard let base = catalog.baseKey(coverThumb: coverThumb, localURL: localURL) else {
            return nil
        }
        let bucket = Self.bucket(for: maxPixel)
        return cache(for: bucket).object(forKey: cacheKey(base: base, bucket: bucket))
    }

    func load(
        coverThumb: String?,
        localURL: URL?,
        maxPixel: Int = 512,
        priority: MusicArtworkPriority = .normal
    ) async -> UIImage? {
        guard let base = catalog.baseKey(coverThumb: coverThumb, localURL: localURL) else {
            return nil
        }
        let bucket = Self.bucket(for: maxPixel)
        let key = cacheKey(base: base, bucket: bucket)
        if let cached = cache(for: bucket).object(forKey: key) {
            return cached
        }
        let task = sharedLoadTask(
            coverThumb: coverThumb,
            localURL: localURL,
            base: base,
            bucket: bucket,
            priority: priority
        )
        let image = await task.value
        if let image {
            cache(for: bucket).setObject(image, forKey: key, cost: cacheCost(of: image))
        }
        return image
    }

    /// 同一个 (base, bucket) 只保留一个 in-flight Task：UI load 与 backfill 共用。
    /// 清理时校验 token，避免旧任务的清理误删新注册的任务。
    private func sharedLoadTask(
        coverThumb: String?,
        localURL: URL?,
        base: String,
        bucket: Int,
        priority: MusicArtworkPriority
    ) -> Task<UIImage?, Never> {
        let key = cacheKey(base: base, bucket: bucket) as String
        stateLock.lock()
        if let existing = inFlight[key] {
            stateLock.unlock()
            return existing.task
        }
        let token = UUID()
        let task = Task<UIImage?, Never>(priority: priority.taskPriority) { [weak self] in
            guard let self else { return nil }
            return await self.performLoad(
                coverThumb: coverThumb,
                localURL: localURL,
                base: base,
                bucket: bucket,
                priority: priority
            )
        }
        inFlight[key] = (token, task)
        stateLock.unlock()
        Task.detached(priority: .utility) { [weak self] in
            _ = await task.value
            guard let self else { return }
            self.stateLock.lock()
            if self.inFlight[key]?.token == token {
                self.inFlight.removeValue(forKey: key)
            }
            self.stateLock.unlock()
        }
        return task
    }

    /// 仅做后台预热，不关心返回值；同一 key 的并发请求由 in-flight 合并。
    /// 预取任务在开始前检查 `prefetchGeneration`，内存告警或页面切换时可整体取消。
    func prefetch(
        coverThumb: String?,
        localURL: URL?,
        maxPixel: Int,
        priority: MusicArtworkPriority = .normal
    ) {
        if cachedImage(coverThumb: coverThumb, localURL: localURL, maxPixel: maxPixel) != nil {
            return
        }
        guard let base = catalog.baseKey(coverThumb: coverThumb, localURL: localURL) else {
            return
        }
        let bucket = Self.bucket(for: maxPixel)
        let key = cacheKey(base: base, bucket: bucket) as String
        stateLock.lock()
        if inFlight[key] != nil {
            stateLock.unlock()
            return
        }
        let generation = prefetchGeneration
        stateLock.unlock()
        Task(priority: priority.taskPriority) { [weak self] in
            guard let self else { return }
            self.stateLock.lock()
            let stillValid = self.prefetchGeneration == generation
            self.stateLock.unlock()
            guard stillValid, !Task.isCancelled else { return }
            _ = await self.load(
                coverThumb: coverThumb,
                localURL: localURL,
                maxPixel: maxPixel,
                priority: priority
            )
        }
    }

    /// 使尚未开始的预取任务失效（不打断正在进行的 UI 加载）。
    func cancelPendingPrefetches() {
        stateLock.lock()
        prefetchGeneration += 1
        stateLock.unlock()
    }

    func cachedBackdrop(coverThumb: String?, localURL: URL?) -> UIImage? {
        guard let base = catalog.baseKey(coverThumb: coverThumb, localURL: localURL) else {
            return nil
        }
        return backdropCache.object(forKey: backdropKey(base: base))
    }

    func loadBackdrop(
        coverThumb: String?,
        localURL: URL?,
        priority: MusicArtworkPriority = .normal
    ) async -> UIImage? {
        guard let base = catalog.baseKey(coverThumb: coverThumb, localURL: localURL) else {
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
            return await existing.task.value
        }
        let token = UUID()
        let task = Task<UIImage?, Never>(priority: priority.taskPriority) { [weak self] in
            guard let self else { return nil }
            return await self.performLoadBackdrop(
                coverThumb: coverThumb,
                localURL: localURL,
                base: base,
                priority: priority
            )
        }
        inFlight[lockKey] = (token, task)
        stateLock.unlock()
        let image = await task.value
        if let image {
            backdropCache.setObject(image, forKey: key, cost: cacheCost(of: image))
        }
        stateLock.lock()
        if inFlight[lockKey]?.token == token {
            inFlight.removeValue(forKey: lockKey)
        }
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
        guard let sourceID = catalog.sourceIdentity(coverThumb: coverThumb, localURL: localURL) else {
            return
        }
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
    /// 回填与 UI `load` 共享 in-flight：同一张封面不会同时解码两次。
    func startBackfill(tracks: [MusicTrack]) {
        var sources: [(String?, URL?, String)] = []
        var seen = Set<String>()
        for track in tracks {
            guard let base = catalog.baseKey(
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
                guard let sourceID = self.catalog.sourceIdentity(
                    coverThumb: source.0,
                    localURL: source.1
                ) else { continue }
                for bucket in [256, 384, 512] {
                    if Task.isCancelled { break }
                    let url = self.variantURL(sourceID: sourceID, bucket: bucket)
                    if FileManager.default.fileExists(atPath: url.path) { continue }
                    await self.ensureVariant(
                        coverThumb: source.0,
                        localURL: source.1,
                        base: source.2,
                        bucket: bucket
                    )
                }
            }
        }
    }

    /// 回填专用入口：与 UI `load` 使用同一张 in-flight 表（同一个 key 只解码一次），
    /// 但成功后不往解码图内存缓存里塞图，避免回填把常用网格图挤出去。
    private func ensureVariant(
        coverThumb: String?,
        localURL: URL?,
        base: String,
        bucket: Int
    ) async {
        let key = cacheKey(base: base, bucket: bucket) as String
        stateLock.lock()
        if let existing = inFlight[key] {
            stateLock.unlock()
            _ = await existing.task.value
            return
        }
        let token = UUID()
        let task = Task<UIImage?, Never>(priority: TaskPriority.background) { [weak self] in
            guard let self else { return nil }
            return await self.performLoad(
                coverThumb: coverThumb,
                localURL: localURL,
                base: base,
                bucket: bucket,
                priority: .low
            )
        }
        inFlight[key] = (token, task)
        stateLock.unlock()
        _ = await task.value
        stateLock.lock()
        if inFlight[key]?.token == token {
            inFlight.removeValue(forKey: key)
        }
        stateLock.unlock()
    }

    /// 删除本地曲目/换封面时调用（在删除原文件之前调用，才能算出旧 hash）。
    func invalidate(localURL: URL, coverThumb: String? = nil) {
        let base = catalog.baseKey(coverThumb: coverThumb, localURL: localURL)
        let sourceID = catalog.sourceIdentity(coverThumb: coverThumb, localURL: localURL)
        catalog.invalidate(url: localURL)
        if let sourceID {
            try? FileManager.default.removeItem(at: variantDirectory(sourceID: sourceID))
        }
        if let base {
            for bucket in Self.variantPixels {
                let key = cacheKey(base: base, bucket: bucket)
                cache(for: bucket).removeObject(forKey: key)
                dataCache.removeObject(forKey: key)
            }
            backdropCache.removeObject(forKey: backdropKey(base: base))
        }
    }

    func invalidate(coverThumb: String?) {
        guard let coverThumb, !coverThumb.isEmpty,
            let base = catalog.baseKey(coverThumb: coverThumb, localURL: nil),
            let sourceID = catalog.sourceIdentity(coverThumb: coverThumb, localURL: nil)
        else { return }
        try? FileManager.default.removeItem(at: variantDirectory(sourceID: sourceID))
        for bucket in Self.variantPixels {
            let key = cacheKey(base: base, bucket: bucket)
            cache(for: bucket).removeObject(forKey: key)
            dataCache.removeObject(forKey: key)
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
                let keys: [URLResourceKey] = [
                    .isRegularFileKey, .contentAccessDateKey, .contentModificationDateKey,
                    .fileSizeKey,
                ]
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
                var total: Int64 = 0
                let now = Date()
                for case let url as URL in enumerator {
                    guard let values = try? url.resourceValues(forKeys: Set(keys)),
                        values.isRegularFile == true
                    else { continue }
                    let date = values.contentModificationDate ?? values.contentAccessDate ?? now
                    let size = Int64(values.fileSize ?? 0)
                    files.append((url, date, size))
                    total += size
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

    // MARK: - 队列调度

    /// 解码队列并发上限：high=2（.userInitiated）、normal=2（.utility）、low=1（.background）。
    private func decodeQueue(for priority: MusicArtworkPriority) -> DispatchQueue {
        switch priority {
        case .high:
            stateLock.lock()
            let index = highQueueCursor
            highQueueCursor += 1
            stateLock.unlock()
            return highQueues[index % highQueues.count]
        case .normal:
            stateLock.lock()
            let index = normalQueueCursor
            normalQueueCursor += 1
            stateLock.unlock()
            return normalQueues[index % normalQueues.count]
        case .low:
            return lowQueue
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
        guard let sourceID = catalog.sourceIdentity(coverThumb: coverThumb, localURL: localURL) else {
            return nil
        }
        let diskURL = variantURL(sourceID: sourceID, bucket: bucket)
        let key = cacheKey(base: base, bucket: bucket)
        return await withCheckedContinuation { (continuation: CheckedContinuation<UIImage?, Never>) in
            let queue = decodeQueue(for: priority)
            queue.async { [weak self] in
                guard let self else {
                    continuation.resume(returning: nil)
                    return
                }
                // 磁盘变体命中：从编码 Data 内存缓存或磁盘读数据，用 ImageIO 在当前
                // 后台队列强制解码；不再 `UIImage(contentsOfFile:)` 懒解码，也不再每次
                // 命中都 setAttributes 写 mtime。
                if let data = self.cachedVariantData(forKey: key, diskURL: diskURL),
                    let diskImage = Self.forceDecodedImage(from: data)
                {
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
                    self.dataCache.setObject(data as NSData, forKey: key, cost: data.count)
                }
                continuation.resume(returning: decoded)
            }
        }
    }

    private func cachedVariantData(forKey key: NSString, diskURL: URL) -> Data? {
        if let cached = dataCache.object(forKey: key) {
            return cached as Data
        }
        guard let data = try? Data(contentsOf: diskURL), !data.isEmpty else {
            return nil
        }
        dataCache.setObject(data as NSData, forKey: key, cost: data.count)
        return data
    }

    /// 强制解码变体文件（同一变体文件、同样像素），把解码从渲染线程挪到后台队列。
    private static func forceDecodedImage(from data: Data) -> UIImage? {
        guard let source = CGImageSourceCreateWithData(data as CFData, nil) else {
            return UIImage(data: data)
        }
        let options: [CFString: Any] = [
            kCGImageSourceShouldCacheImmediately: true,
        ]
        guard let cgImage = CGImageSourceCreateImageAtIndex(source, 0, options as CFDictionary) else {
            return UIImage(data: data)
        }
        return UIImage(cgImage: cgImage)
    }

    private func performLoadBackdrop(
        coverThumb: String?,
        localURL: URL?,
        base: String,
        priority: MusicArtworkPriority
    ) async -> UIImage? {
        guard let sourceID = catalog.sourceIdentity(coverThumb: coverThumb, localURL: localURL) else {
            return nil
        }
        let diskURL = backdropURL(sourceID: sourceID)
        if let data = try? Data(contentsOf: diskURL),
            let diskImage = Self.forceDecodedImage(from: data)
        {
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
