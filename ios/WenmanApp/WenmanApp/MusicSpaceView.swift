import SwiftUI
import UIKit
import UniformTypeIdentifiers
import Combine

enum MusicSpaceTab: String, CaseIterable, Identifiable, Hashable {
    case library
    case search
    case menu

    var id: String { rawValue }

    var title: String {
        switch self {
        case .library: return "音乐库"
        case .search: return "搜索"
        case .menu: return "菜单"
        }
    }

    var icon: String {
        switch self {
        case .library: return "square.stack"
        case .search: return "magnifyingglass"
        case .menu: return "line.3.horizontal"
        }
    }
}

struct MusicSpaceBackdrop: View {
    let track: MusicTrack?
    @State private var image: UIImage?
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    private var ambient: Color {
        MusicColor.ambient(hex: track?.ambientColor)
    }

    init(track: MusicTrack?) {
        self.track = track
        let cached = track.flatMap {
            MusicArtworkLoader.shared.cachedBackdrop(
                coverThumb: $0.coverThumb,
                localURL: $0.localArtworkURL
            )
        }
        _image = State(initialValue: cached)
    }

    var body: some View {
        GeometryReader { proxy in
            ZStack {
                Color.black
                if let image, track != nil {
                    Image(uiImage: image)
                        .resizable()
                        .scaledToFill()
                        .frame(width: proxy.size.width, height: proxy.size.height)
                        .opacity(0.72)
                }
                if track != nil {
                    LinearGradient(
                        colors: [
                            ambient.opacity(0.42),
                            ambient.opacity(0.18),
                            Color.black.opacity(0.80),
                        ],
                        startPoint: .top,
                        endPoint: .bottom
                    )
                    Color.black.opacity(0.20)
                }
            }
            .frame(width: proxy.size.width, height: proxy.size.height)
            .clipped()
        }
        .ignoresSafeArea()
        .allowsHitTesting(false)
        .animation(reduceMotion ? nil : .easeInOut(duration: 0.45), value: track?.id)
        .task(id: track?.id) {
            await loadBackdrop()
        }
    }

    private func loadBackdrop() async {
        guard let track else {
            image = nil
            return
        }
        if let cached = MusicArtworkLoader.shared.cachedBackdrop(
            coverThumb: track.coverThumb,
            localURL: track.localArtworkURL
        ) {
            image = cached
            return
        }
        let loaded = await MusicArtworkLoader.shared.loadBackdrop(
            coverThumb: track.coverThumb,
            localURL: track.localArtworkURL
        )
        guard !Task.isCancelled else { return }
        if reduceMotion {
            image = loaded
        } else {
            withAnimation(MusicMotion.standard) {
                image = loaded
            }
        }
    }
}

/// hero 源隐藏状态：只有源 cell 的 `MusicHeroSourceStateReader` 观察它，
/// 播放页打开/关闭时不再通过 MusicHomeView 参数触发整页重算。
@MainActor
final class MusicHeroState: ObservableObject {
    @Published var hiddenTrackID: String?
}

/// 底部 dock 的测量高度：由 dock 自己的 GeometryReader 写入，只有消费它的
/// 播放页小视图观察；不再通过 PreferenceKey 回写 MusicSpaceView 的 @State。
@MainActor
final class MusicDockMetrics: ObservableObject {
    @Published private(set) var height: CGFloat = 0

    func update(_ value: CGFloat) {
        let clamped = value.isFinite ? max(value, 0) : 0
        guard abs(clamped - height) > 0.01 else { return }
        height = clamped
    }
}

/// 只观察 player.current 的细粒度背景包装：MusicSpaceView 整页不再观察 player。
struct MusicSpacePlayerAmbientBackground: View {
    @ObservedObject var player: AudioPlayerController

    var body: some View {
        MusicSpaceAmbientBackground(track: player.current)
    }
}

/// 迷你播放器 + 播放进度条 + 音乐 tab 栏的统一悬浮胶囊。
struct MusicSpaceDock: View {
    @ObservedObject var player: AudioPlayerController
    let artworkNamespace: Namespace.ID
    @Binding var selectedTab: MusicSpaceTab
    /// 由 MusicSpaceView 的 showNowPlaying 状态传入；迷你播放器是否显示仍由
    /// dock 自己观察 player.current 决定，父视图不再读取 player。
    let hideMiniPlayer: Bool
    let onOpenNowPlaying: () -> Void
    let onExit: () -> Void
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    private var showsMiniPlayer: Bool {
        !hideMiniPlayer && player.current != nil
    }

    var body: some View {
        VStack(spacing: 0) {
            if showsMiniPlayer, player.current != nil {
                MiniPlayerBar(
                    player: player,
                    progress: player.progress,
                    artworkNamespace: artworkNamespace,
                    onOpen: onOpenNowPlaying
                )
                .transition(.opacity)

                MusicDockProgressBar(player: player, progress: player.progress)
                    .transition(.opacity)
            }

            MusicSpaceTabBar(selectedTab: $selectedTab, onExit: onExit)
        }
        .background(
            .ultraThinMaterial,
            in: RoundedRectangle(cornerRadius: 28, style: .continuous)
        )
        .overlay(
            RoundedRectangle(cornerRadius: 28, style: .continuous)
                .stroke(Color.white.opacity(0.16), lineWidth: 1)
        )
        .clipShape(RoundedRectangle(cornerRadius: 28, style: .continuous))
        .shadow(color: Color.black.opacity(0.45), radius: 18, y: 10)
        .animation(reduceMotion ? nil : MusicMotion.spring, value: showsMiniPlayer)
    }
}

struct MusicSpaceView: View {
    @ObservedObject var model: OnboardingModel
    /// 不在这里观察整个 player：环境色/dock/播放页分别由各自的小视图观察，
    /// 避免 lyricsText / currentVersions / queue 等发布触发整页重算。
    let player: AudioPlayerController
    let onExit: () -> Void
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    @State private var selectedTab: MusicSpaceTab = .library
    @State private var selectedAlbum: OnboardingAudioAlbum?
    @State private var showNowPlaying = false
    @State private var nowPlayingHeroTrackID: String?
    @State private var nowPlayingHeroFromLibrary = false
    @StateObject private var heroState = MusicHeroState()
    @StateObject private var dockMetrics = MusicDockMetrics()
    @Namespace private var nowPlayingNamespace
    @Namespace private var libraryAlbumNamespace
    @Namespace private var searchAlbumNamespace

    /// 底栏当前离屏幕下边缘的视觉留白是「安全区下边距 + 10pt 内边距」。
    /// 整体下移这个留白的三分之一，让迷你播放器离底边更近一点。
    private var dockDownShift: CGFloat {
        let bottomInset = UIApplication.shared.connectedScenes
            .compactMap { $0 as? UIWindowScene }
            .flatMap { $0.windows }
            .first(where: { $0.isKeyWindow })?
            .safeAreaInsets.bottom ?? 0
        return (bottomInset + 10) / 3
    }

    var body: some View {
        ZStack(alignment: .bottom) {
            MusicSpacePlayerAmbientBackground(player: player)

            content
                .frame(maxWidth: .infinity, maxHeight: .infinity)
                .ignoresSafeArea(.container, edges: .bottom)

            if let album = selectedAlbum {
                MusicAlbumDetailView(
                    album: album,
                    model: model,
                    player: player,
                    artworkNamespace: selectedTab == .search
                        ? searchAlbumNamespace
                        : libraryAlbumNamespace
                ) {
                    closeAlbum()
                }
                .frame(maxWidth: .infinity, maxHeight: .infinity)
                .zIndex(20)
            }

            if showNowPlaying {
                MusicNowPlayingView(
                    player: player,
                    progress: player.progress,
                    artworkNamespace: nowPlayingNamespace,
                    artworkHeroID: nowPlayingHeroFromLibrary
                        ? MusicHeroID.trackArtwork(nowPlayingHeroTrackID ?? "")
                        : MusicHeroID.nowPlayingArtwork,
                    dockMetrics: dockMetrics
                ) {
                    closeNowPlaying()
                }
                .frame(maxWidth: .infinity, maxHeight: .infinity)
                .zIndex(30)
            }

            MusicSpaceDock(
                player: player,
                artworkNamespace: nowPlayingNamespace,
                selectedTab: selectedTabBinding,
                hideMiniPlayer: showNowPlaying,
                onOpenNowPlaying: openNowPlaying,
                onExit: exitMusicSpace
            )
            .padding(.horizontal, 10)
            .padding(.bottom, 10)
            .offset(y: dockDownShift)
            .background(
                GeometryReader { proxy in
                    Color.clear
                        .onAppear { dockMetrics.update(proxy.size.height) }
                        .onChange(of: proxy.size.height) { newHeight in
                            dockMetrics.update(newHeight)
                        }
                }
            )
            .ignoresSafeArea(.keyboard, edges: .bottom)
            .zIndex(40)

            if MusicDebugFlags.showsFPSHUD {
                MusicFPSDebugHUD()
                    .padding(.leading, 10)
                    .padding(.top, 8)
                    .frame(
                        maxWidth: .infinity,
                        maxHeight: .infinity,
                        alignment: .topLeading
                    )
                    .allowsHitTesting(false)
                    .zIndex(100)
            }
        }
        .animation(reduceMotion ? nil : .easeInOut(duration: 0.2), value: selectedTab)
        .task {
            await model.ensureMusicSpaceAudioReady()
            LocalAudioStore.shared.loadIfNeeded()
        }
        .onReceive(NotificationCenter.default.publisher(for: .v5LocalAudioChanged)) { _ in
            Task { await model.reloadAudioAfterLocalChange() }
        }
    }

    @ViewBuilder
    private var content: some View {
        switch selectedTab {
        case .library:
            MusicHomeView(
                model: model,
                player: player,
                selectedAlbum: $selectedAlbum,
                albumNamespace: libraryAlbumNamespace,
                autoLoadAudio: false,
                onSearch: {
                    withAnimation(reduceMotion ? nil : MusicMotion.quick) {
                        selectedTab = .search
                    }
                },
                trackHeroNamespace: nowPlayingNamespace,
                heroState: heroState,
                onPlayFromCover: { track, queue in
                    openNowPlayingFromCover(track: track, queue: queue)
                }
            )
            .id(MusicSpaceTab.library)
            .transition(.opacity)
        case .search:
            MusicHomeView(
                model: model,
                player: player,
                selectedAlbum: $selectedAlbum,
                albumNamespace: searchAlbumNamespace,
                searchMode: true,
                autoLoadAudio: false,
                trackHeroNamespace: nowPlayingNamespace,
                heroState: heroState,
                onPlayFromCover: { track, queue in
                    openNowPlayingFromCover(track: track, queue: queue)
                }
            )
            .id(MusicSpaceTab.search)
            .transition(.opacity)
        case .menu:
            MusicMenuView(onExit: onExit)
                .id(MusicSpaceTab.menu)
                .transition(.opacity)
        }
    }

    private func openNowPlaying() {
        nowPlayingHeroTrackID = nil
        nowPlayingHeroFromLibrary = false
        heroState.hiddenTrackID = nil
        withAnimation(reduceMotion ? nil : MusicMotion.spring) {
            showNowPlaying = true
        }
    }

    /// 曲库封面点击：立刻播放并打开播放页，源封面与目标封面共用 matchedGeometry，
    /// 播放页其余部件/背景通过 appeared 状态渐显。
    private func openNowPlayingFromCover(track: MusicTrack, queue: [MusicTrack]) {
        nowPlayingHeroTrackID = track.id
        nowPlayingHeroFromLibrary = true
        heroState.hiddenTrackID = track.id
        player.play(track: track, queue: queue)
        withAnimation(reduceMotion ? nil : MusicMotion.spring) {
            showNowPlaying = true
        }
    }

    private func closeNowPlaying() {
        withAnimation(reduceMotion ? nil : MusicMotion.spring) {
            showNowPlaying = false
        }
        // 关闭事务里立刻恢复源 cell 的 matchedGeometryEffect（与旧行为一致）。
        heroState.hiddenTrackID = nil
        scheduleHeroCleanup()
    }

    private func scheduleHeroCleanup() {
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.55) {
            guard !self.showNowPlaying else { return }
            self.nowPlayingHeroFromLibrary = false
            self.heroState.hiddenTrackID = nil
            self.nowPlayingHeroTrackID = nil
        }
    }

    private var selectedTabBinding: Binding<MusicSpaceTab> {
        Binding(
            get: { selectedTab },
            set: { tab in
                if showNowPlaying {
                    withAnimation(reduceMotion ? nil : MusicMotion.spring) {
                        showNowPlaying = false
                        selectedTab = tab
                    }
                    heroState.hiddenTrackID = nil
                    selectedAlbum = nil
                    scheduleHeroCleanup()
                } else {
                    withAnimation(reduceMotion ? nil : MusicMotion.quick) {
                        selectedTab = tab
                    }
                    selectedAlbum = nil
                }
            }
        )
    }

    private func exitMusicSpace() {
        if showNowPlaying {
            withAnimation(reduceMotion ? nil : MusicMotion.spring) {
                showNowPlaying = false
            }
            heroState.hiddenTrackID = nil
            scheduleHeroCleanup()
        }
        onExit()
    }

    private func closeAlbum() {
        withAnimation(reduceMotion ? nil : MusicMotion.spring) {
            selectedAlbum = nil
        }
    }
}

/// 音乐库/列表页的全屏底色：从当前曲目的环境色延伸出来，替代纯黑底栏。
struct MusicSpaceAmbientBackground: View {
    let ambientHex: String?
    let animationID: String?
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    init(track: MusicTrack?) {
        ambientHex = track?.ambientColor
        animationID = track?.id
    }

    init(ambientHex: String?, animationID: String? = nil) {
        self.ambientHex = ambientHex
        self.animationID = animationID
    }

    var body: some View {
        let ambient = MusicColor.ambient(hex: ambientHex)
        ZStack {
            Color.black
            LinearGradient(
                colors: [
                    ambient.opacity(0.46),
                    ambient.opacity(0.22),
                    ambient.opacity(0.08),
                    Color.black.opacity(0.94),
                ],
                startPoint: .top,
                endPoint: .bottom
            )
            Color.black.opacity(0.12)
        }
        .ignoresSafeArea()
        .animation(reduceMotion ? nil : .easeInOut(duration: 0.45), value: animationID)
    }
}

struct MusicSpaceTabBar: View {
    @Binding var selectedTab: MusicSpaceTab
    let onExit: () -> Void
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    var body: some View {
        HStack(spacing: 4) {
            tabButton(.library)
            exitButton
            tabButton(.search)
            tabButton(.menu)
        }
        .padding(8)
    }

    private func tabButton(_ tab: MusicSpaceTab) -> some View {
        Button {
            withAnimation(reduceMotion ? nil : MusicMotion.quick) {
                selectedTab = tab
            }
        } label: {
            VStack(spacing: 3) {
                Image(systemName: tab.icon)
                    .font(.system(size: 16, weight: .semibold))
                Text(tab.title)
                    .font(.system(size: 10, weight: .semibold))
                    .lineLimit(1)
            }
            .foregroundStyle(
                selectedTab == tab ? WenmanPalette.green : Color.white.opacity(0.65)
            )
            .frame(maxWidth: .infinity)
            .padding(.vertical, 7)
            .background(
                selectedTab == tab ? WenmanPalette.green.opacity(0.12) : Color.clear,
                in: RoundedRectangle(cornerRadius: 16, style: .continuous)
            )
        }
        .buttonStyle(MusicPressButtonStyle(scale: 0.94, opacity: 0.86))
        .accessibilityIdentifier("musicSpaceTab-\(tab.rawValue)")
    }

    private var exitButton: some View {
        Button {
            onExit()
        } label: {
            VStack(spacing: 3) {
                Image(systemName: "arrow.left.circle")
                    .font(.system(size: 16, weight: .semibold))
                Text("返回文漫")
                    .font(.system(size: 10, weight: .semibold))
                    .lineLimit(1)
                    .minimumScaleFactor(0.75)
            }
            .foregroundStyle(Color.white.opacity(0.78))
            .frame(maxWidth: .infinity)
            .padding(.vertical, 7)
        }
        .buttonStyle(MusicPressButtonStyle(scale: 0.94, opacity: 0.86))
        .accessibilityIdentifier("musicSpaceExit")
    }
}

struct MusicMenuView: View {
    let onExit: () -> Void
    @StateObject private var localStore = LocalAudioStore.shared
    @State private var showImporter = false
    @State private var isClearingCache = false
    @State private var cacheStatus: String?
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 16) {
                HStack(alignment: .firstTextBaseline) {
                    Text("菜单")
                        .font(.system(size: 22, weight: .bold))
                        .foregroundStyle(.white)
                    Spacer()
                    Text("音乐空间")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
                .padding(.top, 10)

                card("音乐空间") {
                    Text("这是音乐自己的空间。播放会继续在后台运行，锁屏和控制中心仍然可以控制。")
                        .font(.footnote)
                        .foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                }

                card("本地音乐") {
                    Text("已导入 \(localStore.tracks.count) 首。音频文件和文件夹都可以直接导入。")
                        .font(.footnote)
                        .foregroundStyle(.secondary)
                    Button {
                        showImporter = true
                    } label: {
                        Label("导入本地音乐 / 文件夹", systemImage: "plus.circle.fill")
                            .font(.subheadline.weight(.semibold))
                            .foregroundStyle(WenmanPalette.green)
                            .frame(maxWidth: .infinity)
                            .padding(.vertical, 11)
                            .background(
                                WenmanPalette.green.opacity(0.12),
                                in: RoundedRectangle(cornerRadius: 12, style: .continuous)
                            )
                            .overlay(
                                RoundedRectangle(cornerRadius: 12, style: .continuous)
                                    .stroke(WenmanPalette.green.opacity(0.35), lineWidth: 1)
                            )
                    }
                    .buttonStyle(MusicPressButtonStyle(scale: 0.98, opacity: 0.92))
                    .disabled(localStore.isImporting)

                    if localStore.isImporting {
                        HStack(spacing: 8) {
                            ProgressView()
                                .tint(.white)
                            Text(localStore.progressText ?? "正在导入…")
                                .font(.caption)
                                .foregroundStyle(.secondary)
                        }
                    }
                    if let error = localStore.errorText {
                        HStack(alignment: .top, spacing: 8) {
                            Text(error)
                                .font(.caption)
                                .foregroundStyle(.red.opacity(0.9))
                            Spacer()
                            Button("清除") {
                                localStore.errorText = nil
                            }
                            .font(.caption)
                            .foregroundStyle(.secondary)
                        }
                    }
                }

                card("缓存") {
                    Text("清理已播放曲目的音频流缓存。当前正在播放的曲目缓存会保留。")
                        .font(.footnote)
                        .foregroundStyle(.secondary)
                    Button {
                        Task { await clearAudioCache() }
                    } label: {
                        HStack(spacing: 8) {
                            if isClearingCache {
                                ProgressView()
                                    .tint(.white)
                            } else {
                                Image(systemName: "trash")
                            }
                            Text(isClearingCache ? "正在清理…" : "清理音频流缓存")
                                .font(.subheadline.weight(.semibold))
                        }
                        .foregroundStyle(.white.opacity(0.88))
                        .frame(maxWidth: .infinity)
                        .padding(.vertical, 11)
                        .background(
                            Color.white.opacity(0.08),
                            in: RoundedRectangle(cornerRadius: 12, style: .continuous)
                        )
                    }
                    .buttonStyle(MusicPressButtonStyle(scale: 0.98, opacity: 0.92))
                    .disabled(isClearingCache)
                    if let cacheStatus {
                        Text(cacheStatus)
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                }

                Button {
                    onExit()
                } label: {
                    HStack(spacing: 12) {
                        Image(systemName: "arrow.left.circle.fill")
                            .font(.system(size: 22, weight: .semibold))
                            .foregroundStyle(WenmanPalette.green)
                        VStack(alignment: .leading, spacing: 3) {
                            Text("返回文漫")
                                .font(.subheadline.weight(.semibold))
                                .foregroundStyle(.white)
                            Text("离开音乐空间，播放会在后台继续")
                                .font(.caption)
                                .foregroundStyle(.secondary)
                        }
                        Spacer()
                        Image(systemName: "chevron.right")
                            .font(.caption.weight(.semibold))
                            .foregroundStyle(.secondary)
                    }
                    .padding(.horizontal, 14)
                    .padding(.vertical, 13)
                    .background(
                        Color.white.opacity(0.06),
                        in: RoundedRectangle(cornerRadius: 16, style: .continuous)
                    )
                    .overlay(
                        RoundedRectangle(cornerRadius: 16, style: .continuous)
                            .stroke(Color.white.opacity(0.07), lineWidth: 1)
                    )
                }
                .buttonStyle(MusicPressButtonStyle(scale: 0.98, opacity: 0.92))
            }
            .padding(.horizontal, 18)
            .padding(.bottom, 180)
        }
        .fileImporter(
            isPresented: $showImporter,
            allowedContentTypes: [.audio, .folder],
            allowsMultipleSelection: true
        ) { result in
            switch result {
            case .success(let urls):
                Task { await localStore.importURLs(urls) }
            case .failure(let error):
                localStore.errorText = error.localizedDescription
            }
        }
        .task {
            localStore.loadIfNeeded()
        }
    }

    private func clearAudioCache() async {
        guard !isClearingCache else { return }
        isClearingCache = true
        cacheStatus = nil
        let result = await TelegramEngineClient.call(
            ["action": "audio_cache_clear"],
            as: OnboardingAudioCacheClearResult.self
        )
        switch result {
        case .success(let value):
            let formatted = ByteCountFormatter.string(
                fromByteCount: Int64(value.freedBytes),
                countStyle: .file
            )
            var message =
                value.freedBytes > 0
                ? "已清理 \(formatted)。"
                : "没有可清理的旧缓存。"
            if value.keptCurrent {
                message += " 当前播放缓存已保留。"
            }
            cacheStatus = message
        case .failure(let error):
            cacheStatus = error.message
        }
        isClearingCache = false
    }

    private func card<Content: View>(
        _ title: String,
        @ViewBuilder content: () -> Content
    ) -> some View {
        VStack(alignment: .leading, spacing: 10) {
            Text(title)
                .font(.caption.weight(.semibold))
                .foregroundStyle(.secondary)
            content()
        }
        .padding(14)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(
            Color.white.opacity(0.055),
            in: RoundedRectangle(cornerRadius: 16, style: .continuous)
        )
        .overlay(
            RoundedRectangle(cornerRadius: 16, style: .continuous)
                .stroke(Color.white.opacity(0.06), lineWidth: 1)
        )
    }
}
