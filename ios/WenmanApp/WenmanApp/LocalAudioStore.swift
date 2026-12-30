import AVFoundation
import Combine
import Foundation
import UIKit
import UniformTypeIdentifiers

@MainActor
final class LocalAudioStore: ObservableObject {
    static let shared = LocalAudioStore()

    @Published private(set) var records: [LocalAudioRecord] = []
    @Published private(set) var isImporting = false
    @Published private(set) var progressText: String?
    @Published var errorText: String?

    private var loaded = false
    private var registrationRunning = false
    private let fileManager = FileManager.default

    let rootURL: URL
    private var indexURL: URL { rootURL.appendingPathComponent("index.json") }

    nonisolated static let supportedExtensions: Set<String> = [
        "mp3", "m4a", "aac", "flac", "wav", "aiff", "aif", "ogg", "opus",
    ]

    private init() {
        let support = fileManager.urls(
            for: .applicationSupportDirectory,
            in: .userDomainMask
        ).first ?? fileManager.temporaryDirectory
        rootURL = support.appendingPathComponent("WenmanMusic", isDirectory: true)
        createDirectories()
    }

    var tracks: [MusicTrack] {
        records.map { MusicTrack(local: $0, rootURL: rootURL) }
    }

    /// 本地曲库记录集合的轻量签名：供 MusicHomeView 的 onChange / 快照缓存判断
    /// 是否需要重建（不参与任何界面展示，也不需要遍历所有曲目字段）。
    var revisionSignature: Int {
        var hasher = Hasher()
        hasher.combine(records.count)
        for record in records {
            hasher.combine(record.id)
        }
        return hasher.finalize()
    }

    func loadIfNeeded() {
        guard !loaded else { return }
        loaded = true
        createDirectories()
        guard let data = try? Data(contentsOf: indexURL) else {
            records = []
            return
        }
        records = (try? JSONDecoder().decode([LocalAudioRecord].self, from: data)) ?? []
        if !records.isEmpty {
            MusicArtworkLoader.shared.startBackfill(tracks: tracks)
        }
        if records.contains(where: { $0.v5TrackUid == nil && $0.sourceTrackId == nil }) {
            Task { await self.registerPendingRecords() }
        }
        if records.contains(where: {
            $0.metadataScanned != true
                && ($0.artworkRelativePath == nil || $0.lyricsRelativePath == nil)
        }) {
            Task { await self.refreshMissingLocalMetadata() }
        }
    }

    private func refreshMissingLocalMetadata() async {
        let pending = records.filter {
            $0.metadataScanned != true
                && ($0.artworkRelativePath == nil || $0.lyricsRelativePath == nil)
        }
        for snapshot in pending {
            let audioURL = rootURL.appendingPathComponent(snapshot.relativePath)
            guard fileManager.fileExists(atPath: audioURL.path) else {
                if let index = records.firstIndex(where: { $0.id == snapshot.id }) {
                    records[index].metadataScanned = true
                }
                continue
            }
            let metadata = await LocalAudioImporter.readArtworkAndLyrics(for: audioURL)
            guard let index = records.firstIndex(where: { $0.id == snapshot.id }) else {
                continue
            }
            var record = records[index]
            let idPart = String(record.id.dropFirst(6))
            if record.artworkRelativePath == nil,
                let artworkData = metadata.artwork,
                UIImage(data: artworkData) != nil
            {
                let rel = "Artwork/\(idPart).img"
                if (try? artworkData.write(
                    to: rootURL.appendingPathComponent(rel),
                    options: .atomic
                )) != nil {
                    record.artworkRelativePath = rel
                    await MusicArtworkLoader.shared.prepareAllVariants(
                        coverThumb: nil,
                        localURL: rootURL.appendingPathComponent(rel)
                    )
                }
            }
            if record.lyricsRelativePath == nil,
                let lyrics = metadata.lyrics?.trimmingCharacters(
                    in: .whitespacesAndNewlines
                ),
                !lyrics.isEmpty
            {
                let rel = "Lyrics/\(idPart).lrc"
                let lyricsURL = rootURL.appendingPathComponent(rel)
                try? fileManager.createDirectory(
                    at: lyricsURL.deletingLastPathComponent(),
                    withIntermediateDirectories: true
                )
                if (try? lyrics.write(
                    to: lyricsURL,
                    atomically: true,
                    encoding: .utf8
                )) != nil {
                    record.lyricsRelativePath = rel
                }
            }
            record.metadataScanned = true
            records[index] = record
        }
        if !pending.isEmpty {
            save()
        }
    }

    func importURLs(_ urls: [URL]) async {
        guard !urls.isEmpty else { return }
        isImporting = true
        errorText = nil
        progressText = "正在扫描音乐文件…"
        let root = rootURL
        let result = await Task.detached(priority: .userInitiated) {
            await LocalAudioImporter.importURLs(urls, rootURL: root)
        }.value
        records.append(contentsOf: result.records)
        if !result.records.isEmpty {
            save()
            await registerPendingRecords()
        }
        if !result.errors.isEmpty {
            errorText = result.errors.prefix(3).joined(separator: "\n")
        }
        progressText = nil
        isImporting = false
    }

    func remove(_ track: MusicTrack) {
        guard let record = records.first(where: { $0.id == track.id }) else {
            return
        }
        if let v5Uid = record.v5TrackUid {
            Task { @MainActor in
                _ = await TelegramEngineClient.call(
                    ["action": "v5_audio_delete_local", "track_id": v5Uid],
                    as: V5DeleteResult.self
                )
                NotificationCenter.default.post(name: .v5LocalAudioChanged, object: nil)
            }
        }
        let fileURL = rootURL.appendingPathComponent(record.relativePath)
        if let artwork = record.artworkRelativePath {
            MusicArtworkLoader.shared.invalidate(
                localURL: rootURL.appendingPathComponent(artwork)
            )
        }
        if let v5Cover = record.v5CoverPath {
            MusicArtworkLoader.shared.invalidate(
                localURL: WenmanDataPaths.localURL(v5Cover) ?? rootURL.appendingPathComponent(v5Cover)
            )
        }
        try? fileManager.removeItem(at: fileURL)
        if let artwork = record.artworkRelativePath {
            try? fileManager.removeItem(at: rootURL.appendingPathComponent(artwork))
        }
        if let lyrics = record.lyricsRelativePath {
            try? fileManager.removeItem(at: rootURL.appendingPathComponent(lyrics))
        }
        records.removeAll { $0.id == record.id }
        save()
    }

    /// 把本机导入的音频登记进 v5.1 业务库（audio_works/audio_assets）：
    /// 之后由 `sync_v5_audio::bridge_audio` 上传曲目与封面原图资源。
    /// 下载的远端副本（sourceTrackId != nil）不是新的 v5 实体，不登记。
    func registerPendingRecords() async {
        guard !registrationRunning else { return }
        let pending = records.filter { $0.v5TrackUid == nil && $0.sourceTrackId == nil }
        guard !pending.isEmpty else { return }
        registrationRunning = true
        defer { registrationRunning = false }
        var changed = false
        for record in pending {
            let fileURL = rootURL.appendingPathComponent(record.relativePath)
            guard fileManager.fileExists(atPath: fileURL.path) else { continue }
            var request: [String: Any] = [
                "action": "v5_audio_import_local",
                "path": fileURL.path,
                "name": record.originalFileName,
                "title": record.title,
                "artist": record.artist,
                "album": record.album,
                "album_artist": record.artist,
                "content_kind": "music",
                "duration_secs": record.durationSecs,
                "folder": record.folder,
                "folder_root_name": record.folder,
            ]
            if let artworkRelativePath = record.artworkRelativePath {
                let artworkURL = rootURL.appendingPathComponent(artworkRelativePath)
                if let data = try? Data(contentsOf: artworkURL), !data.isEmpty {
                    request["artwork_base64"] = data.base64EncodedString()
                }
            }
            if let lyricsRelativePath = record.lyricsRelativePath {
                let lyricsURL = rootURL.appendingPathComponent(lyricsRelativePath)
                if let text = try? String(contentsOf: lyricsURL, encoding: .utf8),
                    !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                {
                    request["lyrics"] = text
                }
            }
            let result = await TelegramEngineClient.call(
                request,
                as: V5AudioImportResult.self
            )
            guard case .success(let value) = result,
                let uid = value.uid,
                let index = records.firstIndex(where: { $0.id == record.id })
            else {
                if case .failure(let error) = result {
                    DiagnosticsLog.append(
                        "local audio register failed file=\(record.originalFileName) error=\(error.message)"
                    )
                }
                continue
            }
            records[index].v5TrackUid = uid
            records[index].v5CoverPath = value.coverPath
            changed = true
        }
        if changed {
            save()
            NotificationCenter.default.post(name: .v5LocalAudioChanged, object: nil)
        }
    }

    func isDownloaded(_ track: MusicTrack) -> Bool {
        records.contains { $0.sourceTrackId == track.id }
    }

    @discardableResult
    func downloadRemoteTrack(_ track: MusicTrack) async -> Bool {
        guard !track.isLocal else { return false }
        if isDownloaded(track) { return true }
        guard let channelId = track.remoteChannelId, let messageId = track.remoteMessageId else {
            errorText = "这首歌暂时没有可下载的云端文件。"
            return false
        }
        guard !isImporting else { return false }
        isImporting = true
        errorText = nil
        progressText = "正在下载《\(track.title)》…"
        defer {
            isImporting = false
            progressText = nil
        }
        let id = "local-" + UUID().uuidString
        let idPart = String(id.dropFirst(6))
        let originalExtension = (track.fileName as NSString).pathExtension.lowercased()
        let ext = originalExtension.isEmpty ? "audio" : originalExtension
        let relativePath = "Library/\(idPart).\(ext)"
        let destination = rootURL.appendingPathComponent(relativePath)
        let backgroundTask = UIApplication.shared.beginBackgroundTask(
            withName: "WenmanAudioDownload"
        ) {}
        defer {
            if backgroundTask != .invalid {
                UIApplication.shared.endBackgroundTask(backgroundTask)
            }
        }
        let request: [String: Any] = [
            "action": "audio_download_track",
            "channel_id": channelId,
            "message_id": messageId,
            "file_name": track.fileName,
            "destination": destination.path,
        ]
        let result = await TelegramEngineClient.call(
            request,
            as: OnboardingAudioDownloadResult.self
        )
        switch result {
        case .failure(let error):
            errorText = error.message
            try? fileManager.removeItem(at: destination)
            return false
        case .success:
            break
        }
        guard fileManager.fileExists(atPath: destination.path) else {
            errorText = "下载完成但没有找到音频文件。"
            return false
        }
        var artworkRelativePath: String?
        // v5.1 专辑封面是本地原图（cover_path → localArtworkURL），DTO 不带 coverThumb；
        // 先拷本地原图，旧 cover_thumb 只在没有原图时兜底。
        if let artworkURL = track.localArtworkURL,
            let data = try? Data(contentsOf: artworkURL), !data.isEmpty,
            UIImage(data: data) != nil
        {
            let rel = "Artwork/\(idPart).img"
            if (try? data.write(to: rootURL.appendingPathComponent(rel), options: .atomic)) != nil
            {
                artworkRelativePath = rel
            }
        }
        if artworkRelativePath == nil, let coverThumb = track.coverThumb,
            let comma = coverThumb.firstIndex(of: ",")
        {
            let base64 = String(coverThumb[coverThumb.index(after: comma)...])
            if let data = Data(base64Encoded: base64, options: .ignoreUnknownCharacters),
                UIImage(data: data) != nil
            {
                let rel = "Artwork/\(idPart).img"
                if (try? data.write(to: rootURL.appendingPathComponent(rel), options: .atomic)) != nil
                {
                    artworkRelativePath = rel
                }
            }
        }
        let lyricsRelativePath = await downloadLyricsIfAvailable(
            for: track,
            idPart: idPart
        )
        let record = LocalAudioRecord(
            id: id,
            title: track.title,
            artist: track.displayArtist,
            album: track.displayAlbum,
            durationSecs: track.durationSecs,
            relativePath: relativePath,
            folder: "下载",
            originalFileName: track.fileName,
            artworkRelativePath: artworkRelativePath,
            addedAt: Date().timeIntervalSince1970,
            sourceTrackId: track.id,
            lyricsRelativePath: lyricsRelativePath,
            metadataScanned: true
        )
        records.append(record)
        save()
        if let artworkRelativePath {
            await MusicArtworkLoader.shared.prepareAllVariants(
                coverThumb: nil,
                localURL: rootURL.appendingPathComponent(artworkRelativePath)
            )
        } else if let coverThumb = track.coverThumb, !coverThumb.isEmpty {
            await MusicArtworkLoader.shared.prepareAllVariants(
                coverThumb: coverThumb,
                localURL: nil
            )
        }
        return true
    }

    private func createDirectories() {
        try? fileManager.createDirectory(
            at: rootURL.appendingPathComponent("Library", isDirectory: true),
            withIntermediateDirectories: true
        )
        try? fileManager.createDirectory(
            at: rootURL.appendingPathComponent("Artwork", isDirectory: true),
            withIntermediateDirectories: true
        )
        try? fileManager.createDirectory(
            at: rootURL.appendingPathComponent("Lyrics", isDirectory: true),
            withIntermediateDirectories: true
        )
    }

    private func downloadLyricsIfAvailable(
        for track: MusicTrack,
        idPart: String
    ) async -> String? {
        guard let albumId = track.albumId, let trackIndex = track.trackIndex else {
            return nil
        }
        let trackId = track.uid ?? track.id
        let result = await TelegramEngineClient.call(
            [
                "action": "v5_audio_lyrics",
                "track_id": trackId,
                "album_id": albumId,
                "track_index": trackIndex,
            ],
            as: OnboardingAudioLyrics.self
        )
        guard case .success(let value) = result,
            let lyrics = value.lyrics?.trimmingCharacters(in: .whitespacesAndNewlines),
            !lyrics.isEmpty
        else { return nil }
        let relative = "Lyrics/\(idPart).lrc"
        let url = rootURL.appendingPathComponent(relative)
        do {
            try lyrics.write(to: url, atomically: true, encoding: .utf8)
            return relative
        } catch {
            return nil
        }
    }

    private func save() {
        createDirectories()
        guard let data = try? JSONEncoder().encode(records) else { return }
        try? data.write(to: indexURL, options: .atomic)
    }
}

private enum LocalAudioImporter {
    struct Result {
        var records: [LocalAudioRecord]
        var errors: [String]
    }

    static func importURLs(_ urls: [URL], rootURL: URL) async -> Result {
        var records: [LocalAudioRecord] = []
        var errors: [String] = []
        for url in urls {
            let scoped = url.startAccessingSecurityScopedResource()
            defer {
                if scoped { url.stopAccessingSecurityScopedResource() }
            }
            let values = try? url.resourceValues(forKeys: [.isDirectoryKey])
            if values?.isDirectory == true {
                let folderName = url.lastPathComponent.isEmpty ? "本地音乐" : url.lastPathComponent
                let files = collectAudioFiles(in: url)
                for file in files {
                    do {
                        if let record = try await importOne(
                            file,
                            container: url,
                            folderName: folderName,
                            rootURL: rootURL
                        ) {
                            records.append(record)
                        }
                    } catch {
                        errors.append("\(file.lastPathComponent)：\(error.localizedDescription)")
                    }
                }
            } else if isAudioFile(url) {
                let folderName = url.deletingLastPathComponent().lastPathComponent
                do {
                    if let record = try await importOne(
                        url,
                        container: nil,
                        folderName: folderName.isEmpty ? "本地音乐" : folderName,
                        rootURL: rootURL
                    ) {
                        records.append(record)
                    }
                } catch {
                    errors.append("\(url.lastPathComponent)：\(error.localizedDescription)")
                }
            }
        }
        return Result(records: records, errors: errors)
    }

    private static func collectAudioFiles(in folder: URL) -> [URL] {
        var files: [URL] = []
        let keys: [URLResourceKey] = [.isRegularFileKey, .isDirectoryKey, .isHiddenKey]
        guard let enumerator = FileManager.default.enumerator(
            at: folder,
            includingPropertiesForKeys: keys,
            options: [.skipsHiddenFiles],
            errorHandler: nil
        ) else { return files }
        for case let fileURL as URL in enumerator {
            if isAudioFile(fileURL) {
                files.append(fileURL)
            }
        }
        return files
    }

    private static func isAudioFile(_ url: URL) -> Bool {
        let values = try? url.resourceValues(forKeys: [.isRegularFileKey])
        guard values?.isRegularFile == true else { return false }
        return LocalAudioStore.supportedExtensions.contains(
            url.pathExtension.lowercased()
        )
    }

    private static func importOne(
        _ sourceURL: URL,
        container: URL?,
        folderName: String,
        rootURL: URL
    ) async throws -> LocalAudioRecord? {
        let id = "local-" + UUID().uuidString
        let idPart = String(id.dropFirst(6))
        let ext = sourceURL.pathExtension.lowercased()
        let relativePath = "Library/\(idPart).\(ext)"
        let destinationURL = rootURL.appendingPathComponent(relativePath)
        try FileManager.default.copyItem(at: sourceURL, to: destinationURL)

        let fallbackTitle = sourceURL.deletingPathExtension().lastPathComponent
        let metadata = await readMetadata(
            destinationURL,
            fallbackTitle: fallbackTitle,
            fallbackAlbum: folderName
        )
        var artworkData = metadata.artworkData
        if let data = artworkData, UIImage(data: data) == nil {
            artworkData = nil
        }
        if artworkData == nil {
            artworkData = sidecarCoverData(for: sourceURL)
        }
        var artworkRelativePath: String?
        if let artworkData, UIImage(data: artworkData) != nil {
            let rel = "Artwork/\(idPart).img"
            let artworkURL = rootURL.appendingPathComponent(rel)
            if (try? artworkData.write(to: artworkURL, options: .atomic)) != nil {
                artworkRelativePath = rel
                await MusicArtworkLoader.shared.prepareAllVariants(
                    coverThumb: nil,
                    localURL: artworkURL
                )
            }
        }
        var folder = folderName
        if let container, !container.path.isEmpty {
            let relative = sourceURL.path
                .replacingOccurrences(of: container.path + "/", with: "")
            if let slash = relative.firstIndex(of: "/") {
                let sub = String(relative[..<slash])
                if !sub.isEmpty { folder = folderName }
            }
        }
        var lyricsRelativePath: String?
        if let sidecar = lyricsSidecarURL(for: sourceURL) {
            let rel = "Lyrics/\(idPart).lrc"
            let lyricsURL = rootURL.appendingPathComponent(rel)
            try? FileManager.default.createDirectory(
                at: lyricsURL.deletingLastPathComponent(),
                withIntermediateDirectories: true
            )
            if (try? FileManager.default.copyItem(at: sidecar, to: lyricsURL)) != nil {
                lyricsRelativePath = rel
            }
        }
        if lyricsRelativePath == nil,
            let embeddedLyrics = metadata.lyrics?.trimmingCharacters(
                in: .whitespacesAndNewlines
            ),
            !embeddedLyrics.isEmpty
        {
            let rel = "Lyrics/\(idPart).lrc"
            let lyricsURL = rootURL.appendingPathComponent(rel)
            try? FileManager.default.createDirectory(
                at: lyricsURL.deletingLastPathComponent(),
                withIntermediateDirectories: true
            )
            if (try? embeddedLyrics.write(to: lyricsURL, atomically: true, encoding: .utf8)) != nil {
                lyricsRelativePath = rel
            }
        }
        return LocalAudioRecord(
            id: id,
            title: metadata.title,
            artist: metadata.artist,
            album: metadata.album,
            durationSecs: metadata.duration,
            relativePath: relativePath,
            folder: folder,
            originalFileName: sourceURL.lastPathComponent,
            artworkRelativePath: artworkRelativePath,
            addedAt: Date().timeIntervalSince1970,
            sourceTrackId: nil,
            lyricsRelativePath: lyricsRelativePath,
            metadataScanned: true
        )
    }

    private static func lyricsSidecarURL(for audioURL: URL) -> URL? {
        let base = audioURL.deletingPathExtension()
        for ext in ["lrc", "LRC", "Lrc"] {
            let candidate = base.appendingPathExtension(ext)
            if FileManager.default.fileExists(atPath: candidate.path) {
                return candidate
            }
        }
        return nil
    }

    private static func sidecarCoverData(for audioURL: URL) -> Data? {
        let directory = audioURL.deletingLastPathComponent()
        let stem = audioURL.deletingPathExtension().lastPathComponent
        let names = ["cover", "Cover", "folder", "Folder", "front", "Front", "album", "Album", stem]
        let extensions = ["jpg", "jpeg", "png", "webp", "JPG", "JPEG", "PNG", "WEBP"]
        for name in names where !name.isEmpty {
            for ext in extensions {
                let candidate = directory.appendingPathComponent("\(name).\(ext)")
                if FileManager.default.fileExists(atPath: candidate.path),
                    let data = try? Data(contentsOf: candidate)
                {
                    return data
                }
            }
        }
        return nil
    }

    private struct Metadata {
        var title: String
        var artist: String
        var album: String
        var duration: Double
        var artworkData: Data?
        var lyrics: String?
    }

    private static func readMetadata(
        _ url: URL,
        fallbackTitle: String,
        fallbackAlbum: String
    ) async -> Metadata {
        var result = Metadata(
            title: fallbackTitle,
            artist: "本地音乐",
            album: fallbackAlbum,
            duration: 0,
            artworkData: nil,
            lyrics: nil
        )
        let asset = AVURLAsset(url: url)
        if let duration = try? await asset.load(.duration) {
            let seconds = duration.seconds
            if seconds.isFinite, seconds > 0 {
                result.duration = seconds
            }
        }
        guard let items = try? await asset.load(.commonMetadata) else {
            return result
        }
        for item in items {
            guard let key = item.commonKey?.rawValue.lowercased() else { continue }
            switch key {
            case "title":
                if let value = try? await item.load(.stringValue),
                    !value.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                {
                    result.title = value
                }
            case "artist":
                if let value = try? await item.load(.stringValue),
                    !value.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                {
                    result.artist = value
                }
            case "albumname":
                if let value = try? await item.load(.stringValue),
                    !value.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                {
                    result.album = value
                }
            case "artwork":
                if let data = try? await item.load(.dataValue) {
                    result.artworkData = data
                }
            default:
                break
            }
        }
        if result.artworkData == nil || result.lyrics == nil {
            if let allItems = try? await asset.load(.metadata) {
                for item in allItems {
                    let identifier = (item.identifier?.rawValue ?? "").lowercased()
                    let commonKey = item.commonKey?.rawValue.lowercased() ?? ""
                    if result.artworkData == nil,
                        commonKey == "artwork"
                            || identifier.contains("artwork")
                            || identifier.contains("picture")
                            || identifier.contains("apic")
                            || identifier.contains("covr")
                    {
                        if let data = try? await item.load(.dataValue) {
                            result.artworkData = data
                        }
                    } else if result.lyrics == nil,
                        identifier.contains("lyric")
                            || identifier.contains("uslt")
                            || identifier.contains("sylt")
                            || identifier.contains("lyr")
                    {
                        if let value = try? await item.load(.stringValue),
                            !value.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                        {
                            result.lyrics = value
                        }
                    }
                }
            }
        }
        return result
    }

    static func readArtworkAndLyrics(
        for url: URL
    ) async -> (artwork: Data?, lyrics: String?) {
        let metadata = await readMetadata(
            url,
            fallbackTitle: url.deletingPathExtension().lastPathComponent,
            fallbackAlbum: "本地音乐"
        )
        return (metadata.artworkData, metadata.lyrics)
    }
}
