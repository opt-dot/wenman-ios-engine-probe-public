import AVFoundation
import Combine
import CoreImage
import CoreVideo
import CryptoKit
import Darwin
import Foundation
import Photos
import SwiftUI
import UIKit

// MARK: - 引擎返回的数据模型

/// 一个视频分片（Telegram 频道里的一条视频消息）。
struct RemoteVideoPart: Codable, Equatable {
    let partNo: Int
    /// v5.1 分片所属频道；旧数据/旧缓存没有该字段时为 nil（引擎回退文漫·视频频道）。
    let channelId: Int64?
    let messageId: Int
    let size: UInt64
}

/// `video_remote_list` 返回的一个视频分组。
struct RemoteVideoItem: Codable, Identifiable, Equatable {
    let key: String
    let title: String
    let size: UInt64
    let parts: [RemoteVideoPart]
    let durationSecs: Double?
    let width: Int?
    let height: Int?
    let complete: Bool
    let totalParts: Int
    let newestMessageId: Int
    let coverMessageId: Int?
    /// 引擎后续可选的字段；当前 video_remote_list 不返回时按 nil 处理。
    let author: String?
    let tags: [String]?
    /// v5.1 `video_progress` 合并后的续播位置（秒）；旧缓存/旧动作没有该字段时为 nil。
    let resumePositionSecs: Double?
    /// v5.2：跨设备共享的视频活动字段（旧引擎/旧缓存没有时按 nil 处理）。
    let createdAt: Int64?
    let viewsTotal: Int?
    let lastPlayedAt: Int64?
    let pinned: Bool?
    let hidden: Bool?

    var id: String { key }

    /// 跨设备稳定 id（用于与 Android 相同的同分打散 / 最终 tie-break）。
    var stableDocId: UInt64? {
        if key.hasPrefix("doc:"), let value = UInt64(String(key.dropFirst(4))) {
            return value
        }
        if key.hasPrefix("doc#"), let value = UInt64(String(key.dropFirst(4))) {
            return value
        }
        return nil
    }

    /// 写入「文漫·视频信息」频道时使用的 key。`msg:` 这种没有云端键的分组无法上传封面。
    var coverMetaKey: String? {
        if key.hasPrefix("doc:") {
            return "doc#" + String(key.dropFirst(4))
        }
        if key.hasPrefix("video:") {
            return "video#" + String(key.dropFirst(6))
        }
        return nil
    }
}

extension RemoteVideoItem {
    var sortedParts: [RemoteVideoPart] {
        parts.sorted { lhs, rhs in
            if lhs.partNo != rhs.partNo {
                return lhs.partNo < rhs.partNo
            }
            return lhs.messageId < rhs.messageId
        }
    }

    /// 引擎的 part_no 从 0 开始；结合 total_parts 和已返回的分片推算应有的片数。
    var expectedPartCount: Int {
        let highest = (parts.map(\.partNo).max() ?? -1) + 1
        return max(max(totalParts, highest), parts.count)
    }

    var missingPartNumbers: [Int] {
        let present = Set(parts.map(\.partNo))
        return (0..<expectedPartCount).filter { !present.contains($0) }
    }

    var isPlayable: Bool {
        complete && !parts.isEmpty && missingPartNumbers.isEmpty
    }

    /// 按 part_no 升序、按 part_no 去重后的分片。
    var orderedParts: [RemoteVideoPart] {
        var seen = Set<Int>()
        return sortedParts
            .filter { seen.insert($0.partNo).inserted }
    }

    /// 与 downloadChannelIds 一一对应的 message_id 列表。
    var downloadMessageIds: [Int] {
        orderedParts.map(\.messageId)
    }

    /// 与 downloadMessageIds 一一对应的频道；0 表示旧数据，引擎回退视频频道。
    var downloadChannelIds: [Int64] {
        orderedParts.map { $0.channelId ?? 0 }
    }

    var durationLabel: String {
        RemoteVideoFormat.durationLabel(durationSecs)
    }

    var sizeLabel: String {
        RemoteVideoFormat.sizeLabel(size)
    }

    var qualityLabel: String {
        RemoteVideoFormat.qualityLabel(width: width, height: height)
    }

    var resolutionLabel: String {
        RemoteVideoFormat.resolutionLabel(width: width, height: height)
    }

    /// 缺失分片的可读说明；分片完整时返回 nil。
    var missingPartsDescription: String? {
        let missing = missingPartNumbers
        if !missing.isEmpty {
            let shown = missing.prefix(4).map { "第 \($0 + 1) 片" }.joined(separator: "、")
            let suffix = missing.count > 4 ? " 等 \(missing.count) 片" : ""
            return "缺少分片：\(shown)\(suffix)"
        }
        if !complete {
            return "分片信息尚未完整"
        }
        return nil
    }
}

/// `video_remote_download` 的返回值。
struct RemoteVideoDownloadResult: Decodable {
    let path: String
    let size: UInt64
    let cached: Bool
}

/// `video_remote_open` 的返回值。`url` 是本机 loopback HTTP Range 服务的流式播放地址。
struct RemoteVideoOpenResult: Decodable, Equatable {
    let url: String
    let size: UInt64
    let parts: Int
    let contentType: String?
}

/// `video_remote_close` 的返回值。
struct RemoteVideoCloseResult: Decodable, Equatable {
    let closed: Bool
}

private struct RemoteVideoCoverFetchResult: Decodable {
    let path: String
    let cached: Bool
}

private struct RemoteVideoBufferStats: Decodable {
    let active: Bool
    let totalBytes: UInt64?
    let totalBlocks: UInt64?
    let cachedBytes: UInt64?
    let cachedBlocks: UInt64?
    let prefetchDone: UInt64?
    let prefetchTotal: UInt64?
    let prefetchFailed: UInt64?
    let timeoutMs: UInt64?
}

private actor RemoteVideoCoverFetchGate {
    private let limit: Int
    private var running = 0
    private var waiters: [CheckedContinuation<Void, Never>] = []

    init(limit: Int) {
        self.limit = limit
    }

    func acquire() async {
        if running < limit {
            running += 1
            return
        }
        await withCheckedContinuation { continuation in
            waiters.append(continuation)
        }
    }

    func release() {
        if let waiter = waiters.first {
            waiters.removeFirst()
            waiter.resume()
        } else {
            running = max(0, running - 1)
        }
    }
}

@MainActor
final class RemoteVideoCoverStore {
    static let shared = RemoteVideoCoverStore()

    private var images: [Int: UIImage] = [:]
    private var inflight: [Int: Task<UIImage?, Never>] = [:]
    private let fetchGate = RemoteVideoCoverFetchGate(limit: 2)

    private init() {}

    var hasActiveLoads: Bool {
        !inflight.isEmpty
    }

    func cached(messageId: Int) -> UIImage? {
        images[messageId]
    }

    func load(messageId: Int) async -> UIImage? {
        if let image = images[messageId] {
            return image
        }
        if let task = inflight[messageId] {
            return await task.value
        }
        let task = Task { () -> UIImage? in
            await self.fetchGate.acquire()
            let image = await self.fetchCover(messageId: messageId)
            await self.fetchGate.release()
            return image
        }
        inflight[messageId] = task
        let image = await task.value
        inflight.removeValue(forKey: messageId)
        if let image {
            images[messageId] = image
        }
        return image
    }

    private func fetchCover(messageId: Int) async -> UIImage? {
        let attempts = 2
        var lastFailure = "未知错误"
        for attempt in 0..<attempts {
            let result = await TelegramEngineClient.call(
                ["action": "video_cover_fetch", "message_id": messageId],
                as: RemoteVideoCoverFetchResult.self
            )
            switch result {
            case .success(let cover):
                if let image = UIImage(contentsOfFile: cover.path) {
                    return image
                }
                lastFailure = "封面文件无法读取：\(cover.path)"
                NSLog("[WenmanVideo] cover \(messageId) unreadable at \(cover.path)")
            case .failure(let error):
                lastFailure = error.message
                NSLog(
                    "[WenmanVideo] cover \(messageId) fetch failed (try \(attempt + 1)): \(error.message)"
                )
            }
            if attempt + 1 < attempts {
                try? await Task.sleep(nanoseconds: 1_500_000_000)
            }
        }
        NSLog("[WenmanVideo] cover \(messageId) giving up: \(lastFailure)")
        return nil
    }

    func store(_ image: UIImage, messageId: Int) {
        images[messageId] = image
    }
}

struct RemoteVideoLocalCoverMeta: Codable {
    var messageId: Int?
    var pending: Bool
    var updatedAt: TimeInterval
}

/// 本机封面（首帧补封面、播放器截图换封面）：
/// - 云端没有封面时用它兜底；
/// - 用户替换封面后先落本地，再异步上传云端；
/// - `pending` 表示云端上传尚未成功，卡片优先显示本地图。
@MainActor
final class RemoteVideoLocalCoverStore: ObservableObject {
    static let shared = RemoteVideoLocalCoverStore()

    @Published private(set) var keyRevisions: [String: Int] = [:]

    private var entries: [String: RemoteVideoLocalCoverMeta] = [:]
    private var cache: [String: UIImage] = [:]
    private let rootURL: URL
    private let indexURL: URL

    private init() {
        let manager = FileManager.default
        let base = manager.urls(for: .applicationSupportDirectory, in: .userDomainMask).first
            ?? manager.urls(for: .cachesDirectory, in: .userDomainMask).first
            ?? URL(fileURLWithPath: NSTemporaryDirectory(), isDirectory: true)
        let root = base
            .appendingPathComponent("WenmanVideo", isDirectory: true)
            .appendingPathComponent("local-covers", isDirectory: true)
        try? manager.createDirectory(at: root, withIntermediateDirectories: true)
        rootURL = root
        indexURL = root.appendingPathComponent("index.json")
        if let data = try? Data(contentsOf: indexURL),
            let decoded = try? JSONDecoder().decode(
                [String: RemoteVideoLocalCoverMeta].self,
                from: data
            )
        {
            entries = decoded
        }
    }

    func image(for key: String) -> UIImage? {
        if let cached = cache[key] {
            return cached
        }
        guard entries[key] != nil else { return nil }
        guard let image = UIImage(contentsOfFile: fileURL(for: key).path) else { return nil }
        cache[key] = image
        return image
    }

    func hasLocalCover(for key: String) -> Bool {
        guard entries[key] != nil else { return false }
        return FileManager.default.fileExists(atPath: fileURL(for: key).path)
    }

    func isPending(for key: String) -> Bool {
        entries[key]?.pending == true
    }

    func revision(for key: String) -> Int {
        keyRevisions[key] ?? 0
    }

    func pendingImage(for key: String) -> UIImage? {
        guard entries[key]?.pending == true else { return nil }
        return image(for: key)
    }

    /// 优先返回本地图；云端出现比本地更新的封面消息号时让云端赢。
    func displayImage(for key: String, cloudMessageId: Int?) -> UIImage? {
        guard let entry = entries[key], let image = image(for: key) else { return nil }
        if entry.pending {
            return image
        }
        if let cloudMessageId {
            if let localMessageId = entry.messageId {
                return localMessageId >= cloudMessageId ? image : nil
            }
            return nil
        }
        return image
    }

    func store(_ image: UIImage, for key: String, messageId: Int?, pending: Bool) {
        guard let data = image.jpegData(compressionQuality: 0.86) else {
            NSLog("[WenmanVideo] local cover encode failed key=\(key)")
            return
        }
        do {
            try data.write(to: fileURL(for: key), options: .atomic)
        } catch {
            NSLog("[WenmanVideo] local cover write failed key=\(key): \(error.localizedDescription)")
            return
        }
        entries[key] = RemoteVideoLocalCoverMeta(
            messageId: messageId,
            pending: pending,
            updatedAt: Date().timeIntervalSince1970
        )
        cache[key] = image
        persistIndex()
        keyRevisions[key, default: 0] += 1
    }

    func markUploaded(for key: String, messageId: Int) {
        guard var entry = entries[key] else { return }
        entry.messageId = messageId
        entry.pending = false
        entry.updatedAt = Date().timeIntervalSince1970
        entries[key] = entry
        persistIndex()
        keyRevisions[key, default: 0] += 1
    }

    private func persistIndex() {
        guard let data = try? JSONEncoder().encode(entries) else { return }
        try? data.write(to: indexURL, options: .atomic)
    }

    private func fileURL(for key: String) -> URL {
        let digest = SHA256.hash(data: Data(key.utf8))
        let name = digest.map { String(format: "%02x", $0) }.joined()
        return rootURL.appendingPathComponent(name + ".jpg")
    }
}

enum RemoteVideoCoverImage {
    /// 逐张缩放成 JPEG（上传和本机封面共用），避免把 1080p 整帧直接塞进频道。
    static func prepare(_ image: UIImage, maxWidth: CGFloat) -> (image: UIImage, data: Data)? {
        let pixelWidth = image.size.width * image.scale
        let pixelHeight = image.size.height * image.scale
        guard pixelWidth > 0, pixelHeight > 0, pixelWidth.isFinite, pixelHeight.isFinite else {
            return nil
        }
        let scale = min(1, maxWidth / pixelWidth)
        let targetSize = CGSize(
            width: max(1, (pixelWidth * scale).rounded()),
            height: max(1, (pixelHeight * scale).rounded())
        )
        let format = UIGraphicsImageRendererFormat()
        format.scale = 1
        format.opaque = true
        let output = UIGraphicsImageRenderer(size: targetSize, format: format).image { _ in
            UIColor.black.setFill()
            UIRectFill(CGRect(origin: .zero, size: targetSize))
            image.draw(in: CGRect(origin: .zero, size: targetSize))
        }
        guard let data = output.jpegData(compressionQuality: 0.84) else { return nil }
        return (output, data)
    }
}

private struct RemoteVideoCoverUploadResult: Decodable {
    let messageId: Int
    let key: String
    let path: String
    let oldDeleted: Int?
}

struct RemoteVideoCoverUploadFailure: Error {
    let message: String
}

@MainActor
enum RemoteVideoCoverUploader {
    /// 本地立即生效；写入云端成功后记录新消息号，失败保留 pending 等自动补封面重试。
    static func apply(
        image: UIImage,
        for item: RemoteVideoItem,
        maxWidth: CGFloat = 960
    ) async -> Result<Int, RemoteVideoCoverUploadFailure> {
        guard let prepared = RemoteVideoCoverImage.prepare(image, maxWidth: maxWidth) else {
            return .failure(RemoteVideoCoverUploadFailure(message: "封面图片无法编码。"))
        }
        let local = RemoteVideoLocalCoverStore.shared
        guard let key = item.coverMetaKey else {
            local.store(
                prepared.image,
                for: item.key,
                messageId: item.coverMessageId,
                pending: false
            )
            return .failure(RemoteVideoCoverUploadFailure(message: "该视频没有云端封面 key。"))
        }
        local.store(
            prepared.image,
            for: item.key,
            messageId: item.coverMessageId,
            pending: true
        )
        let tempURL = FileManager.default.temporaryDirectory
            .appendingPathComponent("wenman-cover-" + UUID().uuidString + ".jpg")
        do {
            try prepared.data.write(to: tempURL, options: .atomic)
        } catch {
            return .failure(
                RemoteVideoCoverUploadFailure(message: "保存封面临时文件失败：\(error.localizedDescription)")
            )
        }
        var request: [String: Any] = [
            "action": "video_cover_upload",
            "key": key,
            "image_path": tempURL.path,
        ]
        if let oldMessageId = item.coverMessageId {
            request["old_message_id"] = oldMessageId
        }
        let result = await TelegramEngineClient.call(
            request,
            as: RemoteVideoCoverUploadResult.self
        )
        try? FileManager.default.removeItem(at: tempURL)
        switch result {
        case .success(let upload):
            local.markUploaded(for: item.key, messageId: upload.messageId)
            RemoteVideoCoverStore.shared.store(prepared.image, messageId: upload.messageId)
            NSLog(
                "[WenmanVideo] cover uploaded key=\(upload.key) message=\(upload.messageId) oldDeleted=\(upload.oldDeleted ?? 0)"
            )
            return .success(upload.messageId)
        case .failure(let error):
            NSLog("[WenmanVideo] cover upload failed key=\(key): \(error.message)")
            return .failure(RemoteVideoCoverUploadFailure(message: error.message))
        }
    }
}

/// 记录在本机已下载好的视频，便于离线备份展示。
struct RemoteVideoDownloadRecord: Codable, Equatable {
    let path: String
    let size: UInt64
    let cached: Bool
}

// MARK: - 展示格式化

enum RemoteVideoFormat {
    /// 播放器的时间格式：mm:ss（超过一小时也折算成总分钟数）。
    static func clock(_ seconds: Double) -> String {
        guard seconds.isFinite, seconds > 0 else { return "00:00" }
        let total = Int(seconds.rounded())
        let minutes = total / 60
        let secs = total % 60
        return String(format: "%02d:%02d", minutes, secs)
    }

    /// 播放器 HUD 的实时下载速度。
    static func networkSpeed(_ bytesPerSecond: Double) -> String {
        let value = bytesPerSecond.isFinite ? max(0, bytesPerSecond) : 0
        if value >= 1024 * 1024 {
            return String(format: "%.2f MB/s", value / 1024 / 1024)
        }
        if value >= 1024 {
            return String(format: "%.0f KB/s", value / 1024)
        }
        if value >= 1 {
            return String(format: "%.0f B/s", value)
        }
        return "0 KB/s"
    }

    /// 列表/详情里的时长标签。
    static func durationLabel(_ seconds: Double?) -> String {
        guard let seconds, seconds.isFinite, seconds > 0 else { return "时长未知" }
        let total = max(0, Int(seconds.rounded()))
        if total >= 3600 {
            return String(
                format: "%d:%02d:%02d",
                total / 3600,
                (total % 3600) / 60,
                total % 60
            )
        }
        return String(format: "%d:%02d", total / 60, total % 60)
    }

    static func sizeLabel(_ size: UInt64) -> String {
        guard size > 0 else { return "大小未知" }
        return ByteCountFormatter.string(
            fromByteCount: Int64(clamping: size),
            countStyle: .file
        )
    }

    /// 按短边估算清晰度档位（竖屏 1080×1920 也归为 1080P）。
    static func qualityLabel(width: Int?, height: Int?) -> String {
        let sides = [width, height].compactMap { $0 }.filter { $0 > 0 }
        guard let shortSide = sides.min() else { return "清晰度未知" }
        switch shortSide {
        case 2160...:
            return "4K"
        case 1440...:
            return "1440P"
        case 1080...:
            return "1080P"
        case 720...:
            return "720P"
        case 480...:
            return "480P"
        case 360...:
            return "360P"
        default:
            return "\(shortSide)P"
        }
    }

    /// 有宽高时显示实际分辨率，否则退回清晰度档位。
    static func resolutionLabel(width: Int?, height: Int?) -> String {
        if let width, width > 0, let height, height > 0 {
            return "\(width)×\(height)"
        }
        return qualityLabel(width: width, height: height)
    }
}

// MARK: - 列表数据源

@MainActor
final class RemoteVideoLibraryModel: ObservableObject {
    /// 启动同步任务和视频页共用同一份列表，后台刷新完视频页会立即看到。
    static let shared = RemoteVideoLibraryModel()

    @Published private(set) var items: [RemoteVideoItem] = []
    @Published private(set) var isLoading = false
    @Published private(set) var hasLoaded = false
    @Published var listError: String?
    @Published var actionError: String?
    @Published private(set) var busyKey: String?
    @Published private(set) var downloads: [String: RemoteVideoDownloadRecord] = [:]

    private static let downloadsKey = "wenman.remoteVideo.downloads.v1"
    private static let listCacheURL: URL = {
        let manager = FileManager.default
        let base = manager.urls(for: .applicationSupportDirectory, in: .userDomainMask).first
            ?? manager.urls(for: .cachesDirectory, in: .userDomainMask).first
            ?? URL(fileURLWithPath: NSTemporaryDirectory(), isDirectory: true)
        let root = base.appendingPathComponent("WenmanVideo", isDirectory: true)
        try? manager.createDirectory(at: root, withIntermediateDirectories: true)
        return root.appendingPathComponent("library-list.v3.json")
    }()

    init() {
        if let data = UserDefaults.standard.data(forKey: Self.downloadsKey),
            let stored = try? JSONDecoder().decode(
                [String: RemoteVideoDownloadRecord].self,
                from: data
            )
        {
            downloads = stored
        }
        if let data = try? Data(contentsOf: Self.listCacheURL),
            let cached = try? JSONDecoder().decode([RemoteVideoItem].self, from: data)
        {
            items = Self.sortedWall(cached)
            hasLoaded = true
        }
        pruneMissingDownloads()
    }

    // MARK: 远程列表

    private static func sortedWall(_ list: [RemoteVideoItem]) -> [RemoteVideoItem] {
        list.sorted { lhs, rhs in
            if lhs.newestMessageId != rhs.newestMessageId {
                return lhs.newestMessageId > rhs.newestMessageId
            }
            return lhs.key < rhs.key
        }
    }

    func loadIfNeeded() async {
        guard !hasLoaded, !isLoading else { return }
        await reload()
    }

    func reload() async {
        guard !isLoading else { return }
        isLoading = true
        listError = nil
        defer {
            isLoading = false
            hasLoaded = true
        }
        let result = await TelegramEngineClient.call(
            ["action": "v5_video_list"],
            as: [RemoteVideoItem].self
        )
        switch result {
        case .success(let list):
            items = Self.sortedWall(list)
            for item in items {
                if let resume = item.resumePositionSecs, resume > 0 {
                    RemoteVideoPlaybackStore.saveRemotePosition(resume, for: item.key)
                }
            }
            // 旧版 iOS 的续播位置只存在 UserDefaults；v5.1 接管后首次刷新时把本地
            // 非零进度补写进业务库本机寄存器，随后由 video_progress 桥同步出去。
            let migrationKey = "wenman.v5.videoProgressMigrated.v1"
            if !UserDefaults.standard.bool(forKey: migrationKey) {
                for item in items where item.resumePositionSecs == nil {
                    let local = RemoteVideoPlaybackStore.position(for: item.key)
                    if local > 0 {
                        RemoteVideoPlaybackStore.savePosition(local, for: item.key)
                    }
                }
                UserDefaults.standard.set(true, forKey: migrationKey)
            }
            let coverCount = items.filter { $0.coverMessageId != nil }.count
            NSLog("[WenmanVideo] list items=\(items.count) covers=\(coverCount)")
            if let data = try? JSONEncoder().encode(items) {
                try? data.write(to: Self.listCacheURL, options: .atomic)
            }
            pruneMissingDownloads()
            actionError = nil
        case .failure(let error):
            listError = error.message
        }
    }

    /// 共享置顶/隐藏偏好：写入 v5 video_activity，下一次 tick 同步到其他端。
    func setFlags(_ item: RemoteVideoItem, pinned: Bool? = nil, hidden: Bool? = nil) async {
        var request: [String: Any] = [
            "action": "v5_video_set_flags",
            "key": item.key,
        ]
        if let pinned {
            request["pinned"] = pinned
        }
        if let hidden {
            request["hidden"] = hidden
        }
        let result = await TelegramEngineClient.call(request, as: V5VideoSetFlagsResult.self)
        switch result {
        case .failure(let error):
            actionError = error.message
        case .success:
            await reload()
        }
    }

    // MARK: 本地离线备份

    func isDownloaded(_ item: RemoteVideoItem) -> Bool {
        guard let record = downloads[item.key] else { return false }
        return FileManager.default.fileExists(atPath: record.path)
    }

    func pruneMissingDownloads() {
        let existing = downloads.filter { FileManager.default.fileExists(atPath: $0.value.path) }
        if existing.count != downloads.count {
            downloads = existing
            persistDownloads()
        }
    }

    func reportActionError(_ message: String) {
        actionError = message
    }

    /// 把整集完整下载到本地；这只是独立的离线保存能力，不参与默认的在线播放。
    func download(_ item: RemoteVideoItem) async -> RemoteVideoDownloadRecord? {
        guard item.isPlayable else {
            actionError = "《\(item.title)》缺少视频分片，无法备份下载。"
            return nil
        }
        guard busyKey == nil else { return nil }
        let messageIds = item.downloadMessageIds
        guard !messageIds.isEmpty else {
            actionError = "《\(item.title)》没有可下载的视频分片。"
            return nil
        }
        busyKey = item.key
        actionError = nil
        defer { busyKey = nil }

        let result = await TelegramEngineClient.call(
            [
                "action": "video_remote_download",
                "message_ids": messageIds,
                "channel_ids": item.downloadChannelIds,
                "title": item.title,
            ],
            as: RemoteVideoDownloadResult.self
        )
        switch result {
        case .success(let value):
            guard !value.path.isEmpty else {
                actionError = "《\(item.title)》备份失败：引擎没有返回本地文件路径。"
                return nil
            }
            let fileSize = localFileSize(atPath: value.path)
            guard fileSize > 0 else {
                actionError = "《\(item.title)》备份失败：本地文件不存在或为空。"
                return nil
            }
            let record = RemoteVideoDownloadRecord(
                path: value.path,
                size: value.size > 0 ? value.size : UInt64(fileSize),
                cached: value.cached
            )
            downloads[item.key] = record
            persistDownloads()
            return record
        case .failure(let error):
            actionError = "《\(item.title)》备份失败：\(error.message)"
            return nil
        }
    }

    private func localFileSize(atPath path: String) -> Int64 {
        let manager = FileManager.default
        var isDirectory: ObjCBool = false
        guard manager.fileExists(atPath: path, isDirectory: &isDirectory), !isDirectory.boolValue else {
            return 0
        }
        let attributes = try? manager.attributesOfItem(atPath: path)
        return (attributes?[.size] as? NSNumber)?.int64Value ?? 0
    }

    private func persistDownloads() {
        guard let data = try? JSONEncoder().encode(downloads) else { return }
        UserDefaults.standard.set(data, forKey: Self.downloadsKey)
    }
}

// MARK: - 本地观看记录（供排序筛选使用）

struct RemoteVideoWatchStat: Codable, Equatable {
    var lastWatchedAt: TimeInterval
    var watchCount: Int
}

enum RemoteVideoWatchStore {
    private static let key = "wenman.remoteVideo.watch.v1"

    static func load() -> [String: RemoteVideoWatchStat] {
        guard let data = UserDefaults.standard.data(forKey: key),
            let stats = try? JSONDecoder().decode([String: RemoteVideoWatchStat].self, from: data)
        else {
            return [:]
        }
        return stats
    }

    static func recordOpen(for key: String) {
        var stats = load()
        var stat = stats[key] ?? RemoteVideoWatchStat(lastWatchedAt: 0, watchCount: 0)
        stat.lastWatchedAt = Date().timeIntervalSince1970
        stat.watchCount += 1
        stats[key] = stat
        guard let data = try? JSONEncoder().encode(stats) else { return }
        UserDefaults.standard.set(data, forKey: Self.key)
    }
}

private enum RemoteVideoSortMode: String, CaseIterable, Identifiable {
    case standard
    case leastWatched
    case mostWatched
    case newest

    var id: String { rawValue }

    var title: String {
        switch self {
        case .standard:
            return "默认"
        case .leastWatched:
            return "很久没看"
        case .mostWatched:
            return "最多观看"
        case .newest:
            return "最新上传"
        }
    }
}

/// 与 `wenman-core/src/video_rank.rs` 相同的视频墙排序公式。
/// iOS 只把共享活动/元数据当作输入，不再用本机观看次数或 newestMessageId。
private enum RemoteVideoRanker {
    private static let weights: [Double] = [0.28, 0.19, 0.15, 0.17, 0.06, 0.06, 0.05, 0.0]
    private static let dayMs: Double = 86_400_000
    private static let playedHalfLifeDays: Double = 14
    private static let addedHalfLifeDays: Double = 45

    private struct Features {
        let lastPlayed: Double
        let views: Double
        let added: Double
        let resume: Double
        let velocity: Double
        let quality: Double
        let complete: Double
        let jitter: Double
    }

    private static func decay(_ days: Double, _ halfLifeDays: Double) -> Double {
        pow(0.5, max(0, days) / max(0.1, halfLifeDays))
    }

    private static func features(_ item: RemoteVideoItem, nowMs: Double) -> Features {
        let createdAt = Double(item.createdAt ?? 0)
        let ageDays = max(0, (nowMs - createdAt) / dayMs)
        let playedAt = Double(item.lastPlayedAt ?? 0)
        let views = Double(max(0, item.viewsTotal ?? 0))
        let lastPlayed: Double
        if playedAt > 0 {
            lastPlayed = decay(max(0, (nowMs - playedAt) / dayMs), playedHalfLifeDays)
        } else {
            lastPlayed = 0
        }
        let durationMs = (item.durationSecs ?? 0) * 1000
        let positionMs = (item.resumePositionSecs ?? 0) * 1000
        let resume: Double
        if positionMs > 0 && durationMs > 0 {
            let ratio = min(1, max(0, positionMs / durationMs))
            if ratio >= 0.98 {
                resume = 0.15
            } else {
                let centered = 1 - min(1, max(0, abs(ratio - 0.5) * 2))
                resume = 0.3 + 0.7 * centered
            }
        } else {
            resume = 0
        }
        let quality: Double
        if let width = item.width, let height = item.height, width > 0, height > 0 {
            quality = min(1, max(0.05, Double(min(width, height)) / 1080))
        } else if let height = item.height, height > 0 {
            quality = min(1, max(0.05, Double(height) / 1080))
        } else if let width = item.width, width > 0 {
            quality = min(1, max(0.05, Double(width) / 1080))
        } else {
            quality = 0.4
        }
        var complete = 0.0
        if item.coverMessageId != nil {
            complete += 0.5
        }
        if durationMs > 0 {
            complete += 0.3
        }
        if !item.title.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty,
            item.title != "视频"
        {
            complete += 0.2
        }
        var x = item.stableDocId ?? 0
        x ^= x >> 33
        x = x &* 0xff51_afd7_ed55_8ccd
        x ^= x >> 33
        x = x &* 0xc4ce_b9fe_1a85_ec53
        x ^= x >> 33
        let jitter = Double(x % 10_000) / 10_000
        return Features(
            lastPlayed: lastPlayed,
            views: log(views + 1),
            added: decay(ageDays, addedHalfLifeDays),
            resume: resume,
            velocity: log(views / max(1, ageDays) + 1),
            quality: quality,
            complete: complete,
            jitter: jitter
        )
    }

    private static func stableGreater(_ lhs: RemoteVideoItem, _ rhs: RemoteVideoItem) -> Bool {
        let left = lhs.stableDocId ?? 0
        let right = rhs.stableDocId ?? 0
        if left != right {
            return left > right
        }
        return lhs.key > rhs.key
    }

    static func sorted(
        _ items: [RemoteVideoItem],
        mode: RemoteVideoSortMode,
        includeHidden: Bool
    ) -> [RemoteVideoItem] {
        guard !items.isEmpty else { return [] }
        let nowMs = Date().timeIntervalSince1970 * 1000
        let scored: [(RemoteVideoItem, Features)] = items.map {
            ($0, features($0, nowMs: nowMs))
        }
        let maxViews = max(scored.map { $0.1.views }.max() ?? 0, 1e-9)
        let maxVelocity = max(scored.map { $0.1.velocity }.max() ?? 0, 1e-9)
        let sorted = scored.sorted(by: { lhs, rhs in
            let leftPinned = lhs.0.pinned ?? false
            let rightPinned = rhs.0.pinned ?? false
            if leftPinned != rightPinned {
                return leftPinned
            }
            switch mode {
            case .standard:
                let lv = min(1, max(0, lhs.1.views / maxViews))
                let rv = min(1, max(0, rhs.1.views / maxViews))
                let lvelocity = min(1, max(0, lhs.1.velocity / maxVelocity))
                let rvelocity = min(1, max(0, rhs.1.velocity / maxVelocity))
                let leftScore =
                    lhs.1.lastPlayed * weights[0] + lv * weights[1]
                    + lhs.1.added * weights[2] + lhs.1.resume * weights[3]
                    + lvelocity * weights[4] + lhs.1.quality * weights[5]
                    + lhs.1.complete * weights[6]
                let rightScore =
                    rhs.1.lastPlayed * weights[0] + rv * weights[1]
                    + rhs.1.added * weights[2] + rhs.1.resume * weights[3]
                    + rvelocity * weights[4] + rhs.1.quality * weights[5]
                    + rhs.1.complete * weights[6]
                if leftScore != rightScore {
                    return leftScore > rightScore
                }
                if lhs.1.jitter != rhs.1.jitter {
                    return lhs.1.jitter > rhs.1.jitter
                }
                return stableGreater(lhs.0, rhs.0)
            case .leastWatched:
                let leftNever = (lhs.0.lastPlayedAt ?? 0) <= 0
                let rightNever = (rhs.0.lastPlayedAt ?? 0) <= 0
                if leftNever != rightNever {
                    return leftNever
                }
                if leftNever {
                    let leftCreated = lhs.0.createdAt ?? 0
                    let rightCreated = rhs.0.createdAt ?? 0
                    if leftCreated != rightCreated {
                        return leftCreated > rightCreated
                    }
                } else {
                    let leftPlayed = lhs.0.lastPlayedAt ?? 0
                    let rightPlayed = rhs.0.lastPlayedAt ?? 0
                    if leftPlayed != rightPlayed {
                        return leftPlayed < rightPlayed
                    }
                    let leftCreated = lhs.0.createdAt ?? 0
                    let rightCreated = rhs.0.createdAt ?? 0
                    if leftCreated != rightCreated {
                        return leftCreated > rightCreated
                    }
                }
                return stableGreater(lhs.0, rhs.0)
            case .mostWatched:
                let leftViews = lhs.0.viewsTotal ?? 0
                let rightViews = rhs.0.viewsTotal ?? 0
                if leftViews != rightViews {
                    return leftViews > rightViews
                }
                let leftPlayed = lhs.0.lastPlayedAt ?? 0
                let rightPlayed = rhs.0.lastPlayedAt ?? 0
                if leftPlayed != rightPlayed {
                    return leftPlayed > rightPlayed
                }
                return stableGreater(lhs.0, rhs.0)
            case .newest:
                let leftCreated = lhs.0.createdAt ?? 0
                let rightCreated = rhs.0.createdAt ?? 0
                if leftCreated != rightCreated {
                    return leftCreated > rightCreated
                }
                return stableGreater(lhs.0, rhs.0)
            }
        }).map { $0.0 }
        if includeHidden {
            return sorted
        }
        return sorted.filter { !($0.hidden ?? false) }
    }
}

// MARK: - 在线流式播放服务（串行化 open/close）

struct RemoteVideoStreamFailure: Error {
    let message: String
}

/// 所有引擎的 open/close 都按顺序串行执行：
/// - 切视频时先关闭当前服务，再打开新视频；
/// - 退出播放器时关闭服务；
/// - 即使 open 还没返回就退出，也会排在它后面的 close 兜底关闭，避免服务泄漏。
final class RemoteVideoCaptureCancelToken: @unchecked Sendable {
    private let lock = NSLock()
    private var handler: (() -> Void)?
    private var cancelled = false

    var isCancelled: Bool {
        lock.lock()
        defer { lock.unlock() }
        return cancelled
    }

    func setHandler(_ handler: @escaping () -> Void) {
        lock.lock()
        if cancelled {
            lock.unlock()
            handler()
            return
        }
        self.handler = handler
        lock.unlock()
    }

    func cancel() {
        lock.lock()
        cancelled = true
        let handler = self.handler
        self.handler = nil
        lock.unlock()
        handler?()
    }
}

/// 第一帧补齐封面：只读打开流式 URL，生成第 1 秒画面，不显示、不出声。
@MainActor
enum RemoteVideoFrameCapture {
    static func firstFrame(
        from url: URL,
        token: RemoteVideoCaptureCancelToken,
        timeout: TimeInterval = 15
    ) async -> UIImage? {
        let generator = AVAssetImageGenerator(asset: AVURLAsset(url: url))
        generator.appliesPreferredTrackTransform = true
        generator.maximumSize = CGSize(width: 640, height: 640)
        let tolerance = CMTime(seconds: 0.4, preferredTimescale: 600)
        generator.requestedTimeToleranceBefore = tolerance
        generator.requestedTimeToleranceAfter = tolerance
        token.setHandler {
            generator.cancelAllCGImageGeneration()
        }
        let timeoutTask = Task { @MainActor in
            try? await Task.sleep(nanoseconds: UInt64(max(1, timeout) * 1_000_000_000))
            if !Task.isCancelled {
                token.cancel()
                generator.cancelAllCGImageGeneration()
            }
        }
        defer { timeoutTask.cancel() }
        do {
            let (image, _) = try await generator.image(
                at: CMTime(seconds: 1.0, preferredTimescale: 600)
            )
            if token.isCancelled || Task.isCancelled {
                return nil
            }
            return UIImage(cgImage: image)
        } catch {
            return nil
        }
    }
}

/// 所有引擎的 open/close 都按顺序串行执行：
/// - 切视频时先关闭当前服务，再打开新视频；
/// - 退出播放器时关闭服务；
/// - 即使 open 还没返回就退出，也会排在它后面的 close 兜底关闭，避免服务泄漏；
/// - 自动补封面也复用同一服务，但用户播放优先，播放请求会立即取消正在截的封面。
final class RemoteVideoStreamService {
    static let shared = RemoteVideoStreamService()

    private enum ActiveOwner {
        case playback
        case capture
    }

    private var tail: Task<Void, Never>?
    private var activeOwner: ActiveOwner?
    private var pendingPlaybackOpens = 0
    private var activeCaptureToken: RemoteVideoCaptureCancelToken?

    private init() {}

    var isPlaybackBusy: Bool {
        pendingPlaybackOpens > 0 || activeOwner == .playback
    }

    func open(
        messageIds: [Int],
        channelIds: [Int64] = [],
        title: String,
        completion: @escaping (Result<RemoteVideoOpenResult, RemoteVideoStreamFailure>) -> Void
    ) {
        pendingPlaybackOpens += 1
        activeCaptureToken?.cancel()
        let previous = tail
        let task = Task { @MainActor in
            await previous?.value
            defer {
                self.pendingPlaybackOpens = max(0, self.pendingPlaybackOpens - 1)
            }
            if self.activeOwner != nil {
                _ = await TelegramEngineClient.call(
                    ["action": "video_remote_close"],
                    as: RemoteVideoCloseResult.self
                )
                self.activeOwner = nil
            }
            var request: [String: Any] = [
                "action": "video_remote_open",
                "message_ids": messageIds,
                "title": title,
            ]
            if !channelIds.isEmpty {
                request["channel_ids"] = channelIds
            }
            let result = await TelegramEngineClient.call(
                request,
                as: RemoteVideoOpenResult.self
            )
            switch result {
            case .success(let value):
                self.activeOwner = .playback
                completion(.success(value))
            case .failure(let error):
                completion(.failure(RemoteVideoStreamFailure(message: error.message)))
            }
        }
        tail = task
    }

    func close() {
        let previous = tail
        let task = Task { @MainActor in
            await previous?.value
            if self.activeOwner != nil {
                _ = await TelegramEngineClient.call(
                    ["action": "video_remote_close"],
                    as: RemoteVideoCloseResult.self
                )
                self.activeOwner = nil
            }
        }
        tail = task
    }

    /// 顺序打开、截帧、关闭；不抢正在播放的会话。返回截图，失败为 nil。
    func captureStream(
        messageIds: [Int],
        channelIds: [Int64] = [],
        title: String,
        cancelToken: RemoteVideoCaptureCancelToken,
        operation: @escaping @MainActor (URL) async -> UIImage?
    ) async -> UIImage? {
        let previous = tail
        let task = Task<UIImage?, Never> { @MainActor in
            await previous?.value
            if self.isPlaybackBusy {
                return nil
            }
            if let existing = self.activeCaptureToken, existing !== cancelToken {
                existing.cancel()
            }
            if self.activeOwner != nil {
                _ = await TelegramEngineClient.call(
                    ["action": "video_remote_close"],
                    as: RemoteVideoCloseResult.self
                )
                self.activeOwner = nil
            }
            var request: [String: Any] = [
                "action": "video_remote_open",
                "message_ids": messageIds,
                "title": title,
            ]
            if !channelIds.isEmpty {
                request["channel_ids"] = channelIds
            }
            let result = await TelegramEngineClient.call(
                request,
                as: RemoteVideoOpenResult.self
            )
            let url: URL
            switch result {
            case .success(let value):
                guard let candidate = URL(string: value.url),
                    let scheme = candidate.scheme?.lowercased(),
                    scheme == "http" || scheme == "https"
                else {
                    return nil
                }
                url = candidate
            case .failure:
                return nil
            }
            self.activeOwner = .capture
            self.activeCaptureToken = cancelToken
            defer {
                if self.activeCaptureToken === cancelToken {
                    self.activeCaptureToken = nil
                }
            }
            if self.isPlaybackBusy || cancelToken.isCancelled {
                _ = await TelegramEngineClient.call(
                    ["action": "video_remote_close"],
                    as: RemoteVideoCloseResult.self
                )
                self.activeOwner = nil
                return nil
            }
            let image = await operation(url)
            if self.activeOwner == .capture {
                _ = await TelegramEngineClient.call(
                    ["action": "video_remote_close"],
                    as: RemoteVideoCloseResult.self
                )
                self.activeOwner = nil
            }
            return image
        }
        let waiter = Task { @MainActor in
            _ = await task.value
        }
        tail = waiter
        return await task.value
    }
}

/// Android 的 autoCover 同款：云端和本机都没有封面时，用视频第 1 秒画面补封面并上传。
@MainActor
final class RemoteVideoAutoCover {
    static let shared = RemoteVideoAutoCover()

    private struct FailureEntry: Codable {
        var count: Int
        var last: TimeInterval
    }

    private let failuresKey = "wenman.remoteVideo.coverFailures.v1"
    private let cursorKey = "wenman.remoteVideo.coverCursor.v1"
    private let maxPerSweep = 20
    private let firstDelay: TimeInterval = 30
    private let sweepInterval: TimeInterval = 5 * 60

    private var loopTask: Task<Void, Never>?
    private var itemsProvider: (@MainActor () -> [RemoteVideoItem])?

    private init() {}

    func start(items: @escaping @MainActor () -> [RemoteVideoItem]) {
        let wasWaiting = itemsProvider == nil
        itemsProvider = items
        if loopTask == nil || wasWaiting {
            loopTask?.cancel()
            loopTask = Task { @MainActor [weak self] in
                await self?.runLoop()
            }
        }
    }

    private func runLoop() async {
        try? await Task.sleep(nanoseconds: UInt64(firstDelay * 1_000_000_000))
        while !Task.isCancelled {
            if !RemoteVideoStreamService.shared.isPlaybackBusy,
                !RemoteVideoCoverStore.shared.hasActiveLoads
            {
                let filled = await sweep()
                if filled > 0 {
                    NSLog("[WenmanVideo] auto cover swept=\(filled)")
                }
            }
            let delay = RemoteVideoCoverStore.shared.hasActiveLoads
                ? 20.0
                : sweepInterval
            try? await Task.sleep(nanoseconds: UInt64(delay * 1_000_000_000))
        }
    }

    private func sweep() async -> Int {
        guard !RemoteVideoCoverStore.shared.hasActiveLoads else { return 0 }
        guard let items = itemsProvider?() else { return 0 }
        let local = RemoteVideoLocalCoverStore.shared
        var failures = loadFailures()
        let now = Date().timeIntervalSince1970
        let targets = items.filter { item in
            guard item.isPlayable else { return false }
            if local.isPending(for: item.key) {
                return true
            }
            if item.coverMessageId != nil {
                return false
            }
            return !local.hasLocalCover(for: item.key)
        }.filter { !shouldSkip(failures[$0.key], now: now) }
        guard !targets.isEmpty else { return 0 }

        let offset = UserDefaults.standard.integer(forKey: cursorKey)
        let start = offset % targets.count
        let ordered = Array(targets[start...]) + Array(targets[..<start])
        let batch = Array(ordered.prefix(maxPerSweep))
        UserDefaults.standard.set(
            (start + batch.count) % targets.count,
            forKey: cursorKey
        )

        var filled = 0
        for item in batch {
            if Task.isCancelled
                || RemoteVideoStreamService.shared.isPlaybackBusy
                || RemoteVideoCoverStore.shared.hasActiveLoads
            {
                break
            }
            let image: UIImage?
            if local.isPending(for: item.key) {
                guard let pending = local.pendingImage(for: item.key) else {
                    failures = recordFailure(item.key, in: failures)
                    NSLog("[WenmanVideo] auto cover pending file missing key=\(item.key)")
                    continue
                }
                image = pending
            } else {
                let token = RemoteVideoCaptureCancelToken()
                image = await RemoteVideoStreamService.shared.captureStream(
                    messageIds: item.downloadMessageIds,
                    channelIds: item.downloadChannelIds,
                    title: item.title,
                    cancelToken: token
                ) { url in
                    await RemoteVideoFrameCapture.firstFrame(from: url, token: token)
                }
            }
            if RemoteVideoStreamService.shared.isPlaybackBusy {
                break
            }
            guard let image else {
                failures = recordFailure(item.key, in: failures)
                NSLog("[WenmanVideo] auto cover capture failed key=\(item.key)")
                continue
            }
            let result = await RemoteVideoCoverUploader.apply(
                image: image,
                for: item,
                maxWidth: 640
            )
            switch result {
            case .success:
                failures.removeValue(forKey: item.key)
                filled += 1
                NSLog("[WenmanVideo] auto cover filled key=\(item.key)")
            case .failure(let failure):
                failures = recordFailure(item.key, in: failures)
                NSLog(
                    "[WenmanVideo] auto cover upload failed key=\(item.key): \(failure.message)"
                )
            }
            persistFailures(failures)
        }
        persistFailures(failures)
        return filled
    }

    private func loadFailures() -> [String: FailureEntry] {
        guard let data = UserDefaults.standard.data(forKey: failuresKey),
            let decoded = try? JSONDecoder().decode([String: FailureEntry].self, from: data)
        else {
            return [:]
        }
        return decoded
    }

    private func persistFailures(_ failures: [String: FailureEntry]) {
        guard let data = try? JSONEncoder().encode(failures) else { return }
        UserDefaults.standard.set(data, forKey: failuresKey)
    }

    private func shouldSkip(_ entry: FailureEntry?, now: TimeInterval) -> Bool {
        guard let entry else { return false }
        if entry.count >= 5 {
            return true
        }
        let wait = min(6 * 60 * 60, 10 * 60 * TimeInterval(1 << max(0, entry.count - 1)))
        return now - entry.last < wait
    }

    private func recordFailure(
        _ key: String,
        in failures: [String: FailureEntry]
    ) -> [String: FailureEntry] {
        var updated = failures
        var entry = updated[key] ?? FailureEntry(count: 0, last: 0)
        entry.count += 1
        entry.last = Date().timeIntervalSince1970
        updated[key] = entry
        return updated
    }
}

// MARK: - 视频库页面

struct RemoteVideoLibraryView: View {
    @ObservedObject private var store = RemoteVideoLibraryModel.shared
    @State private var playback: RemoteVideoPlaybackRequest?
    @State private var detailItem: RemoteVideoItem?
    @State private var sortMode: RemoteVideoSortMode = .standard
    @State private var showHidden = false

    private let columns = [
        GridItem(.flexible(), spacing: 10),
        GridItem(.flexible(), spacing: 10),
    ]

    var body: some View {
        ZStack {
            Color.black.ignoresSafeArea()

            VStack(spacing: 0) {
                header
                if store.hasLoaded, !store.items.isEmpty {
                    sortBar
                }
                ScrollView {
                    content
                        .padding(.bottom, 108)
                }
                .refreshable {
                    await store.reload()
                }
            }
            .allowsHitTesting(detailItem == nil)

            if let item = detailItem {
                Color.black.opacity(0.62)
                    .ignoresSafeArea()
                    .contentShape(Rectangle())
                    .onTapGesture {
                        closeDetail()
                    }
                    .transition(.opacity)

                detailOverlay(for: item)
            }
        }
        .task {
            await store.loadIfNeeded()
            let model = store
            RemoteVideoAutoCover.shared.start { [weak model] in
                model?.items ?? []
            }
        }
        .fullScreenCover(item: $playback, onDismiss: {
            Task { await store.reload() }
        }) { request in
            RemoteVideoPlayerScreen(request: request)
        }
        .accessibilityIdentifier("videoLibraryPage")
    }

    private var header: some View {
        HStack(alignment: .center, spacing: 8) {
            Text("视频")
                .font(.system(size: 26, weight: .heavy))
                .foregroundStyle(.white)
            Text(headerCount)
                .font(.system(size: 12, weight: .medium))
                .foregroundStyle(.white.opacity(0.52))
            Spacer(minLength: 8)
            Button {
                Task {
                    await store.reload()
                }
            } label: {
                HStack(spacing: 5) {
                    Image(systemName: "arrow.clockwise")
                        .font(.system(size: 11, weight: .semibold))
                    Text("刷新")
                        .font(.system(size: 12, weight: .semibold))
                        .lineLimit(1)
                }
                .foregroundStyle(.white)
                .padding(.horizontal, 12)
                .frame(height: 28)
                .background(Color.white.opacity(0.10), in: Capsule())
                .overlay(Capsule().stroke(Color.white.opacity(0.14), lineWidth: 1))
            }
            .buttonStyle(.plain)
            .disabled(store.isLoading)
            .opacity(store.isLoading ? 0.45 : 1)
            .accessibilityLabel("刷新")
            .accessibilityIdentifier("videoRefreshButton")
        }
        .padding(.horizontal, 18)
        .padding(.top, 8)
        .padding(.bottom, 12)
    }

    private var headerCount: String {
        if !store.hasLoaded || (store.isLoading && store.items.isEmpty) {
            return "扫描中…"
        }
        return "\(store.items.count) 部"
    }

    private var sortBar: some View {
        ScrollView(.horizontal, showsIndicators: false) {
            HStack(spacing: 8) {
                ForEach(RemoteVideoSortMode.allCases) { mode in
                    Button {
                        sortMode = mode
                    } label: {
                        Text(mode.title)
                            .font(.caption.weight(.semibold))
                            .foregroundStyle(
                                sortMode == mode ? Color.black : Color.white.opacity(0.82)
                            )
                            .padding(.horizontal, 14)
                            .frame(height: 30)
                            .background(
                                sortMode == mode
                                    ? Color.white
                                    : Color.white.opacity(0.06),
                                in: Capsule()
                            )
                            .overlay(
                                Capsule().stroke(
                                    sortMode == mode ? Color.clear : Color.white.opacity(0.16),
                                    lineWidth: 1
                                )
                            )
                    }
                    .buttonStyle(.plain)
                    .accessibilityLabel("排序：\(mode.title)")
                    .accessibilityIdentifier("videoSort-\(mode.rawValue)")
                }
                if hiddenCount > 0 {
                    Button {
                        showHidden.toggle()
                    } label: {
                        Text(showHidden ? "收起已隐藏" : "已隐藏 \(hiddenCount)")
                            .font(.caption.weight(.semibold))
                            .foregroundStyle(
                                showHidden ? Color.black : Color.white.opacity(0.82)
                            )
                            .padding(.horizontal, 14)
                            .frame(height: 30)
                            .background(
                                showHidden ? Color.white : Color.white.opacity(0.06),
                                in: Capsule()
                            )
                            .overlay(
                                Capsule().stroke(
                                    showHidden ? Color.clear : Color.white.opacity(0.16),
                                    lineWidth: 1
                                )
                            )
                    }
                    .buttonStyle(.plain)
                    .accessibilityLabel(showHidden ? "收起已隐藏" : "显示已隐藏")
                    .accessibilityIdentifier("videoShowHidden")
                }
            }
            .padding(.horizontal, 18)
            .padding(.bottom, 10)
        }
    }

    /// 与安卓/桌面相同的排序公式；隐藏视频默认过滤，可在排序栏展开。
    private var orderedItems: [RemoteVideoItem] {
        RemoteVideoRanker.sorted(store.items, mode: sortMode, includeHidden: showHidden)
    }

    private var hiddenCount: Int {
        store.items.filter { $0.hidden ?? false }.count
    }

    @ViewBuilder
    private var content: some View {
        if !store.hasLoaded || (store.isLoading && store.items.isEmpty) {
            loadingState
        } else if let error = store.listError, store.items.isEmpty {
            errorState(error)
        } else if store.items.isEmpty {
            emptyState
        } else {
            VStack(spacing: 12) {
                if let error = store.listError {
                    RemoteVideoNoticeBanner(
                        message: "刷新失败：\(error)",
                        tint: .orange,
                        onDismiss: nil
                    )
                }
                if let error = store.actionError {
                    RemoteVideoNoticeBanner(
                        message: error,
                        tint: .red,
                        onDismiss: { store.actionError = nil }
                    )
                }
                LazyVGrid(columns: columns, spacing: 18) {
                    ForEach(orderedItems) { item in
                        RemoteVideoCard(
                            item: item,
                            isBusy: store.busyKey == item.key,
                            isDownloaded: store.isDownloaded(item),
                            onTap: { showDetail(item) }
                        )
                        .contextMenu {
                            Button {
                                Task {
                                    await store.setFlags(
                                        item,
                                        pinned: !(item.pinned ?? false)
                                    )
                                }
                            } label: {
                                Label(
                                    (item.pinned ?? false) ? "取消置顶" : "置顶",
                                    systemImage: "pin"
                                )
                            }
                            Button {
                                Task {
                                    await store.setFlags(
                                        item,
                                        hidden: !(item.hidden ?? false)
                                    )
                                }
                            } label: {
                                Label(
                                    (item.hidden ?? false) ? "取消隐藏" : "隐藏",
                                    systemImage: "eye.slash"
                                )
                            }
                        }
                    }
                }
                .padding(.horizontal, 14)
            }
        }
    }

    private var loadingState: some View {
        VStack(spacing: 16) {
            LazyVGrid(columns: columns, spacing: 18) {
                ForEach(0..<6, id: \.self) { _ in
                    RemoteVideoSkeletonCard()
                }
            }
            .padding(.horizontal, 14)
            Text("正在扫描文漫·视频频道…")
                .font(.footnote)
                .foregroundStyle(.secondary)
        }
        .frame(maxWidth: .infinity)
        .padding(.top, 6)
        .accessibilityIdentifier("videoLoadingLabel")
    }

    private func errorState(_ message: String) -> some View {
        VStack(spacing: 12) {
            Image(systemName: "exclamationmark.triangle")
                .font(.system(size: 26, weight: .semibold))
                .foregroundStyle(.orange)
            Text("加载视频列表失败")
                .font(.subheadline.bold())
                .foregroundStyle(.white)
            Text(message)
                .font(.footnote)
                .foregroundStyle(.secondary)
                .multilineTextAlignment(.center)
                .fixedSize(horizontal: false, vertical: true)
                .accessibilityIdentifier("videoListErrorLabel")
            Button {
                Task {
                    await store.reload()
                }
            } label: {
                Text("重试")
                    .font(.footnote.bold())
                    .foregroundStyle(.white)
                    .padding(.horizontal, 26)
                    .frame(height: 38)
                    .background(WenmanPalette.green.opacity(0.78), in: Capsule())
            }
            .buttonStyle(.plain)
            .disabled(store.isLoading)
            .accessibilityIdentifier("videoRetryButton")
            if store.isLoading {
                ProgressView()
                    .tint(.white)
            }
        }
        .frame(maxWidth: .infinity)
        .padding(.top, 72)
        .padding(.horizontal, 28)
    }

    private var emptyState: some View {
        VStack(spacing: 10) {
            Image(systemName: "video.slash")
                .font(.system(size: 28, weight: .semibold))
                .foregroundStyle(.secondary)
            Text("还没有可播放的视频")
                .font(.subheadline.bold())
                .foregroundStyle(.white)
            Text("在文漫·视频频道发送完整视频后，下拉即可重新扫描。")
                .font(.footnote)
                .foregroundStyle(.secondary)
                .multilineTextAlignment(.center)
            if let error = store.actionError {
                RemoteVideoNoticeBanner(
                    message: error,
                    tint: .red,
                    onDismiss: { store.actionError = nil }
                )
                .padding(.top, 8)
            }
        }
        .frame(maxWidth: .infinity)
        .padding(.top, 72)
        .padding(.horizontal, 28)
        .accessibilityIdentifier("videoEmptyLabel")
    }

    @ViewBuilder
    private func detailOverlay(for item: RemoteVideoItem) -> some View {
        RemoteVideoDetailOverlay(
            item: item,
            watchCount: item.viewsTotal ?? 0,
            isBusy: store.busyKey == item.key,
            isDownloaded: store.isDownloaded(item),
            isAnyBusy: store.busyKey != nil,
            actionError: store.actionError,
            onDismissError: { store.actionError = nil },
            onBack: { closeDetail() },
            onPlay: { startPlayback(from: item) },
            onDownload: {
                Task {
                    await store.download(item)
                }
            }
        )
        .transition(
            .asymmetric(
                insertion: .offset(y: 650).combined(with: .opacity),
                removal: .offset(y: 360).combined(with: .opacity)
            )
        )
    }

    private func showDetail(_ item: RemoteVideoItem) {
        withAnimation(.spring(response: 0.65, dampingFraction: 0.72, blendDuration: 0)) {
            detailItem = item
        }
    }

    private func closeDetail() {
        withAnimation(.easeIn(duration: 0.42)) {
            detailItem = nil
        }
    }

    private func startPlayback(from item: RemoteVideoItem) {
        guard item.isPlayable else {
            store.reportActionError("《\(item.title)》缺少视频分片，无法在线播放。")
            return
        }
        let list = orderedItems
        guard let index = list.firstIndex(where: { $0.key == item.key }) else {
            store.reportActionError("找不到《\(item.title)》，请刷新列表后重试。")
            return
        }
        playback = RemoteVideoPlaybackRequest(items: list, startIndex: index)
    }
}

// MARK: - 视频卡片

private struct RemoteVideoCard: View {
    let item: RemoteVideoItem
    let isBusy: Bool
    let isDownloaded: Bool
    let onTap: () -> Void
    @State private var coverImage: UIImage?
    @ObservedObject private var localCovers = RemoteVideoLocalCoverStore.shared

    var body: some View {
        Button(action: onTap) {
            VStack(alignment: .leading, spacing: 7) {
                cover
                Text(item.title)
                    .font(.system(size: 14, weight: .semibold))
                    .foregroundStyle(.white)
                    .lineLimit(1)
                    .multilineTextAlignment(.leading)
                    .frame(height: 18, alignment: .leading)
                    .frame(maxWidth: .infinity, alignment: .leading)
                Text(metaLine)
                    .font(.system(size: 11))
                    .foregroundStyle(.white.opacity(0.55))
                    .lineLimit(1)
                    .frame(maxWidth: .infinity, alignment: .leading)
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityLabel("\(item.title)，\(metaLine)")
        .accessibilityIdentifier("videoCard-\(item.key)")
        .task(id: "\(item.coverMessageId ?? -1)-\(localCovers.revision(for: item.key))") {
            if let local = localCovers.displayImage(
                for: item.key,
                cloudMessageId: item.coverMessageId
            ) {
                coverImage = local
                return
            }
            guard let messageId = item.coverMessageId else {
                coverImage = nil
                return
            }
            coverImage = await RemoteVideoCoverStore.shared.load(messageId: messageId)
        }
    }

    private var cover: some View {
        RemoteVideoArtwork(title: item.title, image: coverImage)
            .aspectRatio(4.0 / 3.0, contentMode: .fit)
            .overlay(alignment: .bottom) {
                LinearGradient(
                    colors: [Color.clear, Color.black.opacity(0.64)],
                    startPoint: .center,
                    endPoint: .bottom
                )
            }
            .overlay {
                if isBusy {
                    ZStack {
                        Color.black.opacity(0.44)
                        VStack(spacing: 6) {
                            ProgressView()
                                .tint(.white)
                            Text("备份中…")
                                .font(.caption2.bold())
                                .foregroundStyle(.white)
                        }
                    }
                }
            }
            .clipShape(RoundedRectangle(cornerRadius: 16, style: .continuous))
            .overlay(alignment: .topLeading) { topLeadingBadge }
            .overlay(alignment: .bottomLeading) { progressBadge }
            .overlay(alignment: .bottomTrailing) { durationBadge }
            .overlay(
                RoundedRectangle(cornerRadius: 16, style: .continuous)
                    .stroke(Color.white.opacity(0.08), lineWidth: 1)
            )
    }

    private var metaLine: String {
        var parts: [String] = []
        if let author = item.author?.trimmingCharacters(in: .whitespacesAndNewlines),
            !author.isEmpty
        {
            parts.append(author)
        }
        parts.append(item.resolutionLabel)
        parts.append(item.sizeLabel)
        return parts.joined(separator: " · ")
    }

    @ViewBuilder
    private var progressBadge: some View {
        if let label = watchedPercentLabel {
            Text(label)
                .font(.caption2.bold().monospacedDigit())
                .foregroundStyle(.white)
                .padding(.horizontal, 7)
                .padding(.vertical, 3)
                .background(Color.black.opacity(0.62), in: Capsule())
                .padding(8)
        }
    }

    private var watchedPercentLabel: String? {
        guard let duration = item.durationSecs, duration.isFinite, duration > 0 else {
            return nil
        }
        let position = RemoteVideoPlaybackStore.position(for: item.key)
        let fraction = min(max(position / duration, 0), 1)
        let percent = Int((fraction * 100).rounded())
        guard percent > 0 else { return nil }
        return "看至 \(percent)%"
    }

    @ViewBuilder
    private var topLeadingBadge: some View {
        if !item.isPlayable {
            badge(text: "缺片", color: .orange, foreground: .black)
        } else if isDownloaded {
            badge(text: "已备份", color: WenmanPalette.green, foreground: .black)
        }
    }

    @ViewBuilder
    private var durationBadge: some View {
        if let seconds = item.durationSecs, seconds.isFinite, seconds > 0 {
            Text(RemoteVideoFormat.durationLabel(seconds))
                .font(.caption2.bold().monospacedDigit())
                .foregroundStyle(.white)
                .padding(.horizontal, 7)
                .padding(.vertical, 3)
                .background(Color.black.opacity(0.62), in: Capsule())
                .padding(8)
        }
    }

    private func badge(text: String, color: Color, foreground: Color) -> some View {
        Text(text)
            .font(.caption2.bold())
            .foregroundStyle(foreground)
            .padding(.horizontal, 7)
            .padding(.vertical, 3)
            .background(color.opacity(0.92), in: Capsule())
            .padding(8)
    }
}

private struct RemoteVideoSkeletonCard: View {
    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            RoundedRectangle(cornerRadius: 16, style: .continuous)
                .fill(Color.white.opacity(0.07))
                .aspectRatio(4.0 / 3.0, contentMode: .fit)
            RoundedRectangle(cornerRadius: 4, style: .continuous)
                .fill(Color.white.opacity(0.08))
                .frame(height: 12)
                .frame(maxWidth: .infinity)
            HStack(spacing: 6) {
                RoundedRectangle(cornerRadius: 4, style: .continuous)
                    .fill(Color.white.opacity(0.06))
                    .frame(width: 62, height: 9)
                Spacer(minLength: 0)
                RoundedRectangle(cornerRadius: 4, style: .continuous)
                    .fill(Color.white.opacity(0.06))
                    .frame(width: 38, height: 9)
            }
        }
    }
}

private struct RemoteVideoArtwork: View {
    let title: String
    var image: UIImage? = nil

    var body: some View {
        GeometryReader { geometry in
            let side = max(min(geometry.size.width, geometry.size.height), 1)
            ZStack {
                if let image {
                    Image(uiImage: image)
                        .resizable()
                        .scaledToFill()
                        .frame(width: geometry.size.width, height: geometry.size.height)
                        .clipped()
                } else {
                    LinearGradient(
                        colors: palette,
                        startPoint: .topLeading,
                        endPoint: .bottomTrailing
                    )
                    Circle()
                        .fill(Color.white.opacity(0.08))
                        .frame(width: side * 0.90, height: side * 0.90)
                        .offset(x: side * 0.30, y: -side * 0.30)
                    Circle()
                        .fill(Color.white.opacity(0.06))
                        .frame(width: side * 0.64, height: side * 0.64)
                        .offset(x: -side * 0.34, y: side * 0.36)
                    LinearGradient(
                        colors: [Color.clear, Color.black.opacity(0.34)],
                        startPoint: .center,
                        endPoint: .bottom
                    )
                    Text(initial)
                        .font(.system(size: side * 0.34, weight: .heavy, design: .rounded))
                        .foregroundStyle(.white.opacity(0.24))
                        .minimumScaleFactor(0.5)
                        .lineLimit(1)
                }
            }
            .frame(width: geometry.size.width, height: geometry.size.height)
            .clipped()
        }
    }

    private var initial: String {
        let trimmed = title.trimmingCharacters(in: .whitespacesAndNewlines)
        return trimmed.isEmpty ? "视" : String(trimmed.prefix(1))
    }

    private var palette: [Color] {
        let palettes: [[Color]] = [
            [Color(red: 0.22, green: 0.32, blue: 0.62), Color(red: 0.12, green: 0.16, blue: 0.35)],
            [Color(red: 0.35, green: 0.20, blue: 0.45), Color(red: 0.15, green: 0.09, blue: 0.28)],
            [Color(red: 0.18, green: 0.40, blue: 0.38), Color(red: 0.08, green: 0.19, blue: 0.22)],
            [Color(red: 0.45, green: 0.29, blue: 0.18), Color(red: 0.23, green: 0.12, blue: 0.08)],
        ]
        let seed = title.unicodeScalars.reduce(0) { ($0 + Int($1.value)) % palettes.count }
        return palettes[seed]
    }
}

// MARK: - 视频详情浮层

private struct RemoteVideoDetailOverlay: View {
    let item: RemoteVideoItem
    let watchCount: Int
    let isBusy: Bool
    let isDownloaded: Bool
    let isAnyBusy: Bool
    let actionError: String?
    let onDismissError: () -> Void
    let onBack: () -> Void
    let onPlay: () -> Void
    let onDownload: () -> Void
    @State private var coverImage: UIImage?
    @ObservedObject private var localCovers = RemoteVideoLocalCoverStore.shared

    var body: some View {
        GeometryReader { geometry in
            let screenWidth = geometry.size.width
            let screenHeight = geometry.size.height
            let panelWidth = screenWidth * 0.82
            let preferredPanelHeight = screenHeight * 0.70
            let maxPanelHeight = max(480, screenHeight - 48)
            let panelHeight = min(max(preferredPanelHeight, 520), maxPanelHeight)
            let topInset = max(16, (screenHeight - panelHeight) / 2)
            let coverMaxHeight = screenHeight * 0.38
            let coverWidth = min(panelWidth, coverMaxHeight * 4.0 / 3.0)
            let coverHeight = coverWidth * 3.0 / 4.0

            ZStack(alignment: .top) {
                ambientBackground(panelWidth: panelWidth, topInset: topInset)

                panel(
                    panelWidth: panelWidth,
                    panelHeight: panelHeight,
                    coverWidth: coverWidth,
                    coverHeight: coverHeight
                )
                .padding(.top, topInset)
            }
            .frame(width: screenWidth, height: screenHeight, alignment: .top)
            .overlay(alignment: .topLeading) {
                backButton
                    .padding(.leading, 18)
                    .padding(.top, 18)
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .accessibilityIdentifier("videoDetailOverlay")
        .task(id: "\(item.coverMessageId ?? -1)-\(localCovers.revision(for: item.key))") {
            if let local = localCovers.displayImage(
                for: item.key,
                cloudMessageId: item.coverMessageId
            ) {
                coverImage = local
                return
            }
            guard let messageId = item.coverMessageId else {
                coverImage = nil
                return
            }
            coverImage = await RemoteVideoCoverStore.shared.load(messageId: messageId)
        }
    }

    // MARK: 面板

    @ViewBuilder
    private func ambientBackground(panelWidth: CGFloat, topInset: CGFloat) -> some View {
        RemoteVideoArtwork(title: item.title, image: coverImage)
            .frame(width: panelWidth * 1.25, height: panelWidth * 0.95)
            .blur(radius: 46)
            .opacity(0.48)
            .padding(.top, topInset - 20)
            .allowsHitTesting(false)
    }

    private func panel(
        panelWidth: CGFloat,
        panelHeight: CGFloat,
        coverWidth: CGFloat,
        coverHeight: CGFloat
    ) -> some View {
        ScrollView(.vertical, showsIndicators: false) {
            VStack(spacing: 0) {
                cover(width: coverWidth, height: coverHeight, panelWidth: panelWidth)
                infoSection
                    .padding(.horizontal, 18)
                    .padding(.top, 14)
                    .padding(.bottom, 22)
                    .frame(width: panelWidth)
            }
            .frame(width: panelWidth, alignment: .top)
        }
        .frame(width: panelWidth, height: panelHeight)
        .background {
            ZStack {
                RoundedRectangle(cornerRadius: 32, style: .continuous)
                    .fill(.ultraThinMaterial)
                RoundedRectangle(cornerRadius: 32, style: .continuous)
                    .fill(Color.black.opacity(0.62))
            }
        }
        .clipShape(RoundedRectangle(cornerRadius: 32, style: .continuous))
        .overlay(
            RoundedRectangle(cornerRadius: 32, style: .continuous)
                .stroke(Color.white.opacity(0.12), lineWidth: 1)
        )
        .shadow(color: Color.black.opacity(0.55), radius: 28, y: 14)
    }

    private func cover(width: CGFloat, height: CGFloat, panelWidth: CGFloat) -> some View {
        RemoteVideoArtwork(title: item.title, image: coverImage)
            .frame(width: width, height: height)
            .overlay(alignment: .bottom) {
                LinearGradient(
                    colors: [Color.clear, Color.black.opacity(0.72)],
                    startPoint: .center,
                    endPoint: .bottom
                )
                .frame(height: height * 0.55)
            }
            .clipShape(
                RoundedRectangle(
                    cornerRadius: width < panelWidth - 1 ? 24 : 0,
                    style: .continuous
                )
            )
    }

    private var infoSection: some View {
        VStack(spacing: 10) {
            Text(item.title)
                .font(.system(size: 20, weight: .bold))
                .foregroundStyle(.white)
                .multilineTextAlignment(.center)
                .lineLimit(3)
                .fixedSize(horizontal: false, vertical: true)
                .frame(maxWidth: .infinity)

            if let author = detailAuthor {
                Text(author)
                    .font(.system(size: 14))
                    .foregroundStyle(.white.opacity(0.62))
                    .lineLimit(1)
                    .frame(maxWidth: .infinity)
            }

            tagRow
                .padding(.top, 2)

            if !item.isPlayable {
                Text(missingNotice)
                    .font(.footnote)
                    .foregroundStyle(.orange)
                    .multilineTextAlignment(.center)
                    .fixedSize(horizontal: false, vertical: true)
                    .padding(.top, 2)
            }

            playButton
                .padding(.top, 6)

            downloadSection
                .padding(.top, 2)

            if let actionError {
                RemoteVideoNoticeBanner(
                    message: actionError,
                    tint: .red,
                    onDismiss: onDismissError
                )
                .padding(.top, 4)
            }
        }
        .frame(maxWidth: .infinity)
    }

    private var detailAuthor: String? {
        guard let author = item.author?.trimmingCharacters(in: .whitespacesAndNewlines),
            !author.isEmpty
        else {
            return nil
        }
        return author
    }

    private var tagRow: some View {
        ViewThatFits(in: .horizontal) {
            tagStack
            ScrollView(.horizontal, showsIndicators: false) {
                tagStack
                    .padding(.horizontal, 2)
            }
        }
        .frame(maxWidth: .infinity)
    }

    private var tagStack: some View {
        HStack(spacing: 8) {
            ForEach(tagTexts.indices, id: \.self) { index in
                tag(tagTexts[index])
            }
        }
    }

    private var tagTexts: [String] {
        var values: [String] = [item.durationLabel, item.sizeLabel, item.resolutionLabel]
        if watchCount > 0 {
            values.append("观看 \(watchCount)")
        }
        if item.expectedPartCount > 1 {
            values.append("\(item.expectedPartCount) 片")
        }
        if let tags = item.tags {
            for tag in tags {
                let trimmed = tag.trimmingCharacters(in: .whitespacesAndNewlines)
                if !trimmed.isEmpty {
                    values.append(trimmed)
                }
            }
        }
        return values
    }

    private var missingNotice: String {
        if let description = item.missingPartsDescription {
            return "\(description)，暂时无法在线播放或备份下载。"
        }
        return "视频分片尚未完整，暂时无法在线播放或备份下载。"
    }

    private var playButton: some View {
        Button(action: onPlay) {
            ZStack {
                Circle()
                    .fill(Color.white)
                    .frame(width: 72, height: 72)
                    .shadow(color: Color.black.opacity(0.45), radius: 14, y: 6)
                Image(systemName: "play.fill")
                    .font(.system(size: 25, weight: .bold))
                    .foregroundStyle(.black)
                    .offset(x: 2)
            }
        }
        .buttonStyle(.plain)
        .disabled(!item.isPlayable)
        .opacity(item.isPlayable ? 1 : 0.38)
        .accessibilityLabel("播放")
        .accessibilityIdentifier("videoDetailPlayButton")
    }

    private var downloadSection: some View {
        VStack(spacing: 6) {
            Button(action: onDownload) {
                HStack(spacing: 6) {
                    if isBusy {
                        ProgressView()
                            .tint(.white)
                            .scaleEffect(0.72)
                        Text("备份中…")
                    } else if isDownloaded {
                        Image(systemName: "checkmark.circle.fill")
                        Text("已备份")
                    } else {
                        Image(systemName: "arrow.down.circle")
                        Text("备份")
                    }
                }
                .font(.system(size: 13, weight: .semibold))
                .foregroundStyle(.white)
                .padding(.horizontal, 18)
                .frame(height: 36)
                .background(Color.white.opacity(0.12), in: Capsule())
                .overlay(Capsule().stroke(Color.white.opacity(0.22), lineWidth: 1))
            }
            .buttonStyle(.plain)
            .disabled(!item.isPlayable || isBusy || isDownloaded || (isAnyBusy && !isBusy))
            .opacity(downloadButtonOpacity)
            .accessibilityLabel(downloadButtonAccessibilityLabel)
            .accessibilityIdentifier("videoDetailDownloadButton")

            Text(downloadHint)
                .font(.caption2)
                .foregroundStyle(.white.opacity(0.45))
                .multilineTextAlignment(.center)
        }
    }

    private var downloadHint: String {
        if isAnyBusy && !isBusy {
            return "另一个视频正在备份，请稍候"
        }
        return "仅用于离线保存，不影响在线流式播放"
    }

    private var downloadButtonOpacity: Double {
        if !item.isPlayable || (isAnyBusy && !isBusy) {
            return 0.45
        }
        if isDownloaded || isBusy {
            return 0.78
        }
        return 1
    }

    private var downloadButtonAccessibilityLabel: String {
        if isBusy { return "正在备份" }
        if isDownloaded { return "已备份" }
        return "备份"
    }

    private var backButton: some View {
        Button(action: onBack) {
            Image(systemName: "chevron.left")
                .font(.system(size: 17, weight: .bold))
                .foregroundStyle(.white)
                .frame(width: 44, height: 44)
                .background(Color.black.opacity(0.55), in: Circle())
                .overlay(Circle().stroke(Color.white.opacity(0.18), lineWidth: 1))
        }
        .buttonStyle(.plain)
        .accessibilityLabel("返回")
        .accessibilityIdentifier("videoDetailBackButton")
    }

    private func tag(_ text: String) -> some View {
        Text(text)
            .font(.system(size: 11, weight: .semibold))
            .foregroundStyle(.white.opacity(0.88))
            .padding(.horizontal, 10)
            .frame(height: 26)
            .background(Color.white.opacity(0.10), in: Capsule())
            .overlay(Capsule().stroke(Color.white.opacity(0.12), lineWidth: 1))
    }
}

// MARK: - 提示条

private struct RemoteVideoNoticeBanner: View {
    let message: String
    let tint: Color
    let onDismiss: (() -> Void)?

    var body: some View {
        HStack(alignment: .top, spacing: 8) {
            Image(systemName: "exclamationmark.triangle.fill")
                .font(.caption)
                .foregroundStyle(tint)
                .padding(.top, 2)
            Text(message)
                .font(.footnote)
                .foregroundStyle(.white)
                .multilineTextAlignment(.leading)
                .fixedSize(horizontal: false, vertical: true)
                .frame(maxWidth: .infinity, alignment: .leading)
            if let onDismiss {
                Button(action: onDismiss) {
                    Image(systemName: "xmark")
                        .font(.caption.bold())
                        .foregroundStyle(.secondary)
                        .frame(width: 26, height: 26)
                }
                .buttonStyle(.plain)
            }
        }
        .padding(12)
        .background(
            Color.white.opacity(0.08),
            in: RoundedRectangle(cornerRadius: 14, style: .continuous)
        )
        .overlay(
            RoundedRectangle(cornerRadius: 14, style: .continuous)
                .stroke(tint.opacity(0.35), lineWidth: 1)
        )
        .padding(.horizontal, 14)
        .accessibilityIdentifier("videoNoticeBanner")
    }
}

// MARK: - 播放请求与进度存储

struct RemoteVideoPlaybackRequest: Identifiable {
    let id = UUID()
    let items: [RemoteVideoItem]
    let startIndex: Int
}

enum RemoteVideoPlaybackStore {
    private static let positionsKey = "wenman.remoteVideo.positions.v1"

    static func position(for key: String) -> Double {
        load()[key] ?? 0
    }

    static func savePosition(_ seconds: Double, for key: String) {
        var positions = load()
        positions[key] = max(0, seconds)
        guard let data = try? JSONEncoder().encode(positions) else { return }
        UserDefaults.standard.set(data, forKey: positionsKey)
        // v5.1：写入业务库本机播放寄存器，下一次 v5 tick 由 video_progress 桥提交同步。
        let positionMs = Int64((max(0, seconds) * 1000).rounded())
        Task {
            _ = await TelegramEngineClient.call(
                [
                    "action": "v5_video_progress_set",
                    "key": key,
                    "position_ms": positionMs,
                ],
                as: V5VideoProgressResult.self
            )
        }
    }

    /// 列表刷新时采用 v5.1 合并后的续播位置（不再让旧 UserDefaults 覆盖远端更新）。
    static func saveRemotePosition(_ seconds: Double, for key: String) {
        var positions = load()
        positions[key] = max(0, seconds)
        guard let data = try? JSONEncoder().encode(positions) else { return }
        UserDefaults.standard.set(data, forKey: positionsKey)
    }

    private static func load() -> [String: Double] {
        guard let data = UserDefaults.standard.data(forKey: positionsKey),
            let positions = try? JSONDecoder().decode([String: Double].self, from: data)
        else {
            return [:]
        }
        return positions
    }
}

// MARK: - 播放控制器

enum RemoteVideoLoadingPhase: Equatable {
    case connecting
    case connected
    case loading
    case ready
}

@MainActor
final class RemoteVideoNetworkSpeedMonitor: ObservableObject {
    /// 用网卡接收字节数而不是等视频 512KB 块下载完成，避免慢源/首块阶段长时间显示 0。
    @Published private(set) var text = "0 KB/s"
    @Published private(set) var bufferText: String?
    @Published private(set) var bufferProgress: Double?

    private struct InterfaceCounter {
        let bytes: UInt64
        let width: Int
    }

    private var task: Task<Void, Never>?

    func start() {
        guard task == nil else { return }
        text = "0 KB/s"
        bufferText = nil
        bufferProgress = nil
        task = Task { @MainActor [weak self] in
            var previous: [String: InterfaceCounter]?
            var lastSample = Date()
            while !Task.isCancelled {
                let now = Date()
                if let current = Self.snapshot() {
                    if let previous {
                        var delta: UInt64 = 0
                        for (name, values) in current {
                            guard let old = previous[name], old.width == values.width else {
                                continue
                            }
                            if values.bytes >= old.bytes {
                                delta += values.bytes - old.bytes
                            } else if values.width == 4 {
                                delta += (UInt64(UInt32.max) + 1 - old.bytes) + values.bytes
                            }
                        }
                        let elapsed = max(now.timeIntervalSince(lastSample), 0.001)
                        self?.text = RemoteVideoFormat.networkSpeed(
                            Double(delta) / elapsed
                        )
                    }
                    previous = current
                }
                lastSample = now
                let bufferResult = await TelegramEngineClient.call(
                    ["action": "video_remote_buffer_stats"],
                    as: RemoteVideoBufferStats.self
                )
                switch bufferResult {
                case .success(let stats):
                    self?.applyBufferStats(stats)
                case .failure:
                    self?.bufferText = nil
                    self?.bufferProgress = nil
                }
                try? await Task.sleep(nanoseconds: 500_000_000)
            }
        }
    }

    func stop() {
        task?.cancel()
        task = nil
        text = "0 KB/s"
        bufferText = nil
        bufferProgress = nil
    }

    private func applyBufferStats(_ stats: RemoteVideoBufferStats) {
        guard stats.active,
            let totalBytes = stats.totalBytes,
            let totalBlocks = stats.totalBlocks,
            totalBlocks > 0,
            let cachedBytes = stats.cachedBytes,
            let cachedBlocks = stats.cachedBlocks
        else {
            bufferText = nil
            bufferProgress = nil
            return
        }
        let prefetchDone = stats.prefetchDone ?? 0
        let prefetchTotal = stats.prefetchTotal ?? 0
        let prefetchFailed = stats.prefetchFailed ?? 0
        let cachedLabel = ByteCountFormatter.string(
            fromByteCount: Int64(clamping: cachedBytes),
            countStyle: .file
        )
        let totalLabel = ByteCountFormatter.string(
            fromByteCount: Int64(clamping: totalBytes),
            countStyle: .file
        )
        if prefetchTotal > 0 && prefetchDone < prefetchTotal && prefetchFailed == 0 {
            bufferText = "索引预读 \(prefetchDone)/\(prefetchTotal) · 已缓存 \(cachedLabel)"
            bufferProgress = Double(prefetchDone) / Double(prefetchTotal)
        } else {
            bufferText = prefetchFailed > 0
                ? "索引预读受阻 · 已缓存 \(cachedLabel) / \(totalLabel)"
                : "已缓存 \(cachedLabel) / \(totalLabel)"
            bufferProgress = Double(cachedBlocks) / Double(totalBlocks)
        }
    }

    private static func snapshot() -> [String: InterfaceCounter]? {
        var addresses: UnsafeMutablePointer<ifaddrs>?
        guard getifaddrs(&addresses) == 0, let first = addresses else { return nil }
        defer { freeifaddrs(first) }
        var counters: [String: InterfaceCounter] = [:]
        var pointer: UnsafeMutablePointer<ifaddrs>? = first
        while let current = pointer {
            let entry = current.pointee
            let name = String(cString: entry.ifa_name)
            if name.hasPrefix("en") || name.hasPrefix("pdp_ip"),
                let address = entry.ifa_addr,
                address.pointee.sa_family == UInt8(AF_LINK),
                let data = entry.ifa_data
            {
                let info = data.assumingMemoryBound(to: if_data.self).pointee
                counters[name] = InterfaceCounter(
                    bytes: UInt64(info.ifi_ibytes),
                    width: MemoryLayout.size(ofValue: info.ifi_ibytes)
                )
            }
            pointer = entry.ifa_next
        }
        return counters
    }
}

final class RemoteVideoPlayerController: ObservableObject {
    let player: AVPlayer
    let items: [RemoteVideoItem]

    @Published private(set) var currentIndex: Int
    @Published private(set) var isOpening = true
    @Published private(set) var isReady = false
    @Published private(set) var isBuffering = false
    @Published private(set) var isPlaying = false
    @Published private(set) var wantsToPlay = false
    @Published private(set) var isFastForwarding = false
    @Published private(set) var currentTime: Double = 0
    @Published private(set) var duration: Double = 0
    @Published private(set) var playbackRate: Float = 1.0
    @Published var errorText: String?
    @Published private(set) var toastText: String?
    @Published private(set) var loadingPhase: RemoteVideoLoadingPhase = .connecting
    @Published private(set) var loadingProgress: Double?

    private static let playbackRates: [Float] = [0.5, 0.75, 1.0, 1.25, 1.5, 2.0]

    private let streamService = RemoteVideoStreamService.shared
    private var currentKey: String
    private var currentPlayerItem: AVPlayerItem?
    private var videoOutput: AVPlayerItemVideoOutput?
    private var videoPreferredTransform: CGAffineTransform = .identity
    private var itemCancellables: [AnyCancellable] = []
    private var itemNotificationTokens: [NSObjectProtocol] = []
    private var timeObserver: Any?
    private var timeControlCancellable: AnyCancellable?
    private var backgroundObserver: NSObjectProtocol?
    private var sessionToken = 0
    private var toastSerial = 0
    private var didStart = false
    private var didFinish = false
    private var didBeginPlayback = false
    private var didApplyInitialPlayback = false
    private var didReachEnd = false
    private var wasPlayingBeforeFastForward = false
    private var resumeSeconds: Double = 0
    private var lastPersistedSeconds: Double = 0
    private var isItemReady = false
    private var stage3MinimumElapsed = false
    private var openStartedAt = Date()

    init(request: RemoteVideoPlaybackRequest) {
        items = request.items
        let safeIndex = request.items.indices.contains(request.startIndex) ? request.startIndex : 0
        currentIndex = safeIndex
        if request.items.indices.contains(safeIndex) {
            let item = request.items[safeIndex]
            currentKey = item.key
            duration = item.durationSecs ?? 0
            lastPersistedSeconds = RemoteVideoPlaybackStore.position(for: item.key)
            resumeSeconds = lastPersistedSeconds
        } else {
            currentKey = ""
        }
        let player = AVPlayer()
        player.automaticallyWaitsToMinimizeStalling = true
        self.player = player
        installPlayerObservers()
    }

    // MARK: 只读展示

    var currentTitle: String {
        items.indices.contains(currentIndex) ? items[currentIndex].title : ""
    }

    var currentItem: RemoteVideoItem? {
        items.indices.contains(currentIndex) ? items[currentIndex] : nil
    }

    var playbackRateLabel: String {
        Self.rateLabel(playbackRate)
    }

    private static func rateLabel(_ rate: Float) -> String {
        let value = Double(rate)
        if abs(value - value.rounded()) < 0.001 {
            return String(format: "%.1fx", value)
        }
        if abs(value * 2 - (value * 2).rounded()) < 0.001 {
            return String(format: "%.1fx", value)
        }
        return String(format: "%.2fx", value)
    }

    // MARK: 生命周期

    func start() {
        guard !didStart, !didFinish else { return }
        didStart = true
        configureAudioSession()
        beginOpen(at: currentIndex)
    }

    /// 退出播放器：保存进度、停止播放、关闭本机流式服务。
    func stop() {
        guard !didFinish else { return }
        didFinish = true
        sessionToken += 1
        loadingProgress = nil
        isItemReady = false
        stage3MinimumElapsed = false
        persistCurrentPosition()
        wantsToPlay = false
        isFastForwarding = false
        isOpening = false
        isReady = false
        isBuffering = false
        isPlaying = false
        player.pause()
        detachCurrentItem()
        streamService.close()
        try? AVAudioSession.sharedInstance().setActive(
            false,
            options: .notifyOthersOnDeactivation
        )
    }

    func persistNow() {
        persistCurrentPosition()
    }

    func retry() {
        guard didStart, !didFinish else { return }
        beginOpen(at: currentIndex)
    }

    /// 选集：关闭当前流式服务并打开新视频（由 streamService 串行保证顺序）。
    func switchTo(index: Int) {
        guard !didFinish, items.indices.contains(index), index != currentIndex else { return }
        beginOpen(at: index)
    }

    private func configureAudioSession() {
        let session = AVAudioSession.sharedInstance()
        try? session.setCategory(.playback, mode: .moviePlayback, options: [])
        try? session.setActive(true)
    }

    // MARK: 打开 / 切换视频

    private func beginOpen(at index: Int) {
        guard !didFinish else { return }
        guard items.indices.contains(index) else {
            isOpening = false
            isReady = false
            isBuffering = false
            isPlaying = false
            wantsToPlay = false
            errorText = "没有可播放的视频。"
            return
        }

        persistCurrentPosition()
        sessionToken += 1
        let token = sessionToken
        openStartedAt = Date()
        let item = items[index]

        detachCurrentItem()

        currentIndex = index
        currentKey = item.key
        loadingPhase = .connecting
        loadingProgress = nil
        isItemReady = false
        stage3MinimumElapsed = false
        isOpening = true
        isReady = false
        isBuffering = false
        isPlaying = false
        wantsToPlay = false
        isFastForwarding = false
        didBeginPlayback = false
        didApplyInitialPlayback = false
        didReachEnd = false
        errorText = nil
        currentTime = 0
        duration = item.durationSecs ?? 0
        videoPreferredTransform = .identity
        let saved = RemoteVideoPlaybackStore.position(for: item.key)
        resumeSeconds = saved
        lastPersistedSeconds = saved

        let messageIds = item.downloadMessageIds
        guard item.isPlayable, !messageIds.isEmpty else {
            streamService.close()
            failOpening("《\(item.title)》缺少视频分片，无法在线播放。")
            return
        }

        streamService.open(
            messageIds: messageIds,
            channelIds: item.downloadChannelIds,
            title: item.title
        ) { [weak self] result in
            guard let self, self.sessionToken == token else { return }
            switch result {
            case .success(let value):
                guard let url = URL(string: value.url),
                    let scheme = url.scheme?.lowercased(),
                    scheme == "http" || scheme == "https"
                else {
                    self.streamService.close()
                    self.failOpening("引擎返回了无效的播放地址。")
                    return
                }
                NSLog(
                    "[WenmanVideo] open %.2fs size=\(value.size) parts=\(value.parts) type=\(value.contentType ?? "-") url=%@",
                    Date().timeIntervalSince(self.openStartedAt),
                    url.absoluteString
                )
                self.handleOpenSuccess(url: url, token: token)
            case .failure(let failure):
                NSLog("[WenmanVideo] open failed: %@", failure.message)
                self.failOpening("打开视频失败：\(failure.message)")
            }
        }
    }

    /// 阶段 1 至少停留约 0.4 秒；阶段 2（已连接）至少 480ms；阶段 3（正在加载）至少 380ms 且等播放器就绪。
    private func handleOpenSuccess(url: URL, token: Int) {
        guard sessionToken == token,
            !didFinish,
            errorText == nil,
            loadingPhase == .connecting
        else { return }
        let elapsed = Date().timeIntervalSince(openStartedAt)
        let remaining = max(0, 0.40 - elapsed)
        if remaining > 0.001 {
            DispatchQueue.main.asyncAfter(deadline: .now() + remaining) { [weak self] in
                guard let self,
                    self.sessionToken == token,
                    !self.didFinish,
                    self.errorText == nil,
                    self.loadingPhase == .connecting
                else { return }
                self.beginConnectedStage(url: url, token: token)
            }
        } else {
            beginConnectedStage(url: url, token: token)
        }
    }

    private func beginConnectedStage(url: URL, token: Int) {
        guard sessionToken == token,
            !didFinish,
            errorText == nil,
            loadingPhase == .connecting
        else { return }
        loadingPhase = .connected
        let itemURL = url
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.48) { [weak self] in
            guard let self,
                self.sessionToken == token,
                !self.didFinish,
                self.errorText == nil,
                self.loadingPhase == .connected
            else { return }
            self.loadingPhase = .loading
            self.loadingProgress = nil
            self.stage3MinimumElapsed = false
            self.isItemReady = false
            self.beginPlayback(url: itemURL)
            self.scheduleLoadingProgressPolling(token: token)
            DispatchQueue.main.asyncAfter(deadline: .now() + 0.38) { [weak self] in
                guard let self,
                    self.sessionToken == token,
                    !self.didFinish,
                    self.errorText == nil,
                    self.loadingPhase == .loading
                else { return }
                self.stage3MinimumElapsed = true
                self.finishLoadingIfPossible(token: token)
            }
            self.finishLoadingIfPossible(token: token)
        }
    }

    private func beginPlayback(url: URL) {
        let token = sessionToken
        let asset = AVURLAsset(url: url)
        let playerItem = AVPlayerItem(asset: asset)
        let attributes: [String: Any] = [
            kCVPixelBufferPixelFormatTypeKey as String: Int(kCVPixelFormatType_32BGRA)
        ]
        let output = AVPlayerItemVideoOutput(pixelBufferAttributes: attributes)
        playerItem.add(output)

        videoOutput = output
        currentPlayerItem = playerItem
        didApplyInitialPlayback = false
        didReachEnd = false
        observeCurrentItem(playerItem)
        player.replaceCurrentItem(with: playerItem)
        loadPreferredTransform(for: url, token: token)
    }

    private func failOpening(_ message: String) {
        loadingProgress = nil
        isItemReady = false
        stage3MinimumElapsed = false
        isOpening = false
        isReady = false
        isBuffering = false
        isPlaying = false
        wantsToPlay = false
        isFastForwarding = false
        errorText = message
    }

    private func finishLoadingIfPossible(token: Int) {
        guard token == sessionToken,
            !didFinish,
            errorText == nil,
            loadingPhase == .loading,
            isItemReady,
            stage3MinimumElapsed,
            let item = currentPlayerItem,
            item.status == .readyToPlay
        else { return }

        loadingPhase = .ready
        loadingProgress = nil
        isOpening = false
        isReady = true
        wantsToPlay = true
        didBeginPlayback = true
        // v5.2：起播记一次全设备累计观看数 + 最近播放；由引擎桥接进 video_activity。
        Task { [key = currentKey] in
            _ = await TelegramEngineClient.call(
                ["action": "v5_video_play_started", "key": key],
                as: V5VideoPlayStartedResult.self
            )
        }

        let saved = resumeSeconds
        let canResume = saved > 3 && (duration <= 0 || saved < duration - 2)
        if canResume {
            showToast("已从 \(RemoteVideoFormat.clock(saved)) 继续播放")
            performSeek(to: saved)
        } else {
            startPlaybackNow()
        }
    }

    private func scheduleLoadingProgressPolling(token: Int) {
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.2) { [weak self] in
            guard let self,
                self.sessionToken == token,
                self.errorText == nil,
                self.loadingPhase == .loading
            else { return }
            self.refreshLoadingProgress()
            self.scheduleLoadingProgressPolling(token: token)
        }
    }

    private func refreshLoadingProgress() {
        guard loadingPhase == .loading, let item = currentPlayerItem, duration > 0 else {
            return
        }
        let loadedEnds = item.loadedTimeRanges.map { value -> Double in
            let range = value.timeRangeValue
            return range.start.seconds + range.duration.seconds
        }
        guard let loadedEnd = loadedEnds.filter({ $0.isFinite }).max(), loadedEnd > 0 else {
            return
        }
        loadingProgress = min(max(loadedEnd / duration, 0), 1)
    }

    /// 读取视频轨道的旋转矩阵，仅用于截图时校正方向。
    private func loadPreferredTransform(for url: URL, token: Int) {
        Task.detached(priority: .utility) { [weak self] in
            var transform = CGAffineTransform.identity
            do {
                let asset = AVURLAsset(url: url)
                let tracks = try await asset.loadTracks(withMediaType: .video)
                if let track = tracks.first {
                    transform = try await track.load(.preferredTransform)
                }
            } catch {
                transform = .identity
            }
            DispatchQueue.main.async { [weak self] in
                guard let self, self.sessionToken == token else { return }
                self.videoPreferredTransform = transform
            }
        }
    }

    // MARK: AVPlayer 观察

    private func installPlayerObservers() {
        timeControlCancellable = player.publisher(for: \.timeControlStatus)
            .receive(on: DispatchQueue.main)
            .sink { [weak self] status in
                guard let self else { return }
                switch status {
                case .playing:
                    self.isPlaying = true
                    self.isBuffering = false
                case .waitingToPlayAtSpecifiedRate:
                    self.isPlaying = false
                    self.isBuffering = self.wantsToPlay
                case .paused:
                    self.isPlaying = false
                    self.isBuffering = false
                @unknown default:
                    self.isPlaying = false
                    self.isBuffering = false
                }
            }

        timeObserver = player.addPeriodicTimeObserver(
            forInterval: CMTime(seconds: 0.25, preferredTimescale: 600),
            queue: .main
        ) { [weak self] time in
            guard let self, self.currentPlayerItem != nil else { return }
            let seconds = time.seconds
            guard seconds.isFinite, seconds >= 0 else { return }
            self.currentTime = seconds
            self.refreshDuration()
            if self.didBeginPlayback, self.wantsToPlay,
                abs(seconds - self.lastPersistedSeconds) >= 2.0
            {
                self.persistCurrentPosition()
            }
        }

        backgroundObserver = NotificationCenter.default.addObserver(
            forName: UIApplication.willResignActiveNotification,
            object: nil,
            queue: .main
        ) { [weak self] _ in
            self?.persistCurrentPosition()
        }
    }

    private func observeCurrentItem(_ item: AVPlayerItem) {
        itemCancellables.forEach { $0.cancel() }
        itemCancellables.removeAll()

        let statusCancellable = item.publisher(for: \.status)
            .receive(on: DispatchQueue.main)
            .sink { [weak self] status in
                guard let self, self.currentPlayerItem === item else { return }
                switch status {
                case .readyToPlay:
                    self.handleItemReady(item)
                case .failed:
                    self.handleItemFailure(item, message: item.error?.localizedDescription)
                default:
                    break
                }
            }
        itemCancellables = [statusCancellable]

        removeItemNotifications()

        let endToken = NotificationCenter.default.addObserver(
            forName: .AVPlayerItemDidPlayToEndTime,
            object: item,
            queue: .main
        ) { [weak self] _ in
            guard let self, self.currentPlayerItem === item else { return }
            self.handleReachedEnd()
        }
        let failedToken = NotificationCenter.default.addObserver(
            forName: .AVPlayerItemFailedToPlayToEndTime,
            object: item,
            queue: .main
        ) { [weak self] notification in
            guard let self, self.currentPlayerItem === item else { return }
            let error = notification.userInfo?[AVPlayerItemFailedToPlayToEndTimeErrorKey] as? Error
            self.handleItemFailure(item, message: error?.localizedDescription)
        }
        let stalledToken = NotificationCenter.default.addObserver(
            forName: .AVPlayerItemPlaybackStalled,
            object: item,
            queue: .main
        ) { [weak self] _ in
            guard let self, self.currentPlayerItem === item, self.wantsToPlay else { return }
            self.isBuffering = true
        }
        itemNotificationTokens = [endToken, failedToken, stalledToken]
    }

    private func removeItemNotifications() {
        itemNotificationTokens.forEach { NotificationCenter.default.removeObserver($0) }
        itemNotificationTokens.removeAll()
    }

    private func detachCurrentItem() {
        player.pause()
        itemCancellables.forEach { $0.cancel() }
        itemCancellables.removeAll()
        removeItemNotifications()
        currentPlayerItem = nil
        videoOutput = nil
        player.replaceCurrentItem(with: nil)
    }

    private func refreshDuration() {
        guard let item = currentPlayerItem else { return }
        let seconds = item.duration.seconds
        if seconds.isFinite, seconds > 0 {
            duration = seconds
        }
    }

    private func handleItemReady(_ item: AVPlayerItem) {
        guard currentPlayerItem === item, !didApplyInitialPlayback else { return }
        didApplyInitialPlayback = true
        refreshDuration()
        isItemReady = true
        finishLoadingIfPossible(token: sessionToken)
    }

    private func handleItemFailure(_ item: AVPlayerItem, message: String?) {
        guard currentPlayerItem === item else { return }
        NSLog("[WenmanVideo] AVPlayer failed: %@", message ?? "unknown")
        loadingProgress = nil
        isItemReady = false
        stage3MinimumElapsed = false
        persistCurrentPosition()
        isOpening = false
        isReady = false
        isBuffering = false
        isPlaying = false
        wantsToPlay = false
        isFastForwarding = false
        errorText = "视频播放失败：\(message ?? "未知错误")"
    }

    private func handleReachedEnd() {
        guard currentPlayerItem != nil else { return }
        didReachEnd = true
        wantsToPlay = false
        isPlaying = false
        isBuffering = false
        isFastForwarding = false
        if duration > 0 {
            currentTime = duration
        }
        persistCurrentPosition()
    }

    // MARK: 播放控制

    private func startPlaybackNow() {
        guard isReady, wantsToPlay, currentPlayerItem != nil else { return }
        player.playImmediately(atRate: isFastForwarding ? 2.0 : playbackRate)
    }

    func togglePlay() {
        guard isReady, errorText == nil, currentPlayerItem != nil else { return }
        if wantsToPlay {
            pausePlayback()
        } else {
            wantsToPlay = true
            if didReachEnd {
                didReachEnd = false
                performSeek(to: 0)
            } else {
                startPlaybackNow()
            }
        }
    }

    private func pausePlayback() {
        wantsToPlay = false
        player.pause()
        isBuffering = false
        persistCurrentPosition()
    }

    func seek(to seconds: Double) {
        guard isReady, currentPlayerItem != nil else { return }
        performSeek(to: seconds)
    }

    func seekRelative(by delta: Double) {
        guard isReady, currentPlayerItem != nil, duration > 0 else { return }
        performSeek(to: currentTime + delta)
    }

    private func performSeek(to seconds: Double) {
        guard let item = currentPlayerItem else { return }
        var targetSeconds = max(0, seconds)
        if duration > 0 {
            targetSeconds = min(targetSeconds, duration)
        }
        let target = CMTime(seconds: targetSeconds, preferredTimescale: 600)
        currentTime = targetSeconds
        didReachEnd = false
        let token = sessionToken
        player.seek(
            to: target,
            toleranceBefore: .zero,
            toleranceAfter: .zero
        ) { [weak self] finished in
            DispatchQueue.main.async {
                guard let self, self.sessionToken == token, self.currentPlayerItem === item else {
                    return
                }
                if finished {
                    self.currentTime = targetSeconds
                }
                if self.wantsToPlay, self.isReady {
                    self.player.playImmediately(
                        atRate: self.isFastForwarding ? 2.0 : self.playbackRate
                    )
                }
                self.persistCurrentPosition()
            }
        }
    }

    func cyclePlaybackRate() {
        guard let index = Self.playbackRates.firstIndex(of: playbackRate) else {
            playbackRate = 1.0
            return
        }
        let next = Self.playbackRates[(index + 1) % Self.playbackRates.count]
        playbackRate = next
        if wantsToPlay, isReady, !isFastForwarding, currentPlayerItem != nil {
            player.rate = next
        }
        showToast("倍速 \(playbackRateLabel)")
    }

    /// 长按开始：临时 2x 快进（暂停时先开始播放，松开后恢复原状态与原倍速）。
    func beginFastForward() {
        guard isReady, errorText == nil, currentPlayerItem != nil, !isFastForwarding else {
            return
        }
        wasPlayingBeforeFastForward = wantsToPlay
        isFastForwarding = true
        wantsToPlay = true
        if didReachEnd {
            didReachEnd = false
            performSeek(to: 0)
        } else {
            player.playImmediately(atRate: 2.0)
        }
    }

    func endFastForward() {
        guard isFastForwarding else { return }
        isFastForwarding = false
        if wasPlayingBeforeFastForward {
            if wantsToPlay, isReady, currentPlayerItem != nil {
                player.playImmediately(atRate: playbackRate)
            }
        } else {
            wantsToPlay = false
            player.pause()
            isBuffering = false
            persistCurrentPosition()
        }
    }

    // MARK: 进度持久化

    private func persistCurrentPosition() {
        guard didBeginPlayback, !currentKey.isEmpty else { return }
        if didReachEnd {
            RemoteVideoPlaybackStore.savePosition(0, for: currentKey)
            lastPersistedSeconds = 0
            return
        }
        var value = max(0, currentTime)
        if duration > 0 {
            if value >= duration - 1.5 {
                value = 0
            } else {
                value = min(value, duration)
            }
        }
        if !value.isFinite {
            value = 0
        }
        RemoteVideoPlaybackStore.savePosition(value, for: currentKey)
        lastPersistedSeconds = value
    }

    // MARK: 截图

    func captureFrame() -> UIImage? {
        guard isReady, let output = videoOutput, currentPlayerItem != nil else {
            showToast("画面尚未准备好，暂时无法截图")
            return nil
        }
        let time = player.currentTime()
        guard let pixelBuffer = output.copyPixelBuffer(forItemTime: time, itemTimeForDisplay: nil)
        else {
            showToast("截图失败：当前帧暂不可用，请稍后再试")
            return nil
        }
        let ciImage = CIImage(cvPixelBuffer: pixelBuffer)
            .transformed(by: videoPreferredTransform)
        let extent = ciImage.extent.integral
        guard !extent.isInfinite, extent.width > 0, extent.height > 0 else {
            showToast("截图失败：画面尺寸无效")
            return nil
        }
        let context = CIContext(options: nil)
        guard let cgImage = context.createCGImage(ciImage, from: extent) else {
            showToast("截图失败：无法生成图片")
            return nil
        }
        return UIImage(cgImage: cgImage)
    }

    func saveScreenshot(_ image: UIImage) {
        saveImageToPhotos(image)
    }

    func setScreenshotAsCover(_ image: UIImage) {
        guard let item = currentItem else {
            showToast("找不到当前视频，无法更换封面")
            return
        }
        showToast("正在更新封面…")
        Task { @MainActor [weak self] in
            let result = await RemoteVideoCoverUploader.apply(image: image, for: item)
            guard let self else { return }
            switch result {
            case .success:
                self.showToast("封面已更新并上传")
            case .failure(let failure):
                self.showToast("封面已保存到本机；云端上传失败：\(failure.message)", duration: 3.6)
            }
        }
    }

    private func saveImageToPhotos(_ image: UIImage) {
        // 没有配置权限说明时直接调用 Photos 会被系统终止；这里先做保护并给出错误提示。
        guard let usage = Bundle.main.object(
            forInfoDictionaryKey: "NSPhotoLibraryAddUsageDescription"
        ) as? String,
            !usage.isEmpty
        else {
            showToast("无法保存截图：应用尚未配置相册写入权限说明")
            return
        }

        switch PHPhotoLibrary.authorizationStatus(for: .addOnly) {
        case .authorized, .limited:
            performPhotoSave(image)
        case .notDetermined:
            PHPhotoLibrary.requestAuthorization(for: .addOnly) { [weak self] status in
                DispatchQueue.main.async {
                    guard let self else { return }
                    if status == .authorized || status == .limited {
                        self.performPhotoSave(image)
                    } else {
                        self.showToast("无法保存截图：未获得相册写入权限")
                    }
                }
            }
        case .denied, .restricted:
            showToast("无法保存截图：未获得相册写入权限")
        @unknown default:
            showToast("无法保存截图：相册权限状态未知")
        }
    }

    private func performPhotoSave(_ image: UIImage) {
        PHPhotoLibrary.shared().performChanges({
            PHAssetChangeRequest.creationRequestForAsset(from: image)
        }) { [weak self] success, error in
            DispatchQueue.main.async {
                guard let self else { return }
                if success {
                    self.showToast("截图已保存到相册")
                } else {
                    self.showToast("保存截图失败：\(error?.localizedDescription ?? "未知错误")")
                }
            }
        }
    }

    // MARK: 轻提示

    func showToast(_ message: String, duration: TimeInterval = 2.4) {
        toastSerial += 1
        let serial = toastSerial
        toastText = message
        DispatchQueue.main.asyncAfter(deadline: .now() + duration) { [weak self] in
            guard let self, self.toastSerial == serial else { return }
            self.toastText = nil
        }
    }

    deinit {
        if let timeObserver {
            player.removeTimeObserver(timeObserver)
        }
        timeControlCancellable?.cancel()
        if let backgroundObserver {
            NotificationCenter.default.removeObserver(backgroundObserver)
        }
        itemCancellables.forEach { $0.cancel() }
        itemNotificationTokens.forEach { NotificationCenter.default.removeObserver($0) }
        player.pause()
        player.replaceCurrentItem(with: nil)
    }
}

// MARK: - 原生播放页

private struct RemoteVideoNetworkSpeedHUD: View {
    @ObservedObject var monitor: RemoteVideoNetworkSpeedMonitor

    private let color = Color(red: 1.0, green: 0.30, blue: 0.04)

    var body: some View {
        Text(monitor.text)
            .font(.custom("TimesNewRomanPS-BoldMT", size: 16))
            .foregroundStyle(color)
            .lineLimit(1)
            .fixedSize()
            .padding(.horizontal, 12)
            .frame(height: 26)
            .background(Color.black.opacity(0.38), in: Capsule())
            .overlay(Capsule().stroke(color.opacity(0.30), lineWidth: 1))
            .shadow(color: Color.black.opacity(0.35), radius: 3, y: 1)
            .allowsHitTesting(false)
            .accessibilityElement(children: .ignore)
            .accessibilityLabel("实时网速 \(monitor.text)")
            .accessibilityIdentifier("videoNetworkSpeed")
    }
}

struct RemoteVideoPlayerScreen: View {
    let request: RemoteVideoPlaybackRequest
    @Environment(\.dismiss) private var dismiss
    @Environment(\.scenePhase) private var scenePhase
    @StateObject private var controller: RemoteVideoPlayerController
    @StateObject private var speedMonitor = RemoteVideoNetworkSpeedMonitor()

    @State private var aspectMode: RemoteVideoAspectMode = .fit
    @State private var controlsVisible = true
    @State private var isLocked = false
    @State private var isLandscapeLocked = false
    @State private var showEpisodeSheet = false
    @State private var hideSerial = 0
    @State private var scrubPreview: Double?
    @State private var isScrubbing = false
    @State private var capturedScreenshot: UIImage?
    @State private var showScreenshotDialog = false

    init(request: RemoteVideoPlaybackRequest) {
        self.request = request
        _controller = StateObject(wrappedValue: RemoteVideoPlayerController(request: request))
    }

    var body: some View {
        ZStack {
            Color.black.ignoresSafeArea()

            if controller.loadingPhase == .ready {
                playerContent
            } else {
                loadingPage
            }

            if let error = controller.errorText {
                playbackErrorOverlay(error)
            }
        }
        .background(Color.black.ignoresSafeArea())
        .overlay(alignment: .top) {
            if controller.errorText == nil {
                RemoteVideoNetworkSpeedHUD(monitor: speedMonitor)
                    .padding(.top, 4)
            }
        }
        .statusBar(hidden: true)
        .persistentSystemOverlays(.hidden)
        .preferredColorScheme(.dark)
        .onAppear {
            controller.start()
            speedMonitor.start()
        }
        .onDisappear {
            hideSerial += 1
            speedMonitor.stop()
            controller.stop()
            resetOrientationForExit()
        }
        .onChange(of: controller.isPlaying) { playing in
            if playing {
                if controlsVisible, !isLocked, !showEpisodeSheet {
                    scheduleAutoHide()
                }
            } else {
                hideSerial += 1
            }
        }
        .onChange(of: controller.loadingPhase) { phase in
            if phase == .ready {
                if !isLocked {
                    controlsVisible = true
                    scheduleAutoHide()
                }
            } else {
                hideSerial += 1
            }
        }
        .onChange(of: scenePhase) { phase in
            if phase != .active {
                controller.persistNow()
            }
        }
        .sheet(
            isPresented: $showEpisodeSheet,
            onDismiss: {
                if !isLocked {
                    showControls()
                }
            }
        ) {
            RemoteVideoEpisodeSheet(
                items: request.items,
                currentIndex: controller.currentIndex,
                onSelect: selectEpisode
            )
        }
        .confirmationDialog(
            "当前画面",
            isPresented: $showScreenshotDialog,
            titleVisibility: .visible
        ) {
            Button("保存到相册") {
                if let image = capturedScreenshot {
                    controller.saveScreenshot(image)
                }
                capturedScreenshot = nil
            }
            Button("设为封面") {
                if let image = capturedScreenshot {
                    controller.setScreenshotAsCover(image)
                }
                capturedScreenshot = nil
            }
            Button("取消", role: .cancel) {
                capturedScreenshot = nil
            }
        } message: {
            Text("可以保存到相册，或直接替换为这个视频的封面。")
        }
        .onChange(of: showScreenshotDialog) { presented in
            if !presented {
                capturedScreenshot = nil
            }
        }
        .accessibilityIdentifier("videoPlayerPage")
    }

    // MARK: 播放器与加载页

    private var playerContent: some View {
        ZStack {
            GeometryReader { geometry in
                videoSurface(size: geometry.size)
            }
            .ignoresSafeArea()

            if !isLocked, controller.errorText == nil {
                RemoteVideoGestureOverlay(
                    isEnabled: true,
                    onSingleTap: handleSingleTap,
                    onDoubleTapLeft: { handleDoubleTap(left: true) },
                    onDoubleTapRight: { handleDoubleTap(left: false) },
                    onLongPressBegan: handleLongPressBegan,
                    onLongPressEnded: handleLongPressEnded
                )
                .frame(maxWidth: .infinity, maxHeight: .infinity)
                .ignoresSafeArea()
            }

            if controlsVisible, !isLocked, controller.errorText == nil {
                controlGradients
            }

            loadingOverlay
            fastForwardHUD
            controlsOverlay
            lockButtonOverlay
            toastOverlay
        }
    }

    private var loadingPage: some View {
        ZStack {
            Color.black.ignoresSafeArea()
            VStack(spacing: 0) {
                ZStack {
                    HStack(spacing: 0) {
                        Button(action: closePlayer) {
                            circleIcon("chevron.left")
                        }
                        .buttonStyle(.plain)
                        .accessibilityLabel("返回")
                        .accessibilityIdentifier("videoLoadingBackButton")
                        Spacer(minLength: 0)
                    }
                    Text(controller.currentTitle)
                        .font(.system(size: 15, weight: .semibold))
                        .foregroundStyle(.white)
                        .lineLimit(1)
                        .truncationMode(.tail)
                        .padding(.horizontal, 62)
                }
                .padding(.horizontal, 14)
                .padding(.top, 36)

                Spacer(minLength: 0)
                loadingStageView
                Spacer(minLength: 0)
            }
        }
        .accessibilityIdentifier("videoLoadingPage")
    }

    @ViewBuilder
    private var loadingStageView: some View {
        switch controller.loadingPhase {
        case .connecting:
            VStack(spacing: 14) {
                ProgressView()
                    .progressViewStyle(.circular)
                    .tint(.white)
                Text("正在连接数据源…")
                    .font(.system(size: 15, weight: .semibold))
                    .foregroundStyle(.white)
                Text("正在定位可播放的数据源")
                    .font(.system(size: 12))
                    .foregroundStyle(.white.opacity(0.55))
                Text("轻触返回可取消播放")
                    .font(.system(size: 11))
                    .foregroundStyle(.white.opacity(0.32))
                    .padding(.top, 4)
            }
        case .connected:
            VStack(spacing: 14) {
                ZStack {
                    Circle()
                        .stroke(Color.white.opacity(0.35), lineWidth: 1.5)
                        .frame(width: 42, height: 42)
                    Image(systemName: "checkmark")
                        .font(.system(size: 17, weight: .bold))
                        .foregroundStyle(WenmanPalette.green)
                }
                Text("已成功连接数据源")
                    .font(.system(size: 15, weight: .semibold))
                    .foregroundStyle(.white)
                Text("数据源已就绪，即将开始加载")
                    .font(.system(size: 12))
                    .foregroundStyle(.white.opacity(0.55))
                Text("轻触返回可取消播放")
                    .font(.system(size: 11))
                    .foregroundStyle(.white.opacity(0.32))
                    .padding(.top, 4)
            }
        case .loading:
            VStack(spacing: 14) {
                ProgressView()
                    .progressViewStyle(.circular)
                    .tint(.white)
                if let progress = controller.loadingProgress ?? speedMonitor.bufferProgress {
                    ProgressView(value: min(max(progress, 0), 1))
                        .progressViewStyle(.linear)
                        .tint(WenmanPalette.green)
                        .frame(width: 180)
                } else {
                    ProgressView()
                        .progressViewStyle(.linear)
                        .tint(WenmanPalette.green)
                        .frame(width: 180)
                }
                Text("正在加载播放数据…")
                    .font(.system(size: 15, weight: .semibold))
                    .foregroundStyle(.white)
                Text(loadingSubtitle)
                    .font(.system(size: 12))
                    .foregroundStyle(.white.opacity(0.55))
                if controller.loadingProgress == nil, let buffer = speedMonitor.bufferText {
                    Text(buffer)
                        .font(.system(size: 11))
                        .foregroundStyle(.white.opacity(0.42))
                        .lineLimit(1)
                        .minimumScaleFactor(0.8)
                        .accessibilityIdentifier("videoBufferText")
                }
            }
        case .ready:
            EmptyView()
        }
    }

    private var loadingSubtitle: String {
        if let progress = controller.loadingProgress {
            let percent = min(100, max(0, Int((progress * 100).rounded())))
            return "已加载 \(percent)% · 正在准备画面…"
        }
        return "正在准备画面…"
    }

    // MARK: 视频画面

    @ViewBuilder
    private func videoSurface(size: CGSize) -> some View {
        let fitted = Self.fitted16x9(in: size)
        ZStack {
            Color.black
            if aspectMode == .ratio16x9 {
                RemoteVideoPlayerLayerView(
                    player: controller.player,
                    videoGravity: .resizeAspect
                )
                .frame(width: fitted.width, height: fitted.height)
            } else {
                RemoteVideoPlayerLayerView(
                    player: controller.player,
                    videoGravity: aspectMode.gravity
                )
                .frame(width: size.width, height: size.height)
            }
        }
        .frame(width: size.width, height: size.height)
    }

    private static func fitted16x9(in size: CGSize) -> CGSize {
        let ratio: CGFloat = 16.0 / 9.0
        guard size.width > 0, size.height > 0 else { return .zero }
        if size.width / size.height > ratio {
            return CGSize(width: size.height * ratio, height: size.height)
        }
        return CGSize(width: size.width, height: size.width / ratio)
    }

    private var controlGradients: some View {
        VStack(spacing: 0) {
            LinearGradient(
                colors: [Color.black.opacity(0.72), Color.black.opacity(0.0)],
                startPoint: .top,
                endPoint: .bottom
            )
            .frame(height: 150)
            Spacer(minLength: 0)
            LinearGradient(
                colors: [Color.black.opacity(0.0), Color.black.opacity(0.82)],
                startPoint: .top,
                endPoint: .bottom
            )
            .frame(height: 230)
        }
        .ignoresSafeArea()
        .allowsHitTesting(false)
    }

    // MARK: 加载 / 缓冲 / 快进提示

    @ViewBuilder
    private var loadingOverlay: some View {
        if controller.isOpening || controller.isBuffering {
            VStack(spacing: 8) {
                ProgressView()
                    .tint(.white)
                if controller.isOpening {
                    Text("正在打开视频…")
                        .font(.footnote)
                        .foregroundStyle(.white.opacity(0.85))
                }
            }
            .padding(.horizontal, 20)
            .padding(.vertical, 14)
            .background(
                Color.black.opacity(0.5),
                in: RoundedRectangle(cornerRadius: 14, style: .continuous)
            )
            .allowsHitTesting(false)
        }
    }

    @ViewBuilder
    private var fastForwardHUD: some View {
        if controller.isFastForwarding {
            VStack {
                Text("2.0x 快进中")
                    .font(.caption.bold())
                    .foregroundStyle(.white)
                    .padding(.horizontal, 14)
                    .padding(.vertical, 7)
                    .background(Color.black.opacity(0.6), in: Capsule())
                    .overlay(Capsule().stroke(Color.white.opacity(0.14), lineWidth: 1))
                Spacer()
            }
            .padding(.top, 96)
            .allowsHitTesting(false)
        }
    }

    @ViewBuilder
    private var toastOverlay: some View {
        if let toast = controller.toastText {
            VStack {
                Text(toast)
                    .font(.footnote.bold())
                    .foregroundStyle(.white)
                    .multilineTextAlignment(.center)
                    .padding(.horizontal, 14)
                    .padding(.vertical, 9)
                    .background(Color.black.opacity(0.72), in: Capsule())
                    .overlay(Capsule().stroke(Color.white.opacity(0.12), lineWidth: 1))
                Spacer()
            }
            .padding(.top, 60)
            .padding(.horizontal, 24)
            .allowsHitTesting(false)
        }
    }

    // MARK: 控制层

    @ViewBuilder
    private var controlsOverlay: some View {
        if controlsVisible, !isLocked, controller.errorText == nil {
            VStack(spacing: 0) {
                topBar
                Spacer(minLength: 0)
                bottomBar
            }
            .padding(.horizontal, 14)
            .padding(.top, 36)
            .padding(.bottom, 10)
        }
    }

    private var topBar: some View {
        HStack(spacing: 8) {
            Button(action: closePlayer) {
                circleIcon("chevron.left")
            }
            .buttonStyle(.plain)
            .accessibilityLabel("返回")
            .accessibilityIdentifier("videoPlayerCloseButton")

            Text(controller.currentTitle)
                .font(.footnote.bold())
                .foregroundStyle(.white)
                .lineLimit(1)
                .truncationMode(.middle)
                .frame(maxWidth: .infinity, alignment: .leading)

            Button(action: cycleAspectMode) {
                HStack(spacing: 4) {
                    Image(systemName: "aspectratio")
                        .font(.system(size: 12, weight: .semibold))
                    Text(aspectMode.title)
                        .font(.caption2.bold())
                        .lineLimit(1)
                }
                .foregroundStyle(.white)
                .padding(.horizontal, 10)
                .frame(height: 34)
                .background(Color.black.opacity(0.48), in: Capsule())
                .overlay(Capsule().stroke(Color.white.opacity(0.18), lineWidth: 1))
            }
            .buttonStyle(.plain)
            .accessibilityLabel("画面比例：\(aspectMode.title)（点按切换）")
            .accessibilityIdentifier("videoPlayerAspectButton")

            Button(action: takeScreenshot) {
                circleIcon("camera")
            }
            .buttonStyle(.plain)
            .accessibilityLabel("截图 / 更换封面")
            .accessibilityIdentifier("videoPlayerScreenshotButton")

            Button(action: toggleOrientation) {
                circleIcon(isLandscapeLocked ? "rectangle.landscape" : "rectangle.portrait")
            }
            .buttonStyle(.plain)
            .accessibilityLabel("自动旋转（点按切换横屏锁定）")
            .accessibilityIdentifier("videoPlayerRotateButton")
        }
    }

    private var bottomBar: some View {
        VStack(spacing: 12) {
            VStack(spacing: 2) {
                HStack(spacing: 8) {
                    Text(RemoteVideoFormat.clock(scrubPreview ?? controller.currentTime))
                    Spacer(minLength: 0)
                    Text(RemoteVideoFormat.clock(controller.duration))
                }
                .font(.caption.monospacedDigit())
                .foregroundStyle(.white.opacity(0.86))

                RemoteVideoScrubber(
                    currentTime: controller.currentTime,
                    duration: controller.duration,
                    isDragging: $isScrubbing,
                    previewSeconds: $scrubPreview,
                    onSeek: handleScrubEnd
                )
                .disabled(!controller.isReady || controller.duration <= 0)
            }

            HStack(spacing: 22) {
                Spacer(minLength: 0)
                speedButton
                playButton
                episodeButton
                Spacer(minLength: 0)
            }
        }
    }

    private var playButton: some View {
        Button {
            controller.togglePlay()
            bumpControls()
        } label: {
            Image(systemName: controller.wantsToPlay ? "pause.fill" : "play.fill")
                .font(.system(size: 25, weight: .bold))
                .foregroundStyle(.black)
                .frame(width: 64, height: 64)
                .background(Color.white, in: Circle())
                .shadow(color: Color.black.opacity(0.35), radius: 8, y: 3)
        }
        .buttonStyle(.plain)
        .disabled(!controller.isReady)
        .opacity(controller.isReady ? 1 : 0.55)
        .accessibilityLabel(controller.wantsToPlay ? "暂停" : "播放")
        .accessibilityIdentifier("videoPlayerPlayButton")
    }

    private var speedButton: some View {
        Button {
            controller.cyclePlaybackRate()
            bumpControls()
        } label: {
            Text(controller.playbackRateLabel)
                .font(.caption.bold().monospacedDigit())
                .foregroundStyle(.white)
                .padding(.horizontal, 14)
                .frame(height: 34)
                .background(Color.white.opacity(0.18), in: Capsule())
                .overlay(Capsule().stroke(Color.white.opacity(0.22), lineWidth: 1))
        }
        .buttonStyle(.plain)
        .accessibilityLabel("倍速 \(controller.playbackRateLabel)（点按切换）")
        .accessibilityIdentifier("videoPlayerSpeedButton")
    }

    private var episodeButton: some View {
        Button(action: openEpisodeSheet) {
            Image(systemName: "list.bullet")
                .font(.system(size: 15, weight: .semibold))
                .foregroundStyle(.white)
                .frame(width: 40, height: 40)
                .background(Color.white.opacity(0.14), in: Circle())
                .overlay(Circle().stroke(Color.white.opacity(0.22), lineWidth: 1))
        }
        .buttonStyle(.plain)
        .accessibilityLabel("选集")
        .accessibilityIdentifier("videoPlayerEpisodeButton")
    }

    private func circleIcon(_ systemName: String) -> some View {
        Image(systemName: systemName)
            .font(.system(size: 15, weight: .semibold))
            .foregroundStyle(.white)
            .frame(width: 44, height: 44)
            .background(Color.black.opacity(0.48), in: Circle())
            .overlay(Circle().stroke(Color.white.opacity(0.18), lineWidth: 1))
    }

    // MARK: 锁定按钮

    @ViewBuilder
    private var lockButtonOverlay: some View {
        if isLocked || (controlsVisible && controller.errorText == nil) {
            VStack(spacing: 0) {
                Spacer(minLength: 0)
                HStack(spacing: 0) {
                    Button(action: toggleLock) {
                        Image(systemName: isLocked ? "lock.fill" : "lock.open.fill")
                            .font(.system(size: 15, weight: .bold))
                            .foregroundStyle(.white)
                            .frame(width: 44, height: 44)
                            .background(Color.black.opacity(0.5), in: Circle())
                            .overlay(Circle().stroke(Color.white.opacity(0.2), lineWidth: 1))
                    }
                    .buttonStyle(.plain)
                    .accessibilityLabel(isLocked ? "解锁" : "锁定")
                    .accessibilityIdentifier("videoPlayerLockButton")
                    Spacer(minLength: 0)
                }
                Spacer(minLength: 0)
            }
            .padding(.leading, 14)
        }
    }

    // MARK: 错误面板

    private func playbackErrorOverlay(_ error: String) -> some View {
        ZStack {
            Color.black.opacity(0.88).ignoresSafeArea()
            VStack(spacing: 14) {
                Image(systemName: "exclamationmark.triangle.fill")
                    .font(.system(size: 30, weight: .semibold))
                    .foregroundStyle(.orange)
                Text("无法播放视频")
                    .font(.headline)
                    .foregroundStyle(.white)
                Text(error)
                    .font(.footnote)
                    .foregroundStyle(.secondary)
                    .multilineTextAlignment(.center)
                    .fixedSize(horizontal: false, vertical: true)
                    .accessibilityIdentifier("videoPlayerErrorLabel")
                HStack(spacing: 12) {
                    Button {
                        controller.retry()
                        scrubPreview = nil
                        isScrubbing = false
                        showControls()
                    } label: {
                        Text("重试")
                            .font(.footnote.bold())
                            .foregroundStyle(.black)
                            .padding(.horizontal, 24)
                            .frame(height: 40)
                            .background(WenmanPalette.green, in: Capsule())
                    }
                    .buttonStyle(.plain)
                    .accessibilityIdentifier("videoPlayerErrorRetryButton")

                    Button(action: closePlayer) {
                        Text("返回")
                            .font(.footnote.bold())
                            .foregroundStyle(.white)
                            .padding(.horizontal, 24)
                            .frame(height: 40)
                            .background(Color.white.opacity(0.14), in: Capsule())
                    }
                    .buttonStyle(.plain)
                    .accessibilityIdentifier("videoPlayerErrorBackButton")
                }
            }
            .padding(24)
            .frame(maxWidth: 320)
            .background(
                .ultraThinMaterial,
                in: RoundedRectangle(cornerRadius: 18, style: .continuous)
            )
        }
    }

    // MARK: 交互

    private func handleSingleTap() {
        guard !isLocked else { return }
        if controlsVisible {
            hideControls()
        } else {
            showControls()
        }
    }

    private func showControls() {
        if !controlsVisible {
            withAnimation(.easeInOut(duration: 0.18)) {
                controlsVisible = true
            }
        }
        scheduleAutoHide()
    }

    private func hideControls() {
        hideSerial += 1
        withAnimation(.easeInOut(duration: 0.18)) {
            controlsVisible = false
        }
    }

    private func bumpControls() {
        guard !isLocked else { return }
        if !controlsVisible {
            withAnimation(.easeInOut(duration: 0.18)) {
                controlsVisible = true
            }
        }
        scheduleAutoHide()
    }

    /// 控制层约 3.8 秒后自动隐藏（只在播放中；暂停/缓冲/选集时保持显示）。
    private func scheduleAutoHide() {
        hideSerial += 1
        let serial = hideSerial
        DispatchQueue.main.asyncAfter(deadline: .now() + 3.8) {
            guard serial == self.hideSerial,
                !self.isLocked,
                !self.showEpisodeSheet,
                self.controller.isPlaying,
                self.controller.errorText == nil
            else { return }
            withAnimation(.easeInOut(duration: 0.2)) {
                self.controlsVisible = false
            }
        }
    }

    private func toggleLock() {
        if isLocked {
            isLocked = false
            controlsVisible = true
            scheduleAutoHide()
        } else {
            controller.endFastForward()
            hideSerial += 1
            withAnimation(.easeInOut(duration: 0.18)) {
                isLocked = true
                controlsVisible = false
            }
        }
    }

    private func handleDoubleTap(left: Bool) {
        guard !isLocked else { return }
        if controller.isReady {
            controller.seekRelative(by: left ? -10.0 : 10.0)
            controller.showToast(left ? "快退 10 秒" : "快进 10 秒")
        } else {
            controller.showToast("视频尚未准备好")
        }
        bumpControls()
    }

    private func handleLongPressBegan() {
        guard !isLocked else { return }
        controller.beginFastForward()
        if controller.isFastForwarding {
            bumpControls()
        }
    }

    private func handleLongPressEnded() {
        controller.endFastForward()
        bumpControls()
    }

    private func handleScrubEnd(_ target: Double) {
        controller.seek(to: target)
        scrubPreview = nil
        isScrubbing = false
        bumpControls()
    }

    private func cycleAspectMode() {
        aspectMode = aspectMode.next
        bumpControls()
    }

    private func takeScreenshot() {
        if let image = controller.captureFrame() {
            capturedScreenshot = image
            showScreenshotDialog = true
        }
        bumpControls()
    }

    private func openEpisodeSheet() {
        hideSerial += 1
        controlsVisible = true
        showEpisodeSheet = true
    }

    private func selectEpisode(_ index: Int) {
        guard index != controller.currentIndex else { return }
        scrubPreview = nil
        isScrubbing = false
        controller.switchTo(index: index)
        controlsVisible = true
        scheduleAutoHide()
    }

    private func closePlayer() {
        hideSerial += 1
        controller.stop()
        resetOrientationForExit()
        dismiss()
    }

    // MARK: 横竖屏

    private func toggleOrientation() {
        setLandscapeLock(!isLandscapeLocked)
    }

    private func activeWindowScene() -> UIWindowScene? {
        let scenes = UIApplication.shared.connectedScenes.compactMap { $0 as? UIWindowScene }
        return scenes.first(where: { $0.activationState == .foregroundActive }) ?? scenes.first
    }

    /// 在“竖屏/横屏锁定”之间切换，并更新按钮图标。失败时恢复状态并提示。
    private func setLandscapeLock(_ locked: Bool) {
        guard let scene = activeWindowScene() else {
            controller.showToast("无法切换屏幕方向：没有可用窗口")
            return
        }
        let previous = isLandscapeLocked
        let mask: UIInterfaceOrientationMask = locked ? .landscape : .portrait
        isLandscapeLocked = locked
        scene.requestGeometryUpdate(.iOS(interfaceOrientations: mask)) { error in
            DispatchQueue.main.async {
                if self.isLandscapeLocked == locked {
                    self.isLandscapeLocked = previous
                }
                self.controller.showToast(
                    "切换屏幕方向失败：\(error.localizedDescription)"
                )
            }
        }
        bumpControls()
    }

    private func resetOrientationForExit() {
        guard isLandscapeLocked else { return }
        isLandscapeLocked = false
        guard let scene = activeWindowScene() else { return }
        scene.requestGeometryUpdate(.iOS(interfaceOrientations: .portrait)) { _ in }
    }
}

private enum RemoteVideoAspectMode: CaseIterable {
    case fit
    case fill
    case stretch
    case ratio16x9

    var title: String {
        switch self {
        case .fit:
            return "适应"
        case .fill:
            return "铺满"
        case .stretch:
            return "拉伸"
        case .ratio16x9:
            return "16:9"
        }
    }

    var gravity: AVLayerVideoGravity {
        switch self {
        case .fit:
            return .resizeAspect
        case .fill:
            return .resizeAspectFill
        case .stretch:
            return .resize
        case .ratio16x9:
            return .resizeAspect
        }
    }

    var next: RemoteVideoAspectMode {
        let all = Self.allCases
        guard let index = all.firstIndex(of: self) else { return .fit }
        return all[(index + 1) % all.count]
    }
}

// MARK: - 自绘进度条

private struct RemoteVideoScrubber: View {
    let currentTime: Double
    let duration: Double
    @Binding var isDragging: Bool
    @Binding var previewSeconds: Double?
    let onSeek: (Double) -> Void

    var body: some View {
        GeometryReader { geometry in
            let width = max(geometry.size.width, 1)
            let fraction = progressFraction
            ZStack(alignment: .leading) {
                Capsule()
                    .fill(Color.white.opacity(0.24))
                    .frame(height: 4)
                Capsule()
                    .fill(Color.white)
                    .frame(width: max(2, width * fraction), height: 4)
                Circle()
                    .fill(Color.white)
                    .frame(width: 16, height: 16)
                    .shadow(color: Color.black.opacity(0.35), radius: 2, y: 1)
                    .position(
                        x: min(max(width * fraction, 8), max(width - 8, 8)),
                        y: geometry.size.height / 2
                    )
            }
            .contentShape(Rectangle())
            .gesture(
                DragGesture(minimumDistance: 0)
                    .onChanged { value in
                        guard duration > 0 else { return }
                        let fraction = min(max(value.location.x / width, 0), 1)
                        isDragging = true
                        previewSeconds = Double(fraction) * duration
                    }
                    .onEnded { value in
                        guard duration > 0 else {
                            isDragging = false
                            previewSeconds = nil
                            return
                        }
                        let fraction = min(max(value.location.x / width, 0), 1)
                        let target = Double(fraction) * duration
                        isDragging = false
                        previewSeconds = target
                        onSeek(target)
                    }
            )
        }
        .frame(height: 28)
        .accessibilityElement(children: .ignore)
        .accessibilityLabel("播放进度")
        .accessibilityValue(
            "\(RemoteVideoFormat.clock(previewSeconds ?? currentTime)) / \(RemoteVideoFormat.clock(duration))"
        )
    }

    private var progressFraction: CGFloat {
        let fraction: Double
        if isDragging, let previewSeconds, duration > 0 {
            fraction = previewSeconds / duration
        } else if duration > 0 {
            fraction = currentTime / duration
        } else {
            fraction = 0
        }
        return CGFloat(min(max(fraction, 0), 1))
    }
}

// MARK: - 选集

private struct RemoteVideoEpisodeSheet: View {
    let items: [RemoteVideoItem]
    let currentIndex: Int
    let onSelect: (Int) -> Void
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        ZStack {
            Color.black.ignoresSafeArea()
            VStack(spacing: 0) {
                HStack(alignment: .center, spacing: 12) {
                    Text("选集 · 共 \(items.count) 集")
                        .font(.headline)
                        .foregroundStyle(.white)
                    Spacer(minLength: 0)
                    Button {
                        dismiss()
                    } label: {
                        Image(systemName: "xmark")
                            .font(.system(size: 13, weight: .bold))
                            .foregroundStyle(.white)
                            .frame(width: 32, height: 32)
                            .background(Color.white.opacity(0.12), in: Circle())
                    }
                    .buttonStyle(.plain)
                    .accessibilityLabel("关闭")
                }
                .padding(.horizontal, 18)
                .padding(.top, 16)
                .padding(.bottom, 10)

                ScrollView {
                    LazyVStack(spacing: 8) {
                        ForEach(items.indices, id: \.self) { index in
                            episodeRow(index: index)
                        }
                    }
                    .padding(.horizontal, 14)
                    .padding(.bottom, 24)
                }
            }
        }
        .preferredColorScheme(.dark)
        .presentationDetents([.medium, .large])
        .presentationDragIndicator(.visible)
    }

    private func episodeRow(index: Int) -> some View {
        let item = items[index]
        let isCurrent = index == currentIndex
        let playable = item.isPlayable
        return Button {
            guard playable else { return }
            onSelect(index)
            dismiss()
        } label: {
            HStack(spacing: 12) {
                Text(isCurrent ? "▶" : "\(index + 1)")
                    .font(.system(size: isCurrent ? 13 : 12, weight: .bold).monospacedDigit())
                    .foregroundStyle(
                        isCurrent ? WenmanPalette.green : Color.white.opacity(0.55)
                    )
                    .frame(width: 26)

                VStack(alignment: .leading, spacing: 3) {
                    Text(item.title)
                        .font(.footnote.weight(isCurrent ? .bold : .regular))
                        .foregroundStyle(playable ? Color.white : Color.white.opacity(0.45))
                        .lineLimit(2)
                        .multilineTextAlignment(.leading)
                    Text(episodeMeta(item))
                        .font(.caption2)
                        .foregroundStyle(
                            playable ? Color.white.opacity(0.55) : Color.orange.opacity(0.85)
                        )
                        .lineLimit(1)
                }

                Spacer(minLength: 0)

                if isCurrent {
                    Image(systemName: "waveform")
                        .font(.caption)
                        .foregroundStyle(WenmanPalette.green)
                }
            }
            .padding(.horizontal, 12)
            .padding(.vertical, 10)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(
                isCurrent ? WenmanPalette.green.opacity(0.16) : Color.white.opacity(0.05),
                in: RoundedRectangle(cornerRadius: 12, style: .continuous)
            )
            .overlay(
                RoundedRectangle(cornerRadius: 12, style: .continuous)
                    .stroke(
                        isCurrent ? WenmanPalette.green.opacity(0.5) : Color.clear,
                        lineWidth: 1
                    )
            )
        }
        .buttonStyle(.plain)
        .disabled(!playable)
        .accessibilityLabel(
            "\(isCurrent ? "当前，" : "")\(item.title)，\(episodeMeta(item))"
        )
    }

    private func episodeMeta(_ item: RemoteVideoItem) -> String {
        var parts: [String] = []
        if let duration = item.durationSecs, duration.isFinite, duration > 0 {
            parts.append(RemoteVideoFormat.durationLabel(duration))
        }
        parts.append(item.resolutionLabel)
        parts.append(item.sizeLabel)
        if !item.isPlayable {
            parts.append("缺片，无法播放")
        } else {
            parts.append("共 \(item.expectedPartCount) 片")
        }
        return parts.joined(separator: " · ")
    }
}

// MARK: - 全屏播放画面（自定义 AVPlayerLayer 视图）

private struct RemoteVideoPlayerLayerView: UIViewRepresentable {
    let player: AVPlayer
    let videoGravity: AVLayerVideoGravity

    func makeUIView(context: Context) -> RemoteVideoPlayerCanvasView {
        let view = RemoteVideoPlayerCanvasView()
        view.backgroundColor = .black
        view.isUserInteractionEnabled = false
        view.playerLayer.player = player
        view.playerLayer.videoGravity = videoGravity
        return view
    }

    func updateUIView(_ uiView: RemoteVideoPlayerCanvasView, context: Context) {
        if uiView.playerLayer.player !== player {
            uiView.playerLayer.player = player
        }
        if uiView.playerLayer.videoGravity != videoGravity {
            uiView.playerLayer.videoGravity = videoGravity
        }
    }
}

private final class RemoteVideoPlayerCanvasView: UIView {
    override class var layerClass: AnyClass {
        AVPlayerLayer.self
    }

    var playerLayer: AVPlayerLayer {
        layer as! AVPlayerLayer
    }
}

// MARK: - 播放器手势层（单击/双击/长按）

private struct RemoteVideoGestureOverlay: UIViewRepresentable {
    let isEnabled: Bool
    let onSingleTap: () -> Void
    let onDoubleTapLeft: () -> Void
    let onDoubleTapRight: () -> Void
    let onLongPressBegan: () -> Void
    let onLongPressEnded: () -> Void

    func makeCoordinator() -> Coordinator {
        Coordinator(self)
    }

    func makeUIView(context: Context) -> UIView {
        let view = UIView()
        view.backgroundColor = .clear
        view.isOpaque = false
        view.isMultipleTouchEnabled = false

        let single = UITapGestureRecognizer(
            target: context.coordinator,
            action: #selector(Coordinator.handleSingleTap(_:))
        )
        let double = UITapGestureRecognizer(
            target: context.coordinator,
            action: #selector(Coordinator.handleDoubleTap(_:))
        )
        double.numberOfTapsRequired = 2
        single.require(toFail: double)

        let longPress = UILongPressGestureRecognizer(
            target: context.coordinator,
            action: #selector(Coordinator.handleLongPress(_:))
        )
        longPress.minimumPressDuration = 0.4
        longPress.allowableMovement = 24

        view.addGestureRecognizer(single)
        view.addGestureRecognizer(double)
        view.addGestureRecognizer(longPress)
        return view
    }

    func updateUIView(_ uiView: UIView, context: Context) {
        context.coordinator.parent = self
        uiView.gestureRecognizers?.forEach { $0.isEnabled = isEnabled }
    }

    final class Coordinator: NSObject {
        var parent: RemoteVideoGestureOverlay

        init(_ parent: RemoteVideoGestureOverlay) {
            self.parent = parent
        }

        @objc func handleSingleTap(_ recognizer: UITapGestureRecognizer) {
            guard recognizer.state == .ended else { return }
            parent.onSingleTap()
        }

        @objc func handleDoubleTap(_ recognizer: UITapGestureRecognizer) {
            guard recognizer.state == .ended else { return }
            let location = recognizer.location(in: recognizer.view)
            let width = recognizer.view?.bounds.width ?? 0
            if location.x < width / 2 {
                parent.onDoubleTapLeft()
            } else {
                parent.onDoubleTapRight()
            }
        }

        @objc func handleLongPress(_ recognizer: UILongPressGestureRecognizer) {
            switch recognizer.state {
            case .began:
                parent.onLongPressBegan()
            case .ended, .cancelled, .failed:
                parent.onLongPressEnded()
            default:
                break
            }
        }
    }
}
