import Foundation
import UIKit

enum AudioRepeatMode: String, Codable {
    case off
    case all
    case one
}

struct MusicTrack: Identifiable, Equatable, Codable {
    let uid: String?
    let songKey: String?
    let sourcePreferred: Bool?
    let format: String?
    let sampleRate: Int?
    let bitDepth: Int?
    let channels: Int?
    let bitrateKbps: Int?
    let fileSize: UInt64?
    let id: String
    let title: String
    let artist: String
    let album: String
    let albumId: String?
    let albumArtist: String
    let trackIndex: Int?
    let trackNo: Int?
    let discNo: Int?
    let durationSecs: Double
    let remoteChannelId: Int64?
    let remoteMessageId: Int64?
    let fileName: String
    let coverThumb: String?
    let ambientColor: String?
    let year: Int?
    let genre: String?
    let contentKind: String
    let localURL: URL?
    let folder: String?
    let localArtworkURL: URL?
    let localLyricsURL: URL?
    let v5TrackUid: String?
    /// 下载副本对应的远端曲目 id（`sourceTrackId != nil` 表示这是下载副本，不是新导入的本地歌）。
    let sourceTrackId: String?

    var isLocal: Bool { localURL != nil }

    var displayArtist: String {
        let primary = artist.trimmingCharacters(in: .whitespacesAndNewlines)
        if !primary.isEmpty { return primary }
        let albumArtistValue = albumArtist.trimmingCharacters(in: .whitespacesAndNewlines)
        return albumArtistValue.isEmpty ? "未知艺术家" : albumArtistValue
    }

    var displayAlbum: String {
        let value = album.trimmingCharacters(in: .whitespacesAndNewlines)
        return value.isEmpty ? "未知专辑" : value
    }

    var displayAlbumArtist: String {
        let value = albumArtist.trimmingCharacters(in: .whitespacesAndNewlines)
        return value.isEmpty ? "未知艺术家" : value
    }

    var displayFolder: String {
        let value = folder?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        return value.isEmpty ? "本地音乐" : value
    }
}

extension MusicTrack {
    init(
        remote track: OnboardingAudioTrack,
        albumCover: String? = nil,
        albumDetail: OnboardingAudioAlbumDetail? = nil,
        albumCoverPath: String? = nil
    ) {
        let resolvedAlbum = track.albumTitle ?? albumDetail?.title ?? "未知专辑"
        let resolvedContentKind =
            track.contentKind ?? albumDetail?.contentKind ?? "music"
        let resolvedAlbumArtist =
            track.albumArtist ?? albumDetail?.albumArtist ?? ""
        let resolvedArtist = track.artist ?? ""
        let localAudioURL: URL? = {
            guard let url = WenmanDataPaths.localURL(track.localPath) else { return nil }
            return FileManager.default.fileExists(atPath: url.path) ? url : nil
        }()
        self.init(
            uid: track.uid,
            songKey: track.songKey,
            sourcePreferred: track.sourcePreferred,
            format: track.format,
            sampleRate: track.sampleRate,
            bitDepth: track.bitDepth,
            channels: track.channels,
            bitrateKbps: track.bitrateKbps,
            fileSize: track.fileSize,
            id: track.trackId,
            title: track.title,
            artist: resolvedArtist,
            album: resolvedAlbum,
            albumId: track.albumId ?? albumDetail?.albumId,
            albumArtist: resolvedAlbumArtist,
            trackIndex: track.trackIndex,
            trackNo: track.trackNo,
            discNo: track.discNo,
            durationSecs: track.durationSecs,
            remoteChannelId: track.remoteChannelId,
            remoteMessageId: track.remoteMessageId,
            fileName: track.fileName,
            coverThumb: albumDetail?.coverThumb ?? albumCover,
            ambientColor: track.ambientColor ?? albumDetail?.ambientColor,
            year: track.year ?? albumDetail?.year,
            genre: track.genre ?? albumDetail?.genre,
            contentKind: resolvedContentKind,
            localURL: localAudioURL,
            folder: nil,
            localArtworkURL: WenmanDataPaths.localURL(
                albumCoverPath ?? albumDetail?.coverPath ?? track.coverPath
            ),
            localLyricsURL: nil,
            v5TrackUid: nil,
            sourceTrackId: nil
        )
    }

    init(local record: LocalAudioRecord, rootURL: URL) {
        let fileURL = rootURL.appendingPathComponent(record.relativePath)
        let artworkURL =
            WenmanDataPaths.localURL(record.v5CoverPath)
            ?? record.artworkRelativePath.map {
                rootURL.appendingPathComponent($0)
            }
        let lyricsURL = record.lyricsRelativePath.map {
            rootURL.appendingPathComponent($0)
        }
        self.init(
            uid: nil,
            songKey: nil,
            sourcePreferred: nil,
            format: fileURL.pathExtension.lowercased().isEmpty
                ? nil
                : fileURL.pathExtension.lowercased(),
            sampleRate: nil,
            bitDepth: nil,
            channels: nil,
            bitrateKbps: nil,
            fileSize: nil,
            id: record.id,
            title: record.title,
            artist: record.artist,
            album: record.album,
            albumId: nil,
            albumArtist: record.artist,
            trackIndex: nil,
            trackNo: nil,
            discNo: nil,
            durationSecs: record.durationSecs,
            remoteChannelId: nil,
            remoteMessageId: nil,
            fileName: fileURL.lastPathComponent,
            coverThumb: nil,
            ambientColor: nil,
            year: nil,
            genre: nil,
            contentKind: "local",
            localURL: fileURL,
            folder: record.folder,
            localArtworkURL: artworkURL,
            localLyricsURL: lyricsURL,
            v5TrackUid: record.v5TrackUid,
            sourceTrackId: record.sourceTrackId
        )
    }
}

struct LocalAudioRecord: Codable, Identifiable, Equatable {
    let id: String
    var title: String
    var artist: String
    var album: String
    var durationSecs: Double
    var relativePath: String
    var folder: String
    var originalFileName: String
    var artworkRelativePath: String?
    var addedAt: Double
    var sourceTrackId: String?
    var lyricsRelativePath: String?
    var metadataScanned: Bool?
    var v5TrackUid: String? = nil
    var v5CoverPath: String? = nil

    var fileExtension: String {
        let ext = (originalFileName as NSString).pathExtension.lowercased()
        return ext.isEmpty ? "audio" : ext
    }
}
