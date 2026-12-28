import SwiftUI
import UIKit

struct OnboardingRootView: View {
    @StateObject private var model = OnboardingModel()
    @Environment(\.scenePhase) private var scenePhase

    var body: some View {
        ZStack {
            Color.black.ignoresSafeArea()
            switch model.stage {
            case .loading:
                Color.clear
            case .apiEntry:
                ApiEntryView(model: model)
                    .transition(.opacity)
            case .qr, .twoFactor:
                AuthFlowView(model: model)
                    .transition(.opacity)
            case .splash:
                StartupSplashView(model: model)
                    .transition(.opacity)
            case .channels:
                ChannelHomeView(model: model)
                    .transition(.opacity)
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .background(Color.black.ignoresSafeArea())
        .preferredColorScheme(.dark)
        .statusBar(hidden: true)
        .persistentSystemOverlays(.hidden)
        .animation(.easeInOut(duration: 0.32), value: model.stage)
        .sheet(isPresented: $model.showProxySheet) {
            NetworkSettingsSheet(model: model)
        }
        .onAppear {
            model.bootstrap()
        }
        .onChange(of: scenePhase) { phase in
            guard phase == .background else { return }
            Task { @MainActor in
                await model.cleanupSessionCaches()
            }
        }
    }
}

struct ApiEntryView: View {
    @ObservedObject var model: OnboardingModel

    var body: some View {
        ZStack {
            Color.black.ignoresSafeArea()
            VStack(spacing: 16) {
                Spacer()

                TextField("API ID", text: $model.apiIdText)
                    .keyboardType(.numberPad)
                    .textInputAutocapitalization(.never)
                    .autocorrectionDisabled(true)
                    .glassCapsuleField()
                    .accessibilityIdentifier("apiIdField")
                    .onChange(of: model.apiIdText) { _ in
                        model.apiFieldsChanged()
                    }

                SecureField("API HASH", text: $model.apiHashText)
                    .textInputAutocapitalization(.never)
                    .autocorrectionDisabled(true)
                    .glassCapsuleField()
                    .accessibilityIdentifier("apiHashField")
                    .onChange(of: model.apiHashText) { _ in
                        model.apiFieldsChanged()
                    }

                CheckCircleButton(
                    state: $model.apiButtonState,
                    accessibilityID: "apiConfirmButton"
                ) {
                    model.apiConfirmTapped()
                }
                .padding(.top, 14)

                if let error = model.errorText, !error.isEmpty {
                    Text(error)
                        .font(.footnote)
                        .foregroundStyle(.red)
                        .multilineTextAlignment(.center)
                        .padding(.top, 4)
                        .accessibilityIdentifier("apiErrorLabel")
                }

                Spacer()

                Button("网络设置") {
                    model.showProxySheet = true
                }
                .font(.footnote)
                .foregroundStyle(.secondary)
                .padding(.bottom, 16)
                .accessibilityIdentifier("networkSettingsButton")
            }
            .padding(.horizontal, 32)
        }
        .accessibilityIdentifier("apiEntryPage")
    }
}

struct AuthFlowView: View {
    @ObservedObject var model: OnboardingModel

    var body: some View {
        ZStack {
            Color.black.ignoresSafeArea()

            QRLoginView(model: model)
                .opacity(model.stage == .twoFactor ? 0 : 1)
                .scaleEffect(model.stage == .twoFactor ? 0.06 : 1)
                .animation(.spring(response: 0.55, dampingFraction: 0.85), value: model.stage)

            if model.stage == .twoFactor {
                TwoFactorView(model: model)
                    .transition(.scale(scale: 0.62).combined(with: .opacity))
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .animation(.spring(response: 0.55, dampingFraction: 0.85), value: model.stage)
        .accessibilityIdentifier("authFlowPage")
    }
}

struct QRLoginView: View {
    @ObservedObject var model: OnboardingModel

    var body: some View {
        ZStack {
            Color.black.ignoresSafeArea()
            VStack(spacing: 18) {
                Spacer()
                Text("使用 Telegram 扫描二维码")
                    .font(.footnote)
                    .foregroundStyle(.secondary)

                if let qrUrl = model.qrUrl {
                    QRCodeView(content: qrUrl)
                        .frame(maxWidth: 290)
                        .accessibilityIdentifier("telegramQrCode")
                } else {
                    RoundedRectangle(cornerRadius: 16)
                        .fill(.ultraThinMaterial)
                        .frame(width: 260, height: 260)
                        .overlay {
                            ProgressView()
                        }
                }

                if let error = model.errorText, !error.isEmpty {
                    Text(error)
                        .font(.footnote)
                        .foregroundStyle(.red)
                        .multilineTextAlignment(.center)
                        .padding(.horizontal, 24)
                        .accessibilityIdentifier("qrErrorLabel")
                }
                Spacer()
            }
            .padding(.horizontal, 24)
        }
        .accessibilityIdentifier("qrLoginPage")
    }
}

struct TwoFactorView: View {
    @ObservedObject var model: OnboardingModel

    var body: some View {
        ZStack {
            Color.black.ignoresSafeArea()
            VStack(spacing: 18) {
                Spacer()

                Text("两步验证")
                    .font(.footnote)
                    .foregroundStyle(.secondary)

                SecureField("两步验证密码", text: $model.passwordText)
                    .textInputAutocapitalization(.never)
                    .autocorrectionDisabled(true)
                    .glassCapsuleField()
                    .padding(.horizontal, 32)
                    .accessibilityIdentifier("twoFactorPasswordField")

                CheckCircleButton(
                    state: $model.passwordButtonState,
                    accessibilityID: "twoFactorConfirmButton"
                ) {
                    model.twoFactorConfirmTapped()
                }

                if let hint = model.passwordHint, !hint.isEmpty {
                    Text("密码提示：\(hint)")
                        .font(.footnote)
                        .foregroundStyle(.secondary)
                        .multilineTextAlignment(.center)
                        .padding(.horizontal, 24)
                }

                if let error = model.errorText, !error.isEmpty {
                    Text(error)
                        .font(.footnote)
                        .foregroundStyle(.red)
                        .multilineTextAlignment(.center)
                        .padding(.horizontal, 24)
                        .accessibilityIdentifier("twoFactorErrorLabel")
                }

                Spacer()
            }
        }
        .accessibilityIdentifier("twoFactorPage")
    }
}

struct StartupSplashView: View {
    @ObservedObject var model: OnboardingModel
    @State private var breathing = false

    var body: some View {
        ZStack {
            Color.black.ignoresSafeArea()

            VStack(spacing: 22) {
                Text("文漫")
                    .font(.system(size: 34, weight: .semibold))
                    .tracking(18)
                    .padding(.leading, 18)
                    .foregroundStyle(Color(red: 0.93, green: 0.95, blue: 0.98))

                Circle()
                    .fill(WenmanPalette.green)
                    .frame(width: 8, height: 8)
                    .shadow(color: WenmanPalette.green.opacity(0.85), radius: 8)
                    .scaleEffect(breathing ? 1.0 : 0.86)
                    .opacity(breathing ? 1.0 : 0.45)
                    .animation(
                        .easeInOut(duration: 0.8).repeatForever(autoreverses: true),
                        value: breathing
                    )
            }

            VStack {
                Spacer()
                if let status = model.splashStatus, !status.isEmpty {
                    Text(status)
                        .font(.system(size: 13, weight: .medium))
                        .foregroundStyle(.orange)
                        .multilineTextAlignment(.center)
                        .padding(.horizontal, 24)
                        .padding(.bottom, 118)
                        .transition(.opacity.combined(with: .move(edge: .bottom)))
                        .accessibilityIdentifier("startupStatusLabel")
                }
            }
            .animation(.easeInOut(duration: 0.25), value: model.splashStatus)
        }
        .accessibilityIdentifier("startupSplashPage")
        .onAppear {
            breathing = true
        }
    }
}

enum MainTab: String, CaseIterable, Identifiable {
    case manga
    case novel
    case audio
    case video
    case settings

    var id: String { rawValue }

    var title: String {
        switch self {
        case .manga:
            return "漫画"
        case .novel:
            return "小说"
        case .audio:
            return "音频"
        case .video:
            return "视频"
        case .settings:
            return "设置"
        }
    }
}

struct ChannelHomeView: View {
    @ObservedObject var model: OnboardingModel
    @StateObject private var audioPlayer = AudioPlayerController.shared
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @State private var selectedTab: MainTab = .manga
    @State private var selectedWork: OnboardingWorkInfo?
    @State private var musicMode = false

    var body: some View {
        ZStack {
            if musicMode {
                MusicSpaceView(model: model, player: audioPlayer) {
                    exitMusicMode()
                }
                .frame(maxWidth: .infinity, maxHeight: .infinity)
                .transition(.opacity)
            } else {
                wenmanShell
                    .transition(.opacity)
            }
        }
        .animation(reduceMotion ? nil : .easeInOut(duration: 0.22), value: musicMode)
        .fullScreenCover(item: $selectedWork) { work in
            MangaWorkDetailView(work: work, model: model)
        }
    }

    private var wenmanShell: some View {
        ZStack(alignment: .bottom) {
            Color.black.ignoresSafeArea()
            tabContent
                .frame(maxWidth: .infinity, maxHeight: .infinity)
            MobileTabBar(selectedTab: $selectedTab) {
                enterMusicMode()
            }
            .padding(.horizontal, 10)
            .padding(.bottom, 10)
        }
    }

    private func enterMusicMode() {
        withAnimation(reduceMotion ? nil : .easeInOut(duration: 0.22)) {
            musicMode = true
        }
    }

    private func exitMusicMode() {
        withAnimation(reduceMotion ? nil : .easeInOut(duration: 0.22)) {
            musicMode = false
        }
    }

    @ViewBuilder
    private var tabContent: some View {
        switch selectedTab {
                case .manga:
                    ShelfTabView(model: model, kind: .manga) { selectedWork = $0 }
                case .novel:
                    NovelShelfView()
                case .audio:
                    EmptyView()
                case .video:
                    RemoteVideoLibraryView()
                case .settings:
                    SettingsTabView(model: model)
        }
    }
}

struct MobileTabBar: View {
    @Binding var selectedTab: MainTab
    let onAudioEntry: () -> Void

    var body: some View {
        HStack(spacing: 6) {
            ForEach(MainTab.allCases) { tab in
                Button {
                    if tab == .audio {
                        onAudioEntry()
                    } else {
                        selectedTab = tab
                    }
                } label: {
                    Text(tab.title)
                        .font(.system(size: 13, weight: .semibold))
                        .foregroundStyle(
                            selectedTab == tab ? Color.white : Color.white.opacity(0.94)
                        )
                        .frame(maxWidth: .infinity, maxHeight: .infinity)
                        .background(
                            selectedTab == tab ? Color.white.opacity(0.14) : Color.clear,
                            in: Capsule()
                        )
                        .overlay(
                            Capsule().stroke(
                                Color.white.opacity(selectedTab == tab ? 0.18 : 0),
                                lineWidth: 1
                            )
                        )
                }
                .buttonStyle(.plain)
                .accessibilityIdentifier("tab-\(tab.rawValue)")
            }
        }
        .padding(8)
        .frame(height: 58)
        .background(.ultraThinMaterial, in: Capsule())
        .overlay(Capsule().stroke(Color.white.opacity(0.16), lineWidth: 1))
        .shadow(color: Color.black.opacity(0.5), radius: 18, x: 0, y: 10)
    }
}

enum ShelfKind {
    case manga
    case novel

    var searchPlaceholder: String {
        self == .manga ? "搜索漫画" : "搜索小说"
    }

    func includes(_ work: OnboardingWorkInfo) -> Bool {
        if self == .novel {
            return work.workType == "novel"
        }
        return work.workType != "novel"
    }
}

struct ShelfTabView: View {
    @ObservedObject var model: OnboardingModel
    let kind: ShelfKind
    let onSelectWork: (OnboardingWorkInfo) -> Void
    @State private var query = ""

    private let columns = [
        GridItem(.flexible(), spacing: 14),
        GridItem(.flexible(), spacing: 14),
    ]

    private var shelfWorks: [OnboardingWorkInfo] {
        model.works.filter { kind.includes($0) }
    }

    private var visibleWorks: [OnboardingWorkInfo] {
        let needle = query.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        guard !needle.isEmpty else { return shelfWorks }
        return shelfWorks.filter { work in
            work.title.lowercased().contains(needle)
                || (work.author ?? "").lowercased().contains(needle)
        }
    }

    var body: some View {
        VStack(spacing: 0) {
            ShelfSearchField(text: $query, placeholder: kind.searchPlaceholder)
                .padding(.horizontal, 14)
                .padding(.top, 8)
                .padding(.bottom, 10)

            if model.isOffline {
                Text("离线 · 显示本地缓存")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(.horizontal, 18)
                    .padding(.bottom, 8)
            }

            ScrollView {
                Group {
                    if visibleWorks.isEmpty {
                        emptyState
                    } else {
                        LazyVGrid(columns: columns, spacing: 18) {
                            ForEach(visibleWorks) { work in
                                workCard(work)
                            }
                        }
                        .padding(.horizontal, 14)
                    }
                }
                .padding(.bottom, 100)
            }
            .scrollDismissesKeyboard(.interactively)
            .refreshable {
                await model.refreshLibrary()
            }
        }
    }

    @ViewBuilder
    private var emptyState: some View {
        if !query.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            Text("没有匹配「\(query.trimmingCharacters(in: .whitespacesAndNewlines))」的作品。")
                .font(.subheadline)
                .foregroundStyle(.secondary)
                .multilineTextAlignment(.center)
                .frame(maxWidth: .infinity)
                .padding(.top, 64)
                .padding(.horizontal, 24)
        } else if shelfWorks.isEmpty {
            Text(
                kind == .novel
                    ? "还没有小说。桌面导入的小说会显示在这里。"
                    : "漫画书架还是空的。书库同步完成后，作品会显示在这里。"
            )
                .font(.subheadline)
                .foregroundStyle(.secondary)
                .multilineTextAlignment(.center)
                .frame(maxWidth: .infinity)
                .padding(.top, 64)
                .padding(.horizontal, 24)
        }
    }

    private func workCard(_ work: OnboardingWorkInfo) -> some View {
        Button {
            onSelectWork(work)
        } label: {
            VStack(alignment: .leading, spacing: 6) {
                GeometryReader { geo in
                    WorkCoverImage(
                        work: work,
                        model: model,
                        cornerRadius: 18,
                        offlineCount: model.downloadedCount(for: work.workId)
                    )
                    .frame(
                        width: geo.size.width,
                        height: geo.size.width / 0.72
                    )
                    .clipped()
                    .clipShape(RoundedRectangle(cornerRadius: 18, style: .continuous))
                }
                .aspectRatio(0.72, contentMode: .fit)

                Text(work.title)
                    .font(.subheadline.bold())
                    .foregroundStyle(.white)
                    .lineLimit(2)
                    .multilineTextAlignment(.leading)
                    .frame(height: 40, alignment: .topLeading)
                    .frame(maxWidth: .infinity, alignment: .leading)

                Text(cardMeta(work))
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
                    .frame(height: 16, alignment: .topLeading)
                    .frame(maxWidth: .infinity, alignment: .leading)
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityIdentifier("work-\(work.workId)")
    }

    private func cardMeta(_ work: OnboardingWorkInfo) -> String {
        var parts: [String] = []
        if let author = work.author, !author.isEmpty {
            parts.append(author)
        }
        parts.append("\(work.typeLabel) · \(work.countLabel)")
        let offline = model.downloadedCount(for: work.workId)
        if offline > 0 {
            parts.append("离线 \(offline) 话")
        }
        return parts.joined(separator: " · ")
    }
}

struct ShelfSearchField: View {
    @Binding var text: String
    let placeholder: String
    var autoFocus = false
    @FocusState private var focused: Bool

    var body: some View {
        HStack(spacing: 8) {
            Image(systemName: "magnifyingglass")
                .font(.system(size: 14, weight: .semibold))
                .foregroundStyle(.secondary)
            TextField(placeholder, text: $text)
                .textFieldStyle(.plain)
                .textInputAutocapitalization(.never)
                .autocorrectionDisabled(true)
                .foregroundStyle(.white)
                .tint(.white)
                .focused($focused)
            if !text.isEmpty {
                Button {
                    text = ""
                } label: {
                    Image(systemName: "xmark.circle.fill")
                        .foregroundStyle(.secondary)
                }
                .buttonStyle(.plain)
            }
        }
        .padding(.horizontal, 14)
        .frame(height: 44)
        .background(.ultraThinMaterial, in: Capsule())
        .overlay(Capsule().stroke(Color.white.opacity(0.14), lineWidth: 1))
        .task {
            guard autoFocus else { return }
            try? await Task.sleep(nanoseconds: 120_000_000)
            guard !Task.isCancelled else { return }
            focused = true
        }
    }
}

struct AudioLibraryView: View {
    @ObservedObject var model: OnboardingModel
    let onSelectAlbum: (OnboardingAudioAlbum) -> Void
    @State private var query = ""

    private let columns = [
        GridItem(.flexible(), spacing: 14),
        GridItem(.flexible(), spacing: 14),
    ]

    private var totalTrackCount: Int {
        model.audioAlbumList.reduce(0) { $0 + $1.trackCount }
    }

    private var visibleAlbums: [OnboardingAudioAlbum] {
        let needle = query.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        guard !needle.isEmpty else { return model.audioAlbumList }
        return model.audioAlbumList.filter { album in
            album.title.lowercased().contains(needle)
                || (album.albumArtist ?? "").lowercased().contains(needle)
                || (album.genre ?? "").lowercased().contains(needle)
        }
    }

    var body: some View {
        VStack(spacing: 0) {
            HStack(alignment: .firstTextBaseline, spacing: 8) {
                Text("专辑")
                    .font(.system(size: 22, weight: .bold))
                    .foregroundStyle(.white)
                Spacer()
                Text(
                    "\(model.audioLoaded ? model.audioAlbumList.count : model.audioAlbums) 张 · \(model.audioLoaded ? totalTrackCount : model.audioTracks) 首"
                )
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            .padding(.horizontal, 18)
            .padding(.top, 8)

            ShelfSearchField(text: $query, placeholder: "搜索专辑")
                .padding(.horizontal, 14)
                .padding(.top, 10)
                .padding(.bottom, 10)

            ScrollView {
                Group {
                    if let error = model.audioLoadError {
                        Text(error)
                            .font(.subheadline)
                            .foregroundStyle(.secondary)
                            .multilineTextAlignment(.center)
                            .frame(maxWidth: .infinity)
                            .padding(.top, 64)
                            .padding(.horizontal, 24)
                    } else if !model.audioLoaded {
                        ProgressView()
                            .tint(.white)
                            .frame(maxWidth: .infinity)
                            .padding(.top, 64)
                    } else if model.audioAlbumList.isEmpty {
                        Text("曲库还是空的。桌面导入音频后会显示在这里。")
                            .font(.subheadline)
                            .foregroundStyle(.secondary)
                            .multilineTextAlignment(.center)
                            .frame(maxWidth: .infinity)
                            .padding(.top, 64)
                            .padding(.horizontal, 24)
                    } else if visibleAlbums.isEmpty {
                        Text("没有匹配「\(query.trimmingCharacters(in: .whitespacesAndNewlines))」的专辑。")
                            .font(.subheadline)
                            .foregroundStyle(.secondary)
                            .multilineTextAlignment(.center)
                            .frame(maxWidth: .infinity)
                            .padding(.top, 64)
                            .padding(.horizontal, 24)
                    } else {
                        LazyVGrid(columns: columns, spacing: 14) {
                            ForEach(visibleAlbums) { album in
                                albumCard(album)
                            }
                        }
                        .padding(.horizontal, 14)
                    }
                }
                .padding(.bottom, 100)
            }
            .scrollDismissesKeyboard(.interactively)
        }
        .task {
            await model.loadAudioLibraryIfNeeded()
        }
    }

    private func albumCard(_ album: OnboardingAudioAlbum) -> some View {
        Button {
            onSelectAlbum(album)
        } label: {
            ZStack(alignment: .bottomLeading) {
                RoundedRectangle(cornerRadius: 16)
                    .fill(albumGradient(album))
                Text(albumInitial(album.title))
                    .font(.system(size: 42, weight: .bold))
                    .foregroundStyle(.white.opacity(0.18))
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
                VStack(alignment: .leading, spacing: 5) {
                    Text(album.title)
                        .font(.caption.bold())
                        .foregroundStyle(.white)
                        .lineLimit(2)
                        .padding(.horizontal, 8)
                        .padding(.vertical, 4)
                        .background(.ultraThinMaterial, in: Capsule())
                    Text(albumSubtitle(album))
                        .font(.caption2)
                        .foregroundStyle(.white.opacity(0.9))
                        .lineLimit(1)
                        .padding(.horizontal, 8)
                        .padding(.vertical, 4)
                        .background(Color.black.opacity(0.36), in: Capsule())
                }
                .padding(8)
            }
            .aspectRatio(1.0, contentMode: .fit)
            .clipShape(RoundedRectangle(cornerRadius: 16))
        }
        .buttonStyle(.plain)
        .accessibilityIdentifier("audioAlbum-\(album.albumId)")
    }

    private func albumSubtitle(_ album: OnboardingAudioAlbum) -> String {
        var parts: [String] = []
        if let artist = album.albumArtist, !artist.isEmpty {
            parts.append(artist)
        }
        parts.append("\(album.kindLabel) · \(album.trackCount) 首")
        return parts.joined(separator: " · ")
    }

    private func albumInitial(_ title: String) -> String {
        let trimmed = title.trimmingCharacters(in: .whitespacesAndNewlines)
        return trimmed.isEmpty ? "音" : String(trimmed.prefix(1))
    }

    private func albumGradient(_ album: OnboardingAudioAlbum) -> LinearGradient {
        let palettes: [[Color]] = [
            [Color(red: 0.27, green: 0.22, blue: 0.56), Color(red: 0.10, green: 0.09, blue: 0.27)],
            [Color(red: 0.44, green: 0.20, blue: 0.35), Color(red: 0.18, green: 0.08, blue: 0.18)],
            [Color(red: 0.16, green: 0.37, blue: 0.42), Color(red: 0.06, green: 0.16, blue: 0.20)],
            [Color(red: 0.42, green: 0.30, blue: 0.16), Color(red: 0.19, green: 0.12, blue: 0.07)],
        ]
        let seed = album.title.unicodeScalars.reduce(0) { ($0 + Int($1.value)) % palettes.count }
        return LinearGradient(
            colors: palettes[seed],
            startPoint: .topLeading,
            endPoint: .bottomTrailing
        )
    }
}

struct AudioAlbumDetailView: View {
    let album: OnboardingAudioAlbum
    @ObservedObject var model: OnboardingModel
    @Environment(\.dismiss) private var dismiss
    @State private var detail: OnboardingAudioAlbumDetail?
    @State private var errorText: String?

    var body: some View {
        ZStack {
            Color.black.ignoresSafeArea()
            ScrollView {
                VStack(alignment: .leading, spacing: 16) {
                    topBar
                    header
                    if let detail {
                        if detail.tracks.isEmpty {
                            Text("这张专辑还没有曲目。")
                                .font(.subheadline)
                                .foregroundStyle(.secondary)
                        } else {
                            ForEach(detail.tracks) { track in
                                trackRow(track, album: detail)
                            }
                        }
                        Text("播放器将在下一步接入。")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                            .padding(.top, 4)
                    } else if let errorText {
                        Text(errorText)
                            .font(.footnote)
                            .foregroundStyle(.red)
                    } else {
                        ProgressView()
                            .tint(.white)
                            .frame(maxWidth: .infinity)
                            .padding(.top, 20)
                    }
                }
                .padding(20)
            }
        }
        .statusBar(hidden: true)
        .persistentSystemOverlays(.hidden)
        .preferredColorScheme(.dark)
        .task(id: album.albumId) {
            await loadDetail()
        }
    }

    private var topBar: some View {
        HStack {
            Button {
                dismiss()
            } label: {
                Image(systemName: "chevron.left")
                    .font(.system(size: 18, weight: .semibold))
                    .foregroundStyle(.white)
                    .padding(8)
            }
            .buttonStyle(.plain)
            .accessibilityIdentifier("audioAlbumBackButton")
            Spacer()
            Text(album.kindLabel)
                .font(.footnote)
                .foregroundStyle(.secondary)
        }
    }

    private var header: some View {
        VStack(alignment: .leading, spacing: 8) {
            Text(detail?.title ?? album.title)
                .font(.system(size: 22, weight: .bold))
                .foregroundStyle(.white)
                .fixedSize(horizontal: false, vertical: true)
            if let artist = detail?.albumArtist ?? album.albumArtist, !artist.isEmpty {
                Text(artist)
                    .font(.subheadline)
                    .foregroundStyle(.secondary)
            }
            if let detail {
                Text("\(detail.trackCount) 首 · \(durationText(detail.totalDurationSecs))")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
        }
    }

    private func trackRow(_ track: OnboardingAudioTrack, album: OnboardingAudioAlbumDetail) -> some View {
        HStack(alignment: .center, spacing: 12) {
            Text(trackNumber(track))
                .font(.caption.monospacedDigit())
                .foregroundStyle(.secondary)
                .frame(width: 28, alignment: .leading)
            VStack(alignment: .leading, spacing: 3) {
                Text(track.title)
                    .font(.subheadline)
                    .foregroundStyle(.white)
                    .lineLimit(1)
                Text(trackArtist(track, album: album))
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
            }
            Spacer()
            Text(durationText(track.durationSecs))
                .font(.caption.monospacedDigit())
                .foregroundStyle(.secondary)
        }
        .padding(12)
        .background(.ultraThinMaterial, in: RoundedRectangle(cornerRadius: 12))
    }

    private func trackNumber(_ track: OnboardingAudioTrack) -> String {
        let number = track.trackNo ?? 0
        if number > 0 {
            return String(format: "%02d", number)
        }
        return "♪"
    }

    private func trackArtist(_ track: OnboardingAudioTrack, album: OnboardingAudioAlbumDetail) -> String {
        if let artist = track.artist, !artist.isEmpty {
            return artist
        }
        if let artist = album.albumArtist, !artist.isEmpty {
            return artist
        }
        return "未知艺术家"
    }

    private func durationText(_ seconds: Double) -> String {
        let total = max(0, Int(seconds.rounded()))
        if total >= 3600 {
            return String(format: "%d:%02d:%02d", total / 3600, (total % 3600) / 60, total % 60)
        }
        return String(format: "%d:%02d", total / 60, total % 60)
    }

    private func loadDetail() async {
        let albumId = album.albumId
        // SWR：先用内存/磁盘缓存立即显示（条目里带 audio revision），再校验 revision。
        if let cached = MusicAlbumDetailCache.shared.entry(albumId: albumId) {
            detail = cached.detail
            errorText = nil
        }
        let live = await V5RevisionStore.shared.validateAudioRevision()
        let revision = live ?? V5RevisionStore.shared.audio
        if let cached = MusicAlbumDetailCache.shared.entry(albumId: albumId),
            live != nil,
            cached.revision == revision
        {
            return
        }
        if live == nil, detail != nil {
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
        case .failure(let error):
            errorText = error.message
        }
    }
}

struct VideoStorageView: View {
    @ObservedObject var model: OnboardingModel

    private var videoChannel: OnboardingChannelInfo? {
        model.channels.first { $0.key == "video" }
    }

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 14) {
                Text("视频")
                    .font(.system(size: 22, weight: .bold))
                    .foregroundStyle(.white)
                Text("视频存储区")
                    .font(.headline)
                    .foregroundStyle(.white)
                Text("视频同步将在下一阶段接入。当前已连接文漫·视频频道，先保留这个存储区。")
                    .font(.footnote)
                    .foregroundStyle(.secondary)

                if let channel = videoChannel {
                    VStack(alignment: .leading, spacing: 4) {
                        Text(channel.title)
                            .font(.headline)
                            .foregroundStyle(.white)
                        Text(channel.link)
                            .font(.caption.monospaced())
                            .foregroundStyle(.secondary)
                            .lineLimit(1)
                            .truncationMode(.middle)
                    }
                    .padding(14)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(.ultraThinMaterial, in: RoundedRectangle(cornerRadius: 14))
                    .accessibilityIdentifier("videoChannelCard")
                } else {
                    Text("视频频道尚未连接。")
                        .font(.subheadline)
                        .foregroundStyle(.secondary)
                        .padding(.top, 12)
                }
            }
            .padding(20)
            .padding(.bottom, 100)
        }
    }
}

struct SettingsTabView: View {
    @ObservedObject var model: OnboardingModel
    @State private var showChannels = false
    @State private var showCache = false
    @State private var showV5PolicyConfirm = false

    private var mangaCount: Int {
        model.works.filter { $0.workType != "novel" }.count
    }

    private var novelCount: Int {
        model.works.filter { $0.workType == "novel" }.count
    }

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 16) {
                Text("设置")
                    .font(.system(size: 22, weight: .bold))
                    .foregroundStyle(.white)

                card("账号") {
                    Text(model.userName ?? "未登录")
                        .font(.headline)
                        .foregroundStyle(.white)
                    if let username = model.userUsername, !username.isEmpty {
                        Text("@\(username)")
                            .font(.footnote)
                            .foregroundStyle(.secondary)
                    }
                }

                card("同步") {
                    statRow("状态", syncStatusText, identifier: "connectionStateLabel")
                    if let note = model.v5SyncNote, !note.isEmpty {
                        Text(note)
                            .font(.footnote)
                            .foregroundStyle(.secondary)
                    }
                    if let sync = model.syncSummary, sync.found {
                        statRow("书库索引", "\(sync.works) 部 / \(sync.chapters) 章")
                    } else if let message = model.syncSummary?.message, !message.isEmpty {
                        Text(message)
                            .font(.footnote)
                            .foregroundStyle(.secondary)
                    }
                    if !model.startupSyncTasks.isEmpty {
                        Divider().overlay(Color.white.opacity(0.08))
                        VStack(alignment: .leading, spacing: 8) {
                            ForEach(model.startupSyncTasks) { task in
                                HStack(alignment: .firstTextBaseline, spacing: 8) {
                                    Text(task.title)
                                        .font(.footnote)
                                        .foregroundStyle(.white)
                                    Spacer(minLength: 8)
                                    Text(syncTaskStateText(task.state))
                                        .font(.footnote)
                                        .foregroundStyle(syncTaskStateColor(task.state))
                                }
                                if !task.detail.isEmpty {
                                    Text(task.detail)
                                        .font(.caption2)
                                        .foregroundStyle(.secondary)
                                }
                            }
                        }
                        .accessibilityIdentifier("startupSyncTaskList")
                    }
                }

                card("v5.1 同步") {
                    if let status = model.v5Status, status.initialized {
                        if let summary = status.summary {
                            statRow(
                                "任务",
                                "待 \(summary.pending ?? 0) · 失败 \(summary.failed ?? 0) · 冲突 \(summary.conflict ?? 0)"
                            )
                        }
                        statRow("设备", String((status.deviceId ?? "-").prefix(12)))
                        statRow("签名", (status.auth?.signingEnabled ?? false) ? "已启用" : "未启用")
                        statRow("required_minor", "\(status.auth?.requiredMinor ?? 0)")
                        if let admin = status.auth?.adminKey, !admin.isEmpty {
                            statRow("Admin", String(admin.prefix(12)) + "…")
                        } else {
                            statRow("Admin", "未发布 RootPolicy")
                        }
                    } else {
                        Text(model.v5Status == nil ? "正在读取 v5.1 状态…" : "v5.1 引擎尚未初始化。")
                            .font(.footnote)
                            .foregroundStyle(.secondary)
                    }
                    HStack(spacing: 12) {
                        Button("刷新") {
                            Task { await model.loadV5Status() }
                        }
                        .font(.footnote)
                        Spacer()
                        Button("发布同步总表") {
                            Task { await model.publishV5Manifest() }
                        }
                        .font(.footnote)
                        Button("发布 RootPolicy") {
                            showV5PolicyConfirm = true
                        }
                        .font(.footnote)
                    }
                    .buttonStyle(.plain)
                    .foregroundStyle(WenmanPalette.green)

                    if let devices = model.v5DeviceList?.devices, !devices.isEmpty {
                        Divider().overlay(Color.white.opacity(0.08))
                        ForEach(devices) { device in
                            HStack(alignment: .center, spacing: 8) {
                                VStack(alignment: .leading, spacing: 2) {
                                    Text(device.name ?? "未命名设备")
                                        .font(.footnote)
                                        .foregroundStyle(.white)
                                    Text("\(device.platform ?? "") · \(device.deviceId.prefix(8))")
                                        .font(.caption2)
                                        .foregroundStyle(.secondary)
                                }
                                Spacer()
                                Text(device.trusted == true ? "已信任" : "未信任")
                                    .font(.caption2)
                                    .foregroundStyle(
                                        device.trusted == true
                                            ? WenmanPalette.green
                                            : Color.white.opacity(0.55)
                                    )
                                if device.isSelf != true {
                                    if device.trusted == true {
                                        Button("撤销") {
                                            Task { await model.revokeV5Device(device.deviceId) }
                                        }
                                        .font(.caption2)
                                        .foregroundStyle(.red)
                                    } else {
                                        Button("批准") {
                                            Task { await model.approveV5Device(device.deviceId) }
                                        }
                                        .font(.caption2)
                                        .foregroundStyle(WenmanPalette.green)
                                    }
                                }
                            }
                        }
                    }
                    Text("发布 RootPolicy 会把本机设为 admin 并启用 v5.1 ACL；请确认所有活跃设备都已升级后再发布。")
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                }

                card("诊断日志") {
                    Text("日志保存在 App「文件」→ 文漫 → WenmanLogs → app.log，可复制后粘贴给开发者。")
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                    settingsButton("复制最近日志", identifier: "copyDiagnosticsButton") {
                        let text = DiagnosticsLog.tail(400)
                        UIPasteboard.general.string = text.isEmpty ? "（暂无日志）" : text
                        model.v5SyncNote = "已复制最近诊断日志"
                    }
                    settingsButton("清空日志", identifier: "clearDiagnosticsButton") {
                        DiagnosticsLog.clear()
                        model.v5SyncNote = "诊断日志已清空"
                    }
                }

                card("存储区") {
                    statRow("漫画", "\(mangaCount) 部")
                    statRow("小说", "\(novelCount) 部")
                    statRow("音频", "\(model.audioAlbums) 专辑 · \(model.audioTracks) 首")
                    statRow("视频", "待同步")
                }

                card("阅读") {
                    Button {
                        model.adultVisible.toggle()
                    } label: {
                        HStack {
                            Text("R18 封面")
                                .font(.footnote)
                                .foregroundStyle(.white)
                            Spacer()
                            Text(model.adultVisible ? "显示" : "隐藏")
                                .font(.footnote)
                                .foregroundStyle(.white)
                        }
                        .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .accessibilityIdentifier("adultCoverToggle")

                    Text("只影响封面显示；书架里的内容不会因为隐藏封面被删掉。")
                        .font(.caption)
                        .foregroundStyle(.secondary)

                    VStack(alignment: .leading, spacing: 6) {
                        Text("胶片带")
                            .font(.footnote)
                            .foregroundStyle(.white)
                        Picker("胶片带", selection: $model.filmAxisMode) {
                            ForEach(FilmAxisMode.allCases) { mode in
                                Text(mode.label).tag(mode)
                            }
                        }
                        .pickerStyle(.segmented)
                        .labelsHidden()
                    }

                    Text("自动 = 竖屏底部横放、横屏右侧竖放。")
                        .font(.caption)
                        .foregroundStyle(.secondary)

                    Toggle(isOn: $model.filmDense) {
                        Text("密集胶片带")
                            .font(.footnote)
                            .foregroundStyle(.white)
                    }
                    .tint(WenmanPalette.green)
                    .accessibilityIdentifier("filmDenseToggle")

                    Text("密集时缩略图一张叠一张；也可在胶片带上双指捏合切换，默认开启。")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }

                card("缓存") {
                    settingsButton("缓存管理", identifier: "cacheManagerButton") {
                        showCache = true
                    }
                }

                card("频道与网络") {
                    settingsButton("查看频道", identifier: "channelsButton") {
                        showChannels = true
                    }
                    settingsButton("网络设置", identifier: "networkSettingsButton") {
                        model.showProxySheet = true
                    }
                }

                Button {
                    model.logout()
                } label: {
                    Text("退出登录")
                        .font(.footnote)
                        .foregroundStyle(.secondary)
                        .frame(maxWidth: .infinity)
                        .padding(.top, 10)
                }
                .buttonStyle(.plain)
                .accessibilityIdentifier("logoutButton")
            }
            .padding(20)
            .padding(.bottom, 100)
        }
        .sheet(isPresented: $showChannels) {
            ChannelListSheet(model: model)
        }
        .fullScreenCover(isPresented: $showCache) {
            MangaCacheManagerView(model: model)
        }
        .task {
            await model.loadV5Status()
        }
        .confirmationDialog(
            "发布 v5.1 RootPolicy",
            isPresented: $showV5PolicyConfirm,
            titleVisibility: .visible
        ) {
            Button("确认发布（required_minor=1）") {
                Task { await model.publishV5RootPolicy(requiredMinor: 1) }
            }
            Button("取消", role: .cancel) {}
        } message: {
            Text("本机将作为 admin 签名发布 RootPolicy，并要求任务签名校验。确认所有活跃设备都已升级到 v5.1 后再发布。")
        }
    }

    private func card<Content: View>(
        _ title: String,
        @ViewBuilder content: () -> Content
    ) -> some View {
        VStack(alignment: .leading, spacing: 10) {
            Text(title)
                .font(.headline)
                .foregroundStyle(.white)
            content()
        }
        .padding(16)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(.ultraThinMaterial, in: RoundedRectangle(cornerRadius: 16))
    }

    private func statRow(_ title: String, _ value: String, identifier: String? = nil) -> some View {
        HStack {
            Text(title)
                .font(.footnote)
                .foregroundStyle(.secondary)
            Spacer()
            Text(value)
                .font(.footnote)
                .foregroundStyle(.white)
                .accessibilityIdentifier(identifier ?? "")
        }
    }

    private var syncStatusText: String {
        if model.isOffline {
            return "离线"
        }
        if model.isStartupSyncing {
            return "同步中"
        }
        if model.startupSyncHasFailure {
            return "部分失败"
        }
        return "已同步"
    }

    private func syncTaskStateText(_ state: StartupSyncTaskState) -> String {
        switch state {
        case .pending: return "等待中"
        case .running: return "同步中"
        case .done: return "完成"
        case .failed: return "失败"
        }
    }

    private func syncTaskStateColor(_ state: StartupSyncTaskState) -> Color {
        switch state {
        case .pending: return Color.white.opacity(0.55)
        case .running: return .orange
        case .done: return Color.white.opacity(0.55)
        case .failed: return .red
        }
    }

    private func settingsButton(
        _ title: String,
        identifier: String,
        action: @escaping () -> Void
    ) -> some View {
        Button(action: action) {
            HStack {
                Text(title)
                    .font(.footnote)
                    .foregroundStyle(.white)
                Spacer()
                Image(systemName: "chevron.right")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            .padding(.vertical, 6)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityIdentifier(identifier)
    }
}

struct WorkCoverImage: View {
    let work: OnboardingWorkInfo
    @ObservedObject var model: OnboardingModel
    var cornerRadius: CGFloat = 12
    var offlineCount: Int = 0

    private var hidesAdult: Bool {
        work.nsfw && !model.adultVisible
    }

    var body: some View {
        ZStack {
            RoundedRectangle(cornerRadius: cornerRadius)
                .fill(coverGradient(work.title))

            if let coverPath = work.coverPath,
                let url = WenmanDataPaths.localURL(coverPath),
                let image = UIImage(contentsOfFile: url.path)
            {
                Image(uiImage: image)
                    .resizable()
                    .scaledToFill()
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
                    .clipped()
            } else if let messageId = work.coverMessageId,
                let path = model.coverPaths[messageId],
                let image = UIImage(contentsOfFile: path)
            {
                Image(uiImage: image)
                    .resizable()
                    .scaledToFill()
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
                    .clipped()
            } else {
                Text(coverInitial(work.title))
                    .font(.system(size: 34, weight: .bold))
                    .foregroundStyle(.white.opacity(0.88))
            }
        }
        .blur(radius: hidesAdult ? 14 : 0)
        .overlay(alignment: .topTrailing) {
            if hidesAdult {
                Text("R18")
                    .font(.caption2.bold())
                    .foregroundStyle(.white)
                    .padding(.horizontal, 7)
                    .padding(.vertical, 3)
                    .background(Color.red.opacity(0.9), in: Capsule())
                    .padding(8)
            }
        }
        .overlay(alignment: .topLeading) {
            if offlineCount > 0 {
                Text("离线 \(offlineCount) 话")
                    .font(.caption2.bold())
                    .foregroundStyle(.white)
                    .padding(.horizontal, 7)
                    .padding(.vertical, 3)
                    .background(Color.black.opacity(0.62), in: Capsule())
                    .padding(8)
            }
        }
        .clipShape(RoundedRectangle(cornerRadius: cornerRadius))
        .animation(.easeInOut(duration: 0.2), value: model.adultVisible)
        .task(id: work.coverMessageId) {
            if work.coverPath == nil {
                model.requestCover(work.coverMessageId)
            }
        }
    }

    private func coverInitial(_ title: String) -> String {
        let trimmed = title.trimmingCharacters(in: .whitespacesAndNewlines)
        return trimmed.isEmpty ? "文" : String(trimmed.prefix(1))
    }

    private func coverGradient(_ title: String) -> LinearGradient {
        let palettes: [[Color]] = [
            [Color(red: 0.22, green: 0.32, blue: 0.62), Color(red: 0.12, green: 0.16, blue: 0.35)],
            [Color(red: 0.35, green: 0.20, blue: 0.45), Color(red: 0.15, green: 0.09, blue: 0.28)],
            [Color(red: 0.18, green: 0.40, blue: 0.38), Color(red: 0.08, green: 0.19, blue: 0.22)],
            [Color(red: 0.45, green: 0.29, blue: 0.18), Color(red: 0.23, green: 0.12, blue: 0.08)],
        ]
        let seed = title.unicodeScalars.reduce(0) { ($0 + Int($1.value)) % palettes.count }
        return LinearGradient(
            colors: palettes[seed],
            startPoint: .topLeading,
            endPoint: .bottomTrailing
        )
    }
}

struct WorkDetailView: View {
    let work: OnboardingWorkInfo
    @ObservedObject var model: OnboardingModel
    @Environment(\.dismiss) private var dismiss
    @State private var detail: OnboardingWorkDetail?
    @State private var errorText: String?

    var body: some View {
        ZStack {
            Color.black.ignoresSafeArea()
            ScrollView {
                VStack(alignment: .leading, spacing: 18) {
                    topBar
                    header
                    if let detail {
                        if let description = detail.description, !description.isEmpty {
                            Text(description)
                                .font(.footnote)
                                .foregroundStyle(.secondary)
                                .lineSpacing(4)
                        }
                        chapterSection(detail)
                    } else if let errorText {
                        Text(errorText)
                            .font(.footnote)
                            .foregroundStyle(.red)
                    } else {
                        ProgressView()
                            .frame(maxWidth: .infinity)
                            .padding(.top, 20)
                    }
                }
                .padding(20)
            }
        }
        .statusBar(hidden: true)
        .persistentSystemOverlays(.hidden)
        .preferredColorScheme(.dark)
        .task(id: work.workId) {
            await loadDetail()
        }
    }

    private var topBar: some View {
        HStack {
            Button {
                dismiss()
            } label: {
                Image(systemName: "chevron.left")
                    .font(.system(size: 18, weight: .semibold))
                    .foregroundStyle(.white)
                    .padding(8)
            }
            .buttonStyle(.plain)
            .accessibilityIdentifier("workDetailBackButton")
            Spacer()
            Text(work.typeLabel)
                .font(.footnote)
                .foregroundStyle(.secondary)
        }
    }

    private var header: some View {
        HStack(alignment: .top, spacing: 16) {
            WorkCoverImage(work: work, model: model)
                .frame(width: 112, height: 160)
                .clipped()
                .clipShape(RoundedRectangle(cornerRadius: 12, style: .continuous))

            VStack(alignment: .leading, spacing: 8) {
                Text(detail?.title ?? work.title)
                    .font(.system(size: 22, weight: .bold))
                    .foregroundStyle(.white)
                    .fixedSize(horizontal: false, vertical: true)
                if let author = detail?.author ?? work.author, !author.isEmpty {
                    Text(author)
                        .font(.subheadline)
                        .foregroundStyle(.secondary)
                }
                if let year = detail?.year {
                    Text("\(year)")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
                let genres = detail?.genres ?? []
                if !genres.isEmpty {
                    Text(genres.joined(separator: " · "))
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                }
                Text(detail.map { $0.chapterMode ? "\($0.chapterCount) 话" : "\($0.volumeCount) 卷" } ?? work.countLabel)
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
        }
    }

    @ViewBuilder
    private func chapterSection(_ detail: OnboardingWorkDetail) -> some View {
        VStack(alignment: .leading, spacing: 10) {
            Text(detail.chapterMode ? "章节" : "卷")
                .font(.headline)
                .foregroundStyle(.white)
                .padding(.top, 4)

            if detail.chapterMode {
                if detail.chapters.isEmpty {
                    emptyChapters
                } else {
                    ForEach(detail.chapters) { chapter in
                        HStack(alignment: .center, spacing: 12) {
                            Text("第 \(numberText(chapter.chapterNo ?? 0)) 话")
                                .font(.subheadline.monospacedDigit())
                                .foregroundStyle(.white)
                            if let title = chapter.title, !title.isEmpty {
                                Text(title)
                                    .font(.footnote)
                                    .foregroundStyle(.secondary)
                                    .lineLimit(1)
                            }
                            Spacer()
                            Text("\(chapter.pageCount) 页")
                                .font(.caption)
                                .foregroundStyle(.secondary)
                        }
                        .padding(12)
                        .background(.ultraThinMaterial, in: RoundedRectangle(cornerRadius: 12))
                    }
                }
            } else if detail.volumes.isEmpty {
                emptyChapters
            } else {
                ForEach(detail.volumes) { volume in
                    HStack(alignment: .center, spacing: 12) {
                        Text("第 \(volume.volumeNo) 卷")
                            .font(.subheadline.monospacedDigit())
                            .foregroundStyle(.white)
                        if let title = volume.title, !title.isEmpty {
                            Text(title)
                                .font(.footnote)
                                .foregroundStyle(.secondary)
                                .lineLimit(1)
                        }
                        Spacer()
                        Text("\(volume.pageCount) 页")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                    .padding(12)
                    .background(.ultraThinMaterial, in: RoundedRectangle(cornerRadius: 12))
                }
            }

            Text("阅读器将在下一步接入。")
                .font(.caption)
                .foregroundStyle(.secondary)
                .padding(.top, 4)
        }
    }

    private var emptyChapters: some View {
        Text("暂无章节信息。")
            .font(.subheadline)
            .foregroundStyle(.secondary)
    }

    private func numberText(_ value: Double) -> String {
        if value.rounded() == value {
            return String(Int(value))
        }
        return String(format: "%.1f", value)
    }

    private func loadDetail() async {
        let result = await TelegramEngineClient.call(
            ["action": "v5_library_work_detail", "work_id": work.workId],
            as: OnboardingWorkDetail.self
        )
        switch result {
        case .success(let value):
            detail = value
        case .failure(let error):
            errorText = error.message
        }
    }
}

struct ChannelListSheet: View {
    @ObservedObject var model: OnboardingModel
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        NavigationStack {
            ZStack {
                Color.black.ignoresSafeArea()
                ScrollView {
                    VStack(alignment: .leading, spacing: 12) {
                        if let userName = model.userName, !userName.isEmpty {
                            Text("账号：\(userName)")
                                .font(.footnote)
                                .foregroundStyle(.secondary)
                        }

                        if let sync = model.syncSummary, sync.found {
                            Text("书库索引：\(sync.works) 部 / \(sync.chapters) 章")
                                .font(.footnote)
                                .foregroundStyle(.secondary)
                        }

                        if !model.channels.isEmpty {
                            Text("文漫频道")
                                .font(.headline)
                                .foregroundStyle(.white)
                                .padding(.top, 6)
                        }

                        ForEach(model.channels) { channel in
                            HStack(alignment: .center, spacing: 12) {
                                VStack(alignment: .leading, spacing: 4) {
                                    Text(channel.title)
                                        .font(.headline)
                                        .foregroundStyle(.white)
                                    Text(channel.link)
                                        .font(.caption.monospaced())
                                        .foregroundStyle(.secondary)
                                        .lineLimit(1)
                                        .truncationMode(.middle)
                                }
                                Spacer()
                            }
                            .padding(14)
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .background(.ultraThinMaterial, in: RoundedRectangle(cornerRadius: 14))
                            .accessibilityIdentifier("channelRow-\(channel.key)")
                        }

                        if model.channels.isEmpty {
                            Text("当前没有可显示的频道。")
                                .font(.subheadline)
                                .foregroundStyle(.secondary)
                                .padding(.top, 12)
                        }

                        Button("退出登录") {
                            dismiss()
                            model.logout()
                        }
                        .font(.footnote)
                        .foregroundStyle(.secondary)
                        .frame(maxWidth: .infinity)
                        .padding(.top, 14)
                        .accessibilityIdentifier("logoutButton")
                    }
                    .padding(20)
                }
            }
            .navigationTitle("频道")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .confirmationAction) {
                    Button("完成") {
                        dismiss()
                    }
                }
            }
        }
        .preferredColorScheme(.dark)
    }
}

struct NetworkSettingsSheet: View {
    @ObservedObject var model: OnboardingModel
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        NavigationStack {
            ZStack {
                Color.black.ignoresSafeArea()
                VStack(alignment: .leading, spacing: 14) {
                    Text("代理地址")
                        .font(.headline)
                        .foregroundStyle(.white)
                    Text("留空表示直连或跟随手机全局 VPN。支持 http://、socks5://、socks5h://；当前不支持 https://。")
                        .font(.footnote)
                        .foregroundStyle(.secondary)
                    TextField("例如 socks5://127.0.0.1:1080", text: $model.proxyText)
                        .textInputAutocapitalization(.never)
                        .autocorrectionDisabled(true)
                        .glassCapsuleField()
                        .accessibilityIdentifier("proxyField")
                    Spacer()
                }
                .padding(20)
            }
            .navigationTitle("网络设置")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .confirmationAction) {
                    Button("完成") {
                        model.showProxySheet = false
                        dismiss()
                    }
                    .accessibilityIdentifier("proxyDoneButton")
                }
            }
        }
        .preferredColorScheme(.dark)
        .presentationDetents([.medium])
    }
}
