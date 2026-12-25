import Foundation

enum CheckButtonVisualState: Equatable {
    case idle
    case checking
    case success
}

enum OnboardingStage: Equatable {
    case loading
    case apiEntry
    case qr
    case twoFactor
    case splash
    case channels
}

struct OnboardingChannelInfo: Decodable, Identifiable {
    let key: String
    let title: String
    let bareId: Int64
    let username: String?
    let link: String
    let found: Bool

    var id: String { key }
}

struct OnboardingSyncSummary: Decodable {
    let found: Bool
    let works: Int
    let chapters: Int
    let generatedAt: UInt64?
    let fetchedAt: UInt64?
    let metadataMessageId: Int?
    let sha256: String?
    let message: String?
}

struct OnboardingRestoreState: Decodable {
    let loggedInHint: Bool
    let userName: String?
    let userUsername: String?
    let userId: Int64?
    let channelMode: String?
    let channels: [OnboardingChannelInfo]
    let sync: OnboardingSyncSummary?
}

struct OnboardingPrepareResult: Decodable {
    let mode: String
    let success: Bool
    let readyCount: Int
    let totalCount: Int
    let channels: [OnboardingChannelInfo]
    let missing: [String]
    let message: String
}

struct OnboardingWorkInfo: Decodable, Identifiable {
    let workId: String
    let title: String
    let author: String?
    let workType: String
    let nsfw: Bool
    let chapterCount: Int
    let volumeCount: Int
    let chapterMode: Bool
    let coverMessageId: Int?
    let coverPath: String?

    var id: String { workId }

    var typeLabel: String {
        switch workType {
        case "novel":
            return "小说"
        case "manga":
            return "漫画"
        default:
            return workType
        }
    }

    var countLabel: String {
        if chapterMode {
            return chapterCount > 0 ? "\(chapterCount) 话" : "暂无章节"
        }
        return volumeCount > 0 ? "\(volumeCount) 卷" : "暂无章节"
    }
}

struct OnboardingLibraryWorks: Decodable {
    let found: Bool
    let schema: Int
    let generatedAt: UInt64
    let works: [OnboardingWorkInfo]
    let audioAlbums: Int
    let audioTracks: Int
}

struct OnboardingCoverPath: Decodable {
    let path: String
    let cached: Bool
}

struct OnboardingWorkChapter: Decodable, Identifiable {
    let chapterNo: Double?
    let title: String?
    let volumeNo: Int?
    let channelId: Int64
    let messageId: Int
    let pageCount: Int
    let size: UInt64
    let coverMessageId: Int?

    var id: String {
        "\(volumeNo ?? 0)-\(chapterNo ?? -1)-\(messageId)"
    }
}

struct OnboardingWorkVolume: Decodable, Identifiable {
    let volumeNo: Int
    let title: String?
    let channelId: Int64
    let messageId: Int
    let pageCount: Int
    let size: UInt64
    let coverMessageId: Int?
    let coverUrl: String?

    var id: String {
        "\(volumeNo)-\(messageId)"
    }
}

struct OnboardingWorkDetail: Decodable {
    let workId: String
    let title: String
    let author: String?
    let description: String?
    let workType: String
    let nsfw: Bool
    let genres: [String]
    let year: Int?
    let chapterCount: Int
    let volumeCount: Int
    let chapterMode: Bool
    let coverMessageId: Int?
    let coverPath: String?
    let chapters: [OnboardingWorkChapter]
    let volumes: [OnboardingWorkVolume]
}

struct OnboardingAudioLibrary: Decodable {
    let found: Bool
    let albums: [OnboardingAudioAlbum]
}

struct OnboardingAudioAlbum: Decodable, Identifiable {
    let albumId: String
    let title: String
    let contentKind: String
    let albumArtist: String?
    let year: Int?
    let genre: String?
    let ambientColor: String?
    let coverThumb: String?
    let coverPath: String?
    let trackCount: Int
    let totalDurationSecs: Double

    var id: String { albumId }

    var kindLabel: String {
        switch contentKind {
        case "podcast":
            return "播客"
        case "music":
            return "音乐"
        default:
            return contentKind
        }
    }
}

struct OnboardingAudioTrack: Decodable, Identifiable {
    let uid: String?
    let songKey: String?
    let sourcePreferred: Bool?
    let format: String?
    let trackId: String
    let fileName: String
    let title: String
    let artist: String?
    let discNo: Int?
    let trackNo: Int?
    let durationSecs: Double
    let remoteChannelId: Int64?
    let remoteMessageId: Int64?
    let fileSize: UInt64
    let bitrateKbps: Int?
    let sampleRate: Int?
    let bitDepth: Int?
    let channels: Int?
    let trackIndex: Int?
    let albumId: String?
    let albumTitle: String?
    let contentKind: String?
    let albumArtist: String?
    let year: Int?
    let genre: String?
    let ambientColor: String?
    let localPath: String?
    let coverPath: String?

    var id: String { trackId }
}

struct OnboardingAudioAlbumDetail: Decodable {
    let albumId: String
    let title: String
    let contentKind: String
    let albumArtist: String?
    let year: Int?
    let genre: String?
    let ambientColor: String?
    let coverThumb: String?
    let coverPath: String?
    let trackCount: Int
    let totalDurationSecs: Double
    let tracks: [OnboardingAudioTrack]
}

struct OnboardingReaderUnitInfo: Decodable {
    let fileName: String?
    let fileSize: UInt64?
    let pageCount: Int
    let pageNames: [String]
    let source: String?
}

struct OnboardingReaderPage: Decodable {
    let path: String
    let cached: Bool
    let pageCount: Int
    let pageIndex: Int
    let source: String?
}

struct OnboardingAudioStreamInfo: Decodable {
    let url: String
    let size: UInt64
    let contentType: String?
}

struct OnboardingAudioLyrics: Decodable {
    let lyrics: String?
}

struct OnboardingAudioDownloadResult: Decodable {
    let path: String
    let size: UInt64
}

struct OnboardingAudioCacheClearResult: Decodable {
    let freedBytes: UInt64
    let keptCurrent: Bool
}

struct OnboardingAudioCoversFetchResult: Decodable {
    let applied: Bool
    let already: Bool?
    let albums: Int?
    let reason: String?
}

struct DownloadedUnit: Decodable, Identifiable {
    let id: String
    let workId: String?
    let workTitle: String
    let volumeNo: Int?
    let chapterNo: Double?
    let chapterTitle: String?
    let fileName: String
    let path: String
    let bytes: UInt64
    let pageCount: Int?
    let downloadedAt: UInt64
}

struct OnboardingStorageUsage: Decodable {
    let downloads: Int
    let downloadsBytes: UInt64
    let pageCacheBytes: UInt64
    let coversBytes: UInt64
}

struct OnboardingDeleteDownloadResult: Decodable {
    let freedBytes: UInt64
}

struct OnboardingSessionCleanupResult: Decodable {
    let pageCacheBytesRemoved: UInt64?
    let videoCacheBytesRemoved: UInt64?
    let videoCacheSkipped: Bool?
}
