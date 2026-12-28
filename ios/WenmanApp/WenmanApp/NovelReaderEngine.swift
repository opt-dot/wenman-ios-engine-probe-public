import Combine
import CoreText
import Foundation
import SwiftUI
import UIKit

// MARK: - 阅读设置模型

enum NovelReaderMode: String, CaseIterable, Identifiable {
    case vertical
    case paged

    var id: String { rawValue }

    var title: String {
        switch self {
        case .vertical: return "上下滚动"
        case .paged: return "左右翻页"
        }
    }

    var icon: String {
        switch self {
        case .vertical: return "arrow.up.arrow.down"
        case .paged: return "book"
        }
    }
}

struct NovelReaderOptions: Hashable {
    var fontSize: Double = 19
    var lineSpacing: Double = 8
    var chineseFontID: String = "system"
    var latinFontID: String = "timesNewRoman"
    var mode: NovelReaderMode = .vertical
}

enum NovelReaderDefaults {
    static let fontSizeKey = "wenman.ios.novel.reader.fontSize"
    static let lineSpacingKey = "wenman.ios.novel.reader.lineSpacing"
    static let modeKey = "wenman.ios.novel.reader.mode"
    static let chineseFontKey = "wenman.ios.novel.reader.chineseFont"
    static let latinFontKey = "wenman.ios.novel.reader.latinFont"
    static let pageAnimationKey = "wenman.ios.novel.reader.pageAnimation"
}

enum NovelReaderPageAnimation: String, CaseIterable, Identifiable {
    case pageCurl
    case scroll
    case auto

    var id: String { rawValue }

    var title: String {
        switch self {
        case .pageCurl: return "仿真翻页"
        case .scroll: return "平滑滑动"
        case .auto: return "跟随系统"
        }
    }

    var note: String {
        switch self {
        case .pageCurl: return "UIPageViewController 原生 pageCurl 翻页动画"
        case .scroll: return "UIPageViewController 原生横向滑动"
        case .auto: return "系统开启“减弱动态效果”时用平滑滑动，否则用仿真翻页"
        }
    }

    func transitionStyle(reduceMotion: Bool) -> UIPageViewController.TransitionStyle {
        switch self {
        case .pageCurl: return reduceMotion ? .scroll : .pageCurl
        case .scroll: return .scroll
        case .auto: return reduceMotion ? .scroll : .pageCurl
        }
    }
}

// MARK: - 字体

enum NovelReaderFontCatalog {
    struct ChineseFontOption: Identifiable, Equatable {
        let id: String
        let name: String
        let candidates: [String]
        let note: String
    }

    static let allChinese: [ChineseFontOption] = [
        ChineseFontOption(
            id: "system",
            name: "系统（苹方）",
            candidates: [],
            note: "iOS 默认中文界面字体"
        ),
        ChineseFontOption(
            id: "kaiti",
            name: "楷体",
            candidates: [
                "Kaiti SC", "STKaitiSC-Regular", "KaitiSC-Regular",
                "STKaiti-SC-Regular", "Kaiti SC Regular",
            ],
            note: "系统内置楷体"
        ),
        ChineseFontOption(
            id: "songti",
            name: "宋体",
            candidates: [
                "Songti SC", "STSongti-SC-Regular", "SongtiSC-Regular",
                "STSongti-SC-Light", "Songti SC Regular",
            ],
            note: "系统内置宋体"
        ),
        ChineseFontOption(
            id: "chillkai",
            name: "寒蝉正楷体",
            candidates: ["ChillKai", "ChillKai-Regular"],
            note: "随 App 内置（GB2312 常用字子集，OFL-1.1）"
        ),
    ]

    struct LatinFontOption: Identifiable, Equatable {
        let id: String
        let name: String
        let candidates: [String]
    }

    static let allLatin: [LatinFontOption] = [
        LatinFontOption(
            id: "timesNewRoman",
            name: "Times New Roman",
            candidates: ["TimesNewRomanPSMT", "Times New Roman", "TimesNewRomanPS-BoldMT"]
        ),
        LatinFontOption(
            id: "system",
            name: "系统字体",
            candidates: []
        ),
    ]

    /// 只列出本机真的能解析出来的字体，避免选中后回退成别的样子却没有提示。
    static var availableChinese: [ChineseFontOption] {
        allChinese.filter { option in
            option.id == "system" || resolveChinese(option, size: 17, bold: false) != nil
        }
    }

    static var availableLatin: [LatinFontOption] {
        allLatin.filter { option in
            option.id == "system" || resolveLatin(option, size: 17, bold: false) != nil
        }
    }

    private static func resolveChinese(
        _ option: ChineseFontOption,
        size: CGFloat,
        bold: Bool
    ) -> UIFont? {
        for name in option.candidates {
            if let font = UIFont(name: name, size: size) {
                return bold ? bolded(font) : font
            }
        }
        return nil
    }

    private static func resolveLatin(
        _ option: LatinFontOption,
        size: CGFloat,
        bold: Bool
    ) -> UIFont? {
        for name in option.candidates {
            if let font = UIFont(name: name, size: size) {
                return bold ? bolded(font) : font
            }
        }
        return nil
    }

    static func chineseFont(
        id: String,
        size: CGFloat,
        bold: Bool
    ) -> UIFont {
        if id != "system",
            let option = allChinese.first(where: { $0.id == id }),
            let font = resolveChinese(option, size: size, bold: bold)
        {
            return font
        }
        return UIFont.systemFont(ofSize: size, weight: bold ? .semibold : .regular)
    }

    static func latinFont(
        id: String,
        size: CGFloat,
        bold: Bool
    ) -> UIFont {
        if id != "system",
            let option = allLatin.first(where: { $0.id == id }),
            let font = resolveLatin(option, size: size, bold: bold)
        {
            return font
        }
        return UIFont.systemFont(ofSize: size, weight: bold ? .semibold : .regular)
    }

    static func displayName(forChinese id: String) -> String {
        allChinese.first(where: { $0.id == id })?.name ?? "系统（苹方）"
    }

    static func displayName(forLatin id: String) -> String {
        allLatin.first(where: { $0.id == id })?.name ?? "Times New Roman"
    }

    private static func bolded(_ font: UIFont) -> UIFont {
        if let descriptor = font.fontDescriptor.withSymbolicTraits(.traitBold) {
            return UIFont(descriptor: descriptor, size: font.pointSize)
        }
        return font
    }
}

// MARK: - 中西文混排

enum NovelReaderTypography {
    struct Options {
        let fontSize: Double
        let lineSpacing: Double
        let chineseFontID: String
        let latinFontID: String
    }

    /// 把文本拆成“ASCII 可见字符（数字/英文/半角符号）”和“其余（中文/全角标点）”
    /// 两类连续 run，分别套 Times New Roman 与中文字体。
    static func runs(in text: String) -> [(text: String, latin: Bool)] {
        var result: [(String, Bool)] = []
        var buffer = String.UnicodeScalarView()
        var currentLatin: Bool?
        for scalar in text.unicodeScalars {
            let isLatin = scalar.value >= 0x20 && scalar.value <= 0x7E
            if currentLatin == nil { currentLatin = isLatin }
            if isLatin != currentLatin {
                if let flag = currentLatin, !buffer.isEmpty {
                    result.append((String(buffer), flag))
                }
                buffer = String.UnicodeScalarView()
                currentLatin = isLatin
            }
            buffer.append(scalar)
        }
        if let flag = currentLatin, !buffer.isEmpty {
            result.append((String(buffer), flag))
        }
        return result
    }

    static func nsFont(
        latin: Bool,
        options: Options,
        bold: Bool,
        sizeDelta: Double = 0
    ) -> UIFont {
        let size = CGFloat(max(options.fontSize + sizeDelta, 8))
        if latin {
            return NovelReaderFontCatalog.latinFont(
                id: options.latinFontID,
                size: size,
                bold: bold
            )
        }
        return NovelReaderFontCatalog.chineseFont(
            id: options.chineseFontID,
            size: size,
            bold: bold
        )
    }

    static func options(
        fontSize: Double,
        lineSpacing: Double,
        chineseFontID: String,
        latinFontID: String
    ) -> Options {
        Options(
            fontSize: fontSize,
            lineSpacing: lineSpacing,
            chineseFontID: chineseFontID,
            latinFontID: latinFontID
        )
    }

    /// 纵向滚动段落：AttributedString 只带字体，行距交给 SwiftUI Text.lineSpacing。
    static func swiftUI(
        _ text: String,
        options: Options,
        bold: Bool = false,
        sizeDelta: Double = 0
    ) -> AttributedString {
        var result = AttributedString()
        for run in runs(in: text) {
            var chunk = AttributedString(run.text)
            chunk.font = Font(
                nsFont(latin: run.latin, options: options, bold: bold, sizeDelta: sizeDelta)
                    as CTFont
            )
            result.append(chunk)
        }
        if result.characters.isEmpty {
            var chunk = AttributedString(text)
            chunk.font = Font(
                nsFont(latin: false, options: options, bold: bold, sizeDelta: sizeDelta)
                    as CTFont
            )
            result.append(chunk)
        }
        return result
    }

    /// 翻页模式：NSAttributedString 带完整段落样式，交给 CoreText 分页与绘制。
    static func paragraphAttributedString(
        _ text: String,
        options: Options,
        bold: Bool = false,
        sizeDelta: Double = 0,
        paragraphSpacing: Double = 0
    ) -> NSAttributedString {
        let paragraph = NSMutableParagraphStyle()
        paragraph.lineSpacing = CGFloat(max(options.lineSpacing, 0))
        paragraph.paragraphSpacing = CGFloat(max(paragraphSpacing, 0))
        paragraph.lineBreakMode = .byWordWrapping
        let result = NSMutableAttributedString()
        for run in runs(in: text) {
            let font = nsFont(
                latin: run.latin,
                options: options,
                bold: bold,
                sizeDelta: sizeDelta
            )
            result.append(
                NSAttributedString(
                    string: run.text,
                    attributes: [
                        .font: font,
                        .foregroundColor: UIColor(white: 0.92, alpha: 1),
                        .paragraphStyle: paragraph,
                    ]
                )
            )
        }
        if result.length == 0 {
            result.append(
                NSAttributedString(
                    string: text,
                    attributes: [
                        .font: nsFont(latin: false, options: options, bold: bold, sizeDelta: sizeDelta),
                        .foregroundColor: UIColor(white: 0.92, alpha: 1),
                        .paragraphStyle: paragraph,
                    ]
                )
            )
        }
        return result
    }

    /// 翻页模式的整章正文：章节标题 + 正文段落，页与页共用同一份属性串。
    static func chapterAttributedString(
        chapter: NovelRemoteLoadedChapter,
        options: Options
    ) -> NSAttributedString {
        let result = NSMutableAttributedString()
        // 段落样式挂在段末换行符上，所以换行必须和正文放在同一份属性串里，
        // 否则行距/段距会被无属性的 "\n" 覆盖。
        let heading = paragraphAttributedString(
            chapter.heading + "\n",
            options: options,
            bold: true,
            sizeDelta: 8,
            paragraphSpacing: 20
        )
        result.append(heading)
        if chapter.paragraphs.isEmpty {
            result.append(
                paragraphAttributedString(
                    "这一章还没有正文。",
                    options: options
                )
            )
            return result
        }
        for (index, paragraph) in chapter.paragraphs.enumerated() {
            let suffix = index < chapter.paragraphs.count - 1 ? "\n" : ""
            result.append(
                paragraphAttributedString(
                    paragraph + suffix,
                    options: options,
                    paragraphSpacing: options.lineSpacing + 10
                )
            )
        }
        return result
    }
}

// MARK: - CoreText 分页

enum NovelReaderPagination {
    /// 用 CTFramesetter 在固定页面尺寸上逐页取可见字符范围；页码不是按字数
    /// 硬切，而是和真实排版结果一致。分页与绘制使用同一份 NSAttributedString。
    static func paginate(
        attributed: NSAttributedString,
        pageSize: CGSize
    ) -> [NSRange] {
        guard attributed.length > 0,
            pageSize.width > 20,
            pageSize.height > 20
        else { return [] }
        let framesetter = CTFramesetterCreateWithAttributedString(attributed as CFAttributedString)
        let path = CGPath(
            rect: CGRect(origin: .zero, size: pageSize),
            transform: nil
        )
        var pages: [NSRange] = []
        var location = 0
        var iterations = 0
        let maxIterations = 5000
        while location < attributed.length, iterations < maxIterations {
            iterations += 1
            let frame = CTFramesetterCreateFrame(
                framesetter,
                CFRange(location: location, length: 0),
                path,
                nil
            )
            let visible = CTFrameGetVisibleStringRange(frame)
            guard visible.length > 0 else { break }
            let start = max(visible.location, location)
            pages.append(NSRange(location: start, length: visible.length))
            let next = start + visible.length
            guard next > location else { break }
            location = next
        }
        if pages.isEmpty {
            pages = [NSRange(location: 0, length: attributed.length)]
        }
        return pages
    }
}

// MARK: - 翻页页对象

struct NovelPageRef: Hashable {
    let chapterIndex: Int
    let pageIndex: Int
    let location: Int
    let length: Int
}

struct NovelScrollRequest: Equatable {
    let chapter: Int
    let percent: Double
    let token: UUID
}

struct NovelPaginationOutput {
    let attributed: [Int: NSAttributedString]
    let keys: [Int: String]
    let ranges: [Int: [NSRange]]
    let lengths: [Int: Int]
}

/// 加载/错误状态单独放一个 ObservableObject：`loading.insert` / `errors[...] = ...`
/// 只驱动订阅它的页脚/占位小视图，不再让整页正文 body 重算。
@MainActor
final class NovelReaderStatusRelay: ObservableObject {
    @Published var loading: Set<Int> = []
    @Published var errors: [Int: String] = [:]
}

@MainActor
final class NovelReaderProgressRelay: ObservableObject {
    @Published var percent: Double = 0
    @Published var chapterIndex: Int = 0
}

// MARK: - 阅读器状态机

@MainActor
final class NovelReaderViewModel: ObservableObject {
    let launch: NovelRemoteReaderLaunch
    let chapters: [NovelRemoteChapterRef]
    let chapterMessages: [String: NovelRemoteSyncItem]
    let status = NovelReaderStatusRelay()
    let progressRelay = NovelReaderProgressRelay()

    /// 兼容旧调用点的只读视图；发布源在 `status`，不经过 ViewModel 的 objectWillChange。
    var loading: Set<Int> { status.loading }
    var errors: [Int: String] { status.errors }

    @Published private(set) var loaded: [Int: NovelRemoteLoadedChapter] = [:]
    @Published private(set) var order: [Int] = []
    @Published private(set) var chapterIndex: Int
    @Published private(set) var pageList: [NovelPageRef] = []
    @Published private(set) var pageIndex: Int = 0
    @Published private(set) var paginationRevision: Int = 0
    @Published var scrollRequest: NovelScrollRequest?
    @Published private(set) var started = false

    private(set) var options: NovelReaderOptions
    private(set) var pageSize: CGSize = .zero
    private(set) var percent: Double

    private var loadTasks: [Int: Task<NovelRemoteLoadedChapter?, Never>] = [:]
    private var attributedCache: [Int: NSAttributedString] = [:]
    private var attributedKeys: [Int: String] = [:]
    private var pageRanges: [Int: [NSRange]] = [:]
    private var characterCounts: [Int: Int] = [:]
    private var paragraphCache: [String: AttributedString] = [:]
    private var paginatedOrder: [Int] = []
    private var paginatedChapterKeys: [Int: String] = [:]
    private var paginationLayoutKey = ""
    private var paginationTask: Task<Void, Never>?
    private var paginationGeneration = 0
    private var saveTask: Task<Void, Never>?
    private var lastSaveAt: Date = .distantPast
    private static let progressSaveInterval: TimeInterval = 1.0
    private var lastRelayPermille = -1
    private var lastSavedIndex = -1
    private var lastSavedPercent = -1.0

    init(launch: NovelRemoteReaderLaunch) {
        self.launch = launch
        self.chapters = launch.chapters
        self.chapterMessages = launch.chapterMessages
        let safeIndex = min(
            max(launch.startIndex, 0),
            max(launch.chapters.count - 1, 0)
        )
        let start = min(max(launch.startPercent.isFinite ? launch.startPercent : 0, 0), 1)
        self.chapterIndex = safeIndex
        self.percent = start
        self.options = NovelReaderOptions()
        self.progressRelay.percent = start
        self.progressRelay.chapterIndex = safeIndex
    }

    // MARK: 启动与配置

    func start(options newOptions: NovelReaderOptions, pageSize newSize: CGSize) async {
        guard !started else {
            await updateConfiguration(options: newOptions, pageSize: newSize)
            return
        }
        started = true
        options = newOptions
        pageSize = newSize
        progressRelay.percent = percent
        progressRelay.chapterIndex = chapterIndex

        let target = chapterIndex
        let initial = await loadChapter(target)
        if initial != nil, order.isEmpty { order = [target] }
        preload(chapterIndex + 1)
        if options.mode == .paged {
            await rebuildPagination(keepChapter: chapterIndex, keepOffsetFraction: percent)
        } else {
            scrollRequest = NovelScrollRequest(
                chapter: chapterIndex,
                percent: percent,
                token: UUID()
            )
        }
    }

    func updateConfiguration(
        options newOptions: NovelReaderOptions,
        pageSize newSize: CGSize
    ) async {
        let optionsChanged = newOptions != options
        let sizeChanged =
            abs(newSize.width - pageSize.width) > 0.5
            || abs(newSize.height - pageSize.height) > 0.5
        guard optionsChanged || sizeChanged else { return }
        let previousMode = options.mode
        options = newOptions
        pageSize = newSize

        if newOptions.mode == .paged {
            await rebuildPagination(
                keepChapter: chapterIndex,
                keepOffsetFraction: percent
            )
        } else {
            pageList = []
            paginationRevision += 1
            if optionsChanged || previousMode != .vertical {
                // 字体/字号/行距变化后内容高度会变，按当前章节百分比重新定位，
                // 不让 ScrollView 停在旧像素偏移上导致“位置丢了”。
                scrollRequest = NovelScrollRequest(
                    chapter: chapterIndex,
                    percent: percent,
                    token: UUID()
                )
            }
        }
    }

    // MARK: 章节加载

    @discardableResult
    func loadChapter(
        _ index: Int,
        forceRefresh: Bool = false
    ) async -> NovelRemoteLoadedChapter? {
        guard chapters.indices.contains(index) else { return nil }
        if !forceRefresh, let existing = loaded[index] { return existing }
        if let task = loadTasks[index] { return await task.value }
        let task = Task<NovelRemoteLoadedChapter?, Never> { [weak self] in
            guard let self else { return nil }
            return await self.performLoad(index, forceRefresh: forceRefresh)
        }
        loadTasks[index] = task
        let value = await task.value
        loadTasks.removeValue(forKey: index)
        return value
    }

    private func performLoad(
        _ index: Int,
        forceRefresh: Bool
    ) async -> NovelRemoteLoadedChapter? {
        guard chapters.indices.contains(index) else { return nil }
        if !forceRefresh, let existing = loaded[index] { return existing }
        status.loading.insert(index)
        status.errors.removeValue(forKey: index)
        defer { status.loading.remove(index) }

        let chapter = chapters[index]
        // 章节正文缓存 key = chapter.id + chapter.hash（v5 的 hash 即 updated_at）：
        // 重进阅读器、切章、上下章预取先命中内存/磁盘；内容更新时 hash 变化自动失效。
        let cacheKey = NovelChapterCache.cacheKey(projectId: launch.projectId, chapter: chapter)
        if !forceRefresh, let cacheKey {
            if let cached = NovelChapterCache.shared.memoryValue(for: cacheKey) {
                V5PerfCounters.bump("novel_chapter_memory_hit")
                return acceptLoadedChapter(cached, index: index)
            }
            if let cached = await NovelChapterCache.shared.diskValue(for: cacheKey) {
                guard !Task.isCancelled else { return nil }
                V5PerfCounters.bump("novel_chapter_disk_hit")
                return acceptLoadedChapter(cached, index: index)
            }
        }
        V5PerfCounters.bump("novel_chapter_engine_fetch")
        guard let messageId = chapter.messageId ?? chapterMessages[chapter.id]?.messageId else {
            status.errors[index] = "频道里没有这一章的正文，请返回书架下拉刷新后再试。"
            return nil
        }
        let result = await NovelRemoteCache.shared.messageText(
            messageId: messageId,
            forceRefresh: forceRefresh
        )
        guard !Task.isCancelled else { return nil }
        switch result {
        case .failure(let error):
            status.errors[index] = NovelRemoteErrorText.friendly(error.message)
            return nil
        case .success(let text):
            guard let payload = NovelRemoteChapterParser.parse(text),
                let content = payload.content
            else {
                status.errors[index] = "这一章的正文格式无法识别。"
                return nil
            }
            let manifestTitle = chapter.title.trimmingCharacters(in: .whitespacesAndNewlines)
            let payloadTitle = payload.title?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
            let title = manifestTitle.isEmpty ? payloadTitle : manifestTitle
            let chapterValue = NovelRemoteLoadedChapter(
                chapterId: chapter.id,
                no: chapter.no,
                heading: NovelRemoteChapterText.heading(no: chapter.no, title: title),
                paragraphs: NovelRemoteChapterText.paragraphs(from: content)
            )
            if let cacheKey {
                NovelChapterCache.shared.store(chapterValue, for: cacheKey)
            }
            return acceptLoadedChapter(chapterValue, index: index)
        }
    }

    @discardableResult
    private func acceptLoadedChapter(
        _ chapterValue: NovelRemoteLoadedChapter,
        index: Int
    ) -> NovelRemoteLoadedChapter {
        loaded[index] = chapterValue
        status.errors.removeValue(forKey: index)
        appendToWindowIfNeeded(index)
        if options.mode == .paged {
            schedulePagination(
                keepChapter: chapterIndex,
                keepPercent: percent
            )
        }
        return chapterValue
    }

    /// 纵向滚动段落 AttributedString 缓存：key 含章节/段落/加粗/字号偏移与排版
    /// 选项版本；options 或文字变化时 key 自动不同，不会读到旧排版。
    func verticalParagraph(
        chapterIndex: Int,
        paragraphIndex: Int,
        text: String,
        options: NovelReaderOptions,
        bold: Bool = false,
        sizeDelta: Double = 0
    ) -> AttributedString {
        let key =
            "\(chapterIndex)|\(paragraphIndex)|\(bold ? 1 : 0)|\(sizeDelta)|\(options.fontSize)|\(options.lineSpacing)|\(options.chineseFontID)|\(options.latinFontID)|\(text.count)|\(text.prefix(24))"
        if let cached = paragraphCache[key] { return cached }
        let attributed = NovelReaderTypography.swiftUI(
            text,
            options: NovelReaderTypography.options(
                fontSize: options.fontSize,
                lineSpacing: options.lineSpacing,
                chineseFontID: options.chineseFontID,
                latinFontID: options.latinFontID
            ),
            bold: bold,
            sizeDelta: sizeDelta
        )
        if paragraphCache.count > 4096 {
            paragraphCache.removeAll(keepingCapacity: true)
        }
        paragraphCache[key] = attributed
        return attributed
    }

    private func appendToWindowIfNeeded(_ index: Int) {
        if order.contains(index) { return }
        if order.isEmpty {
            order = [index]
        } else if let last = order.last, last + 1 == index {
            order.append(index)
        } else if let first = order.first, first - 1 == index {
            order.insert(index, at: 0)
        }
    }

    private func preload(_ index: Int) {
        guard chapters.indices.contains(index),
            loaded[index] == nil,
            loadTasks[index] == nil
        else { return }
        Task { [weak self] in
            _ = await self?.loadChapter(index)
        }
    }

    @discardableResult
    func retryChapter(_ index: Int) async -> NovelRemoteLoadedChapter? {
        status.errors.removeValue(forKey: index)
        return await loadChapter(index, forceRefresh: true)
    }

    // MARK: 纵向滚动位置

    func verticalPositionDidChange(index: Int, percent value: Double) {
        guard chapters.indices.contains(index) else { return }
        let clamped = min(max(value.isFinite ? value : 0, 0), 1)
        let previousIndex = chapterIndex
        percent = clamped
        if previousIndex != index {
            chapterIndex = index
            progressRelay.chapterIndex = index
        }
        let permille = Int((clamped * 1000).rounded())
        if permille != lastRelayPermille {
            lastRelayPermille = permille
            progressRelay.percent = clamped
        }
        if previousIndex != index
            || abs(clamped - lastSavedPercent) > 0.0008
            || lastSavedIndex != index
        {
            saveProgressDebounced()
        }

        // 已经加载下一章时继续往后预取一章，保证滚到章尾时正文已经就绪。
        let next = index + 1
        if chapters.indices.contains(next) {
            if loaded[next] != nil {
                let afterNext = next + 1
                if chapters.indices.contains(afterNext), loaded[afterNext] == nil {
                    preload(afterNext)
                }
            } else if status.errors[next] == nil {
                preload(next)
            }
        }

        // 读到当前窗口第一章的靠上位置时，向上接续上一章；加载成功会由
        // appendToWindowIfNeeded 插到 order 头部，视图层负责保持滚动锚点。
        if index == order.first, index > 0, clamped < 0.06,
            loaded[index - 1] == nil, status.errors[index - 1] == nil
        {
            preload(index - 1)
        }
    }

    // MARK: 翻页模式

    func attributedString(for chapter: Int) -> NSAttributedString? {
        attributedCache[chapter]
    }

    func pageCount(for chapter: Int) -> Int {
        pageRanges[chapter]?.count ?? 0
    }

    var currentPageRef: NovelPageRef? {
        pageList.indices.contains(pageIndex) ? pageList[pageIndex] : nil
    }

    func setPageIndexFromReader(_ newIndex: Int) {
        guard pageList.indices.contains(newIndex) else { return }
        let target = pageList[newIndex]
        // 重建分页后 pageIndex 可能已经指向目标页，但 chapterIndex 还是旧的
        // （例如从下一页按“上一章”重建到上一章最后一页），这里必须一起更新。
        if newIndex == pageIndex, target.chapterIndex == chapterIndex { return }
        pageIndex = newIndex
        let ref = target
        let previousChapter = chapterIndex
        chapterIndex = ref.chapterIndex
        if let length = characterCounts[ref.chapterIndex], length > 0 {
            percent = min(max(Double(ref.location) / Double(length), 0), 1)
        }
        lastRelayPermille = Int((percent * 1000).rounded())
        progressRelay.percent = percent
        progressRelay.chapterIndex = ref.chapterIndex
        _ = previousChapter
        saveProgressDebounced()
        preload(ref.chapterIndex + 1)
        if ref.pageIndex == 0, ref.chapterIndex > 0 {
            preload(ref.chapterIndex - 1)
        }
    }

    func stepPage(by delta: Int) {
        guard delta != 0 else { return }
        let target = pageIndex + delta
        if pageList.indices.contains(target) {
            setPageIndexFromReader(target)
            return
        }
        if delta > 0 {
            let next = chapterIndex + 1
            guard chapters.indices.contains(next) else { return }
            Task { [weak self] in
                guard let self else { return }
                _ = await self.loadChapter(next)
                self.appendToWindowIfNeeded(next)
                if self.options.mode == .paged {
                    await self.rebuildPagination(
                        keepChapter: self.chapterIndex,
                        keepOffsetFraction: 1.0,
                        forceRevision: true
                    )
                }
                if let firstNext = self.pageList.firstIndex(
                    where: { $0.chapterIndex == next && $0.pageIndex == 0 }
                ) {
                    self.setPageIndexFromReader(firstNext)
                }
            }
        } else {
            let previous = chapterIndex - 1
            guard chapters.indices.contains(previous) else { return }
            Task { [weak self] in
                guard let self else { return }
                _ = await self.loadChapter(previous)
                self.appendToWindowIfNeeded(previous)
                if self.options.mode == .paged {
                    await self.rebuildPagination(
                        keepChapter: previous,
                        keepOffsetFraction: 1.0,
                        forceRevision: true
                    )
                }
                if let lastPrevious = self.pageList.lastIndex(
                    where: { $0.chapterIndex == previous }
                ) {
                    self.setPageIndexFromReader(lastPrevious)
                }
            }
        }
    }

    private func schedulePagination(keepChapter: Int, keepPercent: Double) {
        paginationTask?.cancel()
        paginationTask = Task { [weak self] in
            guard let self else { return }
            await self.rebuildPagination(
                keepChapter: keepChapter,
                keepOffsetFraction: keepPercent
            )
        }
    }

    /// 后台重排已加载章节；完成后按章内字符偏移定位当前页。
    ///
    /// 增量策略：分页结果按 `chapterId+hash+字体/字号/行距+页面尺寸` 记入
    /// `NovelPaginationMemo`（跨阅读器会话复用）；会话内已分页章节只要 key 不变
    /// 就复用已构建的 attributed 与 ranges，只为新追加的章节跑 CoreText。
    /// `paginationRevision` 只在“版式变化 / 已有章节内容或顺序被移除 / 显式要求”
    /// 时递增——仅仅在尾部/头部追加新章不会替换 UIPageViewController 当前页控制器。
    func rebuildPagination(
        keepChapter: Int,
        keepOffsetFraction: Double,
        forceRevision: Bool = false
    ) async {
        guard options.mode == .paged else {
            pageList = []
            return
        }
        guard pageSize.width > 20, pageSize.height > 20 else { return }
        let snapshotOrder = order
        let snapshotLoaded = loaded
        let snapshotChapters = chapters
        let opts = options
        let size = pageSize
        let typographyOptions = NovelReaderTypography.options(
            fontSize: opts.fontSize,
            lineSpacing: opts.lineSpacing,
            chineseFontID: opts.chineseFontID,
            latinFontID: opts.latinFontID
        )
        let layoutKey =
            "\(opts.fontSize)|\(opts.lineSpacing)|\(opts.chineseFontID)|\(opts.latinFontID)|\(Int(size.width.rounded()))x\(Int(size.height.rounded()))"
        let existingAttributed = attributedCache
        let existingKeys = attributedKeys
        let existingRanges = pageRanges
        paginationGeneration += 1
        let generation = paginationGeneration
        let result = await Task.detached(priority: .userInitiated) {
            () -> NovelPaginationOutput in
            var attributed: [Int: NSAttributedString] = [:]
            var keys: [Int: String] = [:]
            var ranges: [Int: [NSRange]] = [:]
            var lengths: [Int: Int] = [:]
            for index in snapshotOrder {
                guard let chapter = snapshotLoaded[index],
                    snapshotChapters.indices.contains(index)
                else { continue }
                let chapterRef = snapshotChapters[index]
                let contentHash = chapterRef.hash.trimmingCharacters(in: .whitespacesAndNewlines)
                let sessionKey = "\(chapterRef.id)|\(contentHash.isEmpty ? "session" : contentHash)"
                let memoKey = NovelPaginationMemo.key(
                    chapterKey: sessionKey,
                    options: typographyOptions,
                    pageSize: size
                )
                keys[index] = memoKey
                let memoHit: (ranges: [NSRange], length: Int)? =
                    contentHash.isEmpty
                    ? nil
                    : NovelPaginationMemo.shared.value(for: memoKey)
                let string: NSAttributedString
                if existingKeys[index] == memoKey, let reused = existingAttributed[index] {
                    string = reused
                } else {
                    string = NovelReaderTypography.chapterAttributedString(
                        chapter: chapter,
                        options: typographyOptions
                    )
                }
                attributed[index] = string
                lengths[index] = string.length
                if let memoHit {
                    ranges[index] = memoHit.ranges
                } else if existingKeys[index] == memoKey, let reused = existingRanges[index] {
                    ranges[index] = reused
                } else {
                    let computed = NovelReaderPagination.paginate(
                        attributed: string,
                        pageSize: size
                    )
                    ranges[index] = computed
                    if !contentHash.isEmpty {
                        NovelPaginationMemo.shared.store(
                            ranges: computed,
                            length: string.length,
                            for: memoKey
                        )
                    }
                }
            }
            return NovelPaginationOutput(
                attributed: attributed,
                keys: keys,
                ranges: ranges,
                lengths: lengths
            )
        }.value
        guard generation == paginationGeneration else { return }
        attributedCache = result.attributed
        attributedKeys = result.keys
        pageRanges = result.ranges
        characterCounts = result.lengths

        let layoutChanged = layoutKey != paginationLayoutKey
        let keptAllPrevious = paginatedOrder.allSatisfy { index in
            snapshotOrder.contains(index)
                && snapshotLoaded[index] != nil
                && paginatedChapterKeys[index] == result.keys[index]
        }
        let orderGrew = snapshotOrder.count >= paginatedOrder.count
        let needsRevisionBump =
            forceRevision || paginationLayoutKey.isEmpty || layoutChanged
            || !keptAllPrevious || !orderGrew
        paginationLayoutKey = layoutKey
        paginatedOrder = snapshotOrder
        paginatedChapterKeys = result.keys

        var newList: [NovelPageRef] = []
        for index in snapshotOrder {
            guard let pages = result.ranges[index] else { continue }
            for (pageNumber, range) in pages.enumerated() {
                newList.append(
                    NovelPageRef(
                        chapterIndex: index,
                        pageIndex: pageNumber,
                        location: range.location,
                        length: range.length
                    )
                )
            }
        }
        pageList = newList
        if needsRevisionBump {
            paginationRevision += 1
        }

        if let chapterLength = characterCounts[keepChapter],
            chapterLength > 0,
            !newList.isEmpty
        {
            let targetLocation = Int(
                (min(max(keepOffsetFraction, 0), 1) * Double(chapterLength)).rounded()
            )
            let candidates = newList.filter { $0.chapterIndex == keepChapter }
            let match = candidates.last(where: { $0.location <= targetLocation })
                ?? candidates.first
            if let match, let globalIndex = newList.firstIndex(of: match) {
                pageIndex = globalIndex
                percent = min(
                    max(Double(match.location) / Double(max(chapterLength, 1)), 0),
                    1
                )
            } else if !newList.isEmpty {
                pageIndex = 0
            }
        } else if !newList.isEmpty {
            pageIndex = 0
        }
        progressRelay.percent = percent
        progressRelay.chapterIndex = chapterIndex
    }

    // MARK: 跳章 / 进度

    func jump(to index: Int, percent startPercent: Double = 0) async {
        guard chapters.indices.contains(index) else { return }
        saveProgress()
        let clamped = min(max(startPercent.isFinite ? startPercent : 0, 0), 1)
        chapterIndex = index
        percent = clamped
        lastRelayPermille = Int((clamped * 1000).rounded())
        progressRelay.percent = clamped
        progressRelay.chapterIndex = index
        pageList = []
        pageIndex = 0
        if loaded[index] == nil {
            order = []
        } else {
            order = [index]
        }
        if loaded[index] == nil {
            _ = await loadChapter(index)
            if order.isEmpty { order = [index] }
        }
        if options.mode == .paged {
            await rebuildPagination(
                keepChapter: index,
                keepOffsetFraction: clamped,
                forceRevision: true
            )
        }
        preload(index + 1)
        scrollRequest = NovelScrollRequest(
            chapter: index,
            percent: clamped,
            token: UUID()
        )
    }

    func saveProgress() {
        guard loaded[chapterIndex] != nil,
            chapters.indices.contains(chapterIndex)
        else { return }
        let chapter = chapters[chapterIndex]
        NovelRemoteProgressStore.save(
            projectId: launch.projectId,
            chapterId: chapter.id,
            chapterNo: chapter.no,
            percent: percent
        )
        lastSavedIndex = chapterIndex
        lastSavedPercent = percent
        lastSaveAt = Date()
    }

    /// 进度保存节流：滚动 tick 只更新内存里的 percent；已有一个待保存任务时直接
    /// 复用（不 cancel/新建 Task），并保证两次真正落盘之间至少间隔 1 秒。
    private func saveProgressDebounced() {
        guard saveTask == nil else { return }
        let elapsed = Date().timeIntervalSince(lastSaveAt)
        let delay = max(0, Self.progressSaveInterval - elapsed)
        saveTask = Task { [weak self] in
            if delay > 0 {
                try? await Task.sleep(nanoseconds: UInt64(delay * 1_000_000_000))
            }
            guard let self, !Task.isCancelled else { return }
            self.saveTask = nil
            self.saveProgress()
        }
    }
}

// MARK: - UIKit 翻页控制器

private final class NovelPageCanvasView: UIView {
    var attributed: NSAttributedString?
    var range: NSRange = NSRange(location: 0, length: 0)

    override func draw(_ rect: CGRect) {
        guard let context = UIGraphicsGetCurrentContext() else { return }
        UIColor.black.setFill()
        context.fill(bounds)
        guard let attributed, range.length > 0,
            bounds.width > 1, bounds.height > 1
        else { return }
        context.textMatrix = .identity
        context.translateBy(x: 0, y: bounds.height)
        context.scaleBy(x: 1, y: -1)
        let framesetter = CTFramesetterCreateWithAttributedString(attributed as CFAttributedString)
        let path = CGPath(
            rect: CGRect(origin: .zero, size: bounds.size),
            transform: nil
        )
        let frame = CTFramesetterCreateFrame(
            framesetter,
            CFRange(location: range.location, length: range.length),
            path,
            nil
        )
        CTFrameDraw(frame, context)
    }
}

final class NovelPageViewController: UIViewController {
    let page: NovelPageRef
    private let attributed: NSAttributedString

    init(page: NovelPageRef, attributed: NSAttributedString) {
        self.page = page
        self.attributed = attributed
        super.init(nibName: nil, bundle: nil)
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("init(coder:) has not been implemented")
    }

    override func loadView() {
        let canvas = NovelPageCanvasView()
        canvas.attributed = attributed
        canvas.range = NSRange(location: page.location, length: page.length)
        canvas.backgroundColor = .black
        canvas.isOpaque = true
        canvas.contentMode = .redraw
        view = canvas
    }
}

struct NovelPagedReaderView: UIViewControllerRepresentable {
    let pages: [NovelPageRef]
    let currentPageIndex: Int
    let revision: Int
    let pageAnimation: NovelReaderPageAnimation
    let pageTextSize: CGSize
    let contentProvider: (Int) -> NSAttributedString?
    let onPageChanged: (Int) -> Void
    let onStepRequest: (Int) -> Void
    let onToggleTools: () -> Void
    let reduceMotion: Bool

    func makeCoordinator() -> Coordinator {
        Coordinator(self)
    }

    func makeUIViewController(context: Context) -> UIPageViewController {
        let style = pageAnimation.transitionStyle(reduceMotion: reduceMotion)
        let controller = UIPageViewController(
            transitionStyle: style,
            navigationOrientation: .horizontal,
            options: nil
        )
        controller.dataSource = context.coordinator
        controller.delegate = context.coordinator
        controller.isDoubleSided = false
        controller.view.backgroundColor = .black
        let tap = UITapGestureRecognizer(
            target: context.coordinator,
            action: #selector(Coordinator.handleTap(_:))
        )
        tap.cancelsTouchesInView = false
        tap.delegate = context.coordinator
        controller.view.addGestureRecognizer(tap)
        context.coordinator.pageViewController = controller
        context.coordinator.currentPageID = nil
        context.coordinator.sync(force: true)
        return controller
    }

    func updateUIViewController(
        _ uiViewController: UIPageViewController,
        context: Context
    ) {
        context.coordinator.parent = self
        context.coordinator.sync(force: false)
    }

    final class Coordinator: NSObject, UIPageViewControllerDataSource, UIPageViewControllerDelegate,
        UIGestureRecognizerDelegate
    {
        var parent: NovelPagedReaderView
        weak var pageViewController: UIPageViewController?
        var pages: [NovelPageRef] = []
        var revision: Int = -1
        var currentPageID: NovelPageRef?
        private var controllerCache: [NovelPageRef: NovelPageViewController] = [:]

        init(_ parent: NovelPagedReaderView) {
            self.parent = parent
        }

        func sync(force: Bool) {
            guard let pvc = pageViewController else { return }
            let oldPages = pages
            let oldID = currentPageID
            let newPages = parent.pages
            pages = newPages
            let revisionChanged = revision != parent.revision
            revision = parent.revision
            if revisionChanged {
                controllerCache.removeAll()
            }
            guard newPages.indices.contains(parent.currentPageIndex) else {
                currentPageID = nil
                return
            }
            let target = newPages[parent.currentPageIndex]
            if !revisionChanged, !force, oldID == target {
                return
            }
            var direction: UIPageViewController.NavigationDirection = .forward
            if let oldID,
                let oldIndex = oldPages.firstIndex(of: oldID),
                let newIndex = newPages.firstIndex(of: target)
            {
                direction = newIndex >= oldIndex ? .forward : .reverse
            }
            // 首次展示、排版参数变化或程序跳页时不做动画；点按/工具栏触发的
            // 页内翻页才使用原生翻页动画。
            let animated = !force && oldID != nil && !revisionChanged
            let controller = controller(for: target)
            currentPageID = target
            pvc.setViewControllers(
                [controller],
                direction: direction,
                animated: animated,
                completion: nil
            )
        }

        private func controller(for page: NovelPageRef) -> NovelPageViewController {
            if let cached = controllerCache[page] { return cached }
            let attributed =
                parent.contentProvider(page.chapterIndex)
                ?? NSAttributedString(string: "")
            let controller = NovelPageViewController(page: page, attributed: attributed)
            controllerCache[page] = controller
            return controller
        }

        func pageViewController(
            _ pageViewController: UIPageViewController,
            viewControllerBefore viewController: UIViewController
        ) -> UIViewController? {
            guard let pageController = viewController as? NovelPageViewController else {
                return nil
            }
            let page = pageController.page
            guard let index = pages.firstIndex(of: page), index > 0 else { return nil }
            return controller(for: pages[index - 1])
        }

        func pageViewController(
            _ pageViewController: UIPageViewController,
            viewControllerAfter viewController: UIViewController
        ) -> UIViewController? {
            guard let pageController = viewController as? NovelPageViewController else {
                return nil
            }
            let page = pageController.page
            guard let index = pages.firstIndex(of: page), index + 1 < pages.count else {
                return nil
            }
            return controller(for: pages[index + 1])
        }

        func pageViewController(
            _ pageViewController: UIPageViewController,
            didFinishAnimating finished: Bool,
            previousViewControllers: [UIViewController],
            transitionCompleted completed: Bool
        ) {
            guard completed,
                let pageController = pageViewController.viewControllers?.first
                    as? NovelPageViewController
            else { return }
            currentPageID = pageController.page
            if let index = pages.firstIndex(of: pageController.page) {
                parent.onPageChanged(index)
            }
        }

        @objc func handleTap(_ recognizer: UITapGestureRecognizer) {
            guard let view = pageViewController?.view else { return }
            let location = recognizer.location(in: view)
            let width = max(view.bounds.width, 1)
            if location.x < width * 0.30 {
                parent.onStepRequest(-1)
            } else if location.x > width * 0.70 {
                parent.onStepRequest(1)
            } else {
                parent.onToggleTools()
            }
        }

        func gestureRecognizer(
            _ gestureRecognizer: UIGestureRecognizer,
            shouldRecognizeSimultaneouslyWith otherGestureRecognizer: UIGestureRecognizer
        ) -> Bool {
            true
        }
    }
}
