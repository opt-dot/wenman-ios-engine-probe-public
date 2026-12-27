import Combine
import CoreText
import Foundation
import SwiftUI
import UIKit

// MARK: - 闃呰璁剧疆妯″瀷

enum NovelReaderMode: String, CaseIterable, Identifiable {
    case vertical
    case paged

    var id: String { rawValue }

    var title: String {
        switch self {
        case .vertical: return "涓婁笅婊氬姩"
        case .paged: return "宸﹀彸缈婚〉"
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
}

// MARK: - 瀛椾綋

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
            name: "绯荤粺锛堣嫻鏂癸級",
            candidates: [],
            note: "iOS 榛樿涓枃鐣岄潰瀛椾綋"
        ),
        ChineseFontOption(
            id: "kaiti",
            name: "妤蜂綋",
            candidates: [
                "Kaiti SC", "STKaitiSC-Regular", "KaitiSC-Regular",
                "STKaiti-SC-Regular", "Kaiti SC Regular",
            ],
            note: "绯荤粺鍐呯疆妤蜂綋"
        ),
        ChineseFontOption(
            id: "songti",
            name: "瀹嬩綋",
            candidates: [
                "Songti SC", "STSongti-SC-Regular", "SongtiSC-Regular",
                "STSongti-SC-Light", "Songti SC Regular",
            ],
            note: "绯荤粺鍐呯疆瀹嬩綋"
        ),
        ChineseFontOption(
            id: "chillkai",
            name: "瀵掕潐姝ｆシ浣?,
            candidates: ["ChillKai", "ChillKai-Regular"],
            note: "闅?App 鍐呯疆锛圤FL-1.1锛?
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
            name: "绯荤粺瀛椾綋",
            candidates: []
        ),
    ]

    /// 鍙垪鍑烘湰鏈虹湡鐨勮兘瑙ｆ瀽鍑烘潵鐨勫瓧浣擄紝閬垮厤閫変腑鍚庡洖閫€鎴愬埆鐨勬牱瀛愬嵈娌℃湁鎻愮ず銆?    static var availableChinese: [ChineseFontOption] {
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
        allChinese.first(where: { $0.id == id })?.name ?? "绯荤粺锛堣嫻鏂癸級"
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

// MARK: - 涓タ鏂囨贩鎺?
enum NovelReaderTypography {
    struct Options {
        let fontSize: Double
        let lineSpacing: Double
        let chineseFontID: String
        let latinFontID: String
    }

    /// 鎶婃枃鏈媶鎴愨€淎SCII 鍙瀛楃锛堟暟瀛?鑻辨枃/鍗婅绗﹀彿锛夆€濆拰鈥滃叾浣欙紙涓枃/鍏ㄨ鏍囩偣锛夆€?    /// 涓ょ被杩炵画 run锛屽垎鍒 Times New Roman 涓庝腑鏂囧瓧浣撱€?    static func runs(in text: String) -> [(text: String, latin: Bool)] {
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

    /// 绾靛悜婊氬姩娈佃惤锛欰ttributedString 鍙甫瀛椾綋锛岃璺濅氦缁?SwiftUI Text.lineSpacing銆?    static func swiftUI(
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
            )
            result.append(chunk)
        }
        if result.characters.isEmpty {
            var chunk = AttributedString(text)
            chunk.font = Font(
                nsFont(latin: false, options: options, bold: bold, sizeDelta: sizeDelta)
            )
            result.append(chunk)
        }
        return result
    }

    /// 缈婚〉妯″紡锛歂SAttributedString 甯﹀畬鏁存钀芥牱寮忥紝浜ょ粰 CoreText 鍒嗛〉涓庣粯鍒躲€?    static func paragraphAttributedString(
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

    /// 缈婚〉妯″紡鐨勬暣绔犳鏂囷細绔犺妭鏍囬 + 姝ｆ枃娈佃惤锛岄〉涓庨〉鍏辩敤鍚屼竴浠藉睘鎬т覆銆?    static func chapterAttributedString(
        chapter: NovelRemoteLoadedChapter,
        options: Options
    ) -> NSAttributedString {
        let result = NSMutableAttributedString()
        // 娈佃惤鏍峰紡鎸傚湪娈垫湯鎹㈣绗︿笂锛屾墍浠ユ崲琛屽繀椤诲拰姝ｆ枃鏀惧湪鍚屼竴浠藉睘鎬т覆閲岋紝
        // 鍚﹀垯琛岃窛/娈佃窛浼氳鏃犲睘鎬х殑 "\n" 瑕嗙洊銆?        let heading = paragraphAttributedString(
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
                    "杩欎竴绔犺繕娌℃湁姝ｆ枃銆?,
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

// MARK: - CoreText 鍒嗛〉

enum NovelReaderPagination {
    /// 鐢?CTFramesetter 鍦ㄥ浐瀹氶〉闈㈠昂瀵镐笂閫愰〉鍙栧彲瑙佸瓧绗﹁寖鍥达紱椤电爜涓嶆槸鎸夊瓧鏁?    /// 纭垏锛岃€屾槸鍜岀湡瀹炴帓鐗堢粨鏋滀竴鑷淬€傚垎椤典笌缁樺埗浣跨敤鍚屼竴浠?NSAttributedString銆?    static func paginate(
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

// MARK: - 缈婚〉椤靛璞?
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
    let ranges: [Int: [NSRange]]
    let lengths: [Int: Int]
}

@MainActor
final class NovelReaderProgressRelay: ObservableObject {
    @Published var percent: Double = 0
    @Published var chapterIndex: Int = 0
}

// MARK: - 闃呰鍣ㄧ姸鎬佹満

@MainActor
final class NovelReaderViewModel: ObservableObject {
    let launch: NovelRemoteReaderLaunch
    let chapters: [NovelRemoteChapterRef]
    let chapterMessages: [String: NovelRemoteSyncItem]
    let progressRelay = NovelReaderProgressRelay()

    @Published private(set) var loaded: [Int: NovelRemoteLoadedChapter] = [:]
    @Published private(set) var order: [Int] = []
    @Published private(set) var loading: Set<Int> = []
    @Published private(set) var errors: [Int: String] = [:]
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
    private var pageRanges: [Int: [NSRange]] = [:]
    private var characterCounts: [Int: Int] = [:]
    private var paginationTask: Task<Void, Never>?
    private var paginationGeneration = 0
    private var saveTask: Task<Void, Never>?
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

    // MARK: 鍚姩涓庨厤缃?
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
                // 瀛椾綋/瀛楀彿/琛岃窛鍙樺寲鍚庡唴瀹归珮搴︿細鍙橈紝鎸夊綋鍓嶇珷鑺傜櫨鍒嗘瘮閲嶆柊瀹氫綅锛?                // 涓嶈 ScrollView 鍋滃湪鏃у儚绱犲亸绉讳笂瀵艰嚧鈥滀綅缃涪浜嗏€濄€?                scrollRequest = NovelScrollRequest(
                    chapter: chapterIndex,
                    percent: percent,
                    token: UUID()
                )
            }
        }
    }

    // MARK: 绔犺妭鍔犺浇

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
        loading.insert(index)
        errors.removeValue(forKey: index)
        defer { loading.remove(index) }

        let chapter = chapters[index]
        guard let messageId = chapter.messageId ?? chapterMessages[chapter.id]?.messageId else {
            errors[index] = "棰戦亾閲屾病鏈夎繖涓€绔犵殑姝ｆ枃锛岃杩斿洖涔︽灦涓嬫媺鍒锋柊鍚庡啀璇曘€?
            return nil
        }
        let result = await NovelRemoteCache.shared.messageText(
            messageId: messageId,
            forceRefresh: forceRefresh
        )
        guard !Task.isCancelled else { return nil }
        switch result {
        case .failure(let error):
            errors[index] = NovelRemoteErrorText.friendly(error.message)
            return nil
        case .success(let text):
            guard let payload = NovelRemoteChapterParser.parse(text),
                let content = payload.content
            else {
                errors[index] = "杩欎竴绔犵殑姝ｆ枃鏍煎紡鏃犳硶璇嗗埆銆?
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
            loaded[index] = chapterValue
            errors.removeValue(forKey: index)
            appendToWindowIfNeeded(index)
            if options.mode == .paged {
                schedulePagination(
                    keepChapter: chapterIndex,
                    keepPercent: percent
                )
            }
            return chapterValue
        }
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
        errors.removeValue(forKey: index)
        return await loadChapter(index, forceRefresh: true)
    }

    // MARK: 绾靛悜婊氬姩浣嶇疆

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

        // 宸茬粡鍔犺浇涓嬩竴绔犳椂缁х画寰€鍚庨鍙栦竴绔狅紝淇濊瘉婊氬埌绔犲熬鏃舵鏂囧凡缁忓氨缁€?        let next = index + 1
        guard chapters.indices.contains(next) else { return }
        if loaded[next] != nil {
            let afterNext = next + 1
            if chapters.indices.contains(afterNext), loaded[afterNext] == nil {
                preload(afterNext)
            }
        } else if errors[next] == nil {
            preload(next)
        }
    }

    // MARK: 缈婚〉妯″紡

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
        // 閲嶅缓鍒嗛〉鍚?pageIndex 鍙兘宸茬粡鎸囧悜鐩爣椤碉紝浣?chapterIndex 杩樻槸鏃х殑
        // 锛堜緥濡備粠涓嬩竴椤垫寜鈥滀笂涓€绔犫€濋噸寤哄埌涓婁竴绔犳渶鍚庝竴椤碉級锛岃繖閲屽繀椤讳竴璧锋洿鏂般€?        if newIndex == pageIndex, target.chapterIndex == chapterIndex { return }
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
                        keepOffsetFraction: 1.0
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
                        keepOffsetFraction: 1.0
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

    /// 鍚庡彴閲嶆帓鍏ㄩ儴宸插姞杞界珷鑺傦紱瀹屾垚鍚庢寜绔犲唴瀛楃鍋忕Щ瀹氫綅褰撳墠椤点€?    func rebuildPagination(
        keepChapter: Int,
        keepOffsetFraction: Double
    ) async {
        guard options.mode == .paged else {
            pageList = []
            return
        }
        guard pageSize.width > 20, pageSize.height > 20 else { return }
        let snapshotOrder = order
        let snapshotLoaded = loaded
        let opts = options
        let size = pageSize
        paginationGeneration += 1
        let generation = paginationGeneration
        let result = await Task.detached(priority: .userInitiated) {
            () -> NovelPaginationOutput in
            var attributed: [Int: NSAttributedString] = [:]
            var ranges: [Int: [NSRange]] = [:]
            var lengths: [Int: Int] = [:]
            for index in snapshotOrder {
                guard let chapter = snapshotLoaded[index] else { continue }
                let string = NovelReaderTypography.chapterAttributedString(
                    chapter: chapter,
                    options: NovelReaderTypography.options(
                        fontSize: opts.fontSize,
                        lineSpacing: opts.lineSpacing,
                        chineseFontID: opts.chineseFontID,
                        latinFontID: opts.latinFontID
                    )
                )
                attributed[index] = string
                lengths[index] = string.length
                ranges[index] = NovelReaderPagination.paginate(
                    attributed: string,
                    pageSize: size
                )
            }
            return NovelPaginationOutput(
                attributed: attributed,
                ranges: ranges,
                lengths: lengths
            )
        }.value
        guard generation == paginationGeneration else { return }
        attributedCache = result.attributed
        pageRanges = result.ranges
        characterCounts = result.lengths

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
        paginationRevision += 1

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

    // MARK: 璺崇珷 / 杩涘害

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
                keepOffsetFraction: clamped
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
    }

    private func saveProgressDebounced() {
        saveTask?.cancel()
        saveTask = Task { [weak self] in
            try? await Task.sleep(nanoseconds: 700_000_000)
            guard !Task.isCancelled else { return }
            self?.saveProgress()
        }
    }
}

// MARK: - UIKit 缈婚〉鎺у埗鍣?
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
        let style: UIPageViewController.TransitionStyle = reduceMotion ? .scroll : .pageCurl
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
            // 棣栨灞曠ず銆佹帓鐗堝弬鏁板彉鍖栨垨绋嬪簭璺抽〉鏃朵笉鍋氬姩鐢伙紱鐐规寜/宸ュ叿鏍忚Е鍙戠殑
            // 椤靛唴缈婚〉鎵嶄娇鐢ㄥ師鐢熺炕椤靛姩鐢汇€?            let animated = !force && oldID != nil && !revisionChanged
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
            guard let pageController = viewController as? NovelPageViewController,
                let page = pageController.page,
                let index = pages.firstIndex(of: page),
                index > 0
            else { return nil }
            return controller(for: pages[index - 1])
        }

        func pageViewController(
            _ pageViewController: UIPageViewController,
            viewControllerAfter viewController: UIViewController
        ) -> UIViewController? {
            guard let pageController = viewController as? NovelPageViewController,
                let page = pageController.page,
                let index = pages.firstIndex(of: page),
                index + 1 < pages.count
            else { return nil }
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
