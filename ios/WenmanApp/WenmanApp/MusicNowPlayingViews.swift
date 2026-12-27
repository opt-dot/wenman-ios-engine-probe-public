import SwiftUI

struct MiniPlayerBar: View {
    @ObservedObject var player: AudioPlayerController
    let progress: AudioPlaybackProgress
    let artworkNamespace: Namespace.ID
    let onOpen: () -> Void

    var body: some View {
        if let track = player.current {
            HStack(spacing: 10) {
                Button {
                    onOpen()
                } label: {
                    HStack(spacing: 10) {
                        MusicArtworkView(
                            coverThumb: track.coverThumb,
                            localURL: track.localArtworkURL,
                            title: track.title,
                            maxPixelSize: 256
                        )
                        .frame(width: 42, height: 42)
                        .clipShape(RoundedRectangle(cornerRadius: 8, style: .continuous))
                        .matchedGeometryEffect(
                            id: MusicHeroID.nowPlayingArtwork,
                            in: artworkNamespace
                        )
                        VStack(alignment: .leading, spacing: 2) {
                            Text(track.title)
                                .font(.footnote.weight(.semibold))
                                .foregroundStyle(.white)
                                .lineLimit(1)
                            if let error = player.errorText {
                                Text(error)
                                    .font(.caption2)
                                    .foregroundStyle(.red.opacity(0.9))
                                    .lineLimit(1)
                            } else {
                                Text(miniPlayerSubtitle(for: track))
                                    .font(.caption2)
                                    .foregroundStyle(.secondary)
                                    .lineLimit(1)
                            }
                        }
                        Spacer(minLength: 4)
                    }
                    .contentShape(Rectangle())
                }
                .buttonStyle(MusicPressButtonStyle(scale: 0.99, opacity: 0.95))
                .accessibilityIdentifier("miniPlayerOpen")

                MiniPlayerPlayPauseButton(player: player, progress: progress)

                Button {
                    player.nextTrack()
                } label: {
                    Image(systemName: "forward.fill")
                        .font(.system(size: 14, weight: .semibold))
                        .foregroundStyle(.white.opacity(0.9))
                        .frame(width: 28, height: 30)
                }
                .buttonStyle(MusicPressButtonStyle(scale: 0.88, opacity: 0.8))
            }
            .padding(.horizontal, 10)
            .padding(.vertical, 7)
        }
    }

    private func miniPlayerSubtitle(for track: MusicTrack) -> String {
        let album = track.album.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !album.isEmpty, album != "未知专辑" else { return track.displayArtist }
        return "\(track.displayArtist) · \(album)"
    }
}

/// 单独观察播放进度对象，避免 0.5 秒一次的时间刷新带动整个迷你播放器重算。
struct MiniPlayerPlayPauseButton: View {
    @ObservedObject var player: AudioPlayerController
    @ObservedObject var progress: AudioPlaybackProgress
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    var body: some View {
        Button {
            player.togglePlayPause()
        } label: {
            ZStack {
                if progress.isBuffering {
                    ProgressView()
                        .tint(.white)
                        .frame(width: 30, height: 30)
                        .transition(.opacity)
                } else if player.isPlaying {
                    Image(systemName: "pause.fill")
                        .font(.system(size: 16, weight: .bold))
                        .foregroundStyle(.white)
                        .frame(width: 30, height: 30)
                        .transition(.scale(scale: 0.7).combined(with: .opacity))
                } else {
                    Image(systemName: "play.fill")
                        .font(.system(size: 16, weight: .bold))
                        .foregroundStyle(.white)
                        .frame(width: 30, height: 30)
                        .transition(.scale(scale: 0.7).combined(with: .opacity))
                }
            }
            .animation(reduceMotion ? nil : MusicMotion.press, value: progress.isBuffering)
            .animation(reduceMotion ? nil : MusicMotion.press, value: player.isPlaying)
        }
        .buttonStyle(MusicPressButtonStyle(scale: 0.88, opacity: 0.8))
        .accessibilityIdentifier("miniPlayerPlayPause")
    }
}

/// 一体化底部胶囊的粗进度分界线：拖动和点击后段都可 seek。
struct MusicDockProgressBar: View {
    @ObservedObject var player: AudioPlayerController
    @ObservedObject var progress: AudioPlaybackProgress
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @State private var dragFraction: Double?

    var body: some View {
        GeometryReader { geometry in
            let width = max(geometry.size.width, 1)
            let duration = max(progress.duration, player.current?.durationSecs ?? 0)
            let current = dragFraction.map { $0 * duration } ?? progress.currentTime
            let fraction = duration > 0 ? min(max(current / duration, 0), 1) : 0
            let fillWidth = max(6, width * fraction)

            ZStack(alignment: .leading) {
                Capsule()
                    .fill(Color.white.opacity(0.16))
                Capsule()
                    .fill(Color.white.opacity(0.88))
                    .frame(width: fillWidth)
                Circle()
                    .fill(Color.white)
                    .frame(width: 7, height: 7)
                    .offset(x: max(0, fillWidth - 3.5))
            }
            .frame(height: 7)
            .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .center)
            .contentShape(Rectangle())
            .gesture(
                DragGesture(minimumDistance: 0)
                    .onChanged { value in
                        guard duration > 0 else { return }
                        dragFraction = min(max(value.location.x / width, 0), 1)
                    }
                    .onEnded { value in
                        guard duration > 0 else {
                            dragFraction = nil
                            return
                        }
                        let target = min(max(value.location.x / width, 0), 1) * duration
                        dragFraction = nil
                        withAnimation(reduceMotion ? nil : MusicMotion.quick) {
                            player.seek(to: target)
                        }
                    }
            )
        }
        .frame(height: 18)
        .padding(.horizontal, 10)
        .accessibilityElement()
        .accessibilityLabel("播放进度")
        .accessibilityValue(
            "\(MusicFormat.duration(progress.currentTime)) / \(MusicFormat.duration(max(progress.duration, player.current?.durationSecs ?? 0)))"
        )
    }
}

struct MusicNowPlayingView: View {
    @ObservedObject var player: AudioPlayerController
    let progress: AudioPlaybackProgress
    let artworkNamespace: Namespace.ID
    let bottomInset: CGFloat
    let onClose: () -> Void
    @StateObject private var localStore = LocalAudioStore.shared
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @State private var showQueue = false
    @State private var showLyrics = false
    @State private var appeared = false
    @State private var dragOffset: CGFloat = 0
    /// 跟手位移同步到 State 驱动界面；GestureState 在手势被 ScrollView/系统取消时
    /// 会自动归零，onChange 收到归零后把 State 也弹回，不会卡在半空。
    @GestureState private var liveDragOffset: CGFloat = 0
    @State private var gestureEnded = false

    var body: some View {
        ZStack {
            MusicSpaceBackdrop(track: player.current)
            ambientBackground
                .opacity(appeared ? 1 : 0)
                .animation(reduceMotion ? nil : MusicMotion.standard, value: appeared)
            if let track = player.current {
                ScrollView {
                    VStack(spacing: 16) {
                        topBar
                            .simultaneousGesture(dragGesture)
                        artwork(track)
                        titleBlock(track)
                            .opacity(appeared ? 1 : 0)
                            .offset(y: appeared ? 0 : 8)
                            .animation(reduceMotion ? nil : MusicMotion.gentleSpring, value: appeared)
                        MusicNowPlayingProgressSection(
                            player: player,
                            progress: progress
                        )
                            .opacity(appeared ? 1 : 0)
                            .offset(y: appeared ? 0 : 10)
                            .animation(reduceMotion ? nil : MusicMotion.gentleSpring, value: appeared)
                        controls
                            .opacity(appeared ? 1 : 0)
                            .offset(y: appeared ? 0 : 12)
                            .animation(reduceMotion ? nil : MusicMotion.gentleSpring, value: appeared)
                        if let error = player.errorText {
                            VStack(spacing: 8) {
                                Text(error)
                                    .font(.caption)
                                    .foregroundStyle(.red.opacity(0.9))
                                    .multilineTextAlignment(.center)
                                    .padding(.horizontal, 18)
                                Button {
                                    player.retryCurrentTrack()
                                } label: {
                                    Label("重试播放", systemImage: "arrow.clockwise")
                                        .font(.caption.weight(.semibold))
                                        .foregroundStyle(.white.opacity(0.9))
                                        .padding(.horizontal, 14)
                                        .padding(.vertical, 8)
                                        .background(
                                            Color.white.opacity(0.08),
                                            in: Capsule()
                                        )
                                }
                                .buttonStyle(MusicPressButtonStyle(scale: 0.94, opacity: 0.85))
                            }
                        }
                        if let error = localStore.errorText {
                            Text(error)
                                .font(.caption)
                                .foregroundStyle(.red.opacity(0.9))
                                .multilineTextAlignment(.center)
                                .padding(.horizontal, 18)
                        }
                    }
                    .padding(.horizontal, 24)
                    .padding(.top, 4)
                    .padding(.bottom, max(36 + bottomInset, 132))
                }
                // 拖封面下移时立刻锁住 ScrollView；否则 ScrollView 会抢走竖直手势，
                // DragGesture 被取消后 onEnded 不触发，dragOffset 卡在半空。
                .scrollDisabled(dragOffset > 0)
            } else {
                VStack(spacing: 12) {
                    topBar
                    Spacer()
                    Text("还没有正在播放的歌曲")
                        .font(.headline)
                        .foregroundStyle(.secondary)
                    Spacer()
                }
                .padding(.horizontal, 20)
            }
        }
        .offset(y: dragOffset)
        .scaleEffect(
            reduceMotion ? 1 : 1 - min(max(dragOffset, 0) / 1200, 0.06),
            anchor: .top
        )
        .preferredColorScheme(.dark)
        .statusBar(hidden: true)
        .onChange(of: liveDragOffset) { newValue in
            if newValue > 0 {
                gestureEnded = false
                dragOffset = newValue
            } else if dragOffset > 0 && !gestureEnded {
                // 手势被系统/ScrollView 取消时没有 onEnded；靠 GestureState
                // 自动归零把已经下移的播放页弹回去。
                withAnimation(reduceMotion ? nil : MusicMotion.spring) {
                    dragOffset = 0
                }
            }
        }
        .sheet(isPresented: $showQueue) {
            MusicQueueView(player: player)
        }
        .sheet(isPresented: $showLyrics) {
            MusicLyricsView(player: player, progress: progress)
        }
        .task {
            localStore.loadIfNeeded()
        }
        .onAppear {
            if reduceMotion {
                appeared = true
            } else {
                withAnimation(MusicMotion.gentleSpring) {
                    appeared = true
                }
            }
        }
        .onDisappear {
            dragOffset = 0
        }
    }

    private var dragGesture: some Gesture {
        DragGesture(minimumDistance: 18, coordinateSpace: .global)
            .updating($liveDragOffset) { value, state, _ in
                guard value.translation.height > 0 else { return }
                state = value.translation.height
            }
            .onEnded { value in
                gestureEnded = true
                let offset = max(0, value.translation.height)
                let shouldClose = offset > 100
                    || value.predictedEndTranslation.height > 220
                dragOffset = offset
                if shouldClose {
                    onClose()
                } else {
                    withAnimation(reduceMotion ? nil : MusicMotion.spring) {
                        dragOffset = 0
                    }
                }
            }
    }

    private var topBar: some View {
        HStack {
            Button {
                onClose()
            } label: {
                Image(systemName: "chevron.down")
                    .font(.system(size: 17, weight: .semibold))
                    .foregroundStyle(.white)
                    .frame(width: 38, height: 38)
            }
            .buttonStyle(MusicPressButtonStyle(scale: 0.9, opacity: 0.8))
            Spacer()
            Text("正在播放")
                .font(.footnote.weight(.semibold))
                .foregroundStyle(.white.opacity(0.85))
            Spacer()
            if player.currentVersions.count > 1 {
                Menu {
                    ForEach(player.currentVersions, id: \.id) { version in
                        Button {
                            player.switchVersion(to: version)
                        } label: {
                            if version.id == player.current?.id {
                                Label(
                                    "\(sourceMenuLabel(version))（当前）",
                                    systemImage: "checkmark"
                                )
                            } else {
                                Text(sourceMenuLabel(version))
                            }
                        }
                    }
                } label: {
                    Image(systemName: "waveform")
                        .font(.system(size: 16, weight: .semibold))
                        .foregroundStyle(.white)
                        .frame(width: 38, height: 38)
                }
                .buttonStyle(MusicPressButtonStyle(scale: 0.9, opacity: 0.8))
                .accessibilityIdentifier("nowPlayingSourceMenu")
                .accessibilityLabel("选择源文件")
            }
            Button {
                showQueue = true
            } label: {
                Image(systemName: "list.bullet")
                    .font(.system(size: 16, weight: .semibold))
                    .foregroundStyle(.white)
                    .frame(width: 38, height: 38)
            }
            .buttonStyle(MusicPressButtonStyle(scale: 0.9, opacity: 0.8))
            .accessibilityIdentifier("nowPlayingQueueButton")
        }
    }

    private func sourceMenuLabel(_ track: MusicTrack) -> String {
        "\(MusicVersioning.displayLabel(for: track)) · \(track.fileName)"
    }

    private var ambientBackground: some View {
        let ambient = MusicColor.ambient(hex: player.current?.ambientColor)
        return ZStack {
            Color.black.opacity(0.16)
            LinearGradient(
                colors: [
                    ambient.opacity(0.26),
                    ambient.opacity(0.10),
                    Color.black.opacity(0.60),
                ],
                startPoint: .top,
                endPoint: .bottom
            )
            LinearGradient(
                colors: [Color.black.opacity(0.0), Color.black.opacity(0.36)],
                startPoint: .top,
                endPoint: .bottom
            )
        }
        .ignoresSafeArea()
        .animation(reduceMotion ? nil : .easeInOut(duration: 0.45), value: player.current?.id)
    }

    private func artwork(_ track: MusicTrack) -> some View {
        ZStack(alignment: .bottomTrailing) {
            // 同样用 Color.clear 固定方形布局；图片只填满方框并裁切，
            // 竖版海报不会把播放页封面撑高。
            Color.clear
                .aspectRatio(1, contentMode: .fit)
                .frame(maxWidth: 330)
                .overlay {
                    MusicArtworkView(
                        coverThumb: track.coverThumb,
                        localURL: track.localArtworkURL,
                        title: track.title,
                        maxPixelSize: 1024
                    )
                    .id(track.id)
                    .transition(.opacity.combined(with: .scale(scale: 0.97)))
                }
                .clipShape(RoundedRectangle(cornerRadius: 22, style: .continuous))
                .overlay(
                    RoundedRectangle(cornerRadius: 22, style: .continuous)
                        .stroke(Color.white.opacity(0.13), lineWidth: 1)
                )
                .shadow(color: .black.opacity(0.55), radius: 24, y: 14)
                .matchedGeometryEffect(
                    id: MusicHeroID.nowPlayingArtwork,
                    in: artworkNamespace
                )
                .contentShape(Rectangle())
                .onTapGesture {
                    onClose()
                }
                .animation(reduceMotion ? nil : MusicMotion.standard, value: player.current?.id)

            artworkActionButtons(track)
                .padding(.trailing, 12)
                .padding(.bottom, 12)
                .opacity(appeared ? 1 : 0)
                .scaleEffect(appeared ? 1 : 0.9)
                .animation(reduceMotion ? nil : MusicMotion.gentleSpring, value: appeared)
        }
        .padding(.top, 4)
        .simultaneousGesture(dragGesture)
    }

    private func titleBlock(_ track: MusicTrack) -> some View {
        VStack(spacing: 5) {
            Text(track.title)
                .font(.system(size: 22, weight: .bold))
                .foregroundStyle(.white)
                .multilineTextAlignment(.center)
                .lineLimit(2)
            Text(track.displayArtist)
                .font(.subheadline.weight(.medium))
                .foregroundStyle(.white.opacity(0.8))
                .lineLimit(1)
            Text(track.displayAlbum)
                .font(.caption)
                .foregroundStyle(.white.opacity(0.55))
                .lineLimit(1)
        }
        .id(track.id)
        .transition(.opacity)
        .animation(reduceMotion ? nil : MusicMotion.standard, value: player.current?.id)
    }

    private var controls: some View {
        HStack(spacing: 26) {
            Button {
                player.toggleShuffle()
            } label: {
                Image(systemName: "shuffle")
                    .font(.system(size: 17, weight: .semibold))
                    .foregroundStyle(player.isShuffle ? WenmanPalette.green : Color.white.opacity(0.65))
                    .frame(width: 36, height: 36)
            }
            .buttonStyle(MusicPressButtonStyle(scale: 0.86, opacity: 0.8))
            .animation(reduceMotion ? nil : MusicMotion.quick, value: player.isShuffle)
            .accessibilityLabel("随机播放")

            Button {
                player.previousTrack()
            } label: {
                Image(systemName: "backward.fill")
                    .font(.system(size: 24, weight: .semibold))
                    .foregroundStyle(.white)
                    .frame(width: 44, height: 44)
            }
            .buttonStyle(MusicPressButtonStyle(scale: 0.88, opacity: 0.82))
            .accessibilityLabel("上一首")

            MusicNowPlayingPlayPauseButton(player: player, progress: progress)

            Button {
                player.nextTrack()
            } label: {
                Image(systemName: "forward.fill")
                    .font(.system(size: 24, weight: .semibold))
                    .foregroundStyle(.white)
                    .frame(width: 44, height: 44)
            }
            .buttonStyle(MusicPressButtonStyle(scale: 0.88, opacity: 0.82))
            .accessibilityLabel("下一首")

            Button {
                player.cycleRepeatMode()
            } label: {
                Image(systemName: player.repeatMode == .one ? "repeat.1" : "repeat")
                    .font(.system(size: 17, weight: .semibold))
                    .foregroundStyle(player.repeatMode == .off ? Color.white.opacity(0.65) : WenmanPalette.green)
                    .frame(width: 36, height: 36)
            }
            .buttonStyle(MusicPressButtonStyle(scale: 0.86, opacity: 0.8))
            .animation(reduceMotion ? nil : MusicMotion.quick, value: player.repeatMode)
            .accessibilityLabel("循环模式")
        }
    }

    private func artworkActionButtons(_ track: MusicTrack) -> some View {
        HStack(spacing: 8) {
            circularActionButton(
                systemName: "quote.bubble",
                accessibilityLabel: "歌词",
                identifier: "nowPlayingLyrics"
            ) {
                showLyrics = true
            }

            circularActionButton(
                systemName: "text.line.first.and.arrowtriangle.forward",
                accessibilityLabel: "队列 \(player.queue.count)",
                identifier: "nowPlayingQueue"
            ) {
                showQueue = true
            }

            offlineActionButton(track)
        }
    }

    private func circularActionButton(
        systemName: String,
        accessibilityLabel: String,
        identifier: String,
        action: @escaping () -> Void
    ) -> some View {
        Button(action: action) {
            Image(systemName: systemName)
                .font(.system(size: 15, weight: .semibold))
                .foregroundStyle(.white.opacity(0.92))
                .frame(width: 36, height: 36)
                .background(.ultraThinMaterial, in: Circle())
                .overlay(Circle().stroke(Color.white.opacity(0.2), lineWidth: 1))
                .shadow(color: .black.opacity(0.35), radius: 8, y: 3)
        }
        .buttonStyle(MusicPressButtonStyle(scale: 0.9, opacity: 0.85))
        .accessibilityLabel(accessibilityLabel)
        .accessibilityIdentifier(identifier)
    }

    @ViewBuilder
    private func offlineActionButton(_ track: MusicTrack) -> some View {
        if track.isLocal || localStore.isDownloaded(track) {
            Image(systemName: "checkmark")
                .font(.system(size: 15, weight: .bold))
                .foregroundStyle(WenmanPalette.green)
                .frame(width: 36, height: 36)
                .background(.ultraThinMaterial, in: Circle())
                .overlay(Circle().stroke(Color.white.opacity(0.2), lineWidth: 1))
                .shadow(color: .black.opacity(0.35), radius: 8, y: 3)
                .accessibilityLabel("已离线")
                .accessibilityIdentifier("nowPlayingOffline")
        } else {
            Button {
                Task {
                    _ = await localStore.downloadRemoteTrack(track)
                }
            } label: {
                ZStack {
                    if localStore.isImporting {
                        ProgressView()
                            .tint(.white)
                            .scaleEffect(0.72)
                    } else {
                        Image(systemName: "arrow.down")
                            .font(.system(size: 15, weight: .semibold))
                            .foregroundStyle(.white.opacity(0.92))
                    }
                }
                .frame(width: 36, height: 36)
                .background(.ultraThinMaterial, in: Circle())
                .overlay(Circle().stroke(Color.white.opacity(0.2), lineWidth: 1))
                .shadow(color: .black.opacity(0.35), radius: 8, y: 3)
            }
            .buttonStyle(MusicPressButtonStyle(scale: 0.9, opacity: 0.85))
            .disabled(localStore.isImporting)
            .accessibilityLabel(localStore.isImporting ? "下载中" : "离线")
            .accessibilityIdentifier("nowPlayingOffline")
        }
    }
}

/// 进度区域单独观察播放进度，避免把整张播放页每 0.5 秒重算一次。
struct MusicNowPlayingProgressSection: View {
    @ObservedObject var player: AudioPlayerController
    @ObservedObject var progress: AudioPlaybackProgress
    @State private var isScrubbing = false
    @State private var scrubTime = 0.0

    var body: some View {
        VStack(spacing: 2) {
            let total = max(progress.duration, 1)
            Slider(
                value: Binding(
                    get: {
                        min(isScrubbing ? scrubTime : progress.currentTime, total)
                    },
                    set: { scrubTime = $0 }
                ),
                in: 0...total,
                onEditingChanged: { editing in
                    if editing {
                        scrubTime = progress.currentTime
                        isScrubbing = true
                    } else {
                        isScrubbing = false
                        player.seek(to: scrubTime)
                    }
                }
            )
            .tint(WenmanPalette.green)
            .disabled(player.current == nil)

            HStack {
                Text(
                    MusicFormat.duration(isScrubbing ? scrubTime : progress.currentTime)
                )
                .font(.caption2.monospacedDigit())
                .foregroundStyle(.secondary)
                Spacer()
                Text(MusicFormat.duration(progress.duration))
                    .font(.caption2.monospacedDigit())
                    .foregroundStyle(.secondary)
            }
        }
    }
}

struct MusicNowPlayingPlayPauseButton: View {
    @ObservedObject var player: AudioPlayerController
    @ObservedObject var progress: AudioPlaybackProgress
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    var body: some View {
        Button {
            player.togglePlayPause()
        } label: {
            ZStack {
                Circle()
                    .fill(WenmanPalette.green)
                    .frame(width: 68, height: 68)
                    .shadow(color: WenmanPalette.green.opacity(0.28), radius: 14, y: 6)
                if progress.isBuffering {
                    ProgressView()
                        .tint(.black)
                        .transition(.opacity)
                } else if player.isPlaying {
                    Image(systemName: "pause.fill")
                        .font(.system(size: 27, weight: .bold))
                        .foregroundStyle(.black)
                        .transition(.scale(scale: 0.6).combined(with: .opacity))
                } else {
                    Image(systemName: "play.fill")
                        .font(.system(size: 27, weight: .bold))
                        .foregroundStyle(.black)
                        .offset(x: 2)
                        .transition(.scale(scale: 0.6).combined(with: .opacity))
                }
            }
            .animation(reduceMotion ? nil : MusicMotion.press, value: progress.isBuffering)
            .animation(reduceMotion ? nil : MusicMotion.press, value: player.isPlaying)
        }
        .buttonStyle(MusicPressButtonStyle(scale: 0.94, opacity: 0.9))
        .accessibilityIdentifier("nowPlayingPlayPause")
    }
}

struct MusicQueueView: View {
    @ObservedObject var player: AudioPlayerController
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        ZStack {
            MusicSpaceAmbientBackground(track: player.current)
            VStack(spacing: 0) {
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
                    Text("播放队列")
                        .font(.headline)
                        .foregroundStyle(.white)
                    Spacer()
                    Text("\(player.queue.count)")
                        .font(.caption.monospacedDigit())
                        .foregroundStyle(.secondary)
                        .frame(width: 32)
                }
                .padding(.horizontal, 14)
                .padding(.top, 8)

                if player.queue.isEmpty {
                    Spacer()
                    Text("队列是空的。")
                        .font(.subheadline)
                        .foregroundStyle(.secondary)
                    Spacer()
                } else {
                    ScrollView {
                        LazyVStack(spacing: 8) {
                            ForEach(Array(player.queue.enumerated()), id: \.offset) { index, track in
                                HStack(spacing: 10) {
                                    Text(String(index + 1))
                                        .font(.caption.monospacedDigit())
                                        .foregroundStyle(.secondary)
                                        .frame(width: 24)
                                    MusicTrackRow(
                                        track: track,
                                        isCurrent: index == player.queueIndex,
                                        isPlaying: player.isPlaying,
                                        showAlbum: true
                                    ) {
                                        player.playFromQueue(at: index)
                                    }
                                }
                            }
                        }
                        .padding(.horizontal, 14)
                        .padding(.top, 8)
                        .padding(.bottom, 30)
                    }
                }
            }
        }
        .preferredColorScheme(.dark)
    }
}

private struct MusicLyricLine: Identifiable {
    let id: String
    let time: Double?
    let text: String
}

private enum MusicLyricsParser {
    private static let timestampRegex = try? NSRegularExpression(
        pattern: "\\[(\\d{1,2}):(\\d{1,2})(?:[.:](\\d{1,3}))?\\]"
    )
    private static let tagRegex = try? NSRegularExpression(
        pattern: "^\\[[a-zA-Z]+:.*\\]$"
    )

    static func parse(_ raw: String?) -> [MusicLyricLine] {
        guard let raw = raw?.trimmingCharacters(in: .whitespacesAndNewlines),
            !raw.isEmpty
        else { return [] }
        var timed: [MusicLyricLine] = []
        var plain: [MusicLyricLine] = []
        for (lineIndex, rawLine) in raw.components(separatedBy: .newlines).enumerated() {
            let line = rawLine.trimmingCharacters(in: .whitespacesAndNewlines)
            if line.isEmpty { continue }
            let nsRange = NSRange(line.startIndex..., in: line)
            let matches = timestampRegex?.matches(in: line, range: nsRange) ?? []
            if matches.isEmpty {
                let ns = line as NSString
                if tagRegex?.firstMatch(in: line, range: nsRange) != nil {
                    continue
                }
                if !line.hasPrefix("[") {
                    plain.append(
                        MusicLyricLine(
                            id: "plain-\(lineIndex)",
                            time: nil,
                            text: line
                        )
                    )
                }
                continue
            }
            let text = timestampRegex?.stringByReplacingMatches(
                in: line,
                range: nsRange,
                withTemplate: ""
            ).trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
            if text.isEmpty { continue }
            let ns = line as NSString
            for (matchIndex, match) in matches.enumerated() {
                let minutes = Double(ns.substring(with: match.range(at: 1))) ?? 0
                let seconds = Double(ns.substring(with: match.range(at: 2))) ?? 0
                var fraction = 0.0
                if match.range(at: 3).location != NSNotFound {
                    let rawFraction = ns.substring(with: match.range(at: 3))
                    if let value = Double(rawFraction) {
                        fraction = value / pow(10, Double(rawFraction.count))
                    }
                }
                let time = minutes * 60 + seconds + fraction
                timed.append(
                    MusicLyricLine(
                        id: "timed-\(time)-\(lineIndex)-\(matchIndex)",
                        time: time,
                        text: text
                    )
                )
            }
        }
        return timed.isEmpty
            ? plain
            : timed.sorted { ($0.time ?? 0) < ($1.time ?? 0) }
    }
}

struct MusicLyricsView: View {
    @ObservedObject var player: AudioPlayerController
    @ObservedObject var progress: AudioPlaybackProgress
    @Environment(\.dismiss) private var dismiss
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @State private var lines: [MusicLyricLine] = []

    private var timed: Bool {
        lines.contains { $0.time != nil }
    }

    private var activeLineID: String? {
        guard timed else { return nil }
        return lines.last { line in
            guard let time = line.time else { return false }
            return time <= progress.currentTime + 0.15
        }?.id
    }

    var body: some View {
        ZStack {
            Color.black.ignoresSafeArea()
            VStack(spacing: 0) {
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
                    Text("歌词")
                        .font(.headline)
                        .foregroundStyle(.white)
                    Spacer()
                    Text(player.current?.title ?? "")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                        .frame(width: 130, alignment: .trailing)
                }
                .padding(.horizontal, 14)
                .padding(.top, 8)

                if lines.isEmpty {
                    Spacer()
                    VStack(spacing: 8) {
                        Image(systemName: "quote.bubble")
                            .font(.system(size: 28))
                            .foregroundStyle(.secondary)
                        Text("这首歌暂时没有歌词")
                            .font(.subheadline)
                            .foregroundStyle(.secondary)
                    }
                    Spacer()
                } else if timed {
                    ScrollViewReader { proxy in
                        ScrollView {
                            LazyVStack(alignment: .leading, spacing: 18) {
                                ForEach(lines) { line in
                                    Text(line.text)
                                        .font(.system(
                                            size: line.id == activeLineID ? 22 : 17,
                                            weight: line.id == activeLineID ? .heavy : .semibold
                                        ))
                                        .foregroundStyle(
                                            line.id == activeLineID
                                                ? WenmanPalette.green
                                                : Color.white.opacity(0.62)
                                        )
                                        .frame(maxWidth: .infinity, alignment: .center)
                                        .multilineTextAlignment(.center)
                                        .id(line.id)
                                }
                            }
                            .padding(.horizontal, 24)
                            .padding(.vertical, 30)
                            .animation(
                                reduceMotion ? nil : MusicMotion.lyricsSpring,
                                value: activeLineID
                            )
                        }
                        .onAppear {
                            if let activeLineID {
                                proxy.scrollTo(activeLineID, anchor: .center)
                            }
                        }
                        .onChange(of: activeLineID) { newValue in
                            guard let newValue else { return }
                            withAnimation(reduceMotion ? nil : MusicMotion.lyricsSpring) {
                                proxy.scrollTo(newValue, anchor: .center)
                            }
                        }
                    }
                } else {
                    ScrollView {
                        VStack(spacing: 10) {
                            ForEach(lines) { line in
                                Text(line.text)
                                    .font(.system(size: 17, weight: .semibold))
                                    .foregroundStyle(.white.opacity(0.8))
                                    .frame(maxWidth: .infinity, alignment: .center)
                                    .multilineTextAlignment(.center)
                            }
                        }
                        .padding(.horizontal, 24)
                        .padding(.vertical, 30)
                    }
                }
            }
        }
        .preferredColorScheme(.dark)
        .task(id: player.lyricsText) {
            lines = MusicLyricsParser.parse(player.lyricsText)
        }
    }
}
