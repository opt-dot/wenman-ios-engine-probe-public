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

struct NovelRemoteLoadedChapter: Equatable {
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
        // v5.1.1：项目/章节合成消息号改为稳定 key（不再带 updated_at），
        // 换文件名强制重新 list 一次，避免旧缓存里的旧合成号继续触发
        // “找不到 v5.1 AI 内容”。
        rootDirectory.appendingPathComponent("shelf-list.v3.json")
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
        if case .success(let text) = result, !text.isEmpty {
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

    init() {
        guard let data = try? Data(contentsOf: NovelRemotePersistence.shelfListURL),
            let cached = try? JSONDecoder().decode([NovelRemoteSyncItem].self, from: data)
        else { return }
        projects = NovelRemoteProjectBuilder.build(from: cached)
        hasLoaded = true
    }

    /// 首次启动或缓存为空时网络读取；有缓存后切换 Tab 不再扫频道。
    func loadIfNeeded() async {
        guard !hasLoaded else { return }
        await refresh()
    }

    /// 下拉刷新、重试时向频道要一次最新列表。
    func refresh() async {
        guard !isLoading else { return }
        isLoading = true
        errorText = nil
        let result = await TelegramEngineClient.call(
            ["action": "ai_sync_list"],
            as: [NovelRemoteSyncItem].self
        )
        switch result {
        case .success(let items):
            projects = NovelRemoteProjectBuilder.build(from: items)
            if let data = try? JSONEncoder().encode(items) {
                try? data.write(to: NovelRemotePersistence.shelfListURL, options: .atomic)
            }
            errorText = nil
        case .failure(let error):
            errorText = NovelRemoteErrorText.friendly(error.message)
        }
        isLoading = false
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
        let result = await NovelRemoteCache.shared.messageText(
            messageId: project.manifest.messageId,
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
            manifest = parsed
            chapters = NovelRemoteManifestParser.chapters(from: parsed)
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

private struct NovelRemoteReaderOffsetKey: PreferenceKey {
    /// 用不可能出现的哨兵值当默认值：即使内容顶端在滚动坐标系里正好是 0，
    /// 第一次布局也会触发 onPreferenceChange，从而记下顶部基准位置。
    static var defaultValue: CGFloat = -1_000_000_000
    static func reduce(value: inout CGFloat, nextValue: () -> CGFloat) {
        value = nextValue()
    }
}

private struct NovelRemoteReaderContentHeightKey: PreferenceKey {
    static var defaultValue: CGFloat = 0
    static func reduce(value: inout CGFloat, nextValue: () -> CGFloat) {
        value = nextValue()
    }
}

struct NovelRemoteReaderView: View {
    let launch: NovelRemoteReaderLaunch
    @Environment(\.dismiss) private var dismiss
    @Environment(\.scenePhase) private var scenePhase
    @AppStorage("wenman.ios.novel.reader.fontSize") private var fontSize: Double = 19
    @AppStorage("wenman.ios.novel.reader.lineSpacing") private var lineSpacing: Double = 8

    @State private var chapterIndex: Int
    @State private var chapterStartPercent: Double
    @State private var scrollPercent: Double
    @State private var loaded: NovelRemoteLoadedChapter?
    @State private var loadError: String?
    @State private var isLoading = true
    @State private var reloadNonce = 0
    @State private var contentTop: CGFloat = 0
    @State private var contentHeight: CGFloat = 0
    @State private var scrollOriginTop: CGFloat?
    @State private var showChapters = false
    @State private var showSettings = false

    private static let scrollSpaceName = "wenmanNovelReaderScroll"
    private static let headerID = "wenmanNovelReaderHeader"

    init(launch: NovelRemoteReaderLaunch) {
        self.launch = launch
        let safeIndex = min(max(launch.startIndex, 0), max(launch.chapters.count - 1, 0))
        let start = min(max(launch.startPercent.isFinite ? launch.startPercent : 0, 0), 1)
        _chapterIndex = State(initialValue: safeIndex)
        _chapterStartPercent = State(initialValue: start)
        _scrollPercent = State(initialValue: start)
    }

    private var chapters: [NovelRemoteChapterRef] { launch.chapters }
    private var chapterMessages: [String: NovelRemoteSyncItem] { launch.chapterMessages }
    private var loadKey: String { "\(chapterIndex)-\(reloadNonce)" }

    var body: some View {
        GeometryReader { viewport in
            ZStack {
                Color.black.ignoresSafeArea()

                ScrollViewReader { proxy in
                    ScrollView {
                        VStack(alignment: .leading, spacing: 0) {
                            GeometryReader { geometry in
                                Color.clear.preference(
                                    key: NovelRemoteReaderOffsetKey.self,
                                    value: geometry.frame(in: .named(Self.scrollSpaceName)).minY
                                )
                            }
                            .frame(height: 0)
                            readerContent
                        }
                    }
                    .coordinateSpace(name: Self.scrollSpaceName)
                    .onPreferenceChange(NovelRemoteReaderOffsetKey.self) { value in
                        // 布局切换的瞬间可能先收到 PreferenceKey 的哨兵默认值，忽略它。
                        guard value > -500_000_000 else { return }
                        let origin = scrollOriginTop ?? value
                        if scrollOriginTop == nil { scrollOriginTop = value }
                        contentTop = value
                        updateScrollPercent(
                            viewportHeight: viewport.size.height,
                            top: value,
                            height: contentHeight,
                            origin: origin
                        )
                    }
                    .onPreferenceChange(NovelRemoteReaderContentHeightKey.self) { value in
                        contentHeight = value
                        updateScrollPercent(
                            viewportHeight: viewport.size.height,
                            top: contentTop,
                            height: value,
                            origin: scrollOriginTop
                        )
                    }
                    .id(chapterIndex)
                    .task(id: loadKey) {
                        await loadChapter(index: chapterIndex, forceRefresh: reloadNonce > 0)
                        guard !Task.isCancelled, loaded != nil else { return }
                        try? await Task.sleep(nanoseconds: 80_000_000)
                        guard !Task.isCancelled else { return }
                        scrollToStart(using: proxy)
                    }
                }

                VStack(spacing: 0) {
                    readerTopBar
                    Spacer(minLength: 0)
                    readerBottomBar
                }
            }
        }
        .preferredColorScheme(.dark)
        .statusBar(hidden: true)
        .persistentSystemOverlays(.hidden)
        .onDisappear {
            saveProgress()
        }
        .onChange(of: scenePhase) { phase in
            if phase != .active { saveProgress() }
        }
        .sheet(isPresented: $showChapters) {
            chapterDrawer
        }
        .sheet(isPresented: $showSettings) {
            settingsSheet
        }
    }

    private var readerTopBar: some View {
        HStack(spacing: 4) {
            Button {
                saveProgress()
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

            Spacer(minLength: 4)

            Text(launch.projectTitle)
                .font(.footnote.weight(.semibold))
                .foregroundStyle(Color.white.opacity(0.86))
                .lineLimit(1)

            Spacer(minLength: 4)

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
        VStack(spacing: 8) {
            ProgressView(value: min(max(scrollPercent, 0), 1))
                .progressViewStyle(.linear)
                .tint(WenmanPalette.green)

            HStack(spacing: 10) {
                Button {
                    goToPrevious()
                } label: {
                    Label("上一章", systemImage: "chevron.left")
                        .font(.footnote.weight(.semibold))
                        .foregroundStyle(chapterIndex > 0 ? Color.white : Color.white.opacity(0.3))
                        .lineLimit(1)
                        .frame(maxWidth: .infinity)
                        .frame(height: 38)
                        .background(
                            Color.white.opacity(chapterIndex > 0 ? 0.08 : 0.04),
                            in: Capsule()
                        )
                }
                .buttonStyle(.plain)
                .disabled(chapterIndex <= 0)
                .accessibilityIdentifier("novelReaderPreviousButton")

                VStack(spacing: 2) {
                    Text(chapterCounterText)
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(Color.white.opacity(0.9))
                        .lineLimit(1)
                        .minimumScaleFactor(0.8)
                    Text("\(NovelRemoteFormat.percent(scrollPercent))%")
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                }
                .frame(minWidth: 76)

                Button {
                    goToNext()
                } label: {
                    Label("下一章", systemImage: "chevron.right")
                        .font(.footnote.weight(.semibold))
                        .foregroundStyle(
                            chapterIndex < chapters.count - 1 ? Color.white : Color.white.opacity(0.3)
                        )
                        .lineLimit(1)
                        .frame(maxWidth: .infinity)
                        .frame(height: 38)
                        .background(
                            Color.white.opacity(chapterIndex < chapters.count - 1 ? 0.08 : 0.04),
                            in: Capsule()
                        )
                }
                .buttonStyle(.plain)
                .disabled(chapterIndex >= chapters.count - 1)
                .accessibilityIdentifier("novelReaderNextButton")
            }
        }
        .padding(.horizontal, 14)
        .padding(.top, 8)
        .padding(.bottom, 6)
        .background(.ultraThinMaterial)
    }

    private var chapterLoadingText: String {
        guard chapters.indices.contains(chapterIndex) else { return "正在加载章节…" }
        return "正在加载第 \(chapters[chapterIndex].no) 章…"
    }

    private var chapterCounterText: String {
        guard !chapters.isEmpty else { return "0 / 0" }
        return "第 \(min(chapterIndex, chapters.count - 1) + 1) / \(chapters.count) 章"
    }

    @ViewBuilder
    private var readerContent: some View {
        VStack(alignment: .leading, spacing: 0) {
            if isLoading {
                VStack(spacing: 12) {
                    ProgressView()
                        .tint(.white)
                    Text(chapterLoadingText)
                        .font(.footnote)
                        .foregroundStyle(.secondary)
                }
                .frame(maxWidth: .infinity, minHeight: 320, alignment: .center)
            } else if let loadError = loadError {
                VStack(spacing: 14) {
                    Image(systemName: "exclamationmark.triangle")
                        .font(.system(size: 28, weight: .semibold))
                        .foregroundStyle(WenmanPalette.green.opacity(0.9))
                    Text(loadError)
                        .font(.subheadline)
                        .foregroundStyle(Color.white.opacity(0.9))
                        .multilineTextAlignment(.center)
                        .lineSpacing(3)
                    Button {
                        retryLoad()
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
                .frame(maxWidth: .infinity, minHeight: 320, alignment: .center)
                .padding(.horizontal, 8)
            } else if let chapter = loaded {
                chapterHeaderView(chapter)
                if chapter.paragraphs.isEmpty {
                    Text("这一章还没有正文。")
                        .font(.subheadline)
                        .foregroundStyle(.secondary)
                        .padding(.vertical, 24)
                } else {
                    ForEach(chapter.paragraphs.indices, id: \.self) { index in
                        Text(chapter.paragraphs[index])
                            .font(.system(size: CGFloat(fontSize)))
                            .lineSpacing(CGFloat(lineSpacing))
                            .foregroundStyle(Color.white.opacity(0.9))
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .fixedSize(horizontal: false, vertical: true)
                            .id(index)
                            .padding(.bottom, CGFloat(lineSpacing) + 10)
                    }
                }
                chapterEndView()
            } else {
                Color.clear.frame(height: 320)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(.horizontal, 22)
        .padding(.top, 82)
        .padding(.bottom, 124)
        .background(
            GeometryReader { geometry in
                Color.clear.preference(
                    key: NovelRemoteReaderContentHeightKey.self,
                    value: geometry.size.height
                )
            }
        )
    }

    private func chapterHeaderView(_ chapter: NovelRemoteLoadedChapter) -> some View {
        VStack(alignment: .leading, spacing: 10) {
            Text(launch.projectTitle)
                .font(.caption.weight(.semibold))
                .foregroundStyle(WenmanPalette.green)
                .lineLimit(1)
            Text(chapter.heading)
                .font(.system(size: CGFloat(fontSize) + 8, weight: .bold))
                .foregroundStyle(.white)
                .lineSpacing(4)
                .fixedSize(horizontal: false, vertical: true)
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(.bottom, 24)
        .id(Self.headerID)
    }

    private func chapterEndView() -> some View {
        VStack(spacing: 12) {
            Text("— 本章完 —")
                .font(.caption)
                .foregroundStyle(.secondary)
            if chapterIndex < chapters.count - 1 {
                Button {
                    goToNext()
                } label: {
                    Text("下一章")
                        .font(.subheadline.bold())
                        .foregroundStyle(.white)
                        .padding(.horizontal, 30)
                        .frame(height: 42)
                        .background(WenmanPalette.green.opacity(0.72), in: Capsule())
                }
                .buttonStyle(.plain)
            } else {
                Text("已经是最后一章了。")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
        }
        .frame(maxWidth: .infinity)
        .padding(.top, 18)
    }

    private var chapterDrawer: some View {
        NovelRemoteChapterDrawer(chapters: chapters, currentIndex: chapterIndex) { index in
            goToChapter(index: index, startPercent: 0)
        }
        .presentationDetents([.large])
        .presentationDragIndicator(.visible)
    }

    private var settingsSheet: some View {
        NovelRemoteReaderSettingsView(fontSize: $fontSize, lineSpacing: $lineSpacing)
            .presentationDetents([.medium, .large])
            .presentationDragIndicator(.visible)
    }

    private func loadChapter(index: Int, forceRefresh: Bool) async {
        guard chapters.indices.contains(index) else {
            loaded = nil
            loadError = "这本作品还没有可阅读的章节。"
            isLoading = false
            return
        }
        let chapter = chapters[index]
        isLoading = true
        loadError = nil
        loaded = nil

        guard let resolvedMessageId = chapter.messageId ?? chapterMessages[chapter.id]?.messageId else {
            isLoading = false
            loadError = "频道里没有这一章的正文，请返回书架下拉刷新后再试。"
            return
        }

        let result = await NovelRemoteCache.shared.messageText(
            messageId: resolvedMessageId,
            forceRefresh: forceRefresh
        )
        guard !Task.isCancelled else { return }
        switch result {
        case .failure(let error):
            loadError = NovelRemoteErrorText.friendly(error.message)
            isLoading = false
        case .success(let text):
            guard let payload = NovelRemoteChapterParser.parse(text), let content = payload.content else {
                loadError = "这一章的正文格式无法识别。"
                isLoading = false
                return
            }
            let manifestTitle = chapter.title.trimmingCharacters(in: .whitespacesAndNewlines)
            let payloadTitle = payload.title?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
            let title = manifestTitle.isEmpty ? payloadTitle : manifestTitle
            loaded = NovelRemoteLoadedChapter(
                chapterId: chapter.id,
                no: chapter.no,
                heading: NovelRemoteChapterText.heading(no: chapter.no, title: title),
                paragraphs: NovelRemoteChapterText.paragraphs(from: content)
            )
            isLoading = false
        }
    }

    private func updateScrollPercent(
        viewportHeight: CGFloat,
        top: CGFloat,
        height: CGFloat,
        origin: CGFloat?
    ) {
        guard loaded != nil, height > 1, let origin = origin else { return }
        let scrollable = height - max(viewportHeight, 1)
        guard scrollable > 1 else {
            if scrollPercent != 0 { scrollPercent = 0 }
            return
        }
        let offset = max(top - origin, 0)
        let value = min(max(Double(offset / scrollable), 0), 1)
        if abs(value - scrollPercent) > 0.0005 {
            scrollPercent = value
        }
    }

    private func scrollToStart(using proxy: ScrollViewProxy) {
        let percent = min(max(chapterStartPercent, 0), 1)
        guard let chapter = loaded, !chapter.paragraphs.isEmpty, percent > 0.001 else {
            proxy.scrollTo(Self.headerID, anchor: .top)
            return
        }
        let count = chapter.paragraphs.count
        let target = min(max(Int((percent * Double(max(count - 1, 0))).rounded()), 0), max(count - 1, 0))
        proxy.scrollTo(target, anchor: .top)
    }

    private func goToChapter(index: Int, startPercent: Double) {
        guard chapters.indices.contains(index), index != chapterIndex else { return }
        saveProgress()
        let clamped = min(max(startPercent.isFinite ? startPercent : 0, 0), 1)
        chapterStartPercent = clamped
        scrollPercent = clamped
        contentTop = 0
        contentHeight = 0
        loaded = nil
        loadError = nil
        isLoading = true
        reloadNonce = 0
        chapterIndex = index
    }

    private func goToPrevious() {
        goToChapter(index: chapterIndex - 1, startPercent: 0)
    }

    private func goToNext() {
        goToChapter(index: chapterIndex + 1, startPercent: 0)
    }

    private func retryLoad() {
        loadError = nil
        isLoading = true
        reloadNonce += 1
    }

    private func saveProgress() {
        guard loaded != nil, chapters.indices.contains(chapterIndex) else { return }
        let chapter = chapters[chapterIndex]
        NovelRemoteProgressStore.save(
            projectId: launch.projectId,
            chapterId: chapter.id,
            chapterNo: chapter.no,
            percent: scrollPercent
        )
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
                                        Text(NovelRemoteChapterText.title(no: chapter.no, title: chapter.title))
                                            .font(.subheadline.weight(index == currentIndex ? .semibold : .regular))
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
    @Environment(\.dismiss) private var dismiss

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

                    VStack(alignment: .leading, spacing: 8) {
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
                        HStack {
                            Text("A")
                                .font(.system(size: 13))
                                .foregroundStyle(.secondary)
                            Spacer()
                            Text("A")
                                .font(.system(size: 21))
                                .foregroundStyle(.secondary)
                        }
                    }

                    VStack(alignment: .leading, spacing: 8) {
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

                    Text("夜色温柔，故事正长。拖动滑块可以即时调整阅读时的字号与行距，设置会自动保存。")
                        .font(.system(size: CGFloat(fontSize)))
                        .lineSpacing(CGFloat(lineSpacing))
                        .foregroundStyle(Color.white.opacity(0.9))
                        .lineLimit(4)
                        .fixedSize(horizontal: false, vertical: true)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .padding(14)
                        .background(
                            Color.white.opacity(0.05),
                            in: RoundedRectangle(cornerRadius: 14, style: .continuous)
                        )

                    Button("恢复默认") {
                        fontSize = 19
                        lineSpacing = 8
                    }
                    .font(.footnote)
                    .foregroundStyle(.secondary)
                    .buttonStyle(.plain)
                }
                .padding(22)
            }
        }
        .preferredColorScheme(.dark)
    }
}
