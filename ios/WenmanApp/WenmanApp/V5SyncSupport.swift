import Foundation
import Security
import os

private let v5SyncLogger = Logger(subsystem: "com.wenman.engineprobe", category: "v5-sync")

/// v5.1 设备签名私钥 seed 的 Keychain 存储。
///
/// 规范要求：每台设备独立生成 32 字节 Ed25519 seed，私钥只进 iOS Keychain，
/// 不进文件/日志/备份导出。Swift 负责生成/读取 seed，再通过 `v5_set_auth_key`
/// 注入 Rust 引擎；引擎本身不把 seed 写盘。
enum V5DeviceKeyStore {
    private static let service = "com.wenman.engineprobe.v5"
    private static let account = "device-seed-v1"

    static func loadOrCreateSeed() -> String {
        if let existing = loadSeed(), !existing.isEmpty {
            return existing
        }
        let seed = generateSeed()
        saveSeed(seed)
        return seed
    }

    private static func loadSeed() -> String? {
        let query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: account,
            kSecReturnData as String: true,
            kSecMatchLimit as String: kSecMatchLimitOne,
        ]
        var item: CFTypeRef?
        let status = SecItemCopyMatching(query as CFDictionary, &item)
        guard status == errSecSuccess, let data = item as? Data else { return nil }
        return String(data: data, encoding: .utf8)
    }

    private static func saveSeed(_ seed: String) {
        let data = Data(seed.utf8)
        let query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: account,
        ]
        let attributes: [String: Any] = [kSecValueData as String: data]
        let status = SecItemUpdate(query as CFDictionary, attributes as CFDictionary)
        if status == errSecItemNotFound {
            var add = query
            add[kSecValueData as String] = data
            add[kSecAttrAccessible as String] = kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly
            let added = SecItemAdd(add as CFDictionary, nil)
            if added != errSecSuccess {
                v5SyncLogger.error("v5 keychain add status=\(added)")
            }
        } else if status != errSecSuccess {
            v5SyncLogger.error("v5 keychain update status=\(status)")
        }
    }

    private static func generateSeed() -> String {
        var bytes = [UInt8](repeating: 0, count: 32)
        let status = SecRandomCopyBytes(kSecRandomDefault, bytes.count, &bytes)
        if status != errSecSuccess {
            for index in bytes.indices {
                bytes[index] = UInt8.random(in: 0...255)
            }
        }
        return base64URL(Data(bytes))
    }

    private static func base64URL(_ data: Data) -> String {
        data.base64EncodedString()
            .replacingOccurrences(of: "+", with: "-")
            .replacingOccurrences(of: "/", with: "_")
            .replacingOccurrences(of: "=", with: "")
    }
}

/// 引擎数据目录与本地媒体文件的统一路径解析。
///
/// v5.1 音频/书库封面都是 `audio_works.cover_path` / `works.cover_path`
/// 指向的本地**原图**文件（相对 `Application Support/WenmanEngine`）。
/// Swift 只读这一份本地文件，按显示尺寸缩放。
enum WenmanDataPaths {
    static let engineDirectory: URL = {
        let fileManager = FileManager.default
        let base = fileManager.urls(for: .applicationSupportDirectory, in: .userDomainMask).first
            ?? fileManager.temporaryDirectory
        let directory = base.appendingPathComponent("WenmanEngine", isDirectory: true)
        try? fileManager.createDirectory(at: directory, withIntermediateDirectories: true)
        return directory
    }()

    static func localURL(_ stored: String?) -> URL? {
        guard let raw = stored?.trimmingCharacters(in: .whitespacesAndNewlines), !raw.isEmpty
        else { return nil }
        if raw.hasPrefix("/") {
            return URL(fileURLWithPath: raw)
        }
        return engineDirectory.appendingPathComponent(raw)
    }
}

struct V5AuthKeyResponse: Decodable {
    let configured: Bool
    let publicKey: String?
}

struct V5TickResult: Decodable {
    let noticesIngested: Int?
    let outboxSent: Int?
    let tasksCreated: Int?
    let tasksApplied: Int?
    let noticesCleaned: Int?
}

struct V5AudioImportResult: Decodable {
    let audioWorkId: Int?
    let audioAssetId: Int?
    let uid: String?
    let albumUid: String?
    let coverPath: String?
    let title: String?
    let album: String?
    let note: String?
}

struct V5DeleteResult: Decodable {
    let deleted: Bool?
    let workDeleted: Bool?
}

struct V5VideoProgressResult: Decodable {
    let saved: Bool?
    let positionMs: Int64?
}

struct V5VideoPlayStartedResult: Decodable {
    let saved: Bool?
    let viewsTotal: Int?
}

struct V5VideoSetFlagsResult: Decodable {
    let saved: Bool?
    let pinned: Bool?
    let hidden: Bool?
}

extension Notification.Name {
    /// 本地曲目登记/删除后通知界面重新从 v5.1 业务库刷新音频列表。
    static let v5LocalAudioChanged = Notification.Name("wenman.v5.localAudioChanged")
    /// v5_tick 落库后通知小说书架重新拉取 v5.1 AI 投影，避免书架
    /// 停在同步前/同步中的旧目录和旧合成消息号上。
    static let v5LocalAiChanged = Notification.Name("wenman.v5.localAiChanged")
}

struct V5SyncStatus: Decodable {
    struct Summary: Decodable {
        let pending: Int?
        let running: Int?
        let retrying: Int?
        let failed: Int?
        let conflict: Int?
        let done: Int?
        let obsolete: Int?
    }

    struct Domain: Decodable, Identifiable {
        let domain: String
        let pending: Int?
        let running: Int?
        let retrying: Int?
        let failed: Int?
        let conflict: Int?
        let done: Int?
        let obsolete: Int?
        let total: Int?
        let lastError: String?

        var id: String { domain }
    }

    let initialized: Bool
    let onboarded: Bool
    let busy: Bool?
    let deviceId: String?
    let summary: Summary?
    let domains: [Domain]?
    let auth: V5AuthStatus?
    let message: String?
}

struct V5AuthStatus: Decodable {
    let signingEnabled: Bool?
    let publicKey: String?
    let requiredMinor: Int?
    let adminKey: String?
    let mediaChannel: String?
    let initialized: Bool?
    let selfDeviceId: String?
    let devices: [V5AuthDevice]?
    let error: String?
}

struct V5AuthDevice: Decodable, Identifiable {
    let deviceId: String
    let signed: Bool?
    let trusted: Bool?

    var id: String { deviceId }
}

struct V5DeviceList: Decodable {
    let initialized: Bool?
    let selfDeviceId: String?
    let signingEnabled: Bool?
    let requiredMinor: Int?
    let adminKey: String?
    let publicKey: String?
    let mediaChannel: String?
    let devices: [V5DeviceInfo]?
    let error: String?
}

struct V5DeviceInfo: Decodable, Identifiable {
    let deviceId: String
    let name: String?
    let platform: String?
    let status: String?
    let signed: Bool?
    let trusted: Bool?
    let isSelf: Bool?
    let lastSeenMs: Int64?
    let capabilities: [String]?

    var id: String { deviceId }
}

/// 只关心“调用是否成功”的 v5 action 回执（引擎返回的 data 结构各异）。
struct V5Ack: Decodable {
    let unused: Bool?
}

/// 应用内诊断日志：写到 `Documents/WenmanLogs/app.log`（文件共享开启后可在
/// 「文件」App 的 文漫 目录下看到），同时由调用方写 os_log。
/// 只记录 action/错误文本，不记录 API hash、session、seed 等凭据。
enum DiagnosticsLog {
    private static let queue = DispatchQueue(label: "com.wenman.engineprobe.diagnostics", qos: .utility)
    private static let maxBytes = 1_000_000
    private static let formatter: ISO8601DateFormatter = {
        let formatter = ISO8601DateFormatter()
        formatter.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
        return formatter
    }()

    static var directoryURL: URL {
        let documents = FileManager.default.urls(for: .documentDirectory, in: .userDomainMask).first
            ?? FileManager.default.temporaryDirectory
        return documents.appendingPathComponent("WenmanLogs", isDirectory: true)
    }

    static var fileURL: URL {
        directoryURL.appendingPathComponent("app.log")
    }

    static func append(_ message: String) {
        let line = "[\(formatter.string(from: Date()))] \(message)\n"
        queue.async {
            let fileManager = FileManager.default
            try? fileManager.createDirectory(at: directoryURL, withIntermediateDirectories: true)
            if let attributes = try? fileManager.attributesOfItem(atPath: fileURL.path),
                let size = attributes[.size] as? NSNumber,
                size.intValue > maxBytes
            {
                let old = directoryURL.appendingPathComponent("app.old.log")
                try? fileManager.removeItem(at: old)
                try? fileManager.moveItem(at: fileURL, to: old)
            }
            if fileManager.fileExists(atPath: fileURL.path) {
                if let handle = try? FileHandle(forWritingTo: fileURL) {
                    _ = try? handle.seekToEnd()
                    try? handle.write(contentsOf: Data(line.utf8))
                    try? handle.close()
                }
            } else {
                try? line.write(to: fileURL, atomically: true, encoding: .utf8)
            }
        }
    }

    static func tail(_ maxLines: Int = 300) -> String {
        queue.sync {
            guard let text = try? String(contentsOf: fileURL, encoding: .utf8) else {
                return ""
            }
            let lines = text.split(separator: "\n", omittingEmptySubsequences: true)
            return lines.suffix(maxLines).joined(separator: "\n")
        }
    }

    static func clear() {
        queue.sync {
            try? FileManager.default.removeItem(at: fileURL)
        }
    }
}
