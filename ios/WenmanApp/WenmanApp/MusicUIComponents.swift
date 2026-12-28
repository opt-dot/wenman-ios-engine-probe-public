import Foundation
import SwiftUI
import UIKit
import CoreImage
import ImageIO

enum MusicLibrarySection: String, CaseIterable, Identifiable, Hashable {
    case albums
    case songs
    case artists
    case albumArtists
    case genres
    case years
    case folders
    case local
    case recent

    var id: String { rawValue }

    var title: String {
        switch self {
        case .albums: return "专辑"
        case .songs: return "所有歌曲"
        case .artists: return "艺术家"
        case .albumArtists: return "专辑艺人"
        case .genres: return "流派"
        case .years: return "年份"
        case .folders: return "文件夹"
        case .local: return "本地"
        case .recent: return "最近"
        }
    }

    var icon: String {
        switch self {
        case .albums: return "square.stack"
        case .songs: return "music.note.list"
        case .artists: return "music.mic"
        case .albumArtists: return "person.2"
        case .genres: return "guitars"
        case .years: return "calendar"
        case .folders: return "folder"
        case .local: return "iphone"
        case .recent: return "clock.arrow.circlepath"
        }
    }
}

struct MusicGroup: Identifiable {
    let id: String
    let title: String
    let tracks: [MusicTrack]

    var totalDuration: Double {
        tracks.reduce(0) { $0 + max($1.durationSecs, 0) }
    }

    var dimension: MusicGroupDimension? {
        guard let prefix = id.split(separator: "|", maxSplits: 1).first else {
            return nil
        }
        return MusicGroupDimension(rawValue: String(prefix))
    }

    /// 分组封面优先取真正有图的那一首，避免第一首恰好没封面时整组都变占位图。
    var artworkTrack: MusicTrack? {
        tracks.first { track in
            !(track.coverThumb ?? "").isEmpty || track.localArtworkURL != nil
        } ?? tracks.first
    }

    var coverThumb: String? {
        artworkTrack?.coverThumb
    }

    var localArtworkURL: URL? {
        artworkTrack?.localArtworkURL
    }
}

enum MusicGroupDimension: String, Equatable {
    case artists
    case albumArtists
    case genres
    case years
    case folders
}

func makeMusicGroups(tracks: [MusicTrack], dimension: MusicGroupDimension) -> [MusicGroup] {
    var buckets: [String: [MusicTrack]] = [:]
    for track in tracks {
        let title: String
        switch dimension {
        case .artists:
            title = track.displayArtist
        case .albumArtists:
            title = track.displayAlbumArtist
        case .genres:
            let value = (track.genre ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
            title = value.isEmpty ? "未知流派" : value
        case .years:
            title = track.year.map { String($0) } ?? "未知年份"
        case .folders:
            title = track.displayFolder
        }
        buckets[title, default: []].append(track)
    }
    return buckets.map { title, tracks in
        MusicGroup(
            id: "\(dimension.rawValue)|\(title)",
            title: title,
            tracks: tracks.sorted { lhs, rhs in
                if (lhs.album, lhs.trackNo ?? Int.max, lhs.title)
                    < (rhs.album, rhs.trackNo ?? Int.max, rhs.title)
                {
                    return true
                }
                return false
            }
        )
    }.sorted { lhs, rhs in
        if dimension == .years {
            if lhs.title == "未知年份" { return false }
            if rhs.title == "未知年份" { return true }
            return (Int(lhs.title) ?? 0) > (Int(rhs.title) ?? 0)
        }
        if dimension == .folders {
            return lhs.title.localizedCaseInsensitiveCompare(rhs.title) == .orderedAscending
        }
        return lhs.title.localizedCaseInsensitiveCompare(rhs.title) == .orderedAscending
    }
}

enum MusicFormat {
    static func duration(_ seconds: Double) -> String {
        let total = max(0, Int(seconds.rounded()))
        if total >= 3600 {
            return String(
                format: "%d:%02d:%02d",
                total / 3600,
                (total % 3600) / 60,
                total % 60
            )
        }
        return String(format: "%d:%02d", total / 60, total % 60)
    }

    static func longDuration(_ seconds: Double) -> String {
        let total = max(0, Int(seconds.rounded()))
        if total >= 3600 {
            return "\(total / 3600) 小时 \((total % 3600) / 60) 分"
        }
        return "\(total / 60) 分"
    }
}

enum MusicColor {
    static func from(hex: String?) -> Color? {
        guard var value = hex?.trimmingCharacters(in: .whitespacesAndNewlines),
            !value.isEmpty
        else { return nil }
        if value.hasPrefix("#") { value.removeFirst() }
        guard value.count == 6 || value.count == 8,
            let raw = UInt64(value, radix: 16)
        else { return nil }
        let red: Double
        let green: Double
        let blue: Double
        if value.count == 6 {
            red = Double((raw >> 16) & 0xFF) / 255
            green = Double((raw >> 8) & 0xFF) / 255
            blue = Double(raw & 0xFF) / 255
        } else {
            red = Double((raw >> 24) & 0xFF) / 255
            green = Double((raw >> 16) & 0xFF) / 255
            blue = Double((raw >> 8) & 0xFF) / 255
        }
        return Color(red: red, green: green, blue: blue)
    }

    static func ambient(hex: String?) -> Color {
        from(hex: hex) ?? .black
    }
}

struct MusicArtworkView: View {
    let coverThumb: String?
    let localURL: URL?
    let title: String
    let maxPixelSize: Int

    @State private var image: UIImage?
    @State private var loadedKey: String?

    init(
        coverThumb: String?,
        localURL: URL?,
        title: String,
        maxPixelSize: Int = 512
    ) {
        self.coverThumb = coverThumb
        self.localURL = localURL
        self.title = title
        self.maxPixelSize = maxPixelSize
        let key = Self.makeImageKey(
            coverThumb: coverThumb,
            localURL: localURL,
            title: title,
            maxPixelSize: maxPixelSize
        )
        let cached = MusicArtworkLoader.shared.cachedImage(
            coverThumb: coverThumb,
            localURL: localURL,
            maxPixel: maxPixelSize
        )
        _image = State(initialValue: cached)
        _loadedKey = State(initialValue: cached != nil ? key : nil)
    }

    private static func makeImageKey(
        coverThumb: String?,
        localURL: URL?,
        title: String,
        maxPixelSize: Int
    ) -> String {
        let sizeSuffix = "-px\(maxPixelSize)"
        // 走 ArtworkSourceCatalog：本地文件只在首次访问时 stat 一次，
        // 不在每次 body / 每次 .task(id:) 里反复 attributesOfItem。
        if let base = ArtworkSourceCatalog.shared.baseKey(coverThumb: coverThumb, localURL: localURL) {
            return "\(base)\(sizeSuffix)"
        }
        return "fallback-\(title)\(sizeSuffix)"
    }

    private var imageKey: String {
        Self.makeImageKey(
            coverThumb: coverThumb,
            localURL: localURL,
            title: title,
            maxPixelSize: maxPixelSize
        )
    }

    var body: some View {
        // 用 Color.clear 当布局锚点：图片只作为 overlay 填满父视图给的尺寸，
        // 不允许 `Image.scaledToFill()` 的原始长宽比反过来把卡片撑高。
        Color.clear
            .overlay {
                ZStack {
                    if let image {
                        Image(uiImage: image)
                            .resizable()
                            .scaledToFill()
                    } else {
                        Color.black
                        Image(systemName: "music.note")
                            .font(.system(size: 34, weight: .semibold))
                            .foregroundStyle(.white.opacity(0.16))
                    }
                }
                .frame(maxWidth: .infinity, maxHeight: .infinity)
            }
            .clipped()
            .task(id: imageKey) {
                if loadedKey == imageKey, image != nil {
                    return
                }
                if let cached = MusicArtworkLoader.shared.cachedImage(
                    coverThumb: coverThumb,
                    localURL: localURL,
                    maxPixel: maxPixelSize
                ) {
                    image = cached
                    loadedKey = imageKey
                    return
                }
                // 换歌/复用格子时保留上一张图，等新图就绪后再替换，避免先黑一下。
                let loaded = await MusicArtworkLoader.shared.load(
                    coverThumb: coverThumb,
                    localURL: localURL,
                    maxPixel: maxPixelSize,
                    priority: maxPixelSize >= 1024 ? .high : .normal
                )
                guard !Task.isCancelled else { return }
                loadedKey = imageKey
                guard let loaded else {
                    image = nil
                    return
                }
                // 小尺寸缩略图在快速滚动时只做直接替换，避免几十张图同时追加
                // SwiftUI 过渡事务把主线程拖慢；播放页大图交叉淡入。
                if UIAccessibility.isReduceMotionEnabled || maxPixelSize < 1024 || image == nil {
                    image = loaded
                } else {
                    withAnimation(MusicMotion.standard) {
                        image = loaded
                    }
                }
            }
    }
}

/// 只观察“当前曲目 id”的小视图：曲库行/网格用它拿 isCurrent，
/// 曲库页整页不再直接观察 AudioPlayerController。
struct MusicTrackPlaybackStateReader<Content: View>: View {
    @ObservedObject var state: MusicPlaybackStateRelay
    let trackID: String
    let content: (Bool) -> Content

    init(
        state: MusicPlaybackStateRelay,
        trackID: String,
        @ViewBuilder content: @escaping (Bool) -> Content
    ) {
        self.state = state
        self.trackID = trackID
        self.content = content
    }

    var body: some View {
        content(state.currentID == trackID)
    }
}

/// 只观察 hero 源隐藏状态的小视图：播放页打开时只让源 cell 自己隐藏，
/// 不通过 MusicHomeView 参数触发整页重算。
struct MusicHeroSourceStateReader<Content: View>: View {
    @ObservedObject var hero: MusicHeroState
    let trackID: String
    let content: (Bool) -> Content

    init(
        hero: MusicHeroState,
        trackID: String,
        @ViewBuilder content: @escaping (Bool) -> Content
    ) {
        self.hero = hero
        self.trackID = trackID
        self.content = content
    }

    var body: some View {
        content(hero.hiddenTrackID == trackID)
    }
}

struct MusicTrackRow: View {
    let track: MusicTrack
    let isCurrent: Bool
    let isPlaying: Bool
    var showAlbum = false
    let onTap: () -> Void

    var body: some View {
        Button(action: onTap) {
            HStack(spacing: 10) {
                Image(
                    systemName: isCurrent
                        ? (isPlaying ? "waveform" : "pause.fill")
                        : "music.note"
                )
                .font(.system(size: 14, weight: .semibold))
                .foregroundStyle(isCurrent ? WenmanPalette.green : Color.white.opacity(0.6))
                .frame(width: 22)
                VStack(alignment: .leading, spacing: 3) {
                    Text(track.title)
                        .font(.subheadline.weight(isCurrent ? .semibold : .regular))
                        .foregroundStyle(isCurrent ? WenmanPalette.green : .white)
                        .lineLimit(1)
                    Text(
                        showAlbum
                            ? "\(track.displayArtist) · \(track.displayAlbum)"
                            : track.displayArtist
                    )
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
                }
                Spacer()
                if track.displayAlbum.count > 0, !showAlbum, isCurrent {
                    Image(systemName: "speaker.wave.2.fill")
                        .font(.caption)
                        .foregroundStyle(WenmanPalette.green)
                }
                Text(MusicFormat.duration(track.durationSecs))
                    .font(.caption.monospacedDigit())
                    .foregroundStyle(.secondary)
            }
            .padding(.horizontal, 12)
            .padding(.vertical, 10)
            .background(
                isCurrent
                    ? WenmanPalette.green.opacity(0.10)
                    : Color.white.opacity(0.055),
                in: RoundedRectangle(cornerRadius: 12, style: .continuous)
            )
            .overlay(
                RoundedRectangle(cornerRadius: 12, style: .continuous)
                    .stroke(
                        isCurrent ? WenmanPalette.green.opacity(0.35) : Color.white.opacity(0.05),
                        lineWidth: 1
                    )
            )
        }
        .buttonStyle(MusicPressButtonStyle(scale: 0.985, opacity: 0.92))
        .accessibilityIdentifier("musicTrack-\(track.id)")
        .animation(MusicMotion.quick, value: isCurrent)
        .animation(MusicMotion.quick, value: isPlaying)
    }
}

struct MusicGroupRow: View {
    let group: MusicGroup
    let icon: String
    let onTap: () -> Void

    var body: some View {
        Button(action: onTap) {
            HStack(spacing: 12) {
                Image(systemName: icon)
                    .font(.system(size: 16, weight: .semibold))
                    .foregroundStyle(WenmanPalette.green)
                    .frame(width: 30)
                VStack(alignment: .leading, spacing: 3) {
                    Text(group.title)
                        .font(.subheadline.weight(.medium))
                        .foregroundStyle(.white)
                        .lineLimit(1)
                    Text(
                        "\(group.tracks.count) 首 · \(MusicFormat.longDuration(group.totalDuration))"
                    )
                    .font(.caption)
                    .foregroundStyle(.secondary)
                }
                Spacer()
                Image(systemName: "chevron.right")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(.secondary)
            }
            .padding(.horizontal, 12)
            .padding(.vertical, 11)
            .background(
                Color.white.opacity(0.055),
                in: RoundedRectangle(cornerRadius: 12, style: .continuous)
            )
        }
        .buttonStyle(MusicPressButtonStyle(scale: 0.98, opacity: 0.9))
    }
}
