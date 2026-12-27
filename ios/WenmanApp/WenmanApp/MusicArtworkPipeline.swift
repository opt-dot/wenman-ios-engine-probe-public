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

/// 闊充箰灏侀潰缁熶竴缂撳瓨灞傘€?///
/// 鏃у疄鐜板彧鏈夊唴瀛?NSCache + 涓茶瑙ｇ爜锛屾洸搴撳揩閫熸粴鍔ㄦ椂 512 鍙樹綋浼氭妸 96MB 鍐呭瓨
/// 缂撳瓨鍙嶅鎸ょ垎锛屽洖鍒板墠闈㈠張瑕侀噸鏂拌В鐮?base64 / 澶у浘銆傝繖閲屾妸灏侀潰澶勭悊鎷嗘垚涓夊眰锛?/// 1. 鍐呭瓨鍥撅紙NSCache锛屾寜鏄剧ず灏哄 bucket 瀛樿В鐮佸悗鐨?UIImage锛夛紱
/// 2. 鎸佷箙鍖栫鐩樺彉浣擄紙128 / 256 / 384 / 512 / 1024锛屾寜灏侀潰鍐呭 hash 鍒嗙洰褰曪級锛?/// 3. 鍘熷灏侀潰锛坈overThumb base64 鎴栨湰鍦板師鍥撅級锛屽彧鍦ㄥ彉浣撲笉瀛樺湪鏃惰В鐮佷竴娆°€?/// 鍚屼竴涓?key 鐨勫苟鍙戣姹備細鍚堝苟鎴愪竴涓?Task锛涘綋鍓嶆挱鏀鹃〉/鐩爣灏侀潰璧伴珮浼樺厛绾ч槦鍒楋紝
/// 鏇插簱缂╃暐鍥捐蛋浣庝紭鍏堢骇闃熷垪锛屼簰涓嶉樆濉炪€?final class MusicArtworkLoader {
    static let shared = MusicArtworkLoader()

    /// 棰勭敓鎴愮殑灏哄妗ｄ綅銆傝姹?300px 浼氳惤鍒?384px 妗ｄ綅锛岄伩鍏嶄负姣忎釜鏄剧ず灏哄
    /// 鍚勫瓨涓€浠藉嚑涔庝竴鏍风殑鏂囦欢銆?    static let variantPixels: [Int] = [128, 256, 384, 512, 1024]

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
        // 鏇插簱 231 棣?脳 384px RGBA 鈮?136MB锛岃繖閲岀粰 144MB锛岃甯哥敤鏇插簱鑳芥暣搴撶暀鍦?        // 鍐呭瓨閲岋紱鏋佺鎯呭喌涓嬫墠閫愬嚭锛岄€愬嚭鍚庣鐩樺彉浣撲篃鑳界珛鍒昏ˉ涓娿€?        cache.totalCostLimit = 144 * 1024 * 1024
        backdropCache.countLimit = 12
        backdropCache.totalCostLimit = 12 * 1024 * 1024
    }

    // MARK: - 璺緞涓?key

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

    /// 渚涘唴瀛樼紦瀛?/ 骞跺彂鍘婚噸浣跨敤鐨勮交閲?key锛屼笉璇诲彇灏侀潰鍐呭鏈韩銆?    private func displayBaseKey(coverThumb: String?, localURL: URL?) -> String? {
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

    /// 鍐呭 hash锛歝overThumb 鎸夊畬鏁村瓧绗︿覆锛屾湰鍦版枃浠舵寜璺緞 + 澶у皬 + 淇敼鏃堕棿銆?    /// 灏侀潰琚浛鎹㈡椂锛堝摢鎬曟枃浠惰矾寰勪笉鍙橈級hash 涔熶細鍙樺寲锛屾棫鍙樹綋鑷劧澶辨晥銆?    private func sourceIdentity(coverThumb: String?, localURL: URL?) -> String? {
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

    // MARK: - 鍏紑璇诲彇 API

    /// 鍚屾鍙煡鍐呭瓨缂撳瓨锛堝彲鍦?View.init 閲岃皟鐢紝涓嶇纾佺洏锛夈€?    func cachedImage(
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

    /// 浠呭仛鍚庡彴棰勭儹锛屼笉鍏冲績杩斿洖鍊硷紱鍚屼竴 key 鐨勫苟鍙戣姹傜敱 load 鍚堝苟銆?    func prefetch(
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

    // MARK: - 鍏ュ簱 / 缁存姢绠＄嚎

    /// 鏂板鍏ユ垨涓嬭浇鐨勫皝闈㈢珛鍗崇敓鎴愬叏閮ㄦ。浣嶏紱鏈湴鏂囦欢璺緞鍜?coverThumb 閮芥敮鎸併€?    func prepareAllVariants(coverThumb: String?, localURL: URL?) async {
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
                // 椤烘墜鎶婃ā绯婅儗鏅篃绠楀ソ锛屾挱鏀鹃〉棣栨鎵撳紑鏃舵棤闇€鍐嶇瓑銆?                let backdropFile = self.backdropURL(sourceID: sourceID)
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

    /// 鏇插簱鍔犺浇鍚庝綆棰戝洖濉幇鏈夊皝闈細256/384/512 涓夋。鍗冲彲瑕嗙洊鍒楄〃銆佺綉鏍间笌涓撹緫銆?    /// 1024 鐣欑粰鎾斁椤垫寜闇€鐢熸垚锛岄伩鍏嶅惎鍔ㄦ椂涓€娆℃€цВ鐮?231 寮犲ぇ鍥俱€?    func startBackfill(tracks: [MusicTrack]) {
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

    /// 鍒犻櫎鏈湴鏇茬洰/鎹㈠皝闈㈡椂璋冪敤锛堝湪鍒犻櫎鍘熸枃浠朵箣鍓嶈皟鐢紝鎵嶈兘绠楀嚭鏃?hash锛夈€?    func invalidate(localURL: URL, coverThumb: String? = nil) {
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
                // 娓呮帀宸茬粡绌轰簡鐨?hash 鐩綍銆?                if let dirs = try? manager.contentsOfDirectory(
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

    // MARK: - 瀹為檯瑙ｇ爜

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
                    // 瑙︽懜璁块棶鏃堕棿锛屼緵纾佺洏 LRU 娓呯悊鍙傝€冦€?                    try? FileManager.default.setAttributes(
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
        // 涓庢挱鏀鹃〉鐜拌瑙嗚涓€鑷达細鍏堢瓑姣旈摵婊★紝鍐嶆斁澶?1.3 鍊嶃€佸仛 58pt 鐨勬ā绯娿€?        // 杩欓噷鍦?160脳346 鐨勫皬鍥句笂棰勬覆鏌撶瓑浠风殑妯＄硦锛屾樉绀烘椂鍐嶆斁澶у埌鍏ㄥ睆锛?        // 閬垮厤 SwiftUI 鍦ㄦ瘡涓€甯у鍏ㄥ睆澶у浘鍋氬疄鏃堕珮鏂ā绯娿€?        let targetSize = CGSize(width: 160, height: 346)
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
        case .normal: return .default
        case .low: return .utility
        }
    }
}
