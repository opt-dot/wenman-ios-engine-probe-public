import Foundation

/// 多版本歌曲的分组与默认源选择（对应桌面校验的 `song_key` / `source_preferred`）。
///
/// 曲库列表按 `songKey` 合并成一条；播放页用同一组数据做源文件选择。
/// 没有 `songKey` 的旧索引/本地曲目保持独立，不强行按标题猜。
enum MusicVersioning {
    static func groupKey(for track: MusicTrack) -> String? {
        let key = track.songKey?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        return key.isEmpty ? nil : key
    }

    static func isPlayable(_ track: MusicTrack) -> Bool {
        track.localURL != nil || track.remoteMessageId != nil
    }

    static func resolvedFormat(for track: MusicTrack) -> String? {
        if let format = track.format?.trimmingCharacters(in: .whitespacesAndNewlines),
            !format.isEmpty
        {
            return format.lowercased()
        }
        let ext = (track.fileName as NSString).pathExtension.lowercased()
        return ext.isEmpty ? nil : ext
    }

    private static func formatRank(_ format: String?) -> Int {
        guard let format else { return 9 }
        switch format {
        case "flac": return 0
        case "wav": return 1
        case "aiff", "aif": return 2
        case "mp3": return 5
        case "m4a", "aac", "ogg", "opus": return 6
        default: return 8
        }
    }

    /// `sourcePreferred`（桌面校验）优先，其次 FLAC → 位深 → 采样率 → 码率 → 可播放。
    static func isBetter(_ lhs: MusicTrack, _ rhs: MusicTrack) -> Bool {
        if (lhs.sourcePreferred ?? false) != (rhs.sourcePreferred ?? false) {
            return lhs.sourcePreferred ?? false
        }
        let lFormat = formatRank(resolvedFormat(for: lhs))
        let rFormat = formatRank(resolvedFormat(for: rhs))
        if lFormat != rFormat { return lFormat < rFormat }
        let lDepth = lhs.bitDepth ?? 0
        let rDepth = rhs.bitDepth ?? 0
        if lDepth != rDepth { return lDepth > rDepth }
        let lRate = lhs.sampleRate ?? 0
        let rRate = rhs.sampleRate ?? 0
        if lRate != rRate { return lRate > rRate }
        if (lhs.bitrateKbps ?? 0) != (rhs.bitrateKbps ?? 0) {
            return (lhs.bitrateKbps ?? 0) > (rhs.bitrateKbps ?? 0)
        }
        let lPlayable = isPlayable(lhs)
        let rPlayable = isPlayable(rhs)
        if lPlayable != rPlayable { return lPlayable }
        return lhs.id < rhs.id
    }

    /// 在版本组里选默认源；没有音频源可播放时仍返回一个代表，方便显示占位。
    static func preferred(from tracks: [MusicTrack]) -> MusicTrack? {
        guard !tracks.isEmpty else { return nil }
        let playable = tracks.filter(isPlayable)
        let pool = playable.isEmpty ? tracks : playable
        return pool.sorted { lhs, rhs in
            if isBetter(lhs, rhs) { return true }
            if isBetter(rhs, lhs) { return false }
            return lhs.id < rhs.id
        }.first
    }

    /// 曲库列表合并：保留每组第一次出现的位置；组内用默认源替换代表。
    static func collapse(_ tracks: [MusicTrack]) -> [MusicTrack] {
        var result: [MusicTrack] = []
        var indexByKey: [String: Int] = [:]
        for track in tracks {
            guard let key = groupKey(for: track) else {
                result.append(track)
                continue
            }
            if let index = indexByKey[key] {
                if isBetter(track, result[index]) {
                    result[index] = track
                }
            } else {
                indexByKey[key] = result.count
                result.append(track)
            }
        }
        return result
    }

    static func playableVersions(_ tracks: [MusicTrack]) -> [MusicTrack] {
        tracks.filter(isPlayable).sorted { lhs, rhs in
            if isBetter(lhs, rhs) { return true }
            if isBetter(rhs, lhs) { return false }
            return lhs.id < rhs.id
        }
    }

    static func displayLabel(for track: MusicTrack) -> String {
        var parts: [String] = []
        if let format = resolvedFormat(for: track) {
            parts.append(format.uppercased())
        } else {
            parts.append("未知格式")
        }
        if let depth = track.bitDepth, let rate = track.sampleRate {
            parts.append("\(depth)bit/\(rate / 1000)kHz")
        } else if let rate = track.sampleRate {
            parts.append("\(rate / 1000)kHz")
        }
        if let fileSize = track.fileSize, fileSize > 0 {
            parts.append(String(format: "%.1f MB", Double(fileSize) / 1_048_576.0))
        }
        if let bitrate = track.bitrateKbps, bitrate > 0 {
            parts.append("\(bitrate)kbps")
        }
        return parts.joined(separator: " · ")
    }
}
