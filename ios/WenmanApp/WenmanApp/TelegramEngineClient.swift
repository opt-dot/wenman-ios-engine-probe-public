import Foundation
import Security
import os

private let telegramLogger = Logger(subsystem: "com.wenman.engineprobe", category: "telegram")
private let engineCallLogger = Logger(subsystem: "com.wenman.engineprobe", category: "engine-call")

struct TelegramProbeSettings: Codable, Equatable {
    var apiId: String
    var apiHash: String
    var proxyUrl: String
}

/// API ID / Hash / 代理只保存到 iOS Keychain，不写进源码、UserDefaults 或日志。
enum TelegramSettingsStore {
    private static let service = "com.wenman.engineprobe.telegram"
    private static let account = "settings-v1"

    private static var baseQuery: [String: Any] {
        [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: account,
        ]
    }

    static func load() -> TelegramProbeSettings? {
        var query = baseQuery
        query[kSecReturnData as String] = true
        query[kSecMatchLimit as String] = kSecMatchLimitOne
        var item: CFTypeRef?
        let status = SecItemCopyMatching(query as CFDictionary, &item)
        guard status == errSecSuccess, let data = item as? Data else {
            return nil
        }
        return try? JSONDecoder().decode(TelegramProbeSettings.self, from: data)
    }

    static func save(_ settings: TelegramProbeSettings) {
        guard let data = try? JSONEncoder().encode(settings) else { return }
        var query = baseQuery
        let attributes: [String: Any] = [kSecValueData as String: data]
        let status = SecItemUpdate(query as CFDictionary, attributes as CFDictionary)
        if status == errSecItemNotFound {
            query[kSecValueData as String] = data
            query[kSecAttrAccessible as String] = kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly
            let added = SecItemAdd(query as CFDictionary, nil)
            if added != errSecSuccess {
                telegramLogger.error("keychain add status=\(added)")
            }
        } else if status != errSecSuccess {
            telegramLogger.error("keychain update status=\(status)")
        }
    }
}

struct TelegramEngineEnvelope<T: Decodable>: Decodable {
    let ok: Bool
    let data: T?
    let error: String?
}

struct TelegramEngineError: Error, ExpressibleByStringLiteral {
    let message: String

    init(_ message: String) {
        self.message = message
    }

    init(stringLiteral value: String) {
        self.message = value
    }
}

struct TelegramLoginState: Decodable {
    let stage: String
    let message: String
    let qrUrl: String?
    let expiresAt: UInt64?
    let passwordHint: String?
    let userName: String?
    let userId: Int64?
    let userUsername: String?
}

struct TelegramChannelCheck: Decodable, Identifiable {
    let input: String
    let kind: String
    let resolved: Bool
    let joined: Bool
    let accessible: Bool
    let title: String?
    let channelId: Int64?
    let username: String?
    let link: String?
    let message: String

    var id: String {
        [input, kind, title ?? "", channelId.map(String.init) ?? ""].joined(separator: "|")
    }
}

struct TelegramManagedChannel: Decodable, Identifiable {
    let key: String
    let title: String
    let found: Bool
    let channelId: Int64?
    let username: String?
    let link: String?
    let message: String

    var id: String { key }
}

/// C ABI 的 JSON 命令封装。真正的阻塞网络调用放到后台任务，SwiftUI 主线程只负责
/// 编码/解析和更新状态。
enum TelegramEngineClient {
    private static let decoder: JSONDecoder = {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        return decoder
    }()

    static func call<T: Decodable>(
        _ request: [String: Any],
        as type: T.Type
    ) async -> Result<T, TelegramEngineError> {
        let actionName = request["action"] as? String ?? "unknown"
        func logFailure(_ message: String) {
            DiagnosticsLog.append("engine action=\(actionName) error=\(message)")
            engineCallLogger.error("action=\(actionName, privacy: .public) error=\(message, privacy: .public)")
        }
        let requestData: Data
        do {
            requestData = try JSONSerialization.data(withJSONObject: request)
        } catch {
            let message = "编码引擎请求失败：\(error)"
            logFailure(message)
            return .failure(TelegramEngineError(message))
        }
        guard let requestString = String(data: requestData, encoding: .utf8) else {
            logFailure("引擎请求不是有效 UTF-8。")
            return .failure(TelegramEngineError("引擎请求不是有效 UTF-8。"))
        }

        let rawResponse = await Task.detached(priority: .userInitiated) { () -> String? in
            requestString.withCString { pointer -> String? in
                guard let response = wenman_telegram_invoke(pointer) else {
                    return nil
                }
                defer { wenman_engine_string_free(response) }
                return String(cString: response)
            }
        }.value

        guard let rawResponse else {
            logFailure("Rust FFI 返回空指针。")
            return .failure(TelegramEngineError("Rust FFI 返回空指针。"))
        }
        guard let responseData = rawResponse.data(using: .utf8) else {
            logFailure("Rust 返回的响应不是有效 UTF-8。")
            return .failure(TelegramEngineError("Rust 返回的响应不是有效 UTF-8。"))
        }
        do {
            let envelope = try decoder.decode(TelegramEngineEnvelope<T>.self, from: responseData)
            if envelope.ok, let data = envelope.data {
                return .success(data)
            }
            let message = envelope.error ?? "未知引擎错误"
            logFailure(message)
            return .failure(TelegramEngineError(message))
        } catch {
            let message = "解析引擎响应失败：\(error)"
            logFailure(message)
            return .failure(TelegramEngineError(message))
        }
    }
}
