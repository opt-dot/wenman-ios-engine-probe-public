import Foundation
import SwiftUI

enum FilmAxisMode: String, CaseIterable, Identifiable, Codable, Hashable {
    case auto
    case bottom
    case side

    var id: String { rawValue }

    var label: String {
        switch self {
        case .auto:
            return "自动"
        case .bottom:
            return "底部横放"
        case .side:
            return "右侧竖放"
        }
    }

    func resolvedAxis(width: CGFloat, height: CGFloat) -> ReaderFilmAxis {
        switch self {
        case .bottom:
            return .bottom
        case .side:
            return .side
        case .auto:
            return width > height ? .side : .bottom
        }
    }
}

enum ReaderFilmAxis: Equatable {
    case bottom
    case side
}

enum ReaderFitMode: Equatable {
    case width
    case page
}

struct ReadingProgress: Codable, Equatable {
    var unitId: String
    var pageIndex: Int
    var pageCount: Int
    var updatedAt: TimeInterval
}

enum MangaProgressStore {
    private static let key = "wenman.reader.progress.v1"

    static func load() -> [String: ReadingProgress] {
        guard let data = UserDefaults.standard.data(forKey: key) else {
            return [:]
        }
        return (try? JSONDecoder().decode([String: ReadingProgress].self, from: data)) ?? [:]
    }

    static func save(_ progress: [String: ReadingProgress]) {
        guard let data = try? JSONEncoder().encode(progress) else {
            return
        }
        UserDefaults.standard.set(data, forKey: key)
    }
}

struct ReaderUnit: Identifiable, Equatable {
    let id: String
    let workId: String
    let channelId: Int64
    let messageId: Int
    let volumeNo: Int?
    let chapterNo: Double?
    let title: String
    let pageCount: Int
    let localPath: String?
}

struct ReaderLaunch: Identifiable {
    let id = UUID()
    let workId: String
    let workTitle: String
    let units: [ReaderUnit]
    let startIndex: Int
    let startPage: Int
}

enum MangaFormat {
    static func bytes(_ bytes: UInt64) -> String {
        if bytes == 0 {
            return "0 MB"
        }
        if bytes < 1024 {
            return "\(bytes) B"
        }
        if bytes < 1024 * 1024 {
            return String(format: "%.0f KB", Double(bytes) / 1024)
        }
        if bytes < 1024 * 1024 * 1024 {
            return String(format: "%.1f MB", Double(bytes) / 1024 / 1024)
        }
        return String(format: "%.2f GB", Double(bytes) / 1024 / 1024 / 1024)
    }

    static func number(_ value: Double) -> String {
        if value.rounded() == value {
            return String(Int(value))
        }
        return String(format: "%.1f", value)
    }

    static func date(_ timestamp: UInt64) -> String {
        guard timestamp > 0 else { return "" }
        let date = Date(timeIntervalSince1970: TimeInterval(timestamp))
        let formatter = DateFormatter()
        formatter.dateFormat = "M-dd"
        return formatter.string(from: date)
    }
}
