import Combine
import SwiftUI
import UIKit

struct MangaPageLoadResult {
    let image: UIImage?
    let pageCount: Int
    let error: String?
}

enum MangaPageLoader {
    static func fetch(
        unit: ReaderUnit,
        page: Int,
        foreground: Bool = true
    ) async -> MangaPageLoadResult {
        var request: [String: Any] = [
            "action": "reader_page",
            "channel_id": unit.channelId,
            "message_id": unit.messageId,
            "page_index": page,
            "foreground": foreground,
        ]
        if let localPath = unit.localPath, !localPath.isEmpty {
            request["path"] = localPath
        }
        let result = await TelegramEngineClient.call(
            request,
            as: OnboardingReaderPage.self
        )
        switch result {
        case .success(let pageResult):
            let image = UIImage(contentsOfFile: pageResult.path)
            return MangaPageLoadResult(
                image: image,
                pageCount: pageResult.pageCount,
                error: image == nil ? "页面图片读取失败。" : nil
            )
        case .failure(let error):
            return MangaPageLoadResult(image: nil, pageCount: 0, error: error.message)
        }
    }

    /// 按页号把页预取到磁盘缓存，不把整张解码图留在内存里。
    /// 返回这批里现在确实在磁盘上的页号。
    static func prefetch(unit: ReaderUnit, pages: [Int]) async -> [Int] {
        guard !pages.isEmpty else { return [] }
        let request: [String: Any] = [
            "action": "cache_remote_pages_at",
            "channel_id": unit.channelId,
            "message_id": unit.messageId,
            "page_indices": pages,
        ]
        let result = await TelegramEngineClient.call(request, as: [Int].self)
        if case .success(let cached) = result {
            return cached
        }
        return []
    }
}

// 与 Android 阅读器一致：向前预取窗口按翻页速度在 10~24 页之间动态调整；
// 连续快翻时每次 +6，慢到一定程度回到 10。向后只做内存保留，不做主动预取。
private let mangaReaderMinLookAhead = 10
private let mangaReaderMaxLookAhead = 24
private let mangaReaderFastTurnSeconds: TimeInterval = 2.5
private let mangaReaderSlowTurnSeconds: TimeInterval = 6.0
private let mangaReaderPrefetchBatch = 4
private let mangaReaderLocalPrefetchWindow = 3
private let mangaReaderHotPreloadWindow = 8
private let mangaReaderMemoryCapacity = 24

@MainActor
final class MangaPageImageStore: ObservableObject {
    static let shared = MangaPageImageStore()

    @Published private(set) var images: [String: UIImage] = [:]
    private var order: [String] = []
    private var inflight: [String: Task<MangaPageLoadResult, Never>] = [:]
    private let capacity = mangaReaderMemoryCapacity

    private init() {}

    func key(unit: ReaderUnit, page: Int) -> String {
        "\(unit.id):\(page)"
    }

    func cachedImage(forKey key: String) -> UIImage? {
        images[key]
    }

    func hasCached(unit: ReaderUnit, page: Int) -> Bool {
        images[key(unit: unit, page: page)] != nil
    }

    func load(
        unit: ReaderUnit,
        page: Int,
        foreground: Bool = true
    ) async -> MangaPageLoadResult {
        let key = key(unit: unit, page: page)
        if let image = images[key] {
            touch(key)
            return MangaPageLoadResult(image: image, pageCount: 0, error: nil)
        }
        if let task = inflight[key] {
            return await task.value
        }
        let task = Task {
            await MangaPageLoader.fetch(unit: unit, page: page, foreground: foreground)
        }
        inflight[key] = task
        let result = await task.value
        inflight.removeValue(forKey: key)
        if let image = result.image {
            store(image, key: key)
        }
        return result
    }

    private func store(_ image: UIImage, key: String) {
        images[key] = image
        order.removeAll { $0 == key }
        order.append(key)
        while order.count > capacity {
            let old = order.removeFirst()
            images.removeValue(forKey: old)
        }
    }

    private func touch(_ key: String) {
        order.removeAll { $0 == key }
        order.append(key)
    }
}

struct MangaReaderView: View {
    @ObservedObject var model: OnboardingModel
    let launch: ReaderLaunch
    @Environment(\.dismiss) private var dismiss

    @State private var unitIndex: Int
    @State private var pageIndex: Int
    @State private var displayedPageIndex: Int
    @State private var pageCount: Int
    @State private var sliderValue: Double
    @State private var image: UIImage?
    @State private var pageTransitionDirection = 1
    @State private var isLoading = true
    @State private var errorText: String?
    @State private var toolbarVisible = true
    @State private var fitMode: ReaderFitMode
    @State private var zoomScale: CGFloat = 1
    @State private var panOffset: CGSize = .zero
    @State private var hint: String?
    @State private var hideTask: Task<Void, Never>?
    @State private var hintTask: Task<Void, Never>?
    @State private var filmstripReady = false
    @State private var prefetchTask: Task<Void, Never>?
    @State private var lookAhead = mangaReaderMinLookAhead
    @State private var prefetchedPages: Set<Int> = []
    @State private var lastPageTurnTime: TimeInterval = 0
    @State private var lastPageTurnPage = -1
    @State private var recentPageTurnDurations: [TimeInterval] = []

    // 胶片带整体按 1.2 倍显示，并比原来略向下贴近底边一点。
    private let filmColumnWidth: CGFloat = 100.8
    // 额外高度留给当前页的放大、上移和投影，避免高亮格被裁掉。
    private let filmBarHeight: CGFloat = 98
    private let filmGap: CGFloat = 0

    init(model: OnboardingModel, launch: ReaderLaunch) {
        self._model = ObservedObject(wrappedValue: model)
        self.launch = launch
        let safeIndex = min(max(0, launch.startIndex), max(0, launch.units.count - 1))
        let unit = launch.units[safeIndex]
        let startPage = min(max(0, launch.startPage), max(0, unit.pageCount - 1))
        self._unitIndex = State(initialValue: safeIndex)
        self._pageIndex = State(initialValue: startPage)
        self._displayedPageIndex = State(initialValue: startPage)
        self._pageCount = State(initialValue: max(0, unit.pageCount))
        self._sliderValue = State(initialValue: Double(startPage))
        let portrait = UIScreen.main.bounds.height >= UIScreen.main.bounds.width
        self._fitMode = State(initialValue: portrait ? .width : .page)
    }

    private var currentUnit: ReaderUnit {
        launch.units[min(max(unitIndex, 0), launch.units.count - 1)]
    }

    /// iOS 原生页面切换的滑动手势：新页从翻页方向滑入，旧页往反方向滑出。
    private var pageTurnTransition: AnyTransition {
        let forward = pageTransitionDirection >= 0
        return .asymmetric(
            insertion: .move(edge: forward ? .trailing : .leading),
            removal: .move(edge: forward ? .leading : .trailing)
        )
    }

    var body: some View {
        GeometryReader { geo in
            let axis = model.filmAxisMode.resolvedAxis(width: geo.size.width, height: geo.size.height)
            let bottomFilmVisible = axis == .bottom
                && image != nil
                && pageCount > 1
            let bottomReserve: CGFloat = axis == .bottom && pageCount > 1
                ? filmBarHeight + filmGap
                : 0

            ZStack {
                Color.black.ignoresSafeArea()

                pageLayer(axis: axis)
                    .clipped()
                    .padding(.trailing, axis == .side ? filmColumnWidth : 0)
                    .padding(.bottom, bottomReserve)

                if axis == .side {
                    sideFilmstrip
                        .frame(width: filmColumnWidth)
                        .frame(maxWidth: .infinity, alignment: .trailing)
                }

                if axis == .bottom {
                    VStack(spacing: 0) {
                        Spacer(minLength: 0)
                        bottomFilmstrip(visible: bottomFilmVisible)
                            .frame(height: filmBarHeight)
                            .padding(.bottom, filmGap)
                    }
                    .opacity(bottomFilmVisible ? 1 : 0)
                    .blur(radius: bottomFilmVisible ? 0 : 10)
                    .allowsHitTesting(bottomFilmVisible)
                    .animation(.easeInOut(duration: 0.22), value: bottomFilmVisible)
                }

                VStack(spacing: 0) {
                    if toolbarVisible {
                        topBar
                            .padding(.top, 40)
                            .padding(.trailing, axis == .side ? filmColumnWidth : 0)
                    }
                    Spacer()
                    if toolbarVisible {
                        bottomBar
                            .padding(
                                .bottom,
                                axis == .bottom && bottomFilmVisible
                                    ? filmBarHeight + filmGap
                                    : 0
                            )
                            .padding(.trailing, axis == .side ? filmColumnWidth : 0)
                    }
                }

                MangaCachePill(
                    unit: currentUnit,
                    displayedPage: displayedPageIndex,
                    pageCount: pageCount,
                    lookAhead: lookAhead,
                    prefetchedPages: prefetchedPages
                )
                    .padding(.top, 6)
                    .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .top)
            }
        }
        .statusBar(hidden: true)
        .persistentSystemOverlays(.hidden)
        .preferredColorScheme(.dark)
        .interactiveDismissDisabled(true)
        .task(id: "\(currentUnit.id):\(pageIndex)") {
            await loadCurrentPage()
        }
        .onAppear {
            scheduleToolbarHide()
            if pageIndex > 0 {
                showHint("上次读到第 \(pageIndex + 1) 页")
            }
        }
        .onChange(of: pageIndex) { newValue in
            sliderValue = Double(newValue)
        }
        .onChange(of: displayedPageIndex) { _ in
            resetZoom()
        }
        .onChange(of: unitIndex) { _ in
            resetZoom()
        }
    }

    @ViewBuilder
    private func pageLayer(axis: ReaderFilmAxis) -> some View {
        ZStack {
            if let image {
                MangaPageStage(
                    image: image,
                    fitMode: fitMode,
                    zoomScale: $zoomScale,
                    panOffset: $panOffset,
                    onTapLeft: { goToPage(pageIndex - 1) },
                    onTapRight: { goToPage(pageIndex + 1) },
                    onCenterTap: { toggleToolbar() }
                )
                .id("\(currentUnit.id)-\(displayedPageIndex)")
                .transition(pageTurnTransition)
            }

            if isLoading {
                ProgressView()
                    .tint(.white)
                    .padding(18)
                    .background(.ultraThinMaterial, in: Circle())
            }

            if let errorText {
                VStack(spacing: 12) {
                    Text(errorText)
                        .font(.footnote)
                        .foregroundStyle(.white)
                        .multilineTextAlignment(.center)
                        .padding(.horizontal, 24)
                    Button("重试") {
                        Task {
                            await loadCurrentPage()
                        }
                    }
                    .font(.subheadline.bold())
                    .foregroundStyle(.white)
                    .padding(.horizontal, 18)
                    .padding(.vertical, 9)
                    .background(.ultraThinMaterial, in: Capsule())
                }
                .padding(20)
                .background(Color.black.opacity(0.72), in: RoundedRectangle(cornerRadius: 16))
                .padding(.horizontal, 24)
            }

            if let hint {
                VStack {
                    Spacer()
                    Text(hint)
                        .font(.footnote)
                        .foregroundStyle(.white)
                        .padding(.horizontal, 16)
                        .padding(.vertical, 9)
                        .background(Color.black.opacity(0.72), in: Capsule())
                        .padding(.bottom, 110)
                }
                .transition(.opacity)
            }
        }
    }

    private var topBar: some View {
        HStack(spacing: 10) {
            Button {
                closeReader()
            } label: {
                Image(systemName: "chevron.left")
                    .font(.system(size: 18, weight: .semibold))
                    .foregroundStyle(.white)
                    .frame(width: 34, height: 34)
            }
            .buttonStyle(.plain)
            .accessibilityIdentifier("mangaReaderBackButton")

            VStack(alignment: .leading, spacing: 2) {
                Text(launch.workTitle)
                    .font(.subheadline.bold())
                    .foregroundStyle(.white)
                    .lineLimit(1)
                Text(currentUnit.title)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
            }
            Spacer()
            Text("\(displayedPageIndex + 1) / \(max(1, pageCount))")
                .font(.caption.monospacedDigit())
                .foregroundStyle(.white)
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 8)
        .background(.ultraThinMaterial)
        .transition(.move(edge: .top).combined(with: .opacity))
    }

    private var bottomBar: some View {
        VStack(spacing: 8) {
            Slider(
                value: $sliderValue,
                in: 0...Double(max(1, pageCount - 1)),
                step: 1
            ) { editing in
                if !editing {
                    goToPage(Int(sliderValue.rounded()))
                }
            }
            .tint(WenmanPalette.green)
            .disabled(pageCount <= 1)

            HStack(spacing: 12) {
                Button {
                    goToPage(pageIndex - 1)
                } label: {
                    Image(systemName: "chevron.left.circle.fill")
                        .font(.system(size: 26))
                        .foregroundStyle(.white)
                }
                .buttonStyle(.plain)

                Button {
                    fitMode = fitMode == .width ? .page : .width
                    resetZoom()
                } label: {
                    Text(fitMode == .width ? "按宽" : "整页")
                        .font(.caption.bold())
                        .foregroundStyle(.white)
                        .padding(.horizontal, 9)
                        .padding(.vertical, 6)
                        .background(Color.white.opacity(0.12), in: Capsule())
                }
                .buttonStyle(.plain)

                Spacer()

                if unitIndex > 0 {
                    Button("上一话") {
                        previousChapter()
                    }
                    .font(.caption)
                    .foregroundStyle(.white)
                    .buttonStyle(.plain)
                }
                if unitIndex + 1 < launch.units.count {
                    Button("下一话") {
                        nextChapter()
                    }
                    .font(.caption)
                    .foregroundStyle(.white)
                    .buttonStyle(.plain)
                }

                Spacer()

                Button {
                    goToPage(pageIndex + 1)
                } label: {
                    Image(systemName: "chevron.right.circle.fill")
                        .font(.system(size: 26))
                        .foregroundStyle(.white)
                }
                .buttonStyle(.plain)
            }
        }
        .padding(.horizontal, 14)
        .padding(.top, 6)
        .padding(.bottom, 8)
        .background(.ultraThinMaterial)
        .transition(.move(edge: .bottom).combined(with: .opacity))
    }

    private func bottomFilmstrip(visible: Bool) -> some View {
        MangaFilmstripView(
            unit: currentUnit,
            pageCount: max(1, pageCount),
            currentPage: pageIndex,
            axis: .bottom,
            dense: $model.filmDense,
            enabled: filmstripReady && visible
        ) { page in
            goToPage(page)
        }
    }

    private var sideFilmstrip: some View {
        MangaFilmstripView(
            unit: currentUnit,
            pageCount: max(1, pageCount),
            currentPage: pageIndex,
            axis: .side,
            dense: $model.filmDense,
            enabled: filmstripReady && pageCount > 1
        ) { page in
            goToPage(page)
        }
    }

    private func loadCurrentPage() async {
        let unit = currentUnit
        let page = pageIndex
        let key = MangaPageImageStore.shared.key(unit: unit, page: page)
        notePageTurn(page)
        isLoading = true
        prefetchTask?.cancel()
        prefetchTask = nil

        if let cached = MangaPageImageStore.shared.cachedImage(forKey: key) {
            showPageImage(cached, page: page)
            errorText = nil
            isLoading = false
            filmstripReady = true
            if pageCount > 0 {
                model.recordProgress(
                    workId: launch.workId,
                    unitId: unit.id,
                    pageIndex: page,
                    pageCount: pageCount
                )
            }
            schedulePrefetch(unit: unit, from: page)
            return
        }

        let result = await MangaPageImageStore.shared.load(unit: unit, page: page)
        guard !Task.isCancelled else {
            return
        }
        if let fetched = result.image {
            showPageImage(fetched, page: page)
            if result.pageCount > 0 {
                pageCount = result.pageCount
            }
            errorText = nil
            isLoading = false
            filmstripReady = true
            model.recordProgress(
                workId: launch.workId,
                unitId: unit.id,
                pageIndex: page,
                pageCount: max(pageCount, 1)
            )
            schedulePrefetch(unit: unit, from: page)
        } else {
            errorText = result.error ?? "加载页面失败。"
            isLoading = false
            withAnimation(.easeInOut(duration: 0.2)) {
                toolbarVisible = true
            }
            scheduleToolbarHide()
        }
    }

    /// 切页时只更新展示图和显示页码，并把翻页方向交给 SwiftUI 的横向页面过渡。
    private func showPageImage(_ newImage: UIImage, page: Int) {
        let previousImage = image
        let previousPage = displayedPageIndex
        guard page != previousPage else {
            image = newImage
            displayedPageIndex = page
            return
        }
        guard previousImage != nil else {
            image = newImage
            displayedPageIndex = page
            return
        }
        pageTransitionDirection = page > previousPage ? 1 : -1
        resetZoom()
        withAnimation(.easeInOut(duration: 0.22)) {
            image = newImage
            displayedPageIndex = page
        }
    }

    private func schedulePrefetch(unit: ReaderUnit, from page: Int) {
        prefetchTask?.cancel()
        let upper = max(pageCount, unit.pageCount)
        let start = page + 1
        guard start < upper else {
            prefetchTask = nil
            return
        }
        let local = isLocalUnit(unit)
        let window = local ? mangaReaderLocalPrefetchWindow : lookAhead
        let end = min(upper, start + window)
        prefetchTask = Task { @MainActor in
            if local {
                for next in start..<end {
                    if Task.isCancelled || currentUnit.id != unit.id {
                        break
                    }
                    if MangaPageImageStore.shared.hasCached(unit: unit, page: next) {
                        continue
                    }
                    let result = await MangaPageImageStore.shared.load(
                        unit: unit,
                        page: next,
                        foreground: false
                    )
                    if Task.isCancelled || currentUnit.id != unit.id {
                        break
                    }
                    if result.image != nil,
                        result.pageCount > 0,
                        currentUnit.id == unit.id,
                        pageCount != result.pageCount
                    {
                        pageCount = result.pageCount
                    }
                }
                return
            }
            // 先让紧邻的几页完成解码并进内存：点击两侧翻页时不再临时解码/闪加载图标。
            // 磁盘 lookAhead 仍继续往后铺，超过这几页的部分走后台落盘，不占解码内存。
            let hotEnd = min(end, start + mangaReaderHotPreloadWindow)
            for next in start..<hotEnd {
                if Task.isCancelled || currentUnit.id != unit.id {
                    break
                }
                if MangaPageImageStore.shared.hasCached(unit: unit, page: next) {
                    continue
                }
                let result = await MangaPageImageStore.shared.load(
                    unit: unit,
                    page: next,
                    foreground: false
                )
                if Task.isCancelled || currentUnit.id != unit.id {
                    break
                }
                if result.image != nil,
                    result.pageCount > 0,
                    pageCount != result.pageCount
                {
                    pageCount = result.pageCount
                }
            }
            while !Task.isCancelled, currentUnit.id == unit.id {
                var batch: [Int] = []
                var target = start
                while target < end, batch.count < mangaReaderPrefetchBatch {
                    if !prefetchedPages.contains(target),
                        !MangaPageImageStore.shared.hasCached(unit: unit, page: target)
                    {
                        batch.append(target)
                    }
                    target += 1
                }
                guard !batch.isEmpty else { break }
                let cached = await MangaPageLoader.prefetch(unit: unit, pages: batch)
                if Task.isCancelled || currentUnit.id != unit.id {
                    break
                }
                if cached.isEmpty {
                    break
                }
                for index in cached where index >= 0 && index < upper {
                    prefetchedPages.insert(index)
                }
            }
        }
    }

    /// Android 的翻页窗口自适应：最近 5 次翻页的中位数 < 2.5s 时向前窗口 +6（上限 24）；
    /// 中位数 > 6s 时回落到 10。
    private func notePageTurn(_ page: Int) {
        guard page != lastPageTurnPage else { return }
        let now = ProcessInfo.processInfo.systemUptime
        if lastPageTurnTime > 0 {
            let delta = now - lastPageTurnTime
            if delta > 0, delta < 60 {
                recentPageTurnDurations.append(delta)
                if recentPageTurnDurations.count > 5 {
                    recentPageTurnDurations.removeFirst(recentPageTurnDurations.count - 5)
                }
                let sorted = recentPageTurnDurations.sorted()
                let median = sorted[sorted.count / 2]
                if median < mangaReaderFastTurnSeconds {
                    lookAhead = min(
                        mangaReaderMaxLookAhead,
                        max(mangaReaderMinLookAhead, lookAhead + 6)
                    )
                } else if median > mangaReaderSlowTurnSeconds {
                    lookAhead = mangaReaderMinLookAhead
                }
            }
        }
        lastPageTurnTime = now
        lastPageTurnPage = page
    }

    private func isLocalUnit(_ unit: ReaderUnit) -> Bool {
        if let path = unit.localPath, !path.isEmpty {
            return true
        }
        return false
    }

    private func goToPage(_ target: Int) {
        if pageCount <= 0 {
            pageIndex = max(0, target)
            return
        }
        if target < 0 {
            if unitIndex > 0 {
                let previous = launch.units[unitIndex - 1]
                switchUnit(to: unitIndex - 1, page: max(0, previous.pageCount - 1))
            } else {
                showHint("已经是第一页")
            }
            return
        }
        if target >= pageCount {
            if unitIndex + 1 < launch.units.count {
                switchUnit(to: unitIndex + 1, page: 0)
            } else {
                showHint("已经是最后一话")
            }
            return
        }
        if target != pageIndex {
            let key = MangaPageImageStore.shared.key(unit: currentUnit, page: target)
            if let cached = MangaPageImageStore.shared.cachedImage(forKey: key) {
                showPageImage(cached, page: target)
                errorText = nil
                isLoading = false
                filmstripReady = true
            } else {
                errorText = nil
                isLoading = true
            }
            pageIndex = target
        }
    }

    private func switchUnit(to index: Int, page: Int) {
        guard launch.units.indices.contains(index) else {
            return
        }
        let target = launch.units[index]
        let safePage = min(max(0, page), max(0, target.pageCount - 1))
        unitIndex = index
        pageIndex = safePage
        displayedPageIndex = safePage
        pageCount = max(0, target.pageCount)
        image = nil
        errorText = nil
        isLoading = true
        lookAhead = mangaReaderMinLookAhead
        prefetchedPages = []
        lastPageTurnTime = 0
        lastPageTurnPage = -1
        recentPageTurnDurations = []
        prefetchTask?.cancel()
        prefetchTask = nil
        resetZoom()
        sliderValue = Double(safePage)
    }

    private func previousChapter() {
        guard unitIndex > 0 else { return }
        let target = launch.units[unitIndex - 1]
        switchUnit(to: unitIndex - 1, page: max(0, target.pageCount - 1))
    }

    private func nextChapter() {
        guard unitIndex + 1 < launch.units.count else { return }
        switchUnit(to: unitIndex + 1, page: 0)
    }

    private func resetZoom() {
        zoomScale = 1
        panOffset = .zero
    }

    private func toggleToolbar() {
        withAnimation(.easeInOut(duration: 0.18)) {
            toolbarVisible.toggle()
        }
        if toolbarVisible {
            scheduleToolbarHide()
        } else {
            hideTask?.cancel()
        }
    }

    private func scheduleToolbarHide() {
        hideTask?.cancel()
        hideTask = Task { @MainActor in
            try? await Task.sleep(nanoseconds: 3_400_000_000)
            if Task.isCancelled {
                return
            }
            if errorText == nil, !isLoading {
                withAnimation(.easeInOut(duration: 0.2)) {
                    toolbarVisible = false
                }
            }
        }
    }

    private func showHint(_ text: String) {
        withAnimation(.easeInOut(duration: 0.15)) {
            hint = text
        }
        hintTask?.cancel()
        hintTask = Task { @MainActor in
            try? await Task.sleep(nanoseconds: 1_200_000_000)
            if Task.isCancelled {
                return
            }
            withAnimation(.easeInOut(duration: 0.2)) {
                hint = nil
            }
        }
    }

    private func closeReader() {
        model.recordProgress(
            workId: launch.workId,
            unitId: currentUnit.id,
            pageIndex: displayedPageIndex,
            pageCount: max(pageCount, 1)
        )
        hideTask?.cancel()
        hintTask?.cancel()
        prefetchTask?.cancel()
        prefetchTask = nil
        dismiss()
    }
}

struct MangaPageStage: View {
    let image: UIImage
    let fitMode: ReaderFitMode
    @Binding var zoomScale: CGFloat
    @Binding var panOffset: CGSize
    let onTapLeft: () -> Void
    let onTapRight: () -> Void
    let onCenterTap: () -> Void

    @State private var zoomBase: CGFloat = 1
    @State private var panBase: CGSize = .zero

    var body: some View {
        GeometryReader { geo in
            let aspect = max(0.01, image.size.width / max(1, image.size.height))
            let baseWidth = fitMode == .width
                ? geo.size.width
                : min(geo.size.width, geo.size.height * aspect)
            let baseHeight = baseWidth / aspect
            let contentWidth = baseWidth * zoomScale
            let contentHeight = baseHeight * zoomScale
            let maxPanX = max(0, (contentWidth - geo.size.width) / 2)
            let maxPanY = max(0, (contentHeight - geo.size.height) / 2)
            let canPan = zoomScale > 1.01
                || contentHeight > geo.size.height + 1
                || contentWidth > geo.size.width + 1

            ZStack {
                Image(uiImage: image)
                    .resizable()
                    .interpolation(.high)
                    .frame(width: baseWidth, height: baseHeight)
                    .scaleEffect(zoomScale)
                    .offset(panOffset)
                    .frame(width: geo.size.width, height: geo.size.height)
                    .clipped()
            }
            .frame(width: geo.size.width, height: geo.size.height)
            .contentShape(Rectangle())
            .overlay(
                HStack(spacing: 0) {
                    // 左右两侧是独立单击区，不再等整页 ExclusiveGesture 的双击判定，
                    // 点击后立刻翻页；中间区域仍保留双击缩放。
                    Color.clear
                        .frame(width: geo.size.width * 0.30, height: geo.size.height)
                        .contentShape(Rectangle())
                        .onTapGesture {
                            onTapLeft()
                        }
                    Color.clear
                        .frame(width: geo.size.width * 0.40, height: geo.size.height)
                        .contentShape(Rectangle())
                        .gesture(
                            ExclusiveGesture(
                                TapGesture(count: 2),
                                SpatialTapGesture()
                            )
                            .onEnded { value in
                                switch value {
                                case .first:
                                    toggleDoubleTapZoom()
                                case .second:
                                    onCenterTap()
                                }
                            }
                        )
                    Color.clear
                        .frame(width: geo.size.width * 0.30, height: geo.size.height)
                        .contentShape(Rectangle())
                        .onTapGesture {
                            onTapRight()
                        }
                }
            )
            .simultaneousGesture(
                DragGesture(minimumDistance: 10)
                    .onChanged { value in
                        guard canPan else {
                            return
                        }
                        let nextX = min(max(panBase.width + value.translation.width, -maxPanX), maxPanX)
                        let nextY = min(max(panBase.height + value.translation.height, -maxPanY), maxPanY)
                        panOffset = CGSize(width: nextX, height: nextY)
                    }
                    .onEnded { value in
                        if canPan {
                            if zoomScale <= 1.01,
                                abs(value.translation.width) > abs(value.translation.height),
                                abs(value.translation.width) > 60
                            {
                                panOffset = .zero
                                panBase = .zero
                                if value.translation.width < 0 {
                                    onTapRight()
                                } else {
                                    onTapLeft()
                                }
                            } else {
                                panBase = panOffset
                            }
                        } else {
                            panBase = .zero
                            panOffset = .zero
                            if abs(value.translation.width) > abs(value.translation.height),
                                abs(value.translation.width) > 60
                            {
                                if value.translation.width < 0 {
                                    onTapRight()
                                } else {
                                    onTapLeft()
                                }
                            }
                        }
                    }
            )
            .simultaneousGesture(
                MagnificationGesture()
                    .onChanged { value in
                        zoomScale = min(max(zoomBase * value, 1), 4)
                    }
                    .onEnded { _ in
                        zoomBase = zoomScale
                        if zoomScale <= 1.01 {
                            zoomScale = 1
                            zoomBase = 1
                            panOffset = .zero
                            panBase = .zero
                        }
                    }
            )
            .onChange(of: zoomScale) { newValue in
                if newValue <= 1.01 {
                    zoomBase = 1
                    panBase = .zero
                    panOffset = .zero
                }
                let width = baseWidth * newValue
                let height = baseHeight * newValue
                let limitX = max(0, (width - geo.size.width) / 2)
                let limitY = max(0, (height - geo.size.height) / 2)
                panOffset = CGSize(
                    width: min(max(panOffset.width, -limitX), limitX),
                    height: min(max(panOffset.height, -limitY), limitY)
                )
                panBase = panOffset
            }
            .onChange(of: fitMode) { _ in
                zoomBase = 1
                panBase = .zero
                zoomScale = 1
                panOffset = .zero
            }
        }
        .onAppear {
            zoomBase = zoomScale
            panBase = panOffset
        }
    }

    private func toggleDoubleTapZoom() {
        if zoomScale > 1.01 {
            zoomScale = 1
            zoomBase = 1
            panOffset = .zero
            panBase = .zero
        } else {
            zoomScale = 2
            zoomBase = 2
            panOffset = .zero
            panBase = .zero
        }
    }
}

private struct MangaCachePill: View {
    let unit: ReaderUnit
    let displayedPage: Int
    let pageCount: Int
    let lookAhead: Int
    let prefetchedPages: Set<Int>
    @ObservedObject private var imageStore = MangaPageImageStore.shared

    var body: some View {
        HStack(spacing: 7) {
            Text("\(cachedAheadCount)")
                .frame(minWidth: 8)
            Circle()
                .fill(WenmanPalette.green)
                .frame(width: 4, height: 4)
            Text("\(cacheTargetCount)")
                .frame(minWidth: 8)
        }
        .font(.system(size: 12, weight: .bold).monospacedDigit())
        .foregroundStyle(WenmanPalette.green)
        .frame(height: 28)
        .padding(.horizontal, 12)
        .background(.ultraThinMaterial, in: Capsule())
        .overlay(Capsule().stroke(WenmanPalette.green, lineWidth: 1))
        .allowsHitTesting(false)
        .accessibilityElement(children: .ignore)
        .accessibilityLabel("已缓存 \(cachedAheadCount) 张，预期缓存 \(cacheTargetCount) 张")
        .accessibilityIdentifier("mangaCachePill")
    }

    private var cacheTargetCount: Int {
        let local = (unit.localPath?.isEmpty == false)
        let window = local ? mangaReaderLocalPrefetchWindow : lookAhead
        return min(window, max(0, pageCount - 1 - displayedPage))
    }

    private var cachedAheadCount: Int {
        let target = cacheTargetCount
        guard target > 0 else { return 0 }
        var count = 0
        for step in 1...target {
            let page = displayedPage + step
            if prefetchedPages.contains(page)
                || imageStore.hasCached(unit: unit, page: page)
            {
                count += 1
            }
        }
        return count
    }
}
