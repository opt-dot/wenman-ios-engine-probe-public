import Combine
import Foundation
import os

private let telegramModelLogger = Logger(subsystem: "com.wenman.engineprobe", category: "telegram-ui")

/// Telegram 登录与频道检查的 UI 状态机。
///
/// 所有 C FFI 调用都在后台任务里执行；这里只处理请求、响应和界面状态。
/// API Hash、验证码、2FA 密码不会写入日志或持久化到本类。
@MainActor
final class TelegramProbeModel: ObservableObject {
    @Published var apiIdText = ""
    @Published var apiHashText = ""
    @Published var proxyText = ""

    @Published var stage = "idle"
    @Published var message = "填写 API ID / API Hash 后连接 Telegram。"
    @Published var qrUrl: String?
    @Published var expiresAt: UInt64?
    @Published var passwordHint: String?
    @Published var userName: String?
    @Published var userId: Int64?
    @Published var userUsername: String?

    @Published var phoneText = ""
    @Published var codeText = ""
    @Published var passwordText = ""

    @Published var linkText = ""
    @Published var managedChannels: [TelegramManagedChannel] = []
    @Published var channels: [TelegramChannelCheck] = []
    @Published var channelMessage = ""

    @Published var errorText: String?
    @Published var isBusy = false

    private var pollTask: Task<Void, Never>?
    private var didLoadSettings = false

    private let dataDirectory: String = {
        let fileManager = FileManager.default
        let base = fileManager.urls(for: .applicationSupportDirectory, in: .userDomainMask).first
            ?? fileManager.temporaryDirectory
        let directory = base.appendingPathComponent("WenmanEngine", isDirectory: true)
        try? fileManager.createDirectory(at: directory, withIntermediateDirectories: true)
        return directory.path
    }()

    var isSignedIn: Bool { stage == "signed_in" }
    var passwordRequired: Bool { stage == "password_required" }

    func loadSettings() {
        guard !didLoadSettings else { return }
        didLoadSettings = true
        guard let settings = TelegramSettingsStore.load() else { return }
        apiIdText = settings.apiId
        apiHashText = settings.apiHash
        proxyText = settings.proxyUrl
        message = "已从 Keychain 读取上次配置，请点击“保存并连接”。"
    }

    func connect() {
        guard !isBusy else { return }
        let apiIdString = apiIdText.trimmingCharacters(in: .whitespacesAndNewlines)
        guard let apiId = Int32(apiIdString), apiId > 0 else {
            errorText = "API ID 必须是 my.telegram.org 提供的正整数。"
            return
        }
        let apiHash = apiHashText.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !apiHash.isEmpty else {
            errorText = "API Hash 不能为空。"
            return
        }
        let proxyUrl = proxyText.trimmingCharacters(in: .whitespacesAndNewlines)
        let settings = TelegramProbeSettings(apiId: apiIdString, apiHash: apiHash, proxyUrl: proxyUrl)

        stopPolling()
        isBusy = true
        errorText = nil
        channelMessage = ""
        Task {
            let result = await TelegramEngineClient.call([
                "action": "configure",
                "api_id": Int(apiId),
                "api_hash": apiHash,
                "proxy_url": proxyUrl,
                "data_dir": dataDirectory,
            ], as: TelegramLoginState.self)
            self.isBusy = false
            switch result {
            case .success(let state):
                TelegramSettingsStore.save(settings)
                self.applyLoginState(state)
            case .failure(let error):
                self.errorText = error.message
            }
        }
    }

    func refreshStatus() {
        guard !isBusy else { return }
        isBusy = true
        errorText = nil
        Task {
            let result = await TelegramEngineClient.call(
                ["action": "status"],
                as: TelegramLoginState.self
            )
            self.isBusy = false
            self.applyResult(result)
        }
    }

    func startQrLogin() {
        guard !isBusy else { return }
        stopPolling()
        isBusy = true
        errorText = nil
        Task {
            let result = await TelegramEngineClient.call(
                ["action": "qr_start"],
                as: TelegramLoginState.self
            )
            self.isBusy = false
            switch result {
            case .success(let state):
                self.applyLoginState(state)
                if state.stage == "qr" {
                    self.startPolling()
                }
            case .failure(let error):
                self.errorText = error.message
            }
        }
    }

    private func startPolling() {
        stopPolling()
        pollTask = Task { [weak self] in
            while !Task.isCancelled {
                try? await Task.sleep(nanoseconds: 2_500_000_000)
                if Task.isCancelled { return }
                guard let self else { return }
                if self.stage != "qr" { return }
                let result = await TelegramEngineClient.call(
                    ["action": "qr_poll"],
                    as: TelegramLoginState.self
                )
                if Task.isCancelled { return }
                switch result {
                case .success(let state):
                    self.applyLoginState(state)
                    if state.stage != "qr" { return }
                case .failure(let error):
                    self.errorText = error.message
                    return
                }
            }
        }
    }

    func stopPolling() {
        pollTask?.cancel()
        pollTask = nil
    }

    func sendPhoneCode() {
        guard !isBusy else { return }
        let phone = phoneText.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !phone.isEmpty else {
            errorText = "请输入包含国家区号的手机号。"
            return
        }
        stopPolling()
        isBusy = true
        errorText = nil
        Task {
            let result = await TelegramEngineClient.call([
                "action": "phone_start",
                "phone": phone,
            ], as: TelegramLoginState.self)
            self.isBusy = false
            self.applyResult(result)
        }
    }

    func submitPhoneCode() {
        guard !isBusy else { return }
        let code = codeText.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !code.isEmpty else {
            errorText = "请输入验证码。"
            return
        }
        isBusy = true
        errorText = nil
        Task {
            let result = await TelegramEngineClient.call([
                "action": "phone_code",
                "code": code,
            ], as: TelegramLoginState.self)
            self.isBusy = false
            self.applyResult(result)
        }
    }

    func submitPassword() {
        guard !isBusy else { return }
        let password = passwordText
        guard !password.isEmpty else {
            errorText = "请输入二级验证密码。"
            return
        }
        isBusy = true
        errorText = nil
        Task {
            let result = await TelegramEngineClient.call([
                "action": "password_submit",
                "password": password,
            ], as: TelegramLoginState.self)
            self.passwordText = ""
            self.isBusy = false
            self.applyResult(result)
        }
    }

    func checkManagedChannels() {
        guard !isBusy else { return }
        isBusy = true
        errorText = nil
        channelMessage = "正在读取会话列表并检查文漫相关频道…"
        Task {
            let result = await TelegramEngineClient.call(
                ["action": "managed_channels"],
                as: [TelegramManagedChannel].self
            )
            self.isBusy = false
            switch result {
            case .success(let list):
                self.managedChannels = list
                let found = list.filter { $0.found }.count
                self.channelMessage = "文漫相关频道：找到 \(found)/\(list.count)。"
            case .failure(let error):
                self.channelMessage = ""
                self.errorText = error.message
            }
        }
    }

    func checkLinks() {
        guard !isBusy else { return }
        let links = linkText
            .split(whereSeparator: { $0.isNewline || $0 == "," })
            .map { String($0).trimmingCharacters(in: .whitespacesAndNewlines) }
            .filter { !$0.isEmpty }
        guard !links.isEmpty else {
            errorText = "请输入至少一个频道链接或 @username。"
            return
        }
        isBusy = true
        errorText = nil
        channels = []
        channelMessage = "正在检查频道链接…"
        Task {
            var results: [TelegramChannelCheck] = []
            var lastError: String?
            for link in links {
                let result = await TelegramEngineClient.call([
                    "action": "channel_check",
                    "link": link,
                ], as: TelegramChannelCheck.self)
                switch result {
                case .success(let channel):
                    results.append(channel)
                case .failure(let error):
                    lastError = error.message
                }
            }
            self.channels = results
            self.isBusy = false
            if let lastError {
                self.channelMessage = ""
                self.errorText = lastError
            } else {
                self.channelMessage = "频道链接检查完成：\(results.count) 个。"
            }
        }
    }

    func logout() {
        guard !isBusy else { return }
        stopPolling()
        isBusy = true
        errorText = nil
        Task {
            let result = await TelegramEngineClient.call(
                ["action": "logout"],
                as: TelegramLoginState.self
            )
            self.isBusy = false
            switch result {
            case .success(let state):
                self.managedChannels = []
                self.channels = []
                self.channelMessage = ""
                self.applyLoginState(state)
            case .failure(let error):
                self.errorText = error.message
            }
        }
    }

    private func applyResult(_ result: Result<TelegramLoginState, TelegramEngineError>) {
        switch result {
        case .success(let state):
            applyLoginState(state)
        case .failure(let error):
            errorText = error.message
        }
    }

    private func applyLoginState(_ state: TelegramLoginState) {
        stage = state.stage
        message = state.message
        qrUrl = state.qrUrl
        expiresAt = state.expiresAt
        passwordHint = state.passwordHint
        userName = state.userName
        userId = state.userId
        userUsername = state.userUsername
        if state.stage == "signed_in" {
            qrUrl = nil
        }
        if state.stage == "code_sent" {
            codeText = ""
        }
        if state.stage == "signed_in" {
            codeText = ""
        }
        telegramModelLogger.info("login stage=\(state.stage, privacy: .public)")
    }
}
