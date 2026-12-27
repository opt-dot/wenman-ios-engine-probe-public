import Foundation
import SwiftUI

enum PowerampPalette {
    static let background = Color.black
    static let surface = Color(red: 0.094, green: 0.094, blue: 0.094)
    static let secondaryText = Color(red: 0.72, green: 0.72, blue: 0.72)
    static let tertiaryText = Color(red: 0.54, green: 0.57, blue: 0.60)
    static let outline = Color(white: 0.37)
    static let playingBackground = Color(white: 0.157)
    static let placeholderBackground = Color(white: 0.106)
    static let placeholderWave = Color(white: 0.23)
    static let playingAccent = Color(red: 0.459, green: 0.984, blue: 0.298)
}

extension MusicLibrarySection {
    /// Poweramp 媒体库首页的分类顺序；只列 App 实际支持的分类。
    static let libraryRootOrder: [MusicLibrarySection] = [
        .songs,
        .folders,
        .albums,
        .artists,
        .albumArtists,
        .genres,
        .years,
        .local,
        .recent,
    ]

    var powerampColor: Color {
        switch self {
        case .songs: return Color(red: 120.0 / 255.0, green: 137.0 / 255.0, blue: 201.0 / 255.0)
        case .folders: return Color(red: 87.0 / 255.0, green: 121.0 / 255.0, blue: 191.0 / 255.0)
        case .albums: return Color(red: 88.0 / 255.0, green: 88.0 / 255.0, blue: 168.0 / 255.0)
        case .artists: return Color(red: 91.0 / 255.0, green: 88.0 / 255.0, blue: 125.0 / 255.0)
        case .albumArtists: return Color(red: 111.0 / 255.0, green: 108.0 / 255.0, blue: 153.0 / 255.0)
        case .genres: return Color(red: 96.0 / 255.0, green: 64.0 / 255.0, blue: 97.0 / 255.0)
        case .years: return Color(red: 98.0 / 255.0, green: 144.0 / 255.0, blue: 160.0 / 255.0)
        case .local: return Color(red: 78.0 / 255.0, green: 93.0 / 255.0, blue: 68.0 / 255.0)
        case .recent: return Color(red: 69.0 / 255.0, green: 69.0 / 255.0, blue: 136.0 / 255.0)
        }
    }

    var powerampIcon: String {
        switch self {
        case .songs: return "music.note"
        case .folders: return "folder.fill"
        case .albums: return "opticaldisc.fill"
        case .artists: return "music.mic"
        case .albumArtists: return "person.2.fill"
        case .genres: return "guitars"
        case .years: return "calendar"
        case .local: return "iphone"
        case .recent: return "clock.arrow.circlepath"
        }
    }
}

struct PowerampCategoryIcon: View {
    let section: MusicLibrarySection
    let size: CGFloat

    var body: some View {
        ZStack {
            Circle().fill(section.powerampColor)
            Image(systemName: section.powerampIcon)
                .font(.system(size: size * 0.46, weight: .bold))
                .foregroundStyle(.black)
        }
        .frame(width: size, height: size)
        .accessibilityHidden(true)
    }
}

extension MusicGroup {
    var powerampUsesCircularArtwork: Bool {
        dimension == .artists || dimension == .albumArtists
    }
}

/// Poweramp 在没有封面时显示的波形占位，不是彩色渐变或随机字母。
struct MusicWaveformShape: Shape {
    func path(in rect: CGRect) -> Path {
        let values: [(CGFloat, CGFloat)] = [
            (0.00, 0.56), (0.08, 0.36), (0.16, 0.62), (0.24, 0.30),
            (0.32, 0.64), (0.40, 0.38), (0.48, 0.68), (0.56, 0.24),
            (0.64, 0.60), (0.72, 0.34), (0.80, 0.58), (0.88, 0.42),
            (1.00, 0.52),
        ]
        var path = Path()
        for (index, pair) in values.enumerated() {
            let point = CGPoint(
                x: rect.minX + rect.width * pair.0,
                y: rect.minY + rect.height * pair.1
            )
            if index == 0 {
                path.move(to: point)
            } else {
                path.addLine(to: point)
            }
        }
        return path
    }
}

struct MusicWaveformPlaceholder: View {
    var lineWidth: CGFloat = 6

    var body: some View {
        ZStack {
            PowerampPalette.placeholderBackground
            MusicWaveformShape()
                .stroke(
                    PowerampPalette.placeholderWave,
                    style: StrokeStyle(
                        lineWidth: lineWidth,
                        lineCap: .round,
                        lineJoin: .round
                    )
                )
                .padding(.horizontal, 10)
                .padding(.vertical, 15)
        }
        .clipped()
    }
}

struct MusicCoverArtwork: View {
    let coverThumb: String?
    let localURL: URL?
    let title: String
    var placeholderLineWidth: CGFloat = 6
    var maxPixelSize: Int = 512

    var hasArtwork: Bool {
        if let coverThumb,
            !coverThumb.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
        {
            return true
        }
        return localURL != nil
    }

    var body: some View {
        Group {
            if hasArtwork {
                MusicArtworkView(
                    coverThumb: coverThumb,
                    localURL: localURL,
                    title: title,
                    maxPixelSize: maxPixelSize
                )
            } else {
                MusicWaveformPlaceholder(lineWidth: placeholderLineWidth)
            }
        }
    }
}

/// Poweramp 的方形网格卡片：封面内缩 6pt，左下角两行文字各带深色胶囊底。
struct PowerampGridCell: View {
    let title: String
    let subtitle: String
    let coverThumb: String?
    let localURL: URL?
    let cornerRadius: CGFloat
    var isCurrent = false
    var heroID: String? = nil
    var heroNamespace: Namespace.ID? = nil
    var identifier: String? = nil
    let onTap: () -> Void

    private var hasArtwork: Bool {
        if let coverThumb,
            !coverThumb.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
        {
            return true
        }
        return localURL != nil
    }

    var body: some View {
        Button(action: onTap) {
            ZStack {
                if isCurrent {
                    RoundedRectangle(cornerRadius: 26, style: .continuous)
                        .fill(PowerampPalette.playingBackground)
                }
                artwork
                VStack(alignment: .leading, spacing: 2) {
                    textLine(
                        title,
                        font: .system(size: 15.5, weight: .bold),
                        isTitle: true
                    )
                    if !subtitle.isEmpty {
                        textLine(
                            subtitle,
                            font: .system(size: 12.5, weight: .regular),
                            isTitle: false
                        )
                    }
                }
                .frame(
                    maxWidth: .infinity,
                    maxHeight: .infinity,
                    alignment: .bottomLeading
                )
                .padding(.horizontal, 14)
                .padding(.bottom, 11)
            }
            .aspectRatio(1, contentMode: .fit)
            .contentShape(Rectangle())
        }
        .buttonStyle(MusicPressButtonStyle(scale: 0.98, opacity: 0.94))
        .accessibilityIdentifier(identifier ?? "powerampGrid-\(title)")
    }

    @ViewBuilder
    private var artwork: some View {
        let base = MusicCoverArtwork(
            coverThumb: coverThumb,
            localURL: localURL,
            title: title,
            placeholderLineWidth: 6,
            maxPixelSize: 512
        )
        .aspectRatio(1, contentMode: .fit)
        .clipShape(RoundedRectangle(cornerRadius: cornerRadius, style: .continuous))

        if let heroID, let heroNamespace {
            base
                .matchedGeometryEffect(id: heroID, in: heroNamespace)
                .padding(6)
        } else {
            base.padding(6)
        }
    }

    @ViewBuilder
    private func textLine(_ text: String, font: Font, isTitle: Bool) -> some View {
        if hasArtwork {
            Text(text)
                .font(font)
                .foregroundStyle(.white)
                .lineLimit(1)
                .padding(.horizontal, 7)
                .padding(.vertical, 1)
                .background(Capsule().fill(Color.black.opacity(0.78)))
        } else {
            Text(text)
                .font(font)
                .foregroundStyle(.white)
                .lineLimit(1)
        }
    }
}

/// 专辑艺术家/歌手分类的大圆形卡片。
struct PowerampCircleGridCell: View {
    let title: String
    let coverThumb: String?
    let localURL: URL?
    var identifier: String? = nil
    let onTap: () -> Void

    var body: some View {
        Button(action: onTap) {
            VStack(spacing: 8) {
                GeometryReader { geometry in
                    let side = max(0, min(geometry.size.width, geometry.size.height))
                    MusicCoverArtwork(
                        coverThumb: coverThumb,
                        localURL: localURL,
                        title: title,
                        placeholderLineWidth: 5
                    )
                    .frame(width: side, height: side)
                    .clipShape(Circle())
                    .frame(
                        maxWidth: .infinity,
                        maxHeight: .infinity,
                        alignment: .center
                    )
                }
                .aspectRatio(1, contentMode: .fit)
                .padding(.horizontal, 14)
                .padding(.top, 14)

                Text(title)
                    .font(.system(size: 16, weight: .semibold))
                    .foregroundStyle(.white)
                    .lineLimit(1)
                    .padding(.bottom, 2)
            }
            .contentShape(Rectangle())
        }
        .buttonStyle(MusicPressButtonStyle(scale: 0.98, opacity: 0.94))
        .accessibilityIdentifier(identifier ?? "powerampCircle-\(title)")
    }
}

/// 专辑详情/分组歌曲列表里的一行；优先呈现小封面、标题、艺人和时长。
struct PowerampTrackRow: View {
    let track: MusicTrack
    let isCurrent: Bool
    var showCover = true
    var number: Int? = nil
    var showSubtitle = true
    var identifier: String? = nil
    let onTap: () -> Void

    var body: some View {
        Button(action: onTap) {
            HStack(spacing: 12) {
                if let number, showCover == false {
                    Text("\(number)")
                        .font(.system(size: 13, weight: .regular).monospacedDigit())
                        .foregroundStyle(PowerampPalette.tertiaryText)
                        .frame(width: 26, alignment: .leading)
                }
                if showCover {
                    MusicCoverArtwork(
                        coverThumb: track.coverThumb,
                        localURL: track.localArtworkURL,
                        title: track.title,
                        placeholderLineWidth: 3,
                        maxPixelSize: 256
                    )
                    .frame(width: 48, height: 48)
                    .clipShape(RoundedRectangle(cornerRadius: 8, style: .continuous))
                }
                VStack(alignment: .leading, spacing: 2) {
                    Text(track.title)
                        .font(
                            .system(
                                size: 16,
                                weight: isCurrent ? .semibold : .regular
                            )
                        )
                        .foregroundStyle(
                            isCurrent ? PowerampPalette.playingAccent : Color.white
                        )
                        .lineLimit(1)
                    if showSubtitle {
                        Text(subtitleText)
                            .font(.system(size: 13, weight: .regular))
                            .foregroundStyle(PowerampPalette.tertiaryText)
                            .lineLimit(1)
                    }
                }
                Spacer(minLength: 8)
                VStack(alignment: .trailing, spacing: 2) {
                    Text(primaryMetadata)
                        .font(.system(size: 13, weight: .regular).monospacedDigit())
                        .foregroundStyle(PowerampPalette.tertiaryText)
                        .lineLimit(1)
                    if let qualityMetadata {
                        Text(qualityMetadata)
                            .font(.system(size: 11, weight: .regular).monospacedDigit())
                            .foregroundStyle(PowerampPalette.tertiaryText.opacity(0.82))
                            .lineLimit(1)
                    }
                }
            }
            .padding(.horizontal, 10)
            .padding(.vertical, 7)
            .background {
                if isCurrent {
                    RoundedRectangle(cornerRadius: 10, style: .continuous)
                        .fill(Color.white.opacity(0.09))
                }
            }
            .contentShape(Rectangle())
        }
        .buttonStyle(MusicPressButtonStyle(scale: 0.99, opacity: 0.93))
        .accessibilityIdentifier(identifier ?? "powerampTrack-\(track.id)")
    }

    private var subtitleText: String {
        let artist = track.displayArtist
        let album = track.album.trimmingCharacters(in: .whitespacesAndNewlines)
        return album.isEmpty ? artist : "\(artist) · \(album)"
    }

    private var formatLabel: String? {
        guard let rawFormat = track.format else { return nil }
        let format = rawFormat.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        guard !format.isEmpty else { return nil }
        return format
    }

    private var primaryMetadata: String {
        let duration = MusicFormat.duration(track.durationSecs)
        guard let formatLabel else { return duration }
        return "\(duration) | \(formatLabel)"
    }

    private var qualityMetadata: String? {
        var parts: [String] = []
        if let bitDepth = track.bitDepth, bitDepth > 0 {
            parts.append("\(bitDepth)bit")
        }
        if let sampleRate = track.sampleRate, sampleRate > 0 {
            let khz = Double(sampleRate) / 1000
            if khz == khz.rounded() {
                parts.append("\(Int(khz))kHz")
            } else {
                parts.append(String(format: "%.1fkHz", khz))
            }
        }
        if parts.isEmpty, let bitrate = track.bitrateKbps, bitrate > 0 {
            parts.append("\(bitrate)kbps")
        }
        return parts.isEmpty ? nil : parts.joined(separator: " · ")
    }
}

enum PowerampGroupRowStyle: Equatable {
    case circle
    case square
}

struct PowerampGroupRow: View {
    let group: MusicGroup
    let style: PowerampGroupRowStyle
    var thumbSize: CGFloat = 64
    var showsTrailingMeta = false
    let onTap: () -> Void

    var body: some View {
        Button(action: onTap) {
            HStack(spacing: 14) {
                artwork
                if showsTrailingMeta {
                    Text(group.title)
                        .font(.system(size: 19, weight: .medium))
                        .foregroundStyle(.white)
                        .lineLimit(1)
                    Spacer(minLength: 8)
                    meta
                } else {
                    VStack(alignment: .leading, spacing: 3) {
                        Text(group.title)
                            .font(.system(size: 19, weight: .medium))
                            .foregroundStyle(.white)
                            .lineLimit(1)
                        meta
                    }
                    Spacer()
                }
            }
            .padding(.vertical, 6)
            .contentShape(Rectangle())
        }
        .buttonStyle(MusicPressButtonStyle(scale: 0.99, opacity: 0.93))
        .accessibilityIdentifier("powerampGroup-\(group.id)")
    }

    @ViewBuilder
    private var artwork: some View {
        let base = MusicCoverArtwork(
            coverThumb: group.coverThumb,
            localURL: group.localArtworkURL,
            title: group.title,
            placeholderLineWidth: 4,
            maxPixelSize: 256
        )
        .frame(width: thumbSize, height: thumbSize)

        if style == .circle {
            base.clipShape(Circle())
        } else {
            base.clipShape(
                RoundedRectangle(cornerRadius: 10, style: .continuous)
            )
        }
    }

    private var meta: some View {
        HStack(spacing: 5) {
            Image(systemName: "music.note")
                .font(.system(size: 11, weight: .medium))
            Text(
                "\(group.tracks.count) | \(MusicFormat.duration(group.totalDuration))"
            )
            .font(.system(size: 13, weight: .regular).monospacedDigit())
            .lineLimit(1)
        }
        .foregroundStyle(PowerampPalette.tertiaryText)
    }
}

struct PowerampActionButton: View {
    let systemImage: String
    var isEnabled = true
    let action: () -> Void

    var body: some View {
        Button(action: action) {
            Image(systemName: systemImage)
                .font(.system(size: 17, weight: .bold))
                .foregroundStyle(.white)
                .frame(width: 54, height: 36)
                .background(Color.black, in: Capsule())
                .overlay(
                    Capsule().stroke(PowerampPalette.outline, lineWidth: 1.6)
                )
                .opacity(isEnabled ? 1 : 0.35)
        }
        .disabled(!isEnabled)
        .buttonStyle(MusicPressButtonStyle(scale: 0.94, opacity: 0.82))
    }
}
