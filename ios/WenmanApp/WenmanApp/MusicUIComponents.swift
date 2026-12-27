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

final class MusicArtworkLoader {
    static let shared = MusicArtworkLoader()

    private let cache = NSCache<NSString, UIImage>()
    private let backdropCache = NSCache<NSString, UIImage>()
    private let queue = DispatchQueue(label: "com.wenman.music.artwork", qos: .utility)
    private let ciContext = CIContext()

    private init() {
        cache.countLimit = 320
        cache.totalCostLimit = 96 * 1024 * 1024
        backdropCache.countLimit = 8
    }

    private func baseKey(coverThumb: String?, localURL: URL?) -> String? {
        if let coverThumb, !coverThumb.isEmpty {
            return "data:\(coverThumb.count)-\(coverThumb.prefix(64))-\(coverThumb.suffix(48))"
        } else if let localURL {
            return "file:\(localURL.path)"
        }
        return nil
    }

    private func cacheKey(
        coverThumb: String?,
        localURL: URL?,
        maxPixel: Int
    ) -> NSString? {
        guard let base = baseKey(coverThumb: coverThumb, localURL: localURL) else {
            return nil
        }
        return "\(base):\(maxPixel)" as NSString
    }

    func cachedImage(
        coverThumb: String?,
        localURL: URL?,
        maxPixel: Int = 512
    ) -> UIImage? {
        guard let key = cacheKey(
            coverThumb: coverThumb,
            localURL: localURL,
            maxPixel: maxPixel
        ) else { return nil }
        return cache.object(forKey: key)
    }

    func load(
        coverThumb: String?,
        localURL: URL?,
        maxPixel: Int = 512
    ) async -> UIImage? {
        guard let key = cacheKey(
            coverThumb: coverThumb,
            localURL: localURL,
            maxPixel: maxPixel
        ) else {
            return nil
        }
        if let cached = cache.object(forKey: key) {
            return cached
        }
        return await withCheckedContinuation { continuation in
            queue.async {
                let image = self.decodeImage(
                    coverThumb: coverThumb,
                    localURL: localURL,
                    maxPixel: maxPixel
                )
                if let image {
                    self.cache.setObject(
                        image,
                        forKey: key,
                        cost: self.cacheCost(of: image)
                    )
                }
                continuation.resume(returning: image)
            }
        }
    }

    private func cacheCost(of image: UIImage) -> Int {
        if let cgImage = image.cgImage {
            return cgImage.bytesPerRow * cgImage.height
        }
        return Int(image.size.width * image.size.height * image.scale * image.scale * 4)
    }

    /// 返回已经预模糊的低分辨率背景图，避免播放页每帧对全屏图实时做高斯模糊。
    func cachedBackdrop(coverThumb: String?, localURL: URL?) -> UIImage? {
        guard let key = baseKey(coverThumb: coverThumb, localURL: localURL) else {
            return nil
        }
        return backdropCache.object(forKey: "backdrop:\(key)" as NSString)
    }

    func loadBackdrop(coverThumb: String?, localURL: URL?) async -> UIImage? {
        guard let key = baseKey(coverThumb: coverThumb, localURL: localURL) else {
            return nil
        }
        let backdropKey = "backdrop:\(key)" as NSString
        if let cached = backdropCache.object(forKey: backdropKey) {
            return cached
        }
        return await withCheckedContinuation { continuation in
            queue.async {
                let source = self.decodeImage(
                    coverThumb: coverThumb,
                    localURL: localURL,
                    maxPixel: 512
                )
                let backdrop = source.flatMap { self.makeBlurredBackdrop(from: $0) }
                if let backdrop {
                    self.backdropCache.setObject(backdrop, forKey: backdropKey)
                }
                continuation.resume(returning: backdrop)
            }
        }
    }

    private func decodeImage(
        coverThumb: String?,
        localURL: URL?,
        maxPixel: Int
    ) -> UIImage? {
        if let coverThumb, !coverThumb.isEmpty {
            var payload = coverThumb
            if let comma = payload.firstIndex(of: ",") {
                payload = String(payload[payload.index(after: comma)...])
            }
            if let data = Data(base64Encoded: payload, options: .ignoreUnknownCharacters) {
                return Self.downsampledImage(data: data, maxPixel: maxPixel)
            }
            return nil
        }
        if let localURL {
            return Self.downsampledImage(url: localURL, maxPixel: maxPixel)
        }
        return nil
    }

    private static func downsampledImage(data: Data, maxPixel: Int) -> UIImage? {
        guard let source = CGImageSourceCreateWithData(data as CFData, nil) else {
            return UIImage(data: data)
        }
        return thumbnail(from: source, maxPixel: maxPixel) ?? UIImage(data: data)
    }

    private static func downsampledImage(url: URL, maxPixel: Int) -> UIImage? {
        guard let source = CGImageSourceCreateWithURL(url as CFURL, nil) else {
            return UIImage(contentsOfFile: url.path)
        }
        return thumbnail(from: source, maxPixel: maxPixel)
            ?? UIImage(contentsOfFile: url.path)
    }

    private static func thumbnail(from source: CGImageSource, maxPixel: Int) -> UIImage? {
        let options: [CFString: Any] = [
            kCGImageSourceCreateThumbnailFromImageAlways: true,
            kCGImageSourceCreateThumbnailWithTransform: true,
            kCGImageSourceShouldCacheImmediately: true,
            kCGImageSourceThumbnailMaxPixelSize: maxPixel,
        ]
        guard let image = CGImageSourceCreateThumbnailAtIndex(
            source,
            0,
            options as CFDictionary
        ) else { return nil }
        return UIImage(cgImage: image)
    }

    private func makeBlurredBackdrop(from image: UIImage) -> UIImage? {
        // 与播放页现行视觉一致：先等比铺满，再放大 1.3 倍、做 58pt 的模糊。
        // 这里在 160×346 的小图上预渲染等价的模糊，显示时再放大到全屏，
        // 避免 SwiftUI 在每一帧对全屏大图做实时高斯模糊。
        let targetSize = CGSize(width: 160, height: 346)
        let visualScale: CGFloat = 1.3
        let format = UIGraphicsImageRendererFormat()
        format.scale = 1
        format.opaque = true
        let rendered = UIGraphicsImageRenderer(size: targetSize, format: format).image { _ in
            guard image.size.width > 0, image.size.height > 0 else { return }
            let scale = max(
                targetSize.width / image.size.width,
                targetSize.height / image.size.height
            ) * visualScale
            let drawSize = CGSize(
                width: image.size.width * scale,
                height: image.size.height * scale
            )
            let origin = CGPoint(
                x: (targetSize.width - drawSize.width) / 2,
                y: (targetSize.height - drawSize.height) / 2
            )
            image.draw(in: CGRect(origin: origin, size: drawSize))
        }
        guard let input = CIImage(image: rendered),
            let blur = CIFilter(name: "CIGaussianBlur")
        else {
            return rendered
        }
        let extent = input.extent
        blur.setValue(input.clampedToExtent(), forKey: kCIInputImageKey)
        blur.setValue(32.0, forKey: kCIInputRadiusKey)
        guard let output = blur.outputImage?.cropped(to: extent),
            let cgImage = ciContext.createCGImage(output, from: extent)
        else {
            return rendered
        }
        return UIImage(cgImage: cgImage)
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
        if let coverThumb, !coverThumb.isEmpty {
            return "data-\(coverThumb.count)-\(coverThumb.prefix(48))-\(coverThumb.suffix(32))\(sizeSuffix)"
        }
        if let localURL { return "file-\(localURL.path)\(sizeSuffix)" }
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
        .clipped()
        .task(id: imageKey) {
            if loadedKey == imageKey {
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
            image = nil
            let loaded = await MusicArtworkLoader.shared.load(
                coverThumb: coverThumb,
                localURL: localURL,
                maxPixel: maxPixelSize
            )
            guard !Task.isCancelled else { return }
            loadedKey = imageKey
            // 小尺寸缩略图在快速滚动时只做直接替换，避免几十张图同时追加
            // SwiftUI 过渡事务把主线程拖慢；播放页大图仍保留渐显。
            if UIAccessibility.isReduceMotionEnabled || maxPixelSize <= 512 {
                image = loaded
            } else {
                withAnimation(MusicMotion.standard) {
                    image = loaded
                }
            }
        }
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
