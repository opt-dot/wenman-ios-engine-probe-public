import SwiftUI
import UniformTypeIdentifiers

/// 曲库一次性派生快照：albumsByID / remoteTracks / allTracks / displayTracks 等
/// 只在 `model.audioRevision`（音频列表变化）或本地曲库签名变化时重建，
/// body 里多次访问直接命中缓存，不再每次重算 200+ 专辑/曲目的 map 与版本合并。
struct MusicLibrarySnapshot {
    let audioRevision: Int
    let localSignature: Int
    let albums: [OnboardingAudioAlbum]
    let albumsByID: [String: OnboardingAudioAlbum]
    let remoteTracks: [MusicTrack]
    let localTracks: [MusicTrack]
    let allTracks: [MusicTrack]
    let displayTracks: [MusicTrack]
    let playbackResolutionTracks: [MusicTrack]

    static func build(
        audioRevision: Int,
        localSignature: Int,
        albums: [OnboardingAudioAlbum],
        tracks: [OnboardingAudioTrack],
        localTracks: [MusicTrack]
    ) -> MusicLibrarySnapshot {
        var albumMap: [String: OnboardingAudioAlbum] = [:]
        albumMap.reserveCapacity(albums.count)
        for album in albums {
            albumMap[album.albumId] = album
        }
        let remoteTracks: [MusicTrack] = tracks.map { track in
            let album = albumMap[track.albumId ?? ""]
            return MusicTrack(
                remote: track,
                albumCover: album?.coverThumb,
                albumCoverPath: album?.coverPath
            )
        }
        // 下载副本（sourceTrackId != nil）不是新的 v5 实体，已由 remoteTracks 代表，
        // 不再并进「所有歌曲」，否则同一首歌会出现「有封面 + 无封面」两份。
        let allTracks =
            remoteTracks + localTracks.filter { $0.v5TrackUid == nil && $0.sourceTrackId == nil }
        let displayTracks = MusicVersioning.collapse(allTracks)
        var seen = Set<String>()
        let playbackResolutionTracks = (remoteTracks + localTracks).filter {
            seen.insert($0.id).inserted
        }
        return MusicLibrarySnapshot(
            audioRevision: audioRevision,
            localSignature: localSignature,
            albums: albums,
            albumsByID: albumMap,
            remoteTracks: remoteTracks,
            localTracks: localTracks,
            allTracks: allTracks,
            displayTracks: displayTracks,
            playbackResolutionTracks: playbackResolutionTracks
        )
    }
}

/// 不触发 SwiftUI 重算的引用盒子缓存（@State 持有引用本身，属性变更不发通知）。
final class MusicLibrarySnapshotStore {
    private var cached: MusicLibrarySnapshot?
    private var cachedKey = ""

    func snapshot(
        audioRevision: Int,
        localSignature: Int,
        albums: [OnboardingAudioAlbum],
        tracks: [OnboardingAudioTrack],
        localTracks: () -> [MusicTrack]
    ) -> MusicLibrarySnapshot {
        let key = "\(audioRevision)|\(localSignature)"
        if cachedKey == key, let cached {
            return cached
        }
        V5PerfCounters.bump("library_snapshot_build")
        let built = MusicLibrarySnapshot.build(
            audioRevision: audioRevision,
            localSignature: localSignature,
            albums: albums,
            tracks: tracks,
            localTracks: localTracks()
        )
        cached = built
        cachedKey = key
        return built
    }
}

/// 可见行 ±3 的后台封面预取（窗口由原来的后 8 / 前 3 收缩到 ±3）。
func musicPrefetchArtwork(
    track: MusicTrack,
    index: Int,
    in tracks: [MusicTrack],
    maxPixel: Int
) {
    guard !tracks.isEmpty else { return }
    let lower = max(0, index - 3)
    let upper = min(tracks.count - 1, index + 3)
    guard lower <= upper else { return }
    for offset in lower...upper {
        let item = tracks[offset]
        MusicArtworkLoader.shared.prefetch(
            coverThumb: item.coverThumb,
            localURL: item.localArtworkURL,
            maxPixel: maxPixel,
            priority: offset >= index && offset <= index + 2 ? .normal : .low
        )
    }
}

func musicPrefetchAlbumArtwork(
    album: OnboardingAudioAlbum,
    index: Int,
    in albums: [OnboardingAudioAlbum]
) {
    guard !albums.isEmpty else { return }
    let lower = max(0, index - 3)
    let upper = min(albums.count - 1, index + 3)
    guard lower <= upper else { return }
    for offset in lower...upper {
        let item = albums[offset]
        MusicArtworkLoader.shared.prefetch(
            coverThumb: item.coverThumb,
            localURL: WenmanDataPaths.localURL(item.coverPath),
            maxPixel: 384,
            priority: .low
        )
    }
}

func musicTrackHeroID(_ track: MusicTrack, namespace: Namespace.ID?) -> String? {
    guard namespace != nil else { return nil }
    return MusicHeroID.trackArtwork(track.id)
}

func musicSearchHeading(_ title: String, count: Int) -> some View {
    HStack(alignment: .firstTextBaseline) {
        Text(title)
            .font(.system(size: 18, weight: .bold))
            .foregroundStyle(.white)
        Spacer()
        Text("\(count)")
            .font(.system(size: 12, weight: .regular).monospacedDigit())
            .foregroundStyle(PowerampPalette.tertiaryText)
    }
    .padding(.horizontal, 4)
    .padding(.top, 6)
}

/// 最近播放列表：单独观察 MusicPlaybackStateRelay（recentTracks / currentID），
/// 曲库整页不再因为播放状态发布而重算。
private struct MusicRecentTracksSection: View {
    @ObservedObject var state: MusicPlaybackStateRelay
    let heroState: MusicHeroState
    let trackHeroNamespace: Namespace.ID?
    let onPlay: (MusicTrack, [MusicTrack]) -> Void
    let headingTitle: String?
    let emptyText: String
    let idleIconName: String?

    private var tracks: [MusicTrack] {
        MusicVersioning.collapse(state.recentTracks)
    }

    var body: some View {
        let items = tracks
        if items.isEmpty {
            if let idleIconName {
                VStack(spacing: 12) {
                    Image(systemName: idleIconName)
                        .font(.system(size: 28, weight: .medium))
                        .foregroundStyle(PowerampPalette.tertiaryText)
                    Text(emptyText)
                        .font(.system(size: 15, weight: .regular))
                        .foregroundStyle(PowerampPalette.tertiaryText)
                        .multilineTextAlignment(.center)
                }
                .frame(maxWidth: .infinity)
                .padding(.vertical, 70)
            } else {
                Text(emptyText)
                    .font(.system(size: 15, weight: .regular))
                    .foregroundStyle(PowerampPalette.tertiaryText)
                    .multilineTextAlignment(.center)
                    .frame(maxWidth: .infinity)
                    .padding(.vertical, 60)
                    .padding(.horizontal, 24)
            }
        } else {
            if let headingTitle {
                musicSearchHeading(headingTitle, count: items.count)
            }
            LazyVStack(alignment: .leading, spacing: 0) {
                ForEach(Array(items.enumerated()), id: \.element.id) { index, track in
                    MusicTrackPlaybackStateReader(state: state, trackID: track.id) { isCurrent in
                        MusicHeroSourceStateReader(hero: heroState, trackID: track.id) { hidden in
                            PowerampTrackRow(
                                track: track,
                                isCurrent: isCurrent,
                                showCover: true,
                                heroID: musicTrackHeroID(track, namespace: trackHeroNamespace),
                                heroNamespace: trackHeroNamespace,
                                heroArtworkHidden: hidden,
                                identifier: "musicTrack-\(track.id)"
                            ) {
                                onPlay(track, items)
                            }
                        }
                    }
                    .onAppear {
                        musicPrefetchArtwork(track: track, index: index, in: items, maxPixel: 256)
                    }
                }
            }
            .padding(.horizontal, 16)
        }
    }
}

enum MusicLibraryLayout: String {
    case two = "2"
    case three = "3"
    case four = "4"
    case list = "list"

    var columnCount: Int? {
        switch self {
        case .two: return 2
        case .three: return 3
        case .four: return 4
        case .list: return nil
        }
    }

    var isList: Bool { self == .list }

    var denser: MusicLibraryLayout {
        switch self {
        case .two: return .three
        case .three: return .four
        case .four: return .list
        case .list: return .list
        }
    }

    var sparser: MusicLibraryLayout {
        switch self {
        case .list: return .four
        case .four: return .three
        case .three: return .two
        case .two: return .two
        }
    }
}

struct MusicHomeView: View {
    @ObservedObject var model: OnboardingModel
    /// 只作为调用入口传入，不在这里观察整个 player；当前曲目态由行/网格小视图
    /// 通过 `player.playbackState`（只含 currentID/isPlaying/recentTracks）观察。
    let player: AudioPlayerController
    @Binding var selectedAlbum: OnboardingAudioAlbum?
    let albumNamespace: Namespace.ID
    var searchMode = false
    var autoLoadAudio = true
    var onSearch: (() -> Void)? = nil
    /// 曲库封面 → 播放页封面的共享 hero 空间；不传时退化为普通点击播放。
    var trackHeroNamespace: Namespace.ID? = nil
    /// hero 源隐藏状态：只由源 cell 通过 `MusicHeroSourceStateReader` 观察，
    /// 不再作为 MusicHomeView 参数变化触发整页重算。
    let heroState: MusicHeroState
    /// 从曲库封面点开时同时打开播放页；nil 则仍然是只播放 + 迷你播放器换歌。
    var onPlayFromCover: ((MusicTrack, [MusicTrack]) -> Void)? = nil
    @StateObject private var localStore = LocalAudioStore.shared
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @AppStorage("wenman.music.libraryLayout.v1") private var layoutRaw = MusicLibraryLayout.two.rawValue

    @State private var activeCategory: MusicLibrarySection?
    @State private var query = ""
    @State private var selectedGroup: MusicGroup?
    @State private var showImporter = false
    @State private var snapshotStore = MusicLibrarySnapshotStore()

    /// 只在 audioRevision / 本地曲库签名变化时重建的曲库快照。
    private var snapshot: MusicLibrarySnapshot {
        snapshotStore.snapshot(
            audioRevision: model.audioRevision,
            localSignature: localStore.revisionSignature,
            albums: model.audioAlbumList,
            tracks: model.audioTrackList
        ) {
            localStore.tracks
        }
    }

    private var albumsByID: [String: OnboardingAudioAlbum] { snapshot.albumsByID }
    private var remoteTracks: [MusicTrack] { snapshot.remoteTracks }
    private var localTracks: [MusicTrack] { snapshot.localTracks }
    /// 本地导入的曲目在 v5.1 里已进入同一个业务库并随 v5 列表返回；
    /// 本地曲库记录（v5TrackUid != nil）继续用于「本地/文件夹」分类，
    /// 但在「所有歌曲」等合并列表里以 v5 记录为准，避免重复显示。
    private var allTracks: [MusicTrack] { snapshot.allTracks }
    /// 列表展示用：同一 `songKey` 的多版本合并为一个条目，默认源由桌面校验/FLAC 偏好决定。
    private var displayTracks: [MusicTrack] { snapshot.displayTracks }
    /// 队列恢复用：保留远程曲目与全部本地曲目，避免本地分类播放的队列 ID 被丢掉。
    private var playbackResolutionTracks: [MusicTrack] { snapshot.playbackResolutionTracks }

    private var isLoadingTracks: Bool {
        !model.audioTracksLoaded && model.audioTracksError == nil
    }

    private var isLoadingAlbums: Bool {
        !model.audioLoaded && model.audioLoadError == nil
    }

    private var searchAlbums: [OnboardingAudioAlbum] {
        let needle = query.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        guard !needle.isEmpty else { return [] }
        return snapshot.albums.filter { album in
            album.title.lowercased().contains(needle)
                || (album.albumArtist ?? "").lowercased().contains(needle)
                || (album.genre ?? "").lowercased().contains(needle)
                || (album.year.map(String.init) ?? "").contains(needle)
        }
    }

    private var searchTracks: [MusicTrack] {
        let needle = query.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        guard !needle.isEmpty else { return [] }
        return displayTracks.filter { track in
            track.title.lowercased().contains(needle)
                || track.displayArtist.lowercased().contains(needle)
                || track.displayAlbum.lowercased().contains(needle)
                || track.displayAlbumArtist.lowercased().contains(needle)
                || (track.genre ?? "").lowercased().contains(needle)
                || (track.year.map(String.init) ?? "").contains(needle)
        }
    }

    private var trimmedQuery: String {
        query.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    var body: some View {
        Group {
            if searchMode {
                searchPage
            } else {
                libraryPage
            }
        }
        .task {
            if autoLoadAudio {
                await model.loadAudioLibraryIfNeeded()
                await model.loadAudioTracksIfNeeded()
            }
            localStore.loadIfNeeded()
            refreshMusicCatalogs()
        }
        .onChange(of: model.audioRevision) { _ in
            refreshMusicCatalogs()
        }
        .onChange(of: localStore.revisionSignature) { _ in
            refreshMusicCatalogs()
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
        .sheet(item: $selectedGroup) { group in
            MusicGroupTracksView(group: group, player: player)
        }
    }

    private var libraryLayout: MusicLibraryLayout {
        MusicLibraryLayout(rawValue: layoutRaw) ?? .two
    }

    private func refreshMusicCatalogs() {
        player.updateVersionCatalog(allTracks)
        player.updatePlaybackResolutionCatalog(playbackResolutionTracks)
        MusicArtworkLoader.shared.startBackfill(tracks: allTracks)
    }

    private func playTrack(
        _ track: MusicTrack,
        queue: [MusicTrack],
        fromCover: Bool = true
    ) {
        if fromCover, let onPlayFromCover {
            onPlayFromCover(track, queue)
        } else {
            player.play(track: track, queue: queue)
        }
    }

    private var layoutMagnificationGesture: some Gesture {
        MagnificationGesture()
            .onEnded { value in
                handlePinch(value)
            }
    }

    private func handlePinch(_ magnification: CGFloat) {
        let next: MusicLibraryLayout
        if magnification < 0.93 {
            next = libraryLayout.denser
        } else if magnification > 1.07 {
            next = libraryLayout.sparser
        } else {
            return
        }
        guard next != libraryLayout else { return }
        withAnimation(reduceMotion ? nil : MusicMotion.quick) {
            layoutRaw = next.rawValue
        }
    }

    // MARK: - Library root / categories

    private var libraryPage: some View {
        GeometryReader { geometry in
            ScrollView {
                Group {
                    if let activeCategory {
                        categoryPage(activeCategory, width: geometry.size.width)
                    } else {
                        libraryRoot
                    }
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(.bottom, 180)
            }
            .id(activeCategory?.rawValue ?? "library-root")
            .scrollDismissesKeyboard(.interactively)
            .simultaneousGesture(layoutMagnificationGesture)
        }
    }

    private var libraryRoot: some View {
        VStack(alignment: .leading, spacing: 0) {
            HStack(alignment: .center, spacing: 12) {
                Text("音乐库")
                    .font(.system(size: 28, weight: .heavy))
                    .foregroundStyle(.white)
                Spacer()
                libraryMenu
            }
            .padding(.horizontal, 20)
            .padding(.top, 14)
            .padding(.bottom, 18)

            VStack(spacing: 0) {
                ForEach(MusicLibrarySection.libraryRootOrder) { category in
                    Button {
                        openCategory(category)
                    } label: {
                        HStack(spacing: 14) {
                            PowerampCategoryIcon(section: category, size: 36)
                            Text(category.title)
                                .font(.system(size: 20, weight: .medium))
                                .foregroundStyle(.white)
                            Spacer(minLength: 0)
                        }
                        .frame(height: 60)
                        .padding(.horizontal, 20)
                        .contentShape(Rectangle())
                    }
                    .buttonStyle(MusicPressButtonStyle(scale: 0.995, opacity: 0.92))
                    .accessibilityIdentifier("musicLibraryCategory-\(category.rawValue)")
                }
            }
        }
    }

    private func categoryPage(
        _ category: MusicLibrarySection,
        width: CGFloat
    ) -> some View {
        VStack(alignment: .leading, spacing: 0) {
            categoryHeader(category)
            categoryBody(category, width: width)
                .padding(.top, 6)
        }
    }

    private func categoryHeader(_ category: MusicLibrarySection) -> some View {
        let queue = categoryQueue(category)
        return VStack(alignment: .leading, spacing: 0) {
            Button {
                closeCategory()
            } label: {
                HStack(spacing: 6) {
                    Image(systemName: "arrow.up")
                        .font(.system(size: 12, weight: .heavy))
                    Text("音乐库")
                        .font(.system(size: 14, weight: .semibold))
                }
                .foregroundStyle(.white)
                .padding(.horizontal, 14)
                .frame(height: 34)
                .background(Color.black, in: Capsule())
                .overlay(
                    Capsule().stroke(Color.white.opacity(0.22), lineWidth: 1.3)
                )
            }
            .buttonStyle(MusicPressButtonStyle(scale: 0.95, opacity: 0.84))
            .accessibilityIdentifier("musicLibraryBack")
            .padding(.leading, 14)
            .padding(.top, 14)

            HStack(spacing: 12) {
                PowerampCategoryIcon(section: category, size: 48)
                Text(category.title)
                    .font(.system(size: 28, weight: .heavy))
                    .foregroundStyle(.white)
                    .lineLimit(1)
                Spacer(minLength: 0)
            }
            .padding(.horizontal, 12)
            .padding(.top, 14)

            HStack(spacing: 4) {
                PowerampActionButton(
                    systemImage: "shuffle",
                    isEnabled: !queue.isEmpty
                ) {
                    playCategory(category, shuffled: true)
                }
                PowerampActionButton(
                    systemImage: "play.fill",
                    isEnabled: !queue.isEmpty
                ) {
                    playCategory(category, shuffled: false)
                }
                if let onSearch {
                    PowerampActionButton(systemImage: "magnifyingglass") {
                        onSearch()
                    }
                }
                Spacer(minLength: 8)
                libraryMenu
            }
            .padding(.leading, 12)
            .padding(.trailing, 12)
            .padding(.top, 14)
            .padding(.bottom, 4)
        }
    }

    private var libraryMenu: some View {
        Menu {
            Button {
                Task { @MainActor in
                    await model.reloadMusicSpaceAudio()
                }
            } label: {
                Label("刷新音乐库与封面", systemImage: "arrow.clockwise")
            }
            Button {
                showImporter = true
            } label: {
                Label("导入本地音乐 / 文件夹", systemImage: "plus.circle")
            }
        } label: {
            Image(systemName: "ellipsis")
                .font(.system(size: 17, weight: .bold))
                .foregroundStyle(.white)
                .frame(width: 42, height: 42)
                .background(Color.black, in: Circle())
                .overlay(
                    Circle().stroke(Color.white.opacity(0.22), lineWidth: 1.5)
                )
        }
        .accessibilityIdentifier("musicLibraryMenu")
    }

    private func openCategory(_ category: MusicLibrarySection) {
        withAnimation(reduceMotion ? nil : MusicMotion.quick) {
            activeCategory = category
        }
    }

    private func closeCategory() {
        withAnimation(reduceMotion ? nil : MusicMotion.quick) {
            activeCategory = nil
        }
    }

    private func categoryQueue(_ category: MusicLibrarySection) -> [MusicTrack] {
        switch category {
        case .folders, .local:
            return localTracks
        case .recent:
            return MusicVersioning.collapse(player.playbackState.recentTracks)
        default:
            return displayTracks
        }
    }

    private func playCategory(
        _ category: MusicLibrarySection,
        shuffled: Bool
    ) {
        let queue = categoryQueue(category)
        guard !queue.isEmpty else { return }
        let ordered = shuffled ? queue.shuffled() : queue
        guard let first = ordered.first else { return }
        player.play(track: first, queue: ordered)
    }

    @ViewBuilder
    private func categoryBody(
        _ category: MusicLibrarySection,
        width: CGFloat
    ) -> some View {
        switch category {
        case .songs:
            songsContent(width: width)
        case .albums:
            albumsContent(width: width)
        case .artists:
            artistsContent(width: width)
        case .albumArtists:
            albumArtistsContent(width: width)
        case .genres:
            groupListContent(
                dimension: .genres,
                title: category.title,
                style: .square,
                thumbSize: 64,
                width: width
            )
        case .years:
            groupListContent(
                dimension: .years,
                title: category.title,
                style: .square,
                thumbSize: 44,
                width: width,
                trailingMeta: true
            )
        case .folders:
            localFolderContent(width: width)
        case .local:
            localContent
        case .recent:
            recentContent
        }
    }

    // MARK: - Library categories

    @ViewBuilder
    private func songsContent(width: CGFloat) -> some View {
        let snap = snapshot
        if isLoadingTracks && snap.displayTracks.isEmpty {
            loadingView
        } else if let error = model.audioTracksError, snap.displayTracks.isEmpty {
            errorText(error)
        } else if snap.displayTracks.isEmpty {
            libraryEmpty("曲库里还没有歌曲。")
        } else if libraryLayout.isList {
            LazyVStack(alignment: .leading, spacing: 0) {
                ForEach(Array(snap.displayTracks.enumerated()), id: \.element.id) { index, track in
                    MusicTrackPlaybackStateReader(state: player.playbackState, trackID: track.id) { isCurrent in
                        MusicHeroSourceStateReader(hero: heroState, trackID: track.id) { hidden in
                            PowerampTrackRow(
                                track: track,
                                isCurrent: isCurrent,
                                showCover: true,
                                heroID: musicTrackHeroID(track, namespace: trackHeroNamespace),
                                heroNamespace: trackHeroNamespace,
                                heroArtworkHidden: hidden,
                                identifier: "musicTrack-\(track.id)"
                            ) {
                                playTrack(track, queue: snap.displayTracks)
                            }
                        }
                    }
                    .onAppear {
                        musicPrefetchArtwork(track: track, index: index, in: snap.displayTracks, maxPixel: 256)
                    }
                }
            }
            .padding(.horizontal, 16)
        } else {
            LazyVGrid(columns: gridColumns(for: width), spacing: 4) {
                ForEach(Array(snap.displayTracks.enumerated()), id: \.element.id) { index, track in
                    trackGridCell(track, queue: snap.displayTracks, index: index)
                }
            }
            .padding(.horizontal, 2)
        }
    }

    @ViewBuilder
    private func albumsContent(width: CGFloat) -> some View {
        let albums = snapshot.albums
        if isLoadingAlbums && albums.isEmpty {
            loadingView
        } else if let error = model.audioLoadError, albums.isEmpty {
            errorText(error)
        } else if albums.isEmpty {
            libraryEmpty("曲库里还没有专辑。桌面导入音频后会显示在这里。")
        } else if libraryLayout.isList {
            LazyVStack(alignment: .leading, spacing: 0) {
                ForEach(Array(albums.enumerated()), id: \.element.id) { index, album in
                    if selectedAlbum?.albumId != album.albumId {
                        albumListRow(album)
                            .onAppear {
                                musicPrefetchAlbumArtwork(
                                    album: album,
                                    index: index,
                                    in: albums
                                )
                            }
                    }
                }
            }
            .padding(.horizontal, 16)
        } else {
            LazyVGrid(columns: gridColumns(for: width), spacing: 4) {
                ForEach(Array(albums.enumerated()), id: \.element.id) { index, album in
                    if selectedAlbum?.albumId != album.albumId {
                        albumGridCell(album)
                            .onAppear {
                                musicPrefetchAlbumArtwork(
                                    album: album,
                                    index: index,
                                    in: albums
                                )
                            }
                    }
                }
            }
            .padding(.horizontal, 2)
        }
    }

    @ViewBuilder
    private func artistsContent(width: CGFloat) -> some View {
        let groups = makeMusicGroups(tracks: displayTracks, dimension: .artists)
        if groups.isEmpty {
            if isLoadingTracks && displayTracks.isEmpty {
                loadingView
            } else if let error = model.audioTracksError {
                errorText(error)
            } else {
                libraryEmpty("还没有可用的艺术家。")
            }
        } else if libraryLayout.isList {
            groupListContent(
                dimension: .artists,
                title: "艺术家",
                style: .circle,
                thumbSize: 56,
                width: width
            )
        } else {
            LazyVGrid(columns: gridColumns(for: width), spacing: 4) {
                ForEach(groups) { group in
                    PowerampCircleGridCell(
                        title: group.title,
                        coverThumb: group.coverThumb,
                        localURL: group.localArtworkURL,
                        identifier: "powerampGroup-\(group.id)"
                    ) {
                        selectedGroup = group
                    }
                }
            }
            .padding(.horizontal, 2)
        }
    }

    @ViewBuilder
    private func albumArtistsContent(width: CGFloat) -> some View {
        let groups = makeMusicGroups(tracks: displayTracks, dimension: .albumArtists)
        if groups.isEmpty {
            if isLoadingTracks && displayTracks.isEmpty {
                loadingView
            } else if let error = model.audioTracksError {
                errorText(error)
            } else {
                libraryEmpty("还没有可用的专辑艺术家。")
            }
        } else if libraryLayout.isList {
            groupListContent(
                dimension: .albumArtists,
                title: "专辑艺人",
                style: .circle,
                thumbSize: 56,
                width: width
            )
        } else {
            LazyVGrid(columns: gridColumns(for: width), spacing: 4) {
                ForEach(groups) { group in
                    PowerampCircleGridCell(
                        title: group.title,
                        coverThumb: group.coverThumb,
                        localURL: group.localArtworkURL,
                        identifier: "powerampGroup-\(group.id)"
                    ) {
                        selectedGroup = group
                    }
                }
            }
            .padding(.horizontal, 2)
        }
    }

    @ViewBuilder
    private func groupListContent(
        dimension: MusicGroupDimension,
        title: String,
        style: PowerampGroupRowStyle,
        thumbSize: CGFloat,
        width: CGFloat,
        trailingMeta: Bool = false
    ) -> some View {
        let groups = makeMusicGroups(tracks: displayTracks, dimension: dimension)
        if groups.isEmpty {
            if isLoadingTracks && displayTracks.isEmpty {
                loadingView
            } else if let error = model.audioTracksError {
                errorText(error)
            } else {
                libraryEmpty("还没有可用的\(title)。")
            }
        } else {
            LazyVStack(alignment: .leading, spacing: 0) {
                ForEach(groups) { group in
                    PowerampGroupRow(
                        group: group,
                        style: style,
                        thumbSize: thumbSize,
                        showsTrailingMeta: trailingMeta
                    ) {
                        selectedGroup = group
                    }
                }
            }
            .padding(.horizontal, 16)
        }
    }

    @ViewBuilder
    private func localFolderContent(width: CGFloat) -> some View {
        let groups = makeMusicGroups(tracks: localTracks, dimension: .folders)
        if localStore.isImporting {
            importProgressView
        }
        if let error = localStore.errorText {
            localErrorText(error)
        }
        if localStore.isImporting {
            EmptyView()
        } else if localTracks.isEmpty {
            localEmpty("从本机导入音乐后，会按文件夹显示在这里。")
        } else if libraryLayout.isList {
            LazyVStack(alignment: .leading, spacing: 0) {
                ForEach(groups) { group in
                    PowerampGroupRow(
                        group: group,
                        style: .square,
                        thumbSize: 52,
                        showsTrailingMeta: true
                    ) {
                        selectedGroup = group
                    }
                }
            }
            .padding(.horizontal, 16)
        } else {
            LazyVGrid(columns: gridColumns(for: width), spacing: 4) {
                ForEach(groups) { group in
                    PowerampGridCell(
                        title: group.title,
                        subtitle: "\(group.tracks.count) 首",
                        coverThumb: group.coverThumb,
                        localURL: group.localArtworkURL,
                        cornerRadius: 12,
                        identifier: "powerampGroup-\(group.id)"
                    ) {
                        selectedGroup = group
                    }
                }
            }
            .padding(.horizontal, 2)
        }
    }

    @ViewBuilder
    private var localContent: some View {
        if localStore.isImporting {
            importProgressView
        }
        if let error = localStore.errorText {
            localErrorText(error)
        }
        if localStore.isImporting {
            EmptyView()
        } else if localTracks.isEmpty {
            localEmpty("还没有本地音乐。可以导入音频文件或整个文件夹。")
        } else {
            LazyVStack(alignment: .leading, spacing: 0) {
                ForEach(Array(localTracks.enumerated()), id: \.element.id) { index, track in
                    MusicTrackPlaybackStateReader(state: player.playbackState, trackID: track.id) { isCurrent in
                        MusicHeroSourceStateReader(hero: heroState, trackID: track.id) { hidden in
                            PowerampTrackRow(
                                track: track,
                                isCurrent: isCurrent,
                                showCover: true,
                                heroID: musicTrackHeroID(track, namespace: trackHeroNamespace),
                                heroNamespace: trackHeroNamespace,
                                heroArtworkHidden: hidden,
                                identifier: "musicTrack-\(track.id)"
                            ) {
                                playTrack(track, queue: localTracks)
                            }
                        }
                    }
                    .onAppear {
                        musicPrefetchArtwork(track: track, index: index, in: localTracks, maxPixel: 256)
                    }
                    .contextMenu {
                        Button(role: .destructive) {
                            localStore.remove(track)
                        } label: {
                            Label("从本地曲库删除", systemImage: "trash")
                        }
                    }
                }
            }
            .padding(.horizontal, 16)
        }
    }

    @ViewBuilder
    private var recentContent: some View {
        MusicRecentTracksSection(
            state: player.playbackState,
            heroState: heroState,
            trackHeroNamespace: trackHeroNamespace,
            onPlay: { track, queue in playTrack(track, queue: queue) },
            headingTitle: nil,
            emptyText: "还没有播放记录。",
            idleIconName: nil
        )
    }

    private var importButton: some View {
        Button {
            showImporter = true
        } label: {
            Label("导入本地音乐 / 文件夹", systemImage: "plus")
                .font(.system(size: 15, weight: .semibold))
                .foregroundStyle(.white)
                .padding(.horizontal, 16)
                .frame(height: 38)
                .background(Color.black, in: Capsule())
                .overlay(
                    Capsule().stroke(PowerampPalette.outline, lineWidth: 1.6)
                )
        }
        .buttonStyle(MusicPressButtonStyle(scale: 0.96, opacity: 0.84))
        .disabled(localStore.isImporting)
        .accessibilityIdentifier("musicImportLocal")
    }

    private var importProgressView: some View {
        HStack(spacing: 8) {
            ProgressView()
                .tint(.white)
            Text(localStore.progressText ?? "正在导入…")
                .font(.caption)
                .foregroundStyle(PowerampPalette.tertiaryText)
        }
        .padding(.horizontal, 16)
        .padding(.vertical, 10)
    }

    private func localEmpty(_ text: String) -> some View {
        VStack(spacing: 16) {
            Text(text)
                .font(.system(size: 15, weight: .regular))
                .foregroundStyle(PowerampPalette.tertiaryText)
                .multilineTextAlignment(.center)
                .padding(.horizontal, 24)
            importButton
        }
        .frame(maxWidth: .infinity)
        .padding(.top, 64)
        .padding(.bottom, 44)
    }

    private func localErrorText(_ text: String) -> some View {
        HStack(alignment: .top, spacing: 8) {
            Text(text)
                .font(.caption)
                .foregroundStyle(.red.opacity(0.9))
            Spacer()
            Button("清除") {
                localStore.errorText = nil
            }
            .font(.caption)
            .foregroundStyle(PowerampPalette.tertiaryText)
        }
        .padding(.horizontal, 16)
        .padding(.vertical, 4)
    }

    // MARK: - Shared grid/list pieces

    private func gridColumns(for width: CGFloat) -> [GridItem] {
        let count = libraryLayout.columnCount ?? max(1, min(8, Int(width / 160)))
        return Array(
            repeating: GridItem(.flexible(), spacing: 4),
            count: count
        )
    }

    private func albumGridCell(_ album: OnboardingAudioAlbum) -> some View {
        PowerampGridCell(
            title: album.title,
            subtitle: albumSubtitle(album),
            coverThumb: album.coverThumb,
            localURL: WenmanDataPaths.localURL(album.coverPath),
            cornerRadius: 8,
            heroID: MusicHeroID.albumCover(album.albumId),
            heroNamespace: albumNamespace,
            identifier: "audioAlbum-\(album.albumId)"
        ) {
            withAnimation(reduceMotion ? nil : MusicMotion.spring) {
                selectedAlbum = album
            }
        }
        .onAppear {
            MusicArtworkLoader.shared.prefetch(
                coverThumb: album.coverThumb,
                localURL: WenmanDataPaths.localURL(album.coverPath),
                maxPixel: 384,
                priority: .low
            )
        }
    }

    private func albumListRow(_ album: OnboardingAudioAlbum) -> some View {
        Button {
            withAnimation(reduceMotion ? nil : MusicMotion.spring) {
                selectedAlbum = album
            }
        } label: {
            HStack(spacing: 12) {
                MusicCoverArtwork(
                    coverThumb: album.coverThumb,
                    localURL: WenmanDataPaths.localURL(album.coverPath),
                    title: album.title,
                    placeholderLineWidth: 4,
                    maxPixelSize: 256
                )
                .frame(width: 52, height: 52)
                .clipShape(RoundedRectangle(cornerRadius: 8, style: .continuous))

                VStack(alignment: .leading, spacing: 2) {
                    Text(album.title)
                        .font(.system(size: 16, weight: .semibold))
                        .foregroundStyle(.white)
                        .lineLimit(1)
                    Text(albumListSubtitle(album))
                        .font(.system(size: 13, weight: .regular))
                        .foregroundStyle(PowerampPalette.tertiaryText)
                        .lineLimit(1)
                }

                Spacer(minLength: 8)

                VStack(alignment: .trailing, spacing: 2) {
                    Text("\(album.trackCount) 首")
                        .font(.system(size: 13, weight: .medium).monospacedDigit())
                        .foregroundStyle(PowerampPalette.tertiaryText)
                    Text(MusicFormat.duration(album.totalDurationSecs))
                        .font(.system(size: 12, weight: .regular).monospacedDigit())
                        .foregroundStyle(PowerampPalette.tertiaryText)
                }
            }
            .padding(.vertical, 7)
            .contentShape(Rectangle())
        }
        .buttonStyle(MusicPressButtonStyle(scale: 0.99, opacity: 0.93))
        .accessibilityIdentifier("audioAlbum-\(album.albumId)")
        .onAppear {
            MusicArtworkLoader.shared.prefetch(
                coverThumb: album.coverThumb,
                localURL: WenmanDataPaths.localURL(album.coverPath),
                maxPixel: 256,
                priority: .low
            )
        }
    }

    private func albumListSubtitle(_ album: OnboardingAudioAlbum) -> String {
        var parts: [String] = []
        let artist = albumSubtitle(album)
        if !artist.isEmpty { parts.append(artist) }
        if let year = album.year { parts.append(String(year)) }
        return parts.joined(separator: " · ")
    }

    private func trackGridCell(
        _ track: MusicTrack,
        queue: [MusicTrack],
        index: Int = 0
    ) -> some View {
        MusicTrackPlaybackStateReader(state: player.playbackState, trackID: track.id) { isCurrent in
            MusicHeroSourceStateReader(hero: heroState, trackID: track.id) { hidden in
                PowerampGridCell(
                    title: track.title,
                    subtitle: track.displayArtist,
                    coverThumb: track.coverThumb,
                    localURL: track.localArtworkURL,
                    cornerRadius: 16,
                    isCurrent: isCurrent,
                    heroID: musicTrackHeroID(track, namespace: trackHeroNamespace),
                    heroNamespace: trackHeroNamespace,
                    heroArtworkHidden: hidden,
                    artworkMaxPixel: 384,
                    identifier: "musicTrack-\(track.id)"
                ) {
                    playTrack(track, queue: queue)
                }
            }
        }
        .onAppear {
            musicPrefetchArtwork(track: track, index: index, in: queue, maxPixel: 384)
        }
    }

    private func albumSubtitle(_ album: OnboardingAudioAlbum) -> String {
        let artist = (album.albumArtist ?? "")
            .trimmingCharacters(in: .whitespacesAndNewlines)
        return artist.isEmpty ? "未知艺术家" : artist
    }

    private var loadingView: some View {
        ProgressView()
            .tint(.white)
            .frame(maxWidth: .infinity)
            .padding(.vertical, 40)
    }

    private func libraryEmpty(_ text: String) -> some View {
        Text(text)
            .font(.system(size: 15, weight: .regular))
            .foregroundStyle(PowerampPalette.tertiaryText)
            .multilineTextAlignment(.center)
            .frame(maxWidth: .infinity)
            .padding(.vertical, 60)
            .padding(.horizontal, 24)
    }

    private func errorText(_ text: String) -> some View {
        Text(text)
            .font(.footnote)
            .foregroundStyle(.red.opacity(0.9))
            .frame(maxWidth: .infinity)
            .padding(.vertical, 30)
            .padding(.horizontal, 16)
    }

    // MARK: - Search

    private var searchPage: some View {
        VStack(spacing: 0) {
            HStack(alignment: .center, spacing: 12) {
                Text("搜索")
                    .font(.system(size: 28, weight: .heavy))
                    .foregroundStyle(.white)
                Spacer()
                libraryMenu
            }
            .padding(.horizontal, 20)
            .padding(.top, 14)
            .padding(.bottom, 2)

            ShelfSearchField(
                text: $query,
                placeholder: "搜索歌曲、专辑、艺术家",
                autoFocus: true
            )
            .padding(.horizontal, 14)
            .padding(.top, 8)
            .padding(.bottom, 10)

            GeometryReader { geometry in
                ScrollView {
                    Group {
                        if trimmedQuery.isEmpty {
                            searchIdleContent
                        } else {
                            searchContent(width: geometry.size.width)
                        }
                    }
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(.bottom, 180)
                }
                .scrollDismissesKeyboard(.interactively)
                .simultaneousGesture(layoutMagnificationGesture)
            }
        }
    }

    @ViewBuilder
    private func searchContent(width: CGFloat) -> some View {
        if searchAlbums.isEmpty && searchTracks.isEmpty {
            libraryEmpty("没有找到匹配「\(query)」的音乐。")
        } else {
            if !searchAlbums.isEmpty {
                musicSearchHeading("专辑", count: searchAlbums.count)
                if libraryLayout.isList {
                    LazyVStack(alignment: .leading, spacing: 0) {
                        ForEach(searchAlbums) { album in
                            if selectedAlbum?.albumId != album.albumId {
                                albumListRow(album)
                            }
                        }
                    }
                    .padding(.horizontal, 16)
                } else {
                    LazyVGrid(columns: gridColumns(for: width), spacing: 4) {
                        ForEach(searchAlbums) { album in
                            if selectedAlbum?.albumId != album.albumId {
                                albumGridCell(album)
                            }
                        }
                    }
                    .padding(.horizontal, 2)
                }
            }
            if !searchTracks.isEmpty {
                musicSearchHeading("歌曲", count: searchTracks.count)
                    .padding(.top, 6)
                if libraryLayout.isList {
                    LazyVStack(alignment: .leading, spacing: 0) {
                        ForEach(Array(searchTracks.enumerated()), id: \.element.id) { index, track in
                            MusicTrackPlaybackStateReader(state: player.playbackState, trackID: track.id) { isCurrent in
                                MusicHeroSourceStateReader(hero: heroState, trackID: track.id) { hidden in
                                    PowerampTrackRow(
                                        track: track,
                                        isCurrent: isCurrent,
                                        showCover: true,
                                        heroID: musicTrackHeroID(track, namespace: trackHeroNamespace),
                                        heroNamespace: trackHeroNamespace,
                                        heroArtworkHidden: hidden,
                                        identifier: "musicTrack-\(track.id)"
                                    ) {
                                        playTrack(track, queue: searchTracks)
                                    }
                                }
                            }
                            .onAppear {
                                musicPrefetchArtwork(
                                    track: track,
                                    index: index,
                                    in: searchTracks,
                                    maxPixel: 256
                                )
                            }
                        }
                    }
                    .padding(.horizontal, 16)
                } else {
                    LazyVGrid(columns: gridColumns(for: width), spacing: 4) {
                        ForEach(Array(searchTracks.enumerated()), id: \.element.id) { index, track in
                            trackGridCell(track, queue: searchTracks, index: index)
                        }
                    }
                    .padding(.horizontal, 2)
                }
            }
        }
    }

    @ViewBuilder
    private var searchIdleContent: some View {
        MusicRecentTracksSection(
            state: player.playbackState,
            heroState: heroState,
            trackHeroNamespace: trackHeroNamespace,
            onPlay: { track, queue in playTrack(track, queue: queue) },
            headingTitle: "最近播放",
            emptyText: "搜索歌曲、专辑、艺术家、流派或年份",
            idleIconName: "magnifyingglass"
        )
    }
}

struct MusicAlbumDetailView: View {
    let album: OnboardingAudioAlbum
    let model: OnboardingModel
    let player: AudioPlayerController
    let artworkNamespace: Namespace.ID
    let onClose: () -> Void
    @State private var detail: OnboardingAudioAlbumDetail?
    @State private var errorText: String?

    var body: some View {
        ZStack {
            MusicSpaceAmbientBackground(
                ambientHex: album.ambientColor,
                animationID: album.albumId
            )
            ScrollView {
                VStack(alignment: .leading, spacing: 16) {
                    topBar
                    header
                    if let detail {
                        if detail.tracks.isEmpty {
                            emptyTrackText
                        } else {
                            let tracks = MusicVersioning.collapse(musicTracks(from: detail))
                            albumActionRow(tracks)
                            ForEach(Array(tracks.enumerated()), id: \.element.id) { index, track in
                                MusicTrackPlaybackStateReader(
                                    state: player.playbackState,
                                    trackID: track.id
                                ) { isCurrent in
                                    PowerampTrackRow(
                                        track: track,
                                        isCurrent: isCurrent,
                                        showCover: false,
                                        number: track.trackNo
                                            ?? track.trackIndex.map { $0 + 1 }
                                            ?? index + 1,
                                        showSubtitle: false,
                                        identifier: "musicTrack-\(track.id)"
                                    ) {
                                        player.play(track: track, queue: tracks)
                                    }
                                }
                            }
                        }
                    } else if let errorText {
                        Text(errorText)
                            .font(.footnote)
                            .foregroundStyle(.red)
                            .padding(.vertical, 30)
                    } else {
                        ProgressView()
                            .tint(.white)
                            .frame(maxWidth: .infinity)
                            .padding(.top, 30)
                    }
                }
                .padding(20)
                .padding(.bottom, 130)
            }
        }
        .statusBar(hidden: true)
        .persistentSystemOverlays(.hidden)
        .preferredColorScheme(.dark)
        .ignoresSafeArea(.container, edges: .bottom)
        .task(id: album.albumId) {
            await loadDetail()
        }
    }

    private var topBar: some View {
        HStack {
            Button {
                onClose()
            } label: {
                Image(systemName: "chevron.left")
                    .font(.system(size: 18, weight: .semibold))
                    .foregroundStyle(.white)
                    .padding(8)
            }
            .buttonStyle(MusicPressButtonStyle())
            Spacer()
            Text(album.kindLabel)
                .font(.footnote)
                .foregroundStyle(PowerampPalette.tertiaryText)
        }
    }

    private var header: some View {
        HStack(alignment: .bottom, spacing: 14) {
            MusicCoverArtwork(
                coverThumb: album.coverThumb,
                localURL: WenmanDataPaths.localURL(album.coverPath),
                title: album.title,
                placeholderLineWidth: 8
            )
            .frame(width: 132, height: 132)
            .clipShape(RoundedRectangle(cornerRadius: 8, style: .continuous))
            .shadow(color: .black.opacity(0.4), radius: 12, y: 6)
            .matchedGeometryEffect(
                id: MusicHeroID.albumCover(album.albumId),
                in: artworkNamespace
            )
            VStack(alignment: .leading, spacing: 6) {
                Text(album.title)
                    .font(.system(size: 22, weight: .heavy))
                    .foregroundStyle(.white)
                    .lineLimit(2)
                if let artist = album.albumArtist, !artist.isEmpty {
                    Text(artist)
                        .font(.system(size: 15, weight: .medium))
                        .foregroundStyle(PowerampPalette.secondaryText)
                        .lineLimit(1)
                }
                Text(
                    "\(detail?.trackCount ?? album.trackCount) 首 · \(MusicFormat.longDuration(detail?.totalDurationSecs ?? album.totalDurationSecs))"
                )
                .font(.system(size: 13, weight: .regular))
                .foregroundStyle(PowerampPalette.tertiaryText)
                HStack(spacing: 8) {
                    if let genre = album.genre, !genre.isEmpty {
                        tag(genre)
                    }
                    if let year = album.year {
                        tag(String(year))
                    }
                }
            }
            Spacer(minLength: 0)
        }
    }

    private func tag(_ text: String) -> some View {
        Text(text)
            .font(.caption2)
            .foregroundStyle(.white.opacity(0.75))
            .padding(.horizontal, 6)
            .padding(.vertical, 3)
            .background(Color.white.opacity(0.08), in: Capsule())
    }

    private var emptyTrackText: some View {
        Text("这张专辑还没有曲目。")
            .font(.system(size: 15, weight: .regular))
            .foregroundStyle(PowerampPalette.tertiaryText)
            .padding(.vertical, 30)
    }

    private func albumActionRow(_ tracks: [MusicTrack]) -> some View {
        HStack(spacing: 4) {
            PowerampActionButton(systemImage: "shuffle") {
                play(tracks, shuffled: true)
            }
            PowerampActionButton(systemImage: "play.fill") {
                play(tracks, shuffled: false)
            }
            Spacer(minLength: 0)
        }
    }

    private func play(_ tracks: [MusicTrack], shuffled: Bool) {
        guard !tracks.isEmpty else { return }
        let ordered = shuffled ? tracks.shuffled() : tracks
        guard let first = ordered.first else { return }
        player.play(track: first, queue: ordered)
    }

    private func musicTracks(from detail: OnboardingAudioAlbumDetail) -> [MusicTrack] {
        detail.tracks.map { track in
            MusicTrack(
                remote: track,
                albumCover: detail.coverThumb,
                albumDetail: detail,
                albumCoverPath: detail.coverPath
            )
        }
    }

    private func loadDetail() async {
        let albumId = album.albumId
        // SWR：先用内存/磁盘缓存立即显示（条目里带 audio revision）。
        if let cached = MusicAlbumDetailCache.shared.entry(albumId: albumId) {
            detail = cached.detail
            errorText = nil
        }
        // 再向引擎校验 revision；没变就直接返回，不再调用 v5_audio_album。
        let live = await V5RevisionStore.shared.validateAudioRevision()
        let revision = live ?? V5RevisionStore.shared.audio
        if let cached = MusicAlbumDetailCache.shared.entry(albumId: albumId),
            live != nil,
            cached.revision == revision
        {
            return
        }
        if live == nil, detail != nil {
            // revision 校验失败时保留已显示的缓存，不因为一次引擎抖动换成错误页。
            return
        }
        let result = await TelegramEngineClient.call(
            ["action": "v5_audio_album", "album_id": albumId],
            as: OnboardingAudioAlbumDetail.self
        )
        switch result {
        case .success(let value):
            detail = value
            errorText = nil
            MusicAlbumDetailCache.shared.store(value, albumId: albumId, revision: revision)
            V5PerfCounters.bump("album_detail_refresh")
        case .failure(let error):
            errorText = error.message
        }
    }
}

struct MusicGroupTracksView: View {
    let group: MusicGroup
    let player: AudioPlayerController
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        ZStack {
            MusicSpaceAmbientBackground(
                ambientHex: group.artworkTrack?.ambientColor,
                animationID: group.id
            )
            ScrollView {
                VStack(alignment: .leading, spacing: 12) {
                    HStack {
                        Button {
                            dismiss()
                        } label: {
                            Image(systemName: "chevron.down")
                                .font(.system(size: 16, weight: .semibold))
                                .foregroundStyle(.white)
                                .padding(8)
                        }
                        .buttonStyle(MusicPressButtonStyle())
                        Spacer()
                        Text("\(group.tracks.count) 首")
                            .font(.caption)
                            .foregroundStyle(PowerampPalette.tertiaryText)
                    }
                    groupHeader
                    groupActionRow
                    ForEach(group.tracks) { track in
                        MusicTrackPlaybackStateReader(
                            state: player.playbackState,
                            trackID: track.id
                        ) { isCurrent in
                            PowerampTrackRow(
                                track: track,
                                isCurrent: isCurrent,
                                showCover: true,
                                identifier: "musicTrack-\(track.id)"
                            ) {
                                player.play(track: track, queue: group.tracks)
                            }
                        }
                    }
                }
                .padding(20)
                .padding(.bottom, 120)
            }
        }
        .preferredColorScheme(.dark)
    }

    private var groupHeader: some View {
        HStack(alignment: .center, spacing: 14) {
            MusicCoverArtwork(
                coverThumb: group.coverThumb,
                localURL: group.localArtworkURL,
                title: group.title,
                placeholderLineWidth: 6
            )
            .frame(width: 88, height: 88)
            .clipShape(
                RoundedRectangle(
                    cornerRadius: group.powerampUsesCircularArtwork ? 44 : 10,
                    style: .continuous
                )
            )
            VStack(alignment: .leading, spacing: 4) {
                Text(group.title)
                    .font(.system(size: 24, weight: .heavy))
                    .foregroundStyle(.white)
                    .lineLimit(2)
                Text(
                    "\(group.tracks.count) 首 · \(MusicFormat.duration(group.totalDuration))"
                )
                .font(.system(size: 14, weight: .regular))
                .foregroundStyle(PowerampPalette.tertiaryText)
            }
            Spacer(minLength: 0)
        }
    }

    private var groupActionRow: some View {
        HStack(spacing: 4) {
            PowerampActionButton(
                systemImage: "shuffle",
                isEnabled: !group.tracks.isEmpty
            ) {
                playGroup(shuffled: true)
            }
            PowerampActionButton(
                systemImage: "play.fill",
                isEnabled: !group.tracks.isEmpty
            ) {
                playGroup(shuffled: false)
            }
            Spacer(minLength: 0)
        }
    }

    private func playGroup(shuffled: Bool) {
        guard !group.tracks.isEmpty else { return }
        let ordered = shuffled ? group.tracks.shuffled() : group.tracks
        guard let first = ordered.first else { return }
        player.play(track: first, queue: ordered)
    }
}
