import Combine
import Foundation
import SwiftUI
import UIKit

// MARK: - 同步消息模型

/// `ai_sync_list` 返回的一条频道消息摘要（只读，来自 caption，不含正文）。
struct NovelRemoteSyncItem: Codable, Identifiable, Equatable {
    let messageId: Int
    let kind: String
    let projectId: String
    let chapterId: String?
    let chapterNo: Int?
    let title: String
    let device: String
    let updatedAt: Int64
    let hash: String
    let tombstones: String?
    let quote: String?
    let quoteKind: String?
    let tags: String?
    let addedAt: Int64?

    var id: Int { messageId }
}

/// 书架上的一个 AI 创作项目：由频道消息投影而来，manifest 正文在点开后才下载。
struct NovelRemoteShelfProject: Identifiable {
    let id: String
    let title: String
    let manifest: NovelRemoteSyncItem
    let cover: NovelRemoteSyncItem?
    /// 同 project_id + chapter_id 只保留最新那条消息的 messageId。
    let chapterMessages: [String: NovelRemoteSyncItem]

    var coverMessageId: Int? { cover?.messageId }
}

/// manifest.chapterIndex 里的一章（只有目录信息，没有正文）。
struct NovelRemoteChapterRef: Decodable, Identifiable, Hashable {
    let id: String
    let no: Int
    let title: String
    let hash: String
    let summary: String
    let createdAt: Int64
    /// v5.1 引擎在最新 manifest 目录里直接带出的章节合成消息号。
    /// 老频道消息没有这个字段，继续回退到书架列表里的 chapterMessages。
    let messageId: Int?

    init(
        id: String,
        no: Int,
        title: String,
        hash: String = "",
        summary: String = "",
        createdAt: Int64 = 0,
        messageId: Int? = nil
    ) {
        self.id = id
        self.no = no
        self.title = title
        self.hash = hash
        self.summary = summary
        self.createdAt = createdAt
        self.messageId = messageId
    }

    private enum CodingKeys: String, CodingKey {
        case id
        case no
        case title
        case hash
        case summary
        case createdAt
        case messageId
    }

    /// 整个 manifest 不能因为目录里某一章的某个可选字段缺失/类型不对就解不出来。
    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        id = (try? container.decode(String.self, forKey: .id)) ?? ""
        no = (try? container.decode(Int.self, forKey: .no)) ?? 0
        title = (try? container.decode(String.self, forKey: .title)) ?? ""
        hash = (try? container.decode(String.self, forKey: .hash)) ?? ""
        summary = (try? container.decode(String.self, forKey: .summary)) ?? ""
        createdAt = (try? container.decode(Int64.self, forKey: .createdAt)) ?? 0
        messageId = try? container.decode(Int.self, forKey: .messageId)
    }
}

struct NovelRemoteReadingPos: Decodable {
    let chapterNo: Int?
    let percent: Double?
    let updatedAt: Int64?
    let paragraphIndex: Int?

    private enum CodingKeys: String, CodingKey {
        case chapterNo
        case percent
        case updatedAt
        case paragraphIndex
    }

    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        chapterNo = try? container.decode(Int.self, forKey: .chapterNo)
        percent = try? container.decode(Double.self, forKey: .percent)
        updatedAt = try? container.decode(Int64.self, forKey: .updatedAt)
        paragraphIndex = try? container.decode(Int.self, forKey: .paragraphIndex)
    }
}

struct NovelRemoteTombstone: Decodable {
    let id: String?
    let at: Int64?

    private enum CodingKeys: String, CodingKey {
        case id
        case at
    }

    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        id = try? container.decode(String.self, forKey: .id)
        at = try? container.decode(Int64.self, forKey: .at)
    }
}

/// 频道里那份 manifest 正文（与 Android `sync.ts` 的 manifestBody 对应）。
struct NovelRemoteManifest: Decodable {
    let id: String?
    let title: String?
    let theme: String?
    let chapterIndex: [NovelRemoteChapterRef]?
    let readingPos: NovelRemoteReadingPos?
    let deletedChapters: [NovelRemoteTombstone]?
    let updatedAt: Int64?
    let lastReadChapterNo: Int?

    private enum CodingKeys: String, CodingKey {
        case id
        case title
        case theme
        case chapterIndex
        case readingPos
        case deletedChapters
        case updatedAt
        case lastReadChapterNo
    }

    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        id = try? container.decode(String.self, forKey: .id)
        title = try? container.decode(String.self, forKey: .title)
        theme = try? container.decode(String.self, forKey: .theme)
        chapterIndex = try? container.decode([NovelRemoteChapterRef].self, forKey: .chapterIndex)
        readingPos = try? container.decode(NovelRemoteReadingPos.self, forKey: .readingPos)
        deletedChapters = try? container.decode([NovelRemoteTombstone].self, forKey: .deletedChapters)
        updatedAt = try? container.decode(Int64.self, forKey: .updatedAt)
        lastReadChapterNo = try? container.decode(Int.self, forKey: .lastReadChapterNo)
    }
}

/// 章节正文 JSON 里的章节对象。新格式在 `{ projectId, chapter }` 里，老桌面格式可能直接是章节对象。
struct NovelRemoteChapterPayload: Decodable {
    let id: String?
    let no: Int?
    let title: String?
    let content: String?
    let summary: String?

    private enum CodingKeys: String, CodingKey {
        case id
        case no
        case title
        case content
        case summary
    }

    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        id = try? container.decode(String.self, forKey: .id)
        no = try? container.decode(Int.self, forKey: .no)
        title = try? container.decode(String.self, forKey: .title)
        content = try? container.decode(String.self, forKey: .content)
        summary = try? container.decode(String.self, forKey: .summary)
    }
}

struct NovelRemoteLoadedChapter: Codable, Equatable {
    let chapterId: String
    let no: Int
    let heading: String
    let paragraphs: [String]
}

/// 本机阅读进度（只写 UserDefaults，不做跨设备写回）。
struct NovelRemoteProgress: Codable, Equatable {
    var chapterId: String
    var chapterNo: Int
    var percent: Double
    var updatedAt: Int64
}

struct NovelRemoteReaderLaunch: Identifiable {
    let id = UUID()
    let projectId: String
    let projectTitle: String
    let chapters: [NovelRemoteChapterRef]
    let chapterMessages: [String: NovelRemoteSyncItem]
    let startIndex: Int
    let startPercent: Double

    init(
        projectId: String,
        projectTitle: String,
        chapters: [NovelRemoteChapterRef],
        chapterMessages: [String: NovelRemoteSyncItem],
        startIndex: Int,
        startPercent: Double
    ) {
        self.projectId = projectId
        self.projectTitle = projectTitle
        self.chapters = chapters
        self.chapterMessages = chapterMessages
        self.startIndex = startIndex
        self.startPercent = startPercent
    }
}

struct NovelRemoteResume {
    let chapterIndex: Int
    let percent: Double
    let updatedAt: Int64
}

// MARK: - 文案与格式化

enum NovelRemoteErrorText {
    static func friendly(_ raw: String) -> String {
        let message = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        if message.isEmpty { return "加载失败，请稍后重试。" }
        let lowered = message.lowercased()
        if message.contains("尚未登录") || message.contains("未登录")
            || lowered.contains("unauthorized") || lowered.contains("not authorized")
        {
            return "Telegram 尚未登录，请先在设置里登录后再试。"
        }
        if message.contains("AI 创作频道") && (message.contains("初始化") || message.contains("未找到")) {
            return "还没有初始化「文漫·AI 创作」频道，请先到设置里初始化频道，再回来刷新。"
        }
        return message
    }
}

enum NovelRemoteFormat {
    private static let dateFormatter: DateFormatter = {
        let formatter = DateFormatter()
        formatter.locale = Locale(identifier: "zh_CN")
        formatter.dateFormat = "yyyy-MM-dd"
        return formatter
    }()

    static func date(ms: Int64) -> String {
        guard ms > 0 else { return "" }
        return dateFormatter.string(from: Date(timeIntervalSince1970: TimeInterval(ms) / 1000))
    }

    static func percent(_ value: Double) -> Int {
        let clamped = min(max(value.isFinite ? value : 0, 0), 1)
        return Int((clamped * 100).rounded())
    }
}

enum NovelRemoteChapterText {
    static func title(no: Int, title: String) -> String {
        let trimmed = title.trimmingCharacters(in: .whitespacesAndNewlines)
        return trimmed.isEmpty ? "第 \(no) 章" : trimmed
    }

    static func heading(no: Int, title: String) -> String {
        let trimmed = title.trimmingCharacters(in: .whitespacesAndNewlines)
        if trimmed.isEmpty { return "第 \(no) 章" }
        let prefixes = ["第\(no)章", "第\(no) 章", "第 \(no)章", "第 \(no) 章"]
        if prefixes.contains(where: { trimmed.hasPrefix($0) }) { return trimmed }
        return "第 \(no) 章 · \(trimmed)"
    }

    /// 按 `/\n{2,}/` 分段的等价实现：段内单换行保留，段间空行拆段。
    static func paragraphs(from content: String) -> [String] {
        let normalized = content
            .replacingOccurrences(of: "\r\n", with: "\n")
            .replacingOccurrences(of: "\r", with: "\n")
        let blocks = normalized.components(separatedBy: "\n\n")
            .map { $0.trimmingCharacters(in: .whitespacesAndNewlines) }
            .filter { !$0.isEmpty }
        if blocks.isEmpty {
            let single = normalized.trimmingCharacters(in: .whitespacesAndNewlines)
            return single.isEmpty ? [] : [single]
        }
        return blocks
    }
}

// MARK: - 频道列表投影

enum NovelRemoteProjectBuilder {
    /// 从一次 `ai_sync_list` 的结果构建书架：
    /// - 项目被 `projdel` 墓碑标记后永久隐藏（remove-wins）；
    /// - 每个项目取 updatedAt/messageId 最新的 manifest，章节以该 manifest 的 chapterIndex 为准；
    /// - 同 chapter_id 只取最新的 chapter 消息，封面可选；
    /// - 同名项目只保留 manifest 最新的一份。
    static func build(from items: [NovelRemoteSyncItem]) -> [NovelRemoteShelfProject] {
        var deletedProjectIds = Set<String>()
        var manifestsByProject: [String: [NovelRemoteSyncItem]] = [:]
        var coversByProject: [String: NovelRemoteSyncItem] = [:]
        var chaptersByProject: [String: [String: NovelRemoteSyncItem]] = [:]

        for item in items {
            if item.kind == "projdel" {
                if !item.projectId.isEmpty { deletedProjectIds.insert(item.projectId) }
                continue
            }
            guard !item.projectId.isEmpty else { continue }
            switch item.kind {
            case "manifest":
                manifestsByProject[item.projectId, default: []].append(item)
            case "cover":
                if let current = coversByProject[item.projectId] {
                    if isNewer(item, than: current) { coversByProject[item.projectId] = item }
                } else {
                    coversByProject[item.projectId] = item
                }
            case "chapter":
                guard let chapterId = item.chapterId, !chapterId.isEmpty else { continue }
                var chapters = chaptersByProject[item.projectId] ?? [:]
                if let current = chapters[chapterId] {
                    if isNewer(item, than: current) { chapters[chapterId] = item }
                } else {
                    chapters[chapterId] = item
                }
                chaptersByProject[item.projectId] = chapters
            default:
                continue
            }
        }

        var projects: [(project: NovelRemoteShelfProject, titleKey: String?)] = []
        for (projectId, manifests) in manifestsByProject {
            if deletedProjectIds.contains(projectId) { continue }
            guard let manifest = newest(manifests) else { continue }
            let captionTitle = manifest.title.trimmingCharacters(in: .whitespacesAndNewlines)
            let project = NovelRemoteShelfProject(
                id: projectId,
                title: captionTitle.isEmpty ? "未命名作品" : captionTitle,
                manifest: manifest,
                cover: coversByProject[projectId],
                chapterMessages: chaptersByProject[projectId] ?? [:]
            )
            // 书名缺失时不能把多本不同的作品都当成「未命名作品」合并掉。
            projects.append((
                project: project,
                titleKey: captionTitle.isEmpty ? nil : captionTitle.lowercased()
            ))
        }

        projects.sort { lhs, rhs in
            if lhs.project.manifest.updatedAt != rhs.project.manifest.updatedAt {
                return lhs.project.manifest.updatedAt > rhs.project.manifest.updatedAt
            }
            if lhs.project.manifest.messageId != rhs.project.manifest.messageId {
                return lhs.project.manifest.messageId > rhs.project.manifest.messageId
            }
            return lhs.project.title.localizedCompare(rhs.project.title) == .orderedAscending
        }

        var seenTitles = Set<String>()
        var deduped: [NovelRemoteShelfProject] = []
        for entry in projects {
            if let key = entry.titleKey {
                if seenTitles.contains(key) { continue }
                seenTitles.insert(key)
            }
            deduped.append(entry.project)
        }
        return deduped
    }

    static func newest(_ items: [NovelRemoteSyncItem]) -> NovelRemoteSyncItem? {
        var best: NovelRemoteSyncItem?
        for item in items {
            if let current = best {
                if isNewer(item, than: current) { best = item }
            } else {
                best = item
            }
        }
        return best
    }

    static func isNewer(_ lhs: NovelRemoteSyncItem, than rhs: NovelRemoteSyncItem) -> Bool {
        if lhs.updatedAt != rhs.updatedAt { return lhs.updatedAt > rhs.updatedAt }
        return lhs.messageId > rhs.messageId
    }
}

// MARK: - 正文解析

enum NovelRemoteManifestParser {
    static func parse(_ text: String) -> NovelRemoteManifest? {
        guard let data = text.data(using: .utf8) else { return nil }
        return try? JSONDecoder().decode(NovelRemoteManifest.self, from: data)
    }

    /// 目录以 manifest.chapterIndex 为准，并过滤章节墓碑里的章节。
    static func chapters(from manifest: NovelRemoteManifest) -> [NovelRemoteChapterRef] {
        let tombstoned = Set((manifest.deletedChapters ?? []).compactMap { entry -> String? in
            guard let id = entry.id, !id.isEmpty else { return nil }
            return id
        })

        var seen = Set<String>()
        var chapters: [NovelRemoteChapterRef] = []
        for (offset, entry) in (manifest.chapterIndex ?? []).enumerated() {
            if entry.id.isEmpty || tombstoned.contains(entry.id) || seen.contains(entry.id) { continue }
            seen.insert(entry.id)
            let number = entry.no > 0 ? entry.no : offset + 1
            chapters.append(NovelRemoteChapterRef(
                id: entry.id,
                no: number,
                title: entry.title,
                hash: entry.hash,
                summary: entry.summary,
                createdAt: entry.createdAt,
                messageId: entry.messageId
            ))
        }
        chapters.sort { lhs, rhs in
            if lhs.no != rhs.no { return lhs.no < rhs.no }
            return lhs.id < rhs.id
        }
        return chapters
    }
}

enum NovelRemoteChapterParser {
    private struct Envelope: Decodable {
        let chapter: NovelRemoteChapterPayload?
    }

    static func parse(_ text: String) -> NovelRemoteChapterPayload? {
        guard let data = text.data(using: .utf8) else { return nil }
        let decoder = JSONDecoder()
        if let envelope = try? decoder.decode(Envelope.self, from: data), let wrapped = envelope.chapter {
            return wrapped
        }
        if let bare = try? decoder.decode(NovelRemoteChapterPayload.self, from: data), bare.content != nil {
            return bare
        }
        return nil
    }
}

enum NovelRemoteCoverDecoder {
    private struct Body: Decodable {
        let cover: String?
    }

    /// 封面正文形如 `{"cover":"data:image/jpeg;base64,..."}`，解出图片字节用于本地缓存。
    static func decode(_ text: String) -> Data? {
        guard let rawData = text.data(using: .utf8),
            let body = try? JSONDecoder().decode(Body.self, from: rawData),
            let raw = body.cover?.trimmingCharacters(in: .whitespacesAndNewlines),
            !raw.isEmpty
        else {
            return nil
        }
        let encoded: String
        if let marker = raw.range(of: "base64,") {
            encoded = String(raw[marker.upperBound...])
        } else {
            encoded = raw
        }
        let cleaned = encoded.trimmingCharacters(in: .whitespacesAndNewlines)
        guard let data = Data(base64Encoded: cleaned, options: [.ignoreUnknownCharacters]), !data.isEmpty else {
            return nil
        }
        return data
    }
}

// MARK: - 本地缓存（Application Support 目录 + 内存）

enum NovelRemotePersistence {
    static var rootDirectory: URL {
        let manager = FileManager.default
        let base = manager.urls(for: .applicationSupportDirectory, in: .userDomainMask).first
            ?? manager.urls(for: .cachesDirectory, in: .userDomainMask).first
            ?? URL(fileURLWithPath: NSTemporaryDirectory(), isDirectory: true)
        let root = base.appendingPathComponent("WenmanNovelSync", isDirectory: true)
        try? manager.createDirectory(at: root, withIntermediateDirectories: true)
        return root
    }

    static var shelfListURL: URL {
        // v5.1.2：v3 也可能是在 v5 同步落库途中写入的中间态，升级后
        // 换文件名强制重新 list 一次；同时书架页每次出现和 v5 同步后都会刷新。
        rootDirectory.appendingPathComponent("shelf-list.v4.json")
    }

    /// 与 shelf-list.v4.json 配套的 AI revision；一致时书架不再重新拉列表/重写磁盘。
    static var shelfRevisionURL: URL {
        rootDirectory.appendingPathComponent("shelf-revision.v4.txt")
    }
}

/// 只读拉取的本地缓存：
/// - `messages/<messageId>.json` 保存 manifest / 章节 / 封面的原始正文；
/// - `covers/<messageId>.img` 保存解出来的封面图片；
/// - 内存里再做一层有限容量缓存，避免来回翻章时反复读盘。
actor NovelRemoteCache {
    static let shared = NovelRemoteCache()

    private let messagesDirectory: URL
    private let coversDirectory: URL
    private let messageLimit = 24
    private let coverLimit = 48

    private var memoryMessages: [Int: String] = [:]
    private var messageOrder: [Int] = []
    private var memoryCovers: [Int: Data] = [:]
    private var coverOrder: [Int] = []

    private init() {
        let manager = FileManager.default
        let root = NovelRemotePersistence.rootDirectory
        let messages = root.appendingPathComponent("messages", isDirectory: true)
        let covers = root.appendingPathComponent("covers", isDirectory: true)
        try? manager.createDirectory(at: messages, withIntermediateDirectories: true)
        try? manager.createDirectory(at: covers, withIntermediateDirectories: true)
        messagesDirectory = messages
        coversDirectory = covers
    }

    /// 清理章节/正文消息缓存；书架索引和封面图片缓存保持不动。
    func clearMessageCache() {
        memoryMessages.removeAll()
        messageOrder.removeAll()
        let manager = FileManager.default
        if manager.fileExists(atPath: messagesDirectory.path) {
            try? manager.removeItem(at: messagesDirectory)
        }
        try? manager.createDirectory(at: messagesDirectory, withIntermediateDirectories: true)
    }

    /// 启动/切后台维护：不再整体清空，只按“超过 14 天或超过容量上限”做 LRU 淘汰。
    /// key 为章节 id+hash 的正文缓存不在这里（由 NovelChapterCache 自己维护）。
    func pruneMessageCache() {
        let manager = FileManager.default
        pruneDirectory(
            messagesDirectory,
            maxFiles: 400,
            maxAge: 14 * 24 * 60 * 60,
            manager: manager
        )
        pruneDirectory(
            coversDirectory,
            maxFiles: 400,
            maxAge: 30 * 24 * 60 * 60,
            manager: manager
        )
        while messageOrder.count > messageLimit {
            let evicted = messageOrder.removeFirst()
            memoryMessages.removeValue(forKey: evicted)
        }
        while coverOrder.count > coverLimit {
            let evicted = coverOrder.removeFirst()
            memoryCovers.removeValue(forKey: evicted)
        }
    }

    private func pruneDirectory(
        _ directory: URL,
        maxFiles: Int,
        maxAge: TimeInterval,
        manager: FileManager
    ) {
        let keys: [URLResourceKey] = [.contentModificationDateKey, .isRegularFileKey]
        guard let urls = try? manager.contentsOfDirectory(
            at: directory,
            includingPropertiesForKeys: keys,
            options: [.skipsHiddenFiles]
        ) else { return }
        let now = Date()
        var files: [(url: URL, date: Date)] = []
        for url in urls {
            guard let values = try? url.resourceValues(forKeys: Set(keys)),
                values.isRegularFile == true
            else { continue }
            let date = values.contentModificationDate ?? now
            if now.timeIntervalSince(date) > maxAge {
                try? manager.removeItem(at: url)
                continue
            }
            files.append((url, date))
        }
        guard files.count > maxFiles else { return }
        files.sort { $0.date < $1.date }
        for file in files.prefix(files.count - maxFiles) {
            try? manager.removeItem(at: file.url)
        }
    }

    func messageText(messageId: Int, forceRefresh: Bool = false) async -> Result<String, TelegramEngineError> {
        // v5.1 合成消息号（负数）直接查本地 SQLite 投影。不要用旧磁盘缓存：
        // 章节正文/目录的同号内容会随同步更新，缓存会在升级后留下旧正文。
        let bypassCache = messageId < 0
        if !forceRefresh && !bypassCache {
            if let memory = memoryMessages[messageId] { return .success(memory) }
            if let disk = readMessage(messageId) {
                rememberMessage(disk, id: messageId)
                return .success(disk)
            }
        }
        let result = await TelegramEngineClient.call(
            ["action": "ai_sync_fetch", "message_id": messageId],
            as: String.self
        )
        if case .success(let text) = result, !text.isEmpty, messageId >= 0 {
            writeMessage(text, id: messageId)
            rememberMessage(text, id: messageId)
        }
        return result
    }

    func coverImageData(messageId: Int, forceRefresh: Bool = false) async -> Result<Data, TelegramEngineError> {
        if !forceRefresh {
            if let memory = memoryCovers[messageId] { return .success(memory) }
            if let disk = readCover(messageId) {
                rememberCover(disk, id: messageId)
                return .success(disk)
            }
        }
        let textResult = await messageText(messageId: messageId, forceRefresh: forceRefresh)
        switch textResult {
        case .failure(let error):
            return .failure(error)
        case .success(let text):
            guard let data = NovelRemoteCoverDecoder.decode(text) else {
                return .failure(TelegramEngineError("封面数据格式无法识别。"))
            }
            writeCover(data, id: messageId)
            rememberCover(data, id: messageId)
            return .success(data)
        }
    }

    private func messageURL(_ messageId: Int) -> URL {
        messagesDirectory.appendingPathComponent("\(messageId).json")
    }

    private func coverURL(_ messageId: Int) -> URL {
        coversDirectory.appendingPathComponent("\(messageId).img")
    }

    private func readMessage(_ messageId: Int) -> String? {
        guard let text = try? String(contentsOf: messageURL(messageId), encoding: .utf8), !text.isEmpty else {
            return nil
        }
        return text
    }

    private func writeMessage(_ text: String, id: Int) {
        try? text.write(to: messageURL(id), atomically: true, encoding: .utf8)
    }

    private func readCover(_ messageId: Int) -> Data? {
        guard let data = try? Data(contentsOf: coverURL(messageId)), !data.isEmpty else { return nil }
        return data
    }

    private func writeCover(_ data: Data, id: Int) {
        try? data.write(to: coverURL(id), options: .atomic)
    }

    private func rememberMessage(_ text: String, id: Int) {
        if memoryMessages[id] == nil { messageOrder.append(id) }
        memoryMessages[id] = text
        while messageOrder.count > messageLimit {
            let evicted = messageOrder.removeFirst()
            memoryMessages.removeValue(forKey: evicted)
        }
    }

    private func rememberCover(_ data: Data, id: Int) {
        if memoryCovers[id] == nil { coverOrder.append(id) }
        memoryCovers[id] = data
        while coverOrder.count > coverLimit {
            let evicted = coverOrder.removeFirst()
            memoryCovers.removeValue(forKey: evicted)
        }
    }
}

/// 解出来的封面图在内存里再留一份，滚动书架/重进详情时不必反复解码。
enum NovelRemoteCoverMemory {
    private static let cache: NSCache<NSNumber, UIImage> = {
        let cache = NSCache<NSNumber, UIImage>()
        cache.countLimit = 80
        return cache
    }()

    static func image(for messageId: Int) -> UIImage? {
        cache.object(forKey: NSNumber(value: messageId))
    }

    static func store(_ image: UIImage, for messageId: Int) {
        cache.setObject(image, forKey: NSNumber(value: messageId))
    }
}

enum NovelRemoteProgressStore {
    private static let prefix = "wenman.ios.novel.progress.v1."

    static func load(projectId: String) -> NovelRemoteProgress? {
        guard let data = UserDefaults.standard.data(forKey: prefix + projectId) else { return nil }
        return try? JSONDecoder().decode(NovelRemoteProgress.self, from: data)
    }

    static func save(projectId: String, chapterId: String, chapterNo: Int, percent: Double) {
        let clamped = min(max(percent.isFinite ? percent : 0, 0), 1)
        let progress = NovelRemoteProgress(
            chapterId: chapterId,
            chapterNo: chapterNo,
            percent: clamped,
            updatedAt: Int64((Date().timeIntervalSince1970 * 1000).rounded())
        )
        guard let data = try? JSONEncoder().encode(progress) else { return }
        UserDefaults.standard.set(data, forKey: prefix + projectId)
    }
}

// MARK: - 书架状态

@MainActor
final class NovelRemoteShelfModel: ObservableObject {
    @Published private(set) var projects: [NovelRemoteShelfProject] = []
    @Published private(set) var isLoading = false
    @Published private(set) var errorText: String?
    @Published private(set) var hasLoaded = false

    /// 上次成功刷新时的 AI 域 revision。
    private var aiRevision: String = ""
    private var isRefreshing = false

    init() {
        aiRevision =
            (try? String(contentsOf: NovelRemotePersistence.shelfRevisionURL, encoding: .utf8))?
            .trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        guard let data = try? Data(contentsOf: NovelRemotePersistence.shelfListURL),
            let cached = try? JSONDecoder().decode([NovelRemoteSyncItem].self, from: data)
        else { return }
        projects = NovelRemoteProjectBuilder.build(from: cached)
        hasLoaded = true
    }

    /// 书架出现时：磁盘缓存由 init 立即显示，这里只向引擎校验 AI revision；
    /// revision 没变就不请求 `ai_sync_list`，也不重写 shelf-list 文件。
    func loadIfNeeded() async {
        await refreshIfNeeded(force: false)
    }

    /// 下拉刷新、重试时向频道要一次最新列表。
    func refresh() async {
        await refreshIfNeeded(force: true)
    }

    private func refreshIfNeeded(force: Bool) async {
        guard !isRefreshing else { return }
        isRefreshing = true
        defer { isRefreshing = false }
        errorText = nil
        let live = await V5RevisionStore.shared.validateAiRevision()
        if !force, let live, !aiRevision.isEmpty, live == aiRevision, hasLoaded {
            return
        }
        isLoading = true
        defer { isLoading = false }
        let result = await TelegramEngineClient.call(
            ["action": "ai_sync_list"],
            as: [NovelRemoteSyncItem].self
        )
        switch result {
        case .success(let items):
            projects = NovelRemoteProjectBuilder.build(from: items)
            if let data = try? JSONEncoder().encode(items) {
                let existing = try? Data(contentsOf: NovelRemotePersistence.shelfListURL)
                if existing != data {
                    try? data.write(to: NovelRemotePersistence.shelfListURL, options: .atomic)
                }
            }
            if let live {
                aiRevision = live
                try? live.write(
                    to: NovelRemotePersistence.shelfRevisionURL,
                    atomically: true,
                    encoding: .utf8
                )
            } else {
                // 引擎 revision 校验失败但列表请求成功：清空本地 revision，下次重新校验。
                aiRevision = ""
                try? "".write(
                    to: NovelRemotePersistence.shelfRevisionURL,
                    atomically: true,
                    encoding: .utf8
                )
            }
            errorText = nil
        case .failure(let error):
            errorText = NovelRemoteErrorText.friendly(error.message)
        }
        hasLoaded = true
    }
}

// MARK: - 书架页

/// 「小说」Tab 的 AI 创作书架。无参构造，直接替换 OnboardingRootView 里的占位即可。
struct NovelShelfView: View {
    @StateObject private var model = NovelRemoteShelfModel()
    @State private var query = ""
    @State private var selectedProject: NovelRemoteShelfProject?

    private let columns = [
        GridItem(.flexible(), spacing: 14),
        GridItem(.flexible(), spacing: 14),
    ]

    private var visibleProjects: [NovelRemoteShelfProject] {
        let needle = query.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        guard !needle.isEmpty else { return model.projects }
        return model.projects.filter { $0.title.lowercased().contains(needle) }
    }

    var body: some View {
        VStack(spacing: 0) {
            header

            ShelfSearchField(text: $query, placeholder: "搜索小说")
                .padding(.horizontal, 14)
                .padding(.top, 10)
                .padding(.bottom, 10)

            if let error = model.errorText, !model.projects.isEmpty {
                inlineErrorBanner(error)
                    .padding(.horizontal, 14)
                    .padding(.bottom, 10)
            }

            ScrollView {
                Group {
                    if model.isLoading && model.projects.isEmpty {
                        loadingState
                    } else if let error = model.errorText, model.projects.isEmpty {
                        errorState(error)
                    } else if !model.hasLoaded && model.projects.isEmpty {
                        loadingState
                    } else if model.projects.isEmpty {
                        emptyState
                    } else if visibleProjects.isEmpty {
                        noMatchState
                    } else {
                        projectGrid
                    }
                }
                .frame(maxWidth: .infinity)
                .padding(.bottom, 100)
            }
            .scrollDismissesKeyboard(.interactively)
            .refreshable {
                await model.refresh()
            }
        }
        .background(Color.black.ignoresSafeArea())
        .task {
            await model.loadIfNeeded()
        }
        .onReceive(NotificationCenter.default.publisher(for: .v5LocalAiChanged)) { _ in
            Task { await model.loadIfNeeded() }
        }
        .fullScreenCover(item: $selectedProject) { project in
            NovelRemoteProjectDetailView(project: project)
        }
    }

    private var header: some View {
        HStack(alignment: .firstTextBaseline, spacing: 8) {
            VStack(alignment: .leading, spacing: 3) {
                Text("小说书架")
                    .font(.system(size: 22, weight: .bold))
                    .foregroundStyle(.white)
                Text("来自「文漫·AI 创作」频道")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            Spacer()
            HStack(spacing: 8) {
                if model.isLoading {
                    ProgressView()
                        .tint(.white)
                        .scaleEffect(0.75)
                }
                Text(model.hasLoaded ? "\(model.projects.count) 本" : "读取中")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
        }
        .padding(.horizontal, 18)
        .padding(.top, 8)
    }

    private var loadingState: some View {
        VStack(spacing: 12) {
            ProgressView()
                .tint(.white)
            Text("正在读取 AI 创作书架…")
                .font(.footnote)
                .foregroundStyle(.secondary)
        }
        .padding(.top, 90)
    }

    private func errorState(_ message: String) -> some View {
        VStack(spacing: 14) {
            Image(systemName: "exclamationmark.triangle")
                .font(.system(size: 30, weight: .semibold))
                .foregroundStyle(WenmanPalette.green.opacity(0.9))
            Text(message)
                .font(.subheadline)
                .foregroundStyle(Color.white.opacity(0.9))
                .multilineTextAlignment(.center)
                .lineSpacing(3)
            Button {
                Task { await model.refresh() }
            } label: {
                Text("重试")
                    .font(.subheadline.bold())
                    .foregroundStyle(.white)
                    .padding(.horizontal, 28)
                    .frame(height: 42)
                    .background(WenmanPalette.green.opacity(0.78), in: Capsule())
            }
            .buttonStyle(.plain)
            .accessibilityIdentifier("novelShelfRetryButton")
        }
        .padding(.horizontal, 28)
        .padding(.top, 76)
    }

    private var emptyState: some View {
        VStack(spacing: 12) {
            Image(systemName: "books.vertical")
                .font(.system(size: 32, weight: .semibold))
                .foregroundStyle(WenmanPalette.green.opacity(0.9))
            Text("书架还是空的")
                .font(.subheadline.weight(.semibold))
                .foregroundStyle(.white)
            Text("在桌面端或安卓的「文漫·AI 创作」里写小说并同步后，作品会出现在这里。")
                .font(.footnote)
                .foregroundStyle(.secondary)
                .multilineTextAlignment(.center)
                .lineSpacing(3)
            Button {
                Task { await model.refresh() }
            } label: {
                Text("刷新")
                    .font(.footnote.bold())
                    .foregroundStyle(.white)
                    .padding(.horizontal, 24)
                    .frame(height: 38)
                    .background(Color.white.opacity(0.10), in: Capsule())
            }
            .buttonStyle(.plain)
        }
        .padding(.horizontal, 28)
        .padding(.top, 76)
    }

    private var noMatchState: some View {
        Text("没有找到标题包含「\(query.trimmingCharacters(in: .whitespacesAndNewlines))」的小说。")
            .font(.subheadline)
            .foregroundStyle(.secondary)
            .multilineTextAlignment(.center)
            .padding(.horizontal, 24)
            .padding(.top, 80)
    }

    private func inlineErrorBanner(_ message: String) -> some View {
        HStack(spacing: 10) {
            Image(systemName: "exclamationmark.triangle.fill")
                .font(.caption)
                .foregroundStyle(.orange)
            Text(message)
                .font(.caption)
                .foregroundStyle(Color.white.opacity(0.85))
                .lineLimit(3)
                .multilineTextAlignment(.leading)
            Spacer(minLength: 0)
            Button {
                Task { await model.refresh() }
            } label: {
                Text("重试")
                    .font(.caption.bold())
                    .foregroundStyle(WenmanPalette.green)
                    .padding(.vertical, 4)
                    .padding(.horizontal, 6)
            }
            .buttonStyle(.plain)
        }
        .padding(12)
        .background(Color.white.opacity(0.06), in: RoundedRectangle(cornerRadius: 14, style: .continuous))
        .overlay(
            RoundedRectangle(cornerRadius: 14, style: .continuous)
                .stroke(Color.white.opacity(0.08), lineWidth: 1)
        )
    }

    private var projectGrid: some View {
        LazyVGrid(columns: columns, spacing: 16) {
            ForEach(visibleProjects) { project in
                projectCard(project)
            }
        }
        .padding(.horizontal, 14)
        .padding(.top, 4)
    }

    private func projectCard(_ project: NovelRemoteShelfProject) -> some View {
        Button {
            selectedProject = project
        } label: {
            VStack(alignment: .leading, spacing: 8) {
                GeometryReader { geometry in
                    NovelRemoteCoverView(
                        coverMessageId: project.coverMessageId,
                        title: project.title,
                        cornerRadius: 12,
                        fontSize: 30
                    )
                    .frame(width: geometry.size.width, height: geometry.size.width / 0.72)
                    .clipped()
                    .clipShape(RoundedRectangle(cornerRadius: 12, style: .continuous))
                }
                .aspectRatio(0.72, contentMode: .fit)

                Text(project.title)
                    .font(.subheadline.bold())
                    .foregroundStyle(.white)
                    .lineLimit(2)
                    .multilineTextAlignment(.leading)
                    .frame(height: 40, alignment: .topLeading)
                    .frame(maxWidth: .infinity, alignment: .leading)

                Text(cardMeta(project))
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
                    .frame(height: 16, alignment: .topLeading)
                    .frame(maxWidth: .infinity, alignment: .leading)
            }
            .padding(8)
            .background(Color.white.opacity(0.055), in: RoundedRectangle(cornerRadius: 16, style: .continuous))
            .overlay(
                RoundedRectangle(cornerRadius: 16, style: .continuous)
                    .stroke(Color.white.opacity(0.07), lineWidth: 1)
            )
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityIdentifier("novel-\(project.id)")
    }

    private func cardMeta(_ project: NovelRemoteShelfProject) -> String {
        let updated = NovelRemoteFormat.date(ms: project.manifest.updatedAt)
        return updated.isEmpty ? "AI 创作" : "更新于 \(updated)"
    }
}

/// AI 项目封面：有频道封面消息时从 Caches 读图/按需拉取，否则用标题生成的渐变占位。
struct NovelRemoteCoverView: View {
    let coverMessageId: Int?
    let title: String
    var cornerRadius: CGFloat = 12
    var fontSize: CGFloat = 34

    @State private var image: UIImage?

    var body: some View {
        ZStack {
            coverGradient(title)
            if let image = image {
                Image(uiImage: image)
                    .resizable()
                    .scaledToFill()
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
                    .clipped()
            } else {
                Text(coverInitial(title))
                    .font(.system(size: fontSize, weight: .bold))
                    .foregroundStyle(Color.white.opacity(0.88))
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .clipShape(RoundedRectangle(cornerRadius: cornerRadius, style: .continuous))
        .task(id: coverMessageId) {
            await loadCover()
        }
    }

    private func loadCover() async {
        guard let messageId = coverMessageId else {
            image = nil
            return
        }
        if let cached = NovelRemoteCoverMemory.image(for: messageId) {
            image = cached
            return
        }
        image = nil
        let result = await NovelRemoteCache.shared.coverImageData(messageId: messageId)
        guard !Task.isCancelled else { return }
        guard case .success(let data) = result else { return }
        guard let decoded = UIImage(data: data) else { return }
        NovelRemoteCoverMemory.store(decoded, for: messageId)
        image = decoded
    }

    private func coverInitial(_ title: String) -> String {
        let trimmed = title.trimmingCharacters(in: .whitespacesAndNewlines)
        return trimmed.isEmpty ? "文" : String(trimmed.prefix(1))
    }

    private func coverGradient(_ title: String) -> LinearGradient {
        let palettes: [[Color]] = [
            [Color(red: 0.16, green: 0.34, blue: 0.26), Color(red: 0.05, green: 0.12, blue: 0.10)],
            [Color(red: 0.22, green: 0.32, blue: 0.62), Color(red: 0.12, green: 0.16, blue: 0.35)],
            [Color(red: 0.35, green: 0.20, blue: 0.45), Color(red: 0.15, green: 0.09, blue: 0.28)],
            [Color(red: 0.45, green: 0.29, blue: 0.18), Color(red: 0.23, green: 0.12, blue: 0.08)],
        ]
        let seed = title.unicodeScalars.reduce(0) { ($0 + Int($1.value)) % palettes.count }
        return LinearGradient(colors: palettes[seed], startPoint: .topLeading, endPoint: .bottomTrailing)
    }
}

// MARK: - 项目详情（目录 / 继续阅读）

struct NovelRemoteProjectDetailView: View {
    let project: NovelRemoteShelfProject
    @Environment(\.dismiss) private var dismiss

    @State private var manifest: NovelRemoteManifest?
    @State private var chapters: [NovelRemoteChapterRef] = []
    @State private var isLoadingManifest = false
    @State private var manifestError: String?
    @State private var localProgress: NovelRemoteProgress?
    @State private var readerLaunch: NovelRemoteReaderLaunch?

    var body: some View {
        ZStack {
            Color.black.ignoresSafeArea()
            ScrollView {
                VStack(alignment: .leading, spacing: 16) {
                    topBar
                    if let manifest = manifest {
                        header(manifest)
                        if let manifestError = manifestError {
                            inlineErrorBanner(manifestError)
                        }
                        progressCard
                        chapterSection
                    } else if isLoadingManifest || manifestError == nil {
                        loadingView
                    } else if let manifestError = manifestError {
                        errorState(manifestError)
                    }
                }
                .padding(20)
                .padding(.bottom, 32)
            }
        }
        .statusBar(hidden: true)
        .preferredColorScheme(.dark)
        .task(id: project.id) {
            await loadManifest(forceRefresh: false)
        }
        .fullScreenCover(item: $readerLaunch, onDismiss: {
            localProgress = NovelRemoteProgressStore.load(projectId: project.id)
        }) { launch in
            NovelRemoteReaderView(launch: launch)
        }
    }

    private var topBar: some View {
        HStack(spacing: 4) {
            Button {
                dismiss()
            } label: {
                Image(systemName: "chevron.left")
                    .font(.system(size: 18, weight: .semibold))
                    .foregroundStyle(.white)
                    .padding(8)
            }
            .buttonStyle(.plain)
            .accessibilityIdentifier("novelDetailBackButton")

            Spacer()

            Text("AI 创作 · 小说")
                .font(.footnote)
                .foregroundStyle(.secondary)

            Spacer()

            Button {
                Task { await loadManifest(forceRefresh: true) }
            } label: {
                Image(systemName: "arrow.clockwise")
                    .font(.system(size: 16, weight: .semibold))
                    .foregroundStyle(Color.white.opacity(0.85))
                    .padding(8)
            }
            .buttonStyle(.plain)
            .disabled(isLoadingManifest)
            .opacity(isLoadingManifest ? 0.4 : 1)
            .accessibilityIdentifier("novelDetailReloadButton")
        }
    }

    private var loadingView: some View {
        VStack(spacing: 12) {
            ProgressView()
                .tint(.white)
            Text("正在读取目录…")
                .font(.footnote)
                .foregroundStyle(.secondary)
        }
        .frame(maxWidth: .infinity)
        .padding(.top, 70)
    }

    private func header(_ manifest: NovelRemoteManifest) -> some View {
        HStack(alignment: .top, spacing: 16) {
            NovelRemoteCoverView(
                coverMessageId: project.coverMessageId,
                title: displayTitle,
                cornerRadius: 14,
                fontSize: 34
            )
            .frame(width: 108, height: 150)
            .clipped()
            .clipShape(RoundedRectangle(cornerRadius: 14, style: .continuous))

            VStack(alignment: .leading, spacing: 8) {
                Text(displayTitle)
                    .font(.system(size: 22, weight: .bold))
                    .foregroundStyle(.white)
                    .fixedSize(horizontal: false, vertical: true)
                if let theme = manifest.theme?.trimmingCharacters(in: .whitespacesAndNewlines),
                    !theme.isEmpty
                {
                    Text(theme)
                        .font(.footnote)
                        .foregroundStyle(.secondary)
                        .lineLimit(4)
                        .fixedSize(horizontal: false, vertical: true)
                }
                Text(metaText(manifest))
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
            Spacer(minLength: 0)
        }
    }

    private var displayTitle: String {
        if let title = manifest?.title?.trimmingCharacters(in: .whitespacesAndNewlines), !title.isEmpty {
            return title
        }
        return project.title
    }

    private func metaText(_ manifest: NovelRemoteManifest) -> String {
        var parts: [String] = ["\(chapters.count) 章"]
        let device = project.manifest.device.trimmingCharacters(in: .whitespacesAndNewlines)
        if !device.isEmpty { parts.append(device) }
        let updated = NovelRemoteFormat.date(ms: manifest.updatedAt ?? project.manifest.updatedAt)
        if !updated.isEmpty { parts.append("更新于 \(updated)") }
        return parts.joined(separator: " · ")
    }

    private var progressCard: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack(alignment: .top, spacing: 10) {
                Image(systemName: "bookmark.fill")
                    .font(.system(size: 13, weight: .semibold))
                    .foregroundStyle(WenmanPalette.green)
                    .padding(.top, 2)
                if let resume = resume, chapters.indices.contains(resume.chapterIndex) {
                    let chapter = chapters[resume.chapterIndex]
                    VStack(alignment: .leading, spacing: 3) {
                        Text("上次读到 · 第 \(chapter.no) 章")
                            .font(.footnote.weight(.semibold))
                            .foregroundStyle(.white)
                        Text(progressSubtitle(resume: resume, chapter: chapter))
                            .font(.caption)
                            .foregroundStyle(.secondary)
                            .lineLimit(2)
                    }
                } else {
                    Text(chapters.isEmpty ? "作品还没有章节" : "还没有阅读记录")
                        .font(.footnote.weight(.semibold))
                        .foregroundStyle(Color.white.opacity(0.9))
                        .padding(.top, 1)
                }
                Spacer(minLength: 0)
            }

            Button {
                startReading()
            } label: {
                HStack(spacing: 8) {
                    Image(systemName: "play.fill")
                        .font(.caption)
                    Text(primaryButtonTitle)
                        .font(.subheadline.bold())
                }
                .foregroundStyle(.white)
                .frame(maxWidth: .infinity)
                .frame(height: 46)
                .background(
                    chapters.isEmpty ? Color.white.opacity(0.12) : WenmanPalette.green.opacity(0.78),
                    in: Capsule()
                )
            }
            .buttonStyle(.plain)
            .disabled(chapters.isEmpty)
            .accessibilityIdentifier("novelStartReadingButton")
        }
        .padding(14)
        .background(Color.white.opacity(0.06), in: RoundedRectangle(cornerRadius: 16, style: .continuous))
        .overlay(
            RoundedRectangle(cornerRadius: 16, style: .continuous)
                .stroke(Color.white.opacity(0.08), lineWidth: 1)
        )
    }

    private var primaryButtonTitle: String {
        if let resume = resume, chapters.indices.contains(resume.chapterIndex) {
            return "继续阅读 · 第 \(chapters[resume.chapterIndex].no) 章"
        }
        return "开始阅读"
    }

    private func progressSubtitle(resume: NovelRemoteResume, chapter: NovelRemoteChapterRef) -> String {
        var parts: [String] = [NovelRemoteChapterText.title(no: chapter.no, title: chapter.title)]
        if resume.percent > 0.005 {
            parts.append("已读 \(NovelRemoteFormat.percent(resume.percent))%")
        }
        return parts.joined(separator: " · ")
    }

    /// 本机进度与 manifest 里的 readingPos 取 updatedAt 更新的一份；章节已不存在时自动退回另一份。
    private var resume: NovelRemoteResume? {
        guard !chapters.isEmpty else { return nil }
        var best: NovelRemoteResume?
        if let local = localProgress,
            let index = chapters.firstIndex(where: { $0.id == local.chapterId })
        {
            best = NovelRemoteResume(
                chapterIndex: index,
                percent: clampedPercent(local.percent),
                updatedAt: local.updatedAt
            )
        }
        if let position = manifest?.readingPos, let index = chapterIndex(forNo: position.chapterNo) {
            let candidate = NovelRemoteResume(
                chapterIndex: index,
                percent: clampedPercent(position.percent),
                updatedAt: position.updatedAt ?? 0
            )
            if best == nil || candidate.updatedAt > (best?.updatedAt ?? 0) {
                best = candidate
            }
        }
        if best == nil, let lastNo = manifest?.lastReadChapterNo, let index = chapterIndex(forNo: lastNo) {
            best = NovelRemoteResume(chapterIndex: index, percent: 0, updatedAt: 0)
        }
        return best
    }

    private func clampedPercent(_ value: Double?) -> Double {
        guard let value = value, value.isFinite else { return 0 }
        return min(max(value, 0), 1)
    }

    private func chapterIndex(forNo no: Int?) -> Int? {
        guard let no = no else { return nil }
        return chapters.firstIndex(where: { $0.no == no })
    }

    private var chapterSection: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack(alignment: .firstTextBaseline) {
                Text("目录")
                    .font(.headline)
                    .foregroundStyle(.white)
                Spacer()
                Text("\(chapters.count) 章")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            .padding(.top, 4)

            if chapters.isEmpty {
                Text("这本作品还没有章节。")
                    .font(.subheadline)
                    .foregroundStyle(.secondary)
                    .frame(maxWidth: .infinity, alignment: .center)
                    .padding(.vertical, 28)
            } else {
                LazyVStack(spacing: 8) {
                    ForEach(chapters.indices, id: \.self) { index in
                        chapterRow(index)
                    }
                }
            }
        }
    }

    private func chapterRow(_ index: Int) -> some View {
        let chapter = chapters[index]
        let isCurrent = resume?.chapterIndex == index
        let percent = isCurrent ? (resume?.percent ?? 0) : 0
        return Button {
            openChapter(index)
        } label: {
            HStack(alignment: .center, spacing: 12) {
                Text("\(chapter.no)")
                    .font(.caption.weight(.bold))
                    .foregroundStyle(isCurrent ? WenmanPalette.green : Color.white.opacity(0.82))
                    .frame(width: 32, height: 32)
                    .background(
                        isCurrent ? WenmanPalette.green.opacity(0.16) : Color.white.opacity(0.07),
                        in: RoundedRectangle(cornerRadius: 10, style: .continuous)
                    )

                VStack(alignment: .leading, spacing: 4) {
                    Text(NovelRemoteChapterText.title(no: chapter.no, title: chapter.title))
                        .font(.subheadline.weight(isCurrent ? .semibold : .regular))
                        .foregroundStyle(.white)
                        .lineLimit(2)
                        .multilineTextAlignment(.leading)
                    if isCurrent {
                        HStack(spacing: 8) {
                            Text("上次读到")
                                .font(.caption2.weight(.semibold))
                                .foregroundStyle(WenmanPalette.green)
                            if percent > 0.005 {
                                ProgressView(value: min(max(percent, 0), 1))
                                    .progressViewStyle(.linear)
                                    .tint(WenmanPalette.green)
                                    .frame(width: 70)
                                Text("\(NovelRemoteFormat.percent(percent))%")
                                    .font(.caption2)
                                    .foregroundStyle(.secondary)
                            }
                        }
                    }
                }

                Spacer(minLength: 0)

                Image(systemName: "chevron.right")
                    .font(.caption2.weight(.semibold))
                    .foregroundStyle(Color.white.opacity(0.3))
            }
            .padding(.horizontal, 12)
            .padding(.vertical, 10)
            .background(
                Color.white.opacity(isCurrent ? 0.09 : 0.045),
                in: RoundedRectangle(cornerRadius: 14, style: .continuous)
            )
            .overlay(
                RoundedRectangle(cornerRadius: 14, style: .continuous)
                    .stroke(
                        isCurrent ? WenmanPalette.green.opacity(0.45) : Color.white.opacity(0.05),
                        lineWidth: 1
                    )
            )
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityIdentifier("novelChapter-\(chapter.id)")
    }

    private func inlineErrorBanner(_ message: String) -> some View {
        HStack(spacing: 10) {
            Image(systemName: "exclamationmark.triangle.fill")
                .font(.caption)
                .foregroundStyle(.orange)
            Text(message)
                .font(.caption)
                .foregroundStyle(Color.white.opacity(0.85))
                .lineLimit(3)
                .multilineTextAlignment(.leading)
            Spacer(minLength: 0)
            Button {
                Task { await loadManifest(forceRefresh: true) }
            } label: {
                Text("重试")
                    .font(.caption.bold())
                    .foregroundStyle(WenmanPalette.green)
            }
            .buttonStyle(.plain)
        }
        .padding(12)
        .background(Color.white.opacity(0.06), in: RoundedRectangle(cornerRadius: 14, style: .continuous))
    }

    private func errorState(_ message: String) -> some View {
        VStack(spacing: 14) {
            Image(systemName: "exclamationmark.triangle")
                .font(.system(size: 30, weight: .semibold))
                .foregroundStyle(WenmanPalette.green.opacity(0.9))
            Text(message)
                .font(.subheadline)
                .foregroundStyle(Color.white.opacity(0.9))
                .multilineTextAlignment(.center)
                .lineSpacing(3)
            Button {
                Task { await loadManifest(forceRefresh: true) }
            } label: {
                Text("重试")
                    .font(.subheadline.bold())
                    .foregroundStyle(.white)
                    .padding(.horizontal, 28)
                    .frame(height: 42)
                    .background(WenmanPalette.green.opacity(0.78), in: Capsule())
            }
            .buttonStyle(.plain)
        }
        .frame(maxWidth: .infinity)
        .padding(.top, 50)
        .padding(.horizontal, 8)
    }

    private func loadManifest(forceRefresh: Bool) async {
        isLoadingManifest = true
        manifestError = nil
        localProgress = NovelRemoteProgressStore.load(projectId: project.id)
        let projectId = project.id
        let updatedAt = project.manifest.updatedAt
        let messageId = project.manifest.messageId
        if !forceRefresh,
            let cached = NovelManifestCache.shared.entry(
                projectId: projectId,
                updatedAt: updatedAt,
                messageId: messageId
            )
        {
            // SWR：先立即显示缓存目录，再向引擎校验 AI revision；没变就直接返回。
            manifest = cached.manifest
            chapters = cached.chapters
            let live = await V5RevisionStore.shared.validateAiRevision()
            guard !Task.isCancelled else { return }
            if let live {
                if live == cached.revision {
                    isLoadingManifest = false
                    return
                }
                NovelManifestCache.shared.touchRevision(
                    projectId: projectId,
                    updatedAt: updatedAt,
                    messageId: messageId,
                    revision: live
                )
            } else {
                // 校验失败时保留已显示的缓存，不因为一次引擎抖动把目录换成错误页。
                isLoadingManifest = false
                return
            }
        }
        let result = await NovelRemoteCache.shared.messageText(
            messageId: messageId,
            forceRefresh: forceRefresh
        )
        guard !Task.isCancelled else { return }
        switch result {
        case .success(let text):
            guard let parsed = NovelRemoteManifestParser.parse(text) else {
                manifestError = "目录数据格式无法识别，请稍后重试。"
                isLoadingManifest = false
                return
            }
            let parsedChapters = NovelRemoteManifestParser.chapters(from: parsed)
            manifest = parsed
            chapters = parsedChapters
            NovelManifestCache.shared.store(
                projectId: projectId,
                updatedAt: updatedAt,
                messageId: messageId,
                revision: V5RevisionStore.shared.ai,
                text: text,
                manifest: parsed,
                chapters: parsedChapters
            )
            isLoadingManifest = false
        case .failure(let error):
            manifestError = NovelRemoteErrorText.friendly(error.message)
            isLoadingManifest = false
        }
    }

    private func openChapter(_ index: Int) {
        guard chapters.indices.contains(index) else { return }
        let percent = resume?.chapterIndex == index ? (resume?.percent ?? 0) : 0
        openReader(chapterIndex: index, percent: percent)
    }

    private func startReading() {
        guard !chapters.isEmpty else { return }
        if let resume = resume, chapters.indices.contains(resume.chapterIndex) {
            openReader(chapterIndex: resume.chapterIndex, percent: resume.percent)
        } else {
            openReader(chapterIndex: 0, percent: 0)
        }
    }

    private func openReader(chapterIndex: Int, percent: Double) {
        guard chapters.indices.contains(chapterIndex) else { return }
        readerLaunch = NovelRemoteReaderLaunch(
            projectId: project.id,
            projectTitle: displayTitle,
            chapters: chapters,
            chapterMessages: project.chapterMessages,
            startIndex: chapterIndex,
            startPercent: min(max(percent.isFinite ? percent : 0, 0), 1)
        )
    }
}

// MARK: - 文字阅读器

struct NovelRemoteReaderView: View {
    let launch: NovelRemoteReaderLaunch
    @Environment(\.dismiss) private var dismiss
    @Environment(\.scenePhase) private var scenePhase
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @StateObject private var model: NovelReaderViewModel
    @AppStorage(NovelReaderDefaults.fontSizeKey) private var fontSize: Double = 19
    @AppStorage(NovelReaderDefaults.lineSpacingKey) private var lineSpacing: Double = 8
    @AppStorage(NovelReaderDefaults.modeKey) private var modeRaw: String =
        NovelReaderMode.vertical.rawValue
    @AppStorage(NovelReaderDefaults.chineseFontKey) private var chineseFontID: String = "system"
    @AppStorage(NovelReaderDefaults.latinFontKey) private var latinFontID: String = "timesNewRoman"
    @AppStorage(NovelReaderDefaults.pageAnimationKey) private var pageAnimationRaw: String =
        NovelReaderPageAnimation.pageCurl.rawValue
    @State private var showToolbar = false
    @State private var showChapters = false
    @State private var showSettings = false

    init(launch: NovelRemoteReaderLaunch) {
        self.launch = launch
        _model = StateObject(wrappedValue: NovelReaderViewModel(launch: launch))
    }

    private var mode: NovelReaderMode {
        NovelReaderMode(rawValue: modeRaw) ?? .vertical
    }

    private var options: NovelReaderOptions {
        NovelReaderOptions(
            fontSize: fontSize,
            lineSpacing: lineSpacing,
            chineseFontID: chineseFontID,
            latinFontID: latinFontID,
            mode: mode
        )
    }

    private var pageAnimation: NovelReaderPageAnimation {
        NovelReaderPageAnimation(rawValue: pageAnimationRaw) ?? .pageCurl
    }

    private struct LayoutConfig: Hashable {
        let fontSize: Double
        let lineSpacing: Double
        let chineseFontID: String
        let latinFontID: String
        let modeRaw: String
        let width: Int
        let height: Int
    }

    var body: some View {
        GeometryReader { geo in
            // 正文区域尺寸在所有模式下都保持固定：工具栏是 overlay，显隐和翻页
            // 都不会触发重排；分页尺寸也直接从这里来，翻页与绘制完全一致。
            let textSize = CGSize(
                width: max(geo.size.width - 44, 80),
                height: max(geo.size.height - 82 - 124, 80)
            )
            let config = LayoutConfig(
                fontSize: fontSize,
                lineSpacing: lineSpacing,
                chineseFontID: chineseFontID,
                latinFontID: latinFontID,
                modeRaw: modeRaw,
                width: Int(geo.size.width.rounded()),
                height: Int(geo.size.height.rounded())
            )
            ZStack {
                Color.black.ignoresSafeArea()

                if mode == .vertical {
                    NovelVerticalReaderContent(
                        model: model,
                        status: model.status,
                        options: options,
                        viewportWidth: geo.size.width,
                        viewportHeight: geo.size.height,
                        onToggleToolbar: toggleToolbar
                    )
                } else {
                    NovelPagedReaderContainer(
                        model: model,
                        pageTextSize: textSize,
                        pageAnimation: pageAnimation,
                        onToggleToolbar: toggleToolbar
                    )
                }

                // 首屏 loading/error 只由这个小子视图观察 status 与 model 并决定是否显示，
                // loading/errors 的发布不会带动整个阅读器 body 重算。
                NovelReaderLoadStateOverlay(
                    model: model,
                    status: model.status,
                    mode: mode,
                    loading: { firstLoadingView },
                    failure: { error in firstLoadErrorView(error) }
                )

                VStack(spacing: 0) {
                    if showToolbar {
                        readerTopBar
                            .transition(.move(edge: .top).combined(with: .opacity))
                    }
                    Spacer(minLength: 0)
                    if showToolbar {
                        readerBottomBar
                            .transition(.move(edge: .bottom).combined(with: .opacity))
                    }
                }
                .animation(
                    reduceMotion ? nil : .easeInOut(duration: 0.2),
                    value: showToolbar
                )
            }
            .task(id: config) {
                let currentOptions = options
                if !model.started {
                    await model.start(options: currentOptions, pageSize: textSize)
                } else {
                    await model.updateConfiguration(options: currentOptions, pageSize: textSize)
                }
            }
        }
        .preferredColorScheme(.dark)
        .statusBar(hidden: true)
        .persistentSystemOverlays(.hidden)
        .onDisappear {
            model.saveProgress()
        }
        .onChange(of: scenePhase) { phase in
            if phase != .active { model.saveProgress() }
        }
        .sheet(isPresented: $showChapters) {
            chapterDrawer
        }
        .sheet(isPresented: $showSettings) {
            settingsSheet
        }
    }

    private var firstLoadingView: some View {
        VStack(spacing: 12) {
            ProgressView()
                .tint(.white)
            Text(firstLoadingText)
                .font(.footnote)
                .foregroundStyle(.secondary)
        }
        .padding(.horizontal, 22)
        .padding(.vertical, 16)
        .background(
            .ultraThinMaterial,
            in: RoundedRectangle(cornerRadius: 16, style: .continuous)
        )
    }

    private var firstLoadingText: String {
        if model.chapters.indices.contains(model.chapterIndex) {
            return "正在加载第 \(model.chapters[model.chapterIndex].no) 章…"
        }
        return "正在加载章节…"
    }

    private func firstLoadErrorView(_ message: String) -> some View {
        VStack(spacing: 14) {
            Image(systemName: "exclamationmark.triangle")
                .font(.system(size: 28, weight: .semibold))
                .foregroundStyle(WenmanPalette.green.opacity(0.9))
            Text(message)
                .font(.subheadline)
                .foregroundStyle(Color.white.opacity(0.9))
                .multilineTextAlignment(.center)
                .lineSpacing(3)
            Button {
                Task { _ = await model.retryChapter(model.chapterIndex) }
            } label: {
                Text("重试")
                    .font(.subheadline.bold())
                    .foregroundStyle(.white)
                    .padding(.horizontal, 28)
                    .frame(height: 42)
                    .background(WenmanPalette.green.opacity(0.78), in: Capsule())
            }
            .buttonStyle(.plain)
        }
        .padding(22)
        .frame(maxWidth: 320)
        .background(
            .ultraThinMaterial,
            in: RoundedRectangle(cornerRadius: 18, style: .continuous)
        )
        .padding(.horizontal, 24)
    }

    private func toggleToolbar() {
        withAnimation(reduceMotion ? nil : .easeInOut(duration: 0.2)) {
            showToolbar.toggle()
        }
    }

    private func selectMode(_ newMode: NovelReaderMode) {
        guard modeRaw != newMode.rawValue else { return }
        modeRaw = newMode.rawValue
    }

    private var readerTopBar: some View {
        HStack(spacing: 2) {
            Button {
                model.saveProgress()
                dismiss()
            } label: {
                Image(systemName: "chevron.left")
                    .font(.system(size: 17, weight: .semibold))
                    .foregroundStyle(.white)
                    .frame(width: 40, height: 40)
                    .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityIdentifier("novelReaderBackButton")

            Spacer(minLength: 2)

            Text(launch.projectTitle)
                .font(.footnote.weight(.semibold))
                .foregroundStyle(Color.white.opacity(0.86))
                .lineLimit(1)

            Spacer(minLength: 2)

            Menu {
                ForEach(NovelReaderMode.allCases) { option in
                    Button {
                        selectMode(option)
                    } label: {
                        if option == mode {
                            Label(option.title, systemImage: "checkmark")
                        } else {
                            Text(option.title)
                        }
                    }
                }
            } label: {
                Image(systemName: mode.icon)
                    .font(.system(size: 16, weight: .semibold))
                    .foregroundStyle(.white)
                    .frame(width: 40, height: 40)
                    .contentShape(Rectangle())
            }
            .accessibilityIdentifier("novelReaderModeButton")
            .accessibilityLabel("阅读方式")

            Button {
                showChapters = true
            } label: {
                Image(systemName: "list.bullet")
                    .font(.system(size: 16, weight: .semibold))
                    .foregroundStyle(.white)
                    .frame(width: 40, height: 40)
                    .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityIdentifier("novelReaderCatalogButton")

            Button {
                showSettings = true
            } label: {
                Image(systemName: "textformat")
                    .font(.system(size: 17, weight: .semibold))
                    .foregroundStyle(.white)
                    .frame(width: 40, height: 40)
                    .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityIdentifier("novelReaderSettingsButton")
        }
        .padding(.horizontal, 8)
        .padding(.vertical, 4)
        .background(.ultraThinMaterial)
    }

    private var readerBottomBar: some View {
        NovelReaderBottomBar(
            model: model,
            relay: model.progressRelay,
            onPrevious: {
                let target = model.chapterIndex - 1
                Task { await model.jump(to: target, percent: 0) }
            },
            onNext: {
                let target = model.chapterIndex + 1
                Task { await model.jump(to: target, percent: 0) }
            }
        )
    }

    private var chapterDrawer: some View {
        NovelRemoteChapterDrawer(
            chapters: model.chapters,
            currentIndex: model.chapterIndex
        ) { index in
            Task { await model.jump(to: index, percent: 0) }
        }
        .presentationDetents([.large])
        .presentationDragIndicator(.visible)
    }

    private var settingsSheet: some View {
        NovelRemoteReaderSettingsView(
            fontSize: $fontSize,
            lineSpacing: $lineSpacing,
            modeRaw: $modeRaw,
            chineseFontID: $chineseFontID,
            latinFontID: $latinFontID,
            pageAnimationRaw: $pageAnimationRaw
        )
        .presentationDetents([.medium, .large])
        .presentationDragIndicator(.visible)
    }
}

// MARK: - 上下滚动连续章节

private enum NovelReaderScrollSpace {
    static let name = "wenmanNovelReaderScroll"
}

private struct NovelChapterFrameKey: PreferenceKey {
    static var defaultValue: [Int: CGRect] = [:]

    static func reduce(value: inout [Int: CGRect], nextValue: () -> [Int: CGRect]) {
        value.merge(nextValue(), uniquingKeysWith: { _, new in new })
    }
}

/// 章节 frame 只用于计算阅读位置，不需要触发 SwiftUI 重绘；放进引用盒子，
/// 避免滚动时每帧改 @State 导致整章正文重新 diff。
private final class NovelChapterFrameStore {
    var frames: [Int: CGRect] = [:]
    var lastOrderFirst: Int?
}

/// 首屏加载/错误 overlay：单独观察 `status`，loading/errors 变化只重算这个小子视图，
/// 不会让整个阅读器（正文 + 工具栏 + 翻页容器）重新计算 body。
private struct NovelReaderLoadStateOverlay<Loading: View, Failure: View>: View {
    @ObservedObject var model: NovelReaderViewModel
    @ObservedObject var status: NovelReaderStatusRelay
    let mode: NovelReaderMode
    let loading: () -> Loading
    let failure: (String) -> Failure

    init(
        model: NovelReaderViewModel,
        status: NovelReaderStatusRelay,
        mode: NovelReaderMode,
        @ViewBuilder loading: @escaping () -> Loading,
        @ViewBuilder failure: @escaping (String) -> Failure
    ) {
        self.model = model
        self.status = status
        self.mode = mode
        self.loading = loading
        self.failure = failure
    }

    var body: some View {
        if model.loaded[model.chapterIndex] == nil {
            if let error = status.errors[model.chapterIndex] {
                failure(error)
            } else {
                loading()
            }
        } else if mode == .paged, model.pageList.isEmpty {
            loading()
        }
    }
}

private struct NovelVerticalReaderContent: View {
    @ObservedObject var model: NovelReaderViewModel
    let status: NovelReaderStatusRelay
    let options: NovelReaderOptions
    let viewportWidth: CGFloat
    let viewportHeight: CGFloat
    let onToggleToolbar: () -> Void
    @State private var frameStore = NovelChapterFrameStore()

    private var typography: NovelReaderTypography.Options {
        NovelReaderTypography.options(
            fontSize: options.fontSize,
            lineSpacing: options.lineSpacing,
            chineseFontID: options.chineseFontID,
            latinFontID: options.latinFontID
        )
    }

    var body: some View {
        ScrollViewReader { proxy in
            ScrollView {
                LazyVStack(alignment: .leading, spacing: 0) {
                    if let first = model.order.first, first > 0 {
                        NovelPreviousChapterStatusView(
                            model: model,
                            status: status,
                            first: first
                        )
                    }
                    ForEach(model.order, id: \.self) { index in
                        NovelVerticalChapterSection(
                            model: model,
                            status: status,
                            index: index,
                            options: options
                        )
                    }
                    NovelChapterTailView(model: model, status: status)
                }
                .padding(.horizontal, 22)
                .padding(.top, 82)
                .padding(.bottom, 124)
            }
            .coordinateSpace(name: NovelReaderScrollSpace.name)
            .onPreferenceChange(NovelChapterFrameKey.self) { frames in
                frameStore.frames = frames
                reportPosition()
            }
            .simultaneousGesture(
                SpatialTapGesture()
                    .onEnded { value in
                        let x = value.location.x
                        if x > viewportWidth * 0.32, x < viewportWidth * 0.68 {
                            onToggleToolbar()
                        }
                    }
            )
            .onAppear {
                if frameStore.lastOrderFirst == nil {
                    frameStore.lastOrderFirst = model.order.first
                }
                DispatchQueue.main.asyncAfter(deadline: .now() + 0.12) {
                    consumeScrollRequest(proxy)
                }
            }
            .onChange(of: model.scrollRequest) { _ in
                DispatchQueue.main.asyncAfter(deadline: .now() + 0.06) {
                    consumeScrollRequest(proxy)
                }
            }
            .onChange(of: model.order) { newOrder in
                handleOrderChange(newOrder, proxy: proxy)
            }
        }
    }

    private func handleOrderChange(_ newOrder: [Int], proxy: ScrollViewProxy) {
        let oldFirst = frameStore.lastOrderFirst
        let newFirst = newOrder.first
        frameStore.lastOrderFirst = newFirst
        guard let oldFirst, let newFirst,
            newFirst < oldFirst,
            newOrder.contains(oldFirst)
        else { return }
        // 向上接续时上一章插到了窗口头部，内容整体下移；把刚才正在读的章节
        // 重新对齐到视口顶部，阅读位置不跳。
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.06) {
            proxy.scrollTo("chapter-\(oldFirst)", anchor: .top)
        }
    }

    private func consumeScrollRequest(_ proxy: ScrollViewProxy) {
        guard let request = model.scrollRequest,
            model.loaded[request.chapter] != nil
        else { return }
        let target = targetID(for: request)
        // 刚加载完的章节可能还没进入 LazyVStack 的布局，稍后再补一次。
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.02) {
            proxy.scrollTo(target, anchor: .top)
        }
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.22) {
            proxy.scrollTo(target, anchor: .top)
        }
    }

    private func targetID(for request: NovelScrollRequest) -> String {
        guard let chapter = model.loaded[request.chapter],
            !chapter.paragraphs.isEmpty,
            request.percent > 0.002
        else { return "chapter-\(request.chapter)" }
        let count = chapter.paragraphs.count
        let index = min(
            max(Int(request.percent * Double(count)), 0),
            count - 1
        )
        return "p-\(request.chapter)-\(index)"
    }

    private func reportPosition() {
        let chapterFrames = frameStore.frames
        let ordered = model.order.filter { chapterFrames[$0] != nil }
        guard !ordered.isEmpty else { return }
        // 阅读锚点放在可视区域上方偏下一点：锚点越过哪一章的顶边，就算读到哪一章。
        let anchor = min(viewportHeight * 0.18, 150)
        var visible = ordered[0]
        for index in ordered {
            if let frame = chapterFrames[index], frame.minY <= anchor {
                visible = index
            }
        }
        let frame = chapterFrames[visible] ?? .zero
        let value: Double
        if frame.height <= viewportHeight {
            value = frame.minY < 0 ? 1 : 0
        } else {
            let denominator = max(frame.height - viewportHeight, 1)
            value = Double(min(max((anchor - frame.minY) / denominator, 0), 1))
        }
        model.verticalPositionDidChange(index: visible, percent: value)
    }
}

/// 单章正文。只观察 ViewModel（loaded/滚动相关发布）；loading/errors 发布由
/// `NovelChapterPlaceholderView` / 页脚小视图各自观察，不触达这里。
private struct NovelVerticalChapterSection: View {
    @ObservedObject var model: NovelReaderViewModel
    let status: NovelReaderStatusRelay
    let index: Int
    let options: NovelReaderOptions

    var body: some View {
        if let chapter = model.loaded[index] {
            VStack(alignment: .leading, spacing: 0) {
                VStack(alignment: .leading, spacing: 10) {
                    Text(model.launch.projectTitle)
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(WenmanPalette.green)
                        .lineLimit(1)
                    Text(
                        model.verticalParagraph(
                            chapterIndex: index,
                            paragraphIndex: -1,
                            text: chapter.heading,
                            options: options,
                            bold: true,
                            sizeDelta: 8
                        )
                    )
                    .foregroundStyle(.white)
                    .lineSpacing(4)
                    .fixedSize(horizontal: false, vertical: true)
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(.bottom, 24)

                if chapter.paragraphs.isEmpty {
                    Text("这一章还没有正文。")
                        .font(.subheadline)
                        .foregroundStyle(.secondary)
                        .padding(.vertical, 24)
                } else {
                    ForEach(chapter.paragraphs.indices, id: \.self) { paragraphIndex in
                        Text(
                            model.verticalParagraph(
                                chapterIndex: index,
                                paragraphIndex: paragraphIndex,
                                text: chapter.paragraphs[paragraphIndex],
                                options: options
                            )
                        )
                        .foregroundStyle(Color.white.opacity(0.9))
                        .lineSpacing(CGFloat(options.lineSpacing))
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .fixedSize(horizontal: false, vertical: true)
                        .padding(.bottom, CGFloat(options.lineSpacing) + 10)
                        .id("p-\(index)-\(paragraphIndex)")
                    }
                }
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .id("chapter-\(index)")
            .background(
                GeometryReader { geometry in
                    Color.clear.preference(
                        key: NovelChapterFrameKey.self,
                        value: [
                            index: geometry.frame(in: .named(NovelReaderScrollSpace.name))
                        ]
                    )
                }
            )
        } else {
            NovelChapterPlaceholderView(
                status: status,
                index: index,
                chapterNo: model.chapters.indices.contains(index)
                    ? model.chapters[index].no
                    : index + 1,
                retry: { Task { _ = await model.retryChapter(index) } }
            )
        }
    }
}

private struct NovelChapterPlaceholderView: View {
    @ObservedObject var status: NovelReaderStatusRelay
    let index: Int
    let chapterNo: Int
    let retry: () -> Void

    var body: some View {
        if let error = status.errors[index] {
            VStack(spacing: 12) {
                Text(error)
                    .font(.subheadline)
                    .foregroundStyle(Color.white.opacity(0.9))
                    .multilineTextAlignment(.center)
                Button {
                    retry()
                } label: {
                    Text("重试")
                        .font(.subheadline.bold())
                        .foregroundStyle(.white)
                        .padding(.horizontal, 26)
                        .frame(height: 40)
                        .background(WenmanPalette.green.opacity(0.75), in: Capsule())
                }
                .buttonStyle(.plain)
            }
            .frame(maxWidth: .infinity)
            .padding(.vertical, 48)
        } else {
            VStack(spacing: 10) {
                ProgressView()
                    .tint(.white)
                Text("正在加载第 \(chapterNo) 章…")
                    .font(.footnote)
                    .foregroundStyle(.secondary)
            }
            .frame(maxWidth: .infinity)
            .padding(.vertical, 48)
        }
    }
}

/// 顶部“正在向上接续上一章”页脚状态：观察 status 与 model，独立重算。
private struct NovelPreviousChapterStatusView: View {
    @ObservedObject var model: NovelReaderViewModel
    @ObservedObject var status: NovelReaderStatusRelay
    let first: Int

    var body: some View {
        let previous = first - 1
        if let error = status.errors[previous], model.loaded[previous] == nil {
            VStack(spacing: 10) {
                Text("上一章加载失败：\(error)")
                    .font(.caption)
                    .foregroundStyle(Color.white.opacity(0.8))
                    .multilineTextAlignment(.center)
                Button {
                    Task { _ = await model.retryChapter(previous) }
                } label: {
                    Text("重试接续上一章")
                        .font(.footnote.bold())
                        .foregroundStyle(.white)
                        .padding(.horizontal, 22)
                        .frame(height: 38)
                        .background(WenmanPalette.green.opacity(0.72), in: Capsule())
                }
                .buttonStyle(.plain)
            }
            .frame(maxWidth: .infinity)
            .padding(.vertical, 24)
        } else if model.loaded[previous] == nil {
            HStack(spacing: 8) {
                ProgressView()
                    .tint(.white)
                Text("正在向上接续第 \(model.chapters[previous].no) 章…")
                    .font(.footnote)
                    .foregroundStyle(.secondary)
            }
            .frame(maxWidth: .infinity)
            .padding(.vertical, 24)
        }
    }
}

/// 底部“正在接续下一章”页脚状态：观察 status 与 model，独立重算。
private struct NovelChapterTailView: View {
    @ObservedObject var model: NovelReaderViewModel
    @ObservedObject var status: NovelReaderStatusRelay

    var body: some View {
        if let last = model.order.last, last < model.chapters.count - 1 {
            let next = last + 1
            if let error = status.errors[next], model.loaded[next] == nil {
                VStack(spacing: 12) {
                    Text("下一章加载失败：\(error)")
                        .font(.caption)
                        .foregroundStyle(Color.white.opacity(0.8))
                        .multilineTextAlignment(.center)
                    Button {
                        Task { _ = await model.retryChapter(next) }
                    } label: {
                        Text("重试接续下一章")
                            .font(.footnote.bold())
                            .foregroundStyle(.white)
                            .padding(.horizontal, 22)
                            .frame(height: 38)
                            .background(WenmanPalette.green.opacity(0.72), in: Capsule())
                    }
                    .buttonStyle(.plain)
                }
                .frame(maxWidth: .infinity)
                .padding(.vertical, 34)
            } else if model.loaded[next] == nil {
                HStack(spacing: 8) {
                    ProgressView()
                        .tint(.white)
                    Text("正在接续第 \(model.chapters[next].no) 章…")
                        .font(.footnote)
                        .foregroundStyle(.secondary)
                }
                .frame(maxWidth: .infinity)
                .padding(.vertical, 36)
            }
        } else if let last = model.order.last, last == model.chapters.count - 1 {
            Text("已经是最后一章了。")
                .font(.caption)
                .foregroundStyle(.secondary)
                .frame(maxWidth: .infinity)
                .padding(.vertical, 36)
        }
    }
}

// MARK: - 左右翻页

private struct NovelPagedReaderContainer: View {
    @ObservedObject var model: NovelReaderViewModel
    let pageTextSize: CGSize
    let pageAnimation: NovelReaderPageAnimation
    let onToggleToolbar: () -> Void
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    var body: some View {
        GeometryReader { geometry in
            NovelPagedReaderView(
                pages: model.pageList,
                currentPageIndex: model.pageIndex,
                revision: model.paginationRevision,
                pageAnimation: pageAnimation,
                pageTextSize: pageTextSize,
                contentProvider: { index in
                    model.attributedString(for: index)
                },
                onPageChanged: { index in
                    model.setPageIndexFromReader(index)
                },
                onStepRequest: { delta in
                    model.stepPage(by: delta)
                },
                onToggleTools: onToggleToolbar,
                reduceMotion: reduceMotion
            )
            .frame(width: pageTextSize.width, height: pageTextSize.height)
            .position(
                x: geometry.size.width / 2,
                y: 82 + pageTextSize.height / 2
            )
            .id(pageAnimation.rawValue)
        }
    }
}

// MARK: - 底部进度与章节切换

private struct NovelReaderBottomBar: View {
    @ObservedObject var model: NovelReaderViewModel
    @ObservedObject var relay: NovelReaderProgressRelay
    let onPrevious: () -> Void
    let onNext: () -> Void

    private var chapterCounterText: String {
        guard !model.chapters.isEmpty else { return "0 / 0" }
        return "第 \(min(model.chapterIndex, model.chapters.count - 1) + 1) / \(model.chapters.count) 章"
    }

    var body: some View {
        VStack(spacing: 8) {
            ProgressView(value: min(max(relay.percent, 0), 1))
                .progressViewStyle(.linear)
                .tint(WenmanPalette.green)

            HStack(spacing: 10) {
                Button(action: onPrevious) {
                    Label("上一章", systemImage: "chevron.left")
                        .font(.footnote.weight(.semibold))
                        .foregroundStyle(
                            model.chapterIndex > 0 ? Color.white : Color.white.opacity(0.3)
                        )
                        .lineLimit(1)
                        .frame(maxWidth: .infinity)
                        .frame(height: 38)
                        .background(
                            Color.white.opacity(model.chapterIndex > 0 ? 0.08 : 0.04),
                            in: Capsule()
                        )
                }
                .buttonStyle(.plain)
                .disabled(model.chapterIndex <= 0)
                .accessibilityIdentifier("novelReaderPreviousButton")

                VStack(spacing: 2) {
                    Text(chapterCounterText)
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(Color.white.opacity(0.9))
                        .lineLimit(1)
                        .minimumScaleFactor(0.8)
                    Text("\(NovelRemoteFormat.percent(relay.percent))%")
                        .font(.caption2.monospacedDigit())
                        .foregroundStyle(.secondary)
                }
                .frame(minWidth: 76)

                Button(action: onNext) {
                    Label("下一章", systemImage: "chevron.right")
                        .font(.footnote.weight(.semibold))
                        .foregroundStyle(
                            model.chapterIndex < model.chapters.count - 1
                                ? Color.white
                                : Color.white.opacity(0.3)
                        )
                        .lineLimit(1)
                        .frame(maxWidth: .infinity)
                        .frame(height: 38)
                        .background(
                            Color.white.opacity(
                                model.chapterIndex < model.chapters.count - 1 ? 0.08 : 0.04
                            ),
                            in: Capsule()
                        )
                }
                .buttonStyle(.plain)
                .disabled(model.chapterIndex >= model.chapters.count - 1)
                .accessibilityIdentifier("novelReaderNextButton")
            }
        }
        .padding(.horizontal, 14)
        .padding(.top, 8)
        .padding(.bottom, 6)
        .background(.ultraThinMaterial)
    }
}

// MARK: - 章节目录抽屉

struct NovelRemoteChapterDrawer: View {
    let chapters: [NovelRemoteChapterRef]
    let currentIndex: Int
    let onSelect: (Int) -> Void
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        ZStack {
            Color(red: 0.055, green: 0.06, blue: 0.065).ignoresSafeArea()
            VStack(spacing: 0) {
                HStack(alignment: .center, spacing: 10) {
                    Text("目录")
                        .font(.headline)
                        .foregroundStyle(.white)
                    Text("\(chapters.count) 章")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                    Spacer()
                    Button {
                        dismiss()
                    } label: {
                        Image(systemName: "xmark")
                            .font(.system(size: 14, weight: .semibold))
                            .foregroundStyle(Color.white.opacity(0.85))
                            .frame(width: 36, height: 36)
                            .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                }
                .padding(.horizontal, 20)
                .padding(.top, 18)
                .padding(.bottom, 10)

                ScrollViewReader { proxy in
                    ScrollView {
                        LazyVStack(spacing: 6) {
                            ForEach(chapters.indices, id: \.self) { index in
                                let chapter = chapters[index]
                                Button {
                                    onSelect(index)
                                    dismiss()
                                } label: {
                                    HStack(spacing: 10) {
                                        Text("\(chapter.no)")
                                            .font(.caption.weight(.semibold))
                                            .foregroundStyle(
                                                index == currentIndex
                                                    ? WenmanPalette.green
                                                    : Color.white.opacity(0.55)
                                            )
                                            .frame(width: 34, alignment: .trailing)
                                        Text(
                                            NovelRemoteChapterText.title(
                                                no: chapter.no,
                                                title: chapter.title
                                            )
                                        )
                                        .font(
                                            .subheadline.weight(
                                                index == currentIndex ? .semibold : .regular
                                            )
                                        )
                                        .foregroundStyle(
                                            index == currentIndex
                                                ? WenmanPalette.green
                                                : Color.white.opacity(0.9)
                                        )
                                        .lineLimit(2)
                                        .multilineTextAlignment(.leading)
                                        Spacer(minLength: 0)
                                        if index == currentIndex {
                                            Circle()
                                                .fill(WenmanPalette.green)
                                                .frame(width: 6, height: 6)
                                        }
                                    }
                                    .padding(.horizontal, 12)
                                    .padding(.vertical, 10)
                                    .background(
                                        index == currentIndex
                                            ? Color.white.opacity(0.08)
                                            : Color.clear,
                                        in: RoundedRectangle(cornerRadius: 12, style: .continuous)
                                    )
                                    .contentShape(Rectangle())
                                }
                                .buttonStyle(.plain)
                                .id(index)
                            }
                        }
                        .padding(.horizontal, 14)
                        .padding(.bottom, 30)
                    }
                    .task {
                        try? await Task.sleep(nanoseconds: 80_000_000)
                        if chapters.indices.contains(currentIndex) {
                            proxy.scrollTo(currentIndex, anchor: .center)
                        }
                    }
                }
            }
        }
        .preferredColorScheme(.dark)
    }
}

// MARK: - 阅读设置

struct NovelRemoteReaderSettingsView: View {
    @Binding var fontSize: Double
    @Binding var lineSpacing: Double
    @Binding var modeRaw: String
    @Binding var chineseFontID: String
    @Binding var latinFontID: String
    @Binding var pageAnimationRaw: String
    @Environment(\.dismiss) private var dismiss

    private var mode: NovelReaderMode {
        NovelReaderMode(rawValue: modeRaw) ?? .vertical
    }

    private var pageAnimation: NovelReaderPageAnimation {
        NovelReaderPageAnimation(rawValue: pageAnimationRaw) ?? .pageCurl
    }

    private var typographyOptions: NovelReaderTypography.Options {
        NovelReaderTypography.options(
            fontSize: fontSize,
            lineSpacing: lineSpacing,
            chineseFontID: chineseFontID,
            latinFontID: latinFontID
        )
    }

    var body: some View {
        ZStack {
            Color(red: 0.055, green: 0.06, blue: 0.065).ignoresSafeArea()
            ScrollView {
                VStack(alignment: .leading, spacing: 18) {
                    HStack {
                        Text("阅读设置")
                            .font(.headline)
                            .foregroundStyle(.white)
                        Spacer()
                        Button("完成") {
                            dismiss()
                        }
                        .font(.footnote.weight(.semibold))
                        .foregroundStyle(WenmanPalette.green)
                        .buttonStyle(.plain)
                    }

                    section("阅读方式") {
                        Picker("阅读方式", selection: $modeRaw) {
                            ForEach(NovelReaderMode.allCases) { option in
                                Text(option.title).tag(option.rawValue)
                            }
                        }
                        .pickerStyle(.segmented)
                        Text(
                            mode == .vertical
                                ? "上下滚动，读到章尾自动接续下一章。点击正文中间可召唤/收起工具栏。"
                                : "左右翻页（系统原生 UIPageViewController）。点击左右两侧翻页，点击中间召唤工具栏。"
                        )
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                    }

                    section("中文字体") {
                        ForEach(NovelReaderFontCatalog.availableChinese) { option in
                            Button {
                                chineseFontID = option.id
                            } label: {
                                HStack(spacing: 10) {
                                    VStack(alignment: .leading, spacing: 2) {
                                        Text(option.name)
                                            .font(.subheadline.weight(.semibold))
                                            .foregroundStyle(.white)
                                        Text(option.note)
                                            .font(.caption2)
                                            .foregroundStyle(.secondary)
                                    }
                                    Spacer(minLength: 8)
                                    if chineseFontID == option.id {
                                        Image(systemName: "checkmark.circle.fill")
                                            .foregroundStyle(WenmanPalette.green)
                                    }
                                }
                                .padding(.horizontal, 12)
                                .frame(height: 48)
                                .background(
                                    Color.white.opacity(
                                        chineseFontID == option.id ? 0.10 : 0.05
                                    ),
                                    in: RoundedRectangle(cornerRadius: 12, style: .continuous)
                                )
                            }
                            .buttonStyle(.plain)
                        }
                    }

                    section("翻页动画") {
                        Picker("翻页动画", selection: $pageAnimationRaw) {
                            ForEach(NovelReaderPageAnimation.allCases) { option in
                                Text(option.title).tag(option.rawValue)
                            }
                        }
                        .pickerStyle(.segmented)
                        Text(pageAnimation.note)
                            .font(.caption2)
                            .foregroundStyle(.secondary)
                            .fixedSize(horizontal: false, vertical: true)
                    }

                    section("数字 / 英文") {
                        ForEach(NovelReaderFontCatalog.availableLatin) { option in
                            Button {
                                latinFontID = option.id
                            } label: {
                                HStack {
                                    Text(option.name)
                                        .font(.subheadline.weight(.semibold))
                                        .foregroundStyle(.white)
                                    Spacer()
                                    if latinFontID == option.id {
                                        Image(systemName: "checkmark.circle.fill")
                                            .foregroundStyle(WenmanPalette.green)
                                    }
                                }
                                .padding(.horizontal, 12)
                                .frame(height: 42)
                                .background(
                                    Color.white.opacity(latinFontID == option.id ? 0.10 : 0.05),
                                    in: RoundedRectangle(cornerRadius: 12, style: .continuous)
                                )
                            }
                            .buttonStyle(.plain)
                        }
                    }

                    section("字号") {
                        HStack {
                            Text("字号")
                                .font(.subheadline.weight(.semibold))
                                .foregroundStyle(.white)
                            Spacer()
                            Text("\(Int(fontSize.rounded()))")
                                .font(.subheadline)
                                .foregroundStyle(.secondary)
                        }
                        Slider(value: $fontSize, in: 14...32, step: 1)
                            .tint(WenmanPalette.green)
                    }

                    section("行距") {
                        HStack {
                            Text("行距")
                                .font(.subheadline.weight(.semibold))
                                .foregroundStyle(.white)
                            Spacer()
                            Text("\(Int(lineSpacing.rounded()))")
                                .font(.subheadline)
                                .foregroundStyle(.secondary)
                        }
                        Slider(value: $lineSpacing, in: 2...24, step: 1)
                            .tint(WenmanPalette.green)
                    }

                    section("预览") {
                        Text(
                            NovelReaderTypography.swiftUI(
                                "夜色温柔，故事正长。Chapter 12 · 2026，时光慢慢。",
                                options: typographyOptions
                            )
                        )
                        .lineSpacing(CGFloat(lineSpacing))
                        .foregroundStyle(Color.white.opacity(0.9))
                        .fixedSize(horizontal: false, vertical: true)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .padding(14)
                        .background(
                            Color.white.opacity(0.05),
                            in: RoundedRectangle(cornerRadius: 14, style: .continuous)
                        )
                    }

                    Button("恢复默认") {
                        fontSize = 19
                        lineSpacing = 8
                        chineseFontID = "system"
                        latinFontID = "timesNewRoman"
                        pageAnimationRaw = NovelReaderPageAnimation.pageCurl.rawValue
                    }
                    .font(.footnote)
                    .foregroundStyle(.secondary)
                    .buttonStyle(.plain)
                }
                .padding(20)
                .padding(.bottom, 30)
            }
        }
        .preferredColorScheme(.dark)
    }

    private func section<Content: View>(
        _ title: String,
        @ViewBuilder content: () -> Content
    ) -> some View {
        VStack(alignment: .leading, spacing: 8) {
            Text(title)
                .font(.caption.weight(.semibold))
                .foregroundStyle(.secondary)
            content()
        }
    }
}
