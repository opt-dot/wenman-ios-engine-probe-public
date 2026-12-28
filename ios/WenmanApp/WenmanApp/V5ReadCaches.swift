import CryptoKit
import Foundation
import UIKit

/// 引擎 v5 四个域的 revision 快照（`v5_revisions`）。
struct V5Revisions: Decodable {
    let audio: String
    let library: String
    let video: String
    let ai: String
}

/// 单域 revision 回执（`v5_audio_revision` / `v5_ai_revision` 等）。
struct V5RevisionValue: Decodable {
    let revision: String
}

/// 全局 revision 内存存储：OnboardingModel 在每次 `v5_revisions` 后写入；
/// 各读路径缓存用 revision 作为 key 的一部分。用锁保护，任何线程都可读。
final class V5RevisionStore {
    static let shared = V5RevisionStore()

    private let lock = NSLock()
    private var _audio = ""
    private var _library = ""
    private var _video = ""
    private var _ai = ""

    var audio: String {
        lock.lock()
        defer { lock.unlock() }
        return _audio
    }

    var library: String {
        lock.lock()
        defer { lock.unlock() }
        return _library
    }

    var video: String {
        lock.lock()
        defer { lock.unlock() }
        return _video
    }

    var ai: String {
        lock.lock()
        defer { lock.unlock() }
        return _ai
    }

    func apply(_ revisions: V5Revisions) {
        setAudio(revisions.audio)
        setLibrary(revisions.library)
        setVideo(revisions.video)
        setAi(revisions.ai)
    }

    func setAudio(_ revision: String) {
        lock.lock()
        _audio = revision
        lock.unlock()
    }

    func setLibrary(_ revision: String) {
        lock.lock()
        _library = revision
        lock.unlock()
    }

    func setVideo(_ revision: String) {
        lock.lock()
        _video = revision
        lock.unlock()
    }

    func setAi(_ revision: String) {
        lock.lock()
        _ai = revision
        lock.unlock()
    }

    /// 向引擎确认当前 audio revision；变化时同步到本店，返回最新值。
    @discardableResult
    func validateAudioRevision() async -> String? {
        let result = await TelegramEngineClient.call(
            ["action": "v5_audio_revision"],
            as: V5RevisionValue.self
        )
        guard case .success(let value) = result else { return nil }
        setAudio(value.revision)
        return value.revision
    }

    /// 向引擎确认当前 AI revision；变化时同步到本店，返回最新值。
    @discardableResult
    func validateAiRevision() async -> String? {
        let result = await TelegramEngineClient.call(
            ["action": "v5_ai_revision"],
            as: V5RevisionValue.self
        )
        guard case .success(let value) = result else { return nil }
        setAi(value.revision)
        return value.revision
    }
}

/// 常用读路径的磁盘缓存目录与 LRU 维护。
/// 文件按 key 的 SHA256 命名，key 里已经带章节 hash / revision 等内容版本。
enum V5ReadCacheDisk {
    static var rootURL: URL {
        let manager = FileManager.default
        let base = manager.urls(for: .applicationSupportDirectory, in: .userDomainMask).first
            ?? manager.urls(for: .cachesDirectory, in: .userDomainMask).first
            ?? URL(fileURLWithPath: NSTemporaryDirectory(), isDirectory: true)
        let directory = base.appendingPathComponent("WenmanReadCache", isDirectory: true)
        try? manager.createDirectory(at: directory, withIntermediateDirectories: true)
        return directory
    }

    static func directoryURL(_ name: String) -> URL {
        let url = rootURL.appendingPathComponent(name, isDirectory: true)
        try? FileManager.default.createDirectory(at: url, withIntermediateDirectories: true)
        return url
    }

    static func fileName(for key: String) -> String {
        let digest = SHA256.hash(data: Data(key.utf8))
        return digest.map { String(format: "%02x", $0) }.joined() + ".json"
    }

    static func fileURL(_ directory: String, key: String) -> URL {
        directoryURL(directory).appendingPathComponent(fileName(for: key))
    }

    static func readData(_ url: URL) -> Data? {
        guard let data = try? Data(contentsOf: url), !data.isEmpty else { return nil }
        return data
    }

    static func writeData(_ data: Data, to url: URL) {
        let manager = FileManager.default
        try? manager.createDirectory(
            at: url.deletingLastPathComponent(),
            withIntermediateDirectories: true
        )
        try? data.write(to: url, options: .atomic)
    }

    /// 超过 maxAge 或文件数超过 maxFiles 时按 mtime 从旧到新删除。
    static func prune(_ directory: String, maxFiles: Int, maxAge: TimeInterval) {
        let manager = FileManager.default
        let url = rootURL.appendingPathComponent(directory, isDirectory: true)
        let keys: [URLResourceKey] = [.contentModificationDateKey, .isRegularFileKey, .fileSizeKey]
        guard let enumerator = manager.enumerator(
            at: url,
            includingPropertiesForKeys: keys,
            options: [.skipsHiddenFiles],
            errorHandler: nil
        ) else { return }
        let now = Date()
        var files: [(url: URL, date: Date)] = []
        for case let fileURL as URL in enumerator {
            guard let values = try? fileURL.resourceValues(forKeys: Set(keys)),
                values.isRegularFile == true
            else { continue }
            let date = values.contentModificationDate ?? now
            if now.timeIntervalSince(date) > maxAge {
                try? manager.removeItem(at: fileURL)
                continue
            }
            files.append((fileURL, date))
        }
        guard files.count > maxFiles else { return }
        files.sort { $0.date < $1.date }
        for file in files.prefix(files.count - maxFiles) {
            try? manager.removeItem(at: file.url)
        }
    }
}

// MARK: - 专辑详情缓存（key = albumId；条目里带 audio revision）

private struct CachedAlbumDetail: Codable {
    let revision: String
    let detail: OnboardingAudioAlbumDetail
}

final class MusicAlbumDetailCache {
    static let shared = MusicAlbumDetailCache()

    private let lock = NSLock()
    private var memory: [String: CachedAlbumDetail] = [:]
    private var order: [String] = []
    private let memoryLimit = 48
    private let directory = "audio-albums"

    /// 返回该专辑最近一次缓存的详情与它对应的 revision（可能已过期）。
    func entry(albumId: String) -> (revision: String, detail: OnboardingAudioAlbumDetail)? {
        lock.lock()
        if let hit = memory[albumId] {
            lock.unlock()
            return (hit.revision, hit.detail)
        }
        lock.unlock()
        let url = V5ReadCacheDisk.fileURL(directory, key: albumId)
        guard let data = V5ReadCacheDisk.readData(url),
            let decoded = try? JSONDecoder().decode(CachedAlbumDetail.self, from: data)
        else { return nil }
        remember(decoded, albumId: albumId)
        return (decoded.revision, decoded.detail)
    }

    func store(_ detail: OnboardingAudioAlbumDetail, albumId: String, revision: String) {
        let entry = CachedAlbumDetail(revision: revision, detail: detail)
        remember(entry, albumId: albumId)
        let url = V5ReadCacheDisk.fileURL(directory, key: albumId)
        guard let data = try? JSONEncoder().encode(entry) else { return }
        let directoryName = directory
        Task.detached(priority: .utility) {
            V5ReadCacheDisk.writeData(data, to: url)
            V5ReadCacheDisk.prune(directoryName, maxFiles: 96, maxAge: 30 * 24 * 60 * 60)
        }
    }

    private func remember(_ entry: CachedAlbumDetail, albumId: String) {
        lock.lock()
        defer { lock.unlock() }
        if memory[albumId] == nil { order.append(albumId) }
        memory[albumId] = entry
        while order.count > memoryLimit {
            let evicted = order.removeFirst()
            memory.removeValue(forKey: evicted)
        }
    }
}

// MARK: - 歌词缓存（key = trackId + audio revision）

private struct CachedLyrics: Codable {
    let revision: String
    let text: String
}

final class MusicLyricsCache {
    static let shared = MusicLyricsCache()

    /// 空字符串表示“引擎确认这首歌没有歌词”，避免切来切去反复查询。
    private let lock = NSLock()
    private var memory: [String: CachedLyrics] = [:]
    private var order: [String] = []
    private let memoryLimit = 64
    private let directory = "lyrics"

    func cached(trackId: String, revision: String) -> String? {
        guard let entry = entry(trackId: trackId), entry.revision == revision else {
            return nil
        }
        return entry.text
    }

    func store(_ text: String, trackId: String, revision: String) {
        let entry = CachedLyrics(revision: revision, text: text)
        remember(entry, trackId: trackId)
        let url = V5ReadCacheDisk.fileURL(directory, key: trackId)
        guard let data = try? JSONEncoder().encode(entry) else { return }
        let directoryName = directory
        Task.detached(priority: .utility) {
            V5ReadCacheDisk.writeData(data, to: url)
            V5ReadCacheDisk.prune(directoryName, maxFiles: 400, maxAge: 30 * 24 * 60 * 60)
        }
    }

    private func entry(trackId: String) -> CachedLyrics? {
        lock.lock()
        if let hit = memory[trackId] {
            lock.unlock()
            return hit
        }
        lock.unlock()
        let url = V5ReadCacheDisk.fileURL(directory, key: trackId)
        guard let data = V5ReadCacheDisk.readData(url),
            let decoded = try? JSONDecoder().decode(CachedLyrics.self, from: data)
        else { return nil }
        remember(decoded, trackId: trackId)
        return decoded
    }

    private func remember(_ entry: CachedLyrics, trackId: String) {
        lock.lock()
        defer { lock.unlock() }
        if memory[trackId] == nil { order.append(trackId) }
        memory[trackId] = entry
        while order.count > memoryLimit {
            let evicted = order.removeFirst()
            memory.removeValue(forKey: evicted)
        }
    }
}

// MARK: - 小说 manifest 缓存（key = projectId + updatedAt + messageId）

private struct CachedManifestText: Codable {
    let revision: String
    let text: String
}

final class NovelManifestCache {
    static let shared = NovelManifestCache()

    private struct MemoryEntry {
        let revision: String
        let text: String
        let manifest: NovelRemoteManifest
        let chapters: [NovelRemoteChapterRef]
    }

    private let lock = NSLock()
    private var memory: [String: MemoryEntry] = [:]
    private var order: [String] = []
    private let memoryLimit = 24
    private let directory = "novel-manifests"

    private func key(projectId: String, updatedAt: Int64, messageId: Int) -> String {
        "\(projectId)|\(updatedAt)|\(messageId)"
    }

    /// 内存 / 磁盘命中返回解析好的 manifest 与章节目录（含条目 revision）。
    func entry(
        projectId: String,
        updatedAt: Int64,
        messageId: Int
    ) -> (revision: String, manifest: NovelRemoteManifest, chapters: [NovelRemoteChapterRef])? {
        let cacheKey = key(projectId: projectId, updatedAt: updatedAt, messageId: messageId)
        lock.lock()
        if let hit = memory[cacheKey] {
            lock.unlock()
            return (hit.revision, hit.manifest, hit.chapters)
        }
        lock.unlock()
        let url = V5ReadCacheDisk.fileURL(directory, key: cacheKey)
        guard let data = V5ReadCacheDisk.readData(url),
            let stored = try? JSONDecoder().decode(CachedManifestText.self, from: data),
            let manifest = NovelRemoteManifestParser.parse(stored.text)
        else { return nil }
        let chapters = NovelRemoteManifestParser.chapters(from: manifest)
        remember(
            MemoryEntry(
                revision: stored.revision,
                text: stored.text,
                manifest: manifest,
                chapters: chapters
            ),
            key: cacheKey
        )
        return (stored.revision, manifest, chapters)
    }

    func store(
        projectId: String,
        updatedAt: Int64,
        messageId: Int,
        revision: String,
        text: String,
        manifest: NovelRemoteManifest,
        chapters: [NovelRemoteChapterRef]
    ) {
        let cacheKey = key(projectId: projectId, updatedAt: updatedAt, messageId: messageId)
        remember(
            MemoryEntry(revision: revision, text: text, manifest: manifest, chapters: chapters),
            key: cacheKey
        )
        let stored = CachedManifestText(revision: revision, text: text)
        guard let data = try? JSONEncoder().encode(stored) else { return }
        let url = V5ReadCacheDisk.fileURL(directory, key: cacheKey)
        let directoryName = directory
        Task.detached(priority: .utility) {
            V5ReadCacheDisk.writeData(data, to: url)
            V5ReadCacheDisk.prune(directoryName, maxFiles: 64, maxAge: 30 * 24 * 60 * 60)
        }
    }

    /// 仅更新内存条目里的 revision（校验后发现数据没变时避免重复重写磁盘）。
    func touchRevision(
        projectId: String,
        updatedAt: Int64,
        messageId: Int,
        revision: String
    ) {
        let cacheKey = key(projectId: projectId, updatedAt: updatedAt, messageId: messageId)
        lock.lock()
        defer { lock.unlock() }
        guard let hit = memory[cacheKey], hit.revision != revision else { return }
        memory[cacheKey] = MemoryEntry(
            revision: revision,
            text: hit.text,
            manifest: hit.manifest,
            chapters: hit.chapters
        )
    }

    private func remember(_ entry: MemoryEntry, key: String) {
        lock.lock()
        defer { lock.unlock() }
        if memory[key] == nil { order.append(key) }
        memory[key] = entry
        while order.count > memoryLimit {
            let evicted = order.removeFirst()
            memory.removeValue(forKey: evicted)
        }
    }
}

// MARK: - 小说章节正文缓存（key = chapterId + chapter.hash）

private struct CachedChapterBody: Codable {
    let key: String
    let chapter: NovelRemoteLoadedChapter
}

final class NovelChapterCache {
    static let shared = NovelChapterCache()

    private let lock = NSLock()
    private var memory: [String: NovelRemoteLoadedChapter] = [:]
    private var order: [String] = []
    private let memoryLimit = 32
    private let directory = "novel-chapters"

    static func cacheKey(projectId: String, chapter: NovelRemoteChapterRef) -> String? {
        let hash = chapter.hash.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !chapter.id.isEmpty, !hash.isEmpty else { return nil }
        return "\(projectId)|\(chapter.id)|\(hash)"
    }

    func memoryValue(for key: String) -> NovelRemoteLoadedChapter? {
        lock.lock()
        defer { lock.unlock() }
        return memory[key]
    }

    func diskValue(for key: String) async -> NovelRemoteLoadedChapter? {
        let url = V5ReadCacheDisk.fileURL(directory, key: key)
        let body: NovelRemoteLoadedChapter? = await Task.detached(priority: .utility) {
            guard let data = V5ReadCacheDisk.readData(url),
                let stored = try? JSONDecoder().decode(CachedChapterBody.self, from: data),
                stored.key == key
            else { return nil }
            return stored.chapter
        }.value
        if let body { remember(body, key: key) }
        return body
    }

    func store(_ chapter: NovelRemoteLoadedChapter, for key: String) {
        remember(chapter, key: key)
        let url = V5ReadCacheDisk.fileURL(directory, key: key)
        let body = CachedChapterBody(key: key, chapter: chapter)
        guard let data = try? JSONEncoder().encode(body) else { return }
        let directoryName = directory
        Task.detached(priority: .utility) {
            V5ReadCacheDisk.writeData(data, to: url)
            V5ReadCacheDisk.prune(directoryName, maxFiles: 320, maxAge: 30 * 24 * 60 * 60)
        }
    }

    private func remember(_ chapter: NovelRemoteLoadedChapter, key: String) {
        lock.lock()
        defer { lock.unlock() }
        if memory[key] == nil { order.append(key) }
        memory[key] = chapter
        while order.count > memoryLimit {
            let evicted = order.removeFirst()
            memory.removeValue(forKey: evicted)
        }
    }
}

// MARK: - 阅读分页结果缓存（chapterHash + 字体/字号/行距 + 页面尺寸）

final class NovelPaginationMemo {
    static let shared = NovelPaginationMemo()

    private struct Entry {
        let ranges: [NSRange]
        let length: Int
    }

    private let lock = NSLock()
    private var storage: [String: Entry] = [:]
    private var order: [String] = []
    private let limit = 240

    static func key(
        chapterKey: String,
        options: NovelReaderTypography.Options,
        pageSize: CGSize
    ) -> String {
        let width = Int(pageSize.width.rounded())
        let height = Int(pageSize.height.rounded())
        return "\(chapterKey)|\(options.fontSize)|\(options.lineSpacing)|\(options.chineseFontID)|\(options.latinFontID)|\(width)x\(height)"
    }

    func value(for key: String) -> (ranges: [NSRange], length: Int)? {
        lock.lock()
        defer { lock.unlock() }
        guard let entry = storage[key] else { return nil }
        return (entry.ranges, entry.length)
    }

    func store(ranges: [NSRange], length: Int, for key: String) {
        lock.lock()
        defer { lock.unlock() }
        if storage[key] == nil { order.append(key) }
        storage[key] = Entry(ranges: ranges, length: length)
        while order.count > limit {
            let evicted = order.removeFirst()
            storage.removeValue(forKey: evicted)
        }
    }
}

// MARK: - 非 UI 性能计数（只写 DiagnosticsLog，不参与任何界面展示）

enum V5PerfCounters {
    private static let queue = DispatchQueue(label: "com.wenman.engineprobe.perf", qos: .utility)
    private static let lock = NSLock()
    private static var counters: [String: Int] = [:]

    static func bump(_ name: String) {
        queue.async {
            lock.lock()
            counters[name, default: 0] += 1
            lock.unlock()
        }
    }

    static func snapshotLine() -> String {
        queue.sync { () -> String in
            lock.lock()
            defer { lock.unlock() }
            return counters.keys.sorted().map { "\($0)=\(counters[$0] ?? 0)" }.joined(separator: " ")
        }
    }
}
