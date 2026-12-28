import Combine
import Foundation
import SwiftUI
import os

private let onboardingLogger = Logger(subsystem: "com.wenman.engineprobe", category: "onboarding")

enum StartupSyncTaskState: String, Equatable {
    case pending
    case running
    case done
    case failed
}

struct StartupSyncTaskItem: Identifiable, Equatable {
    let id: String
    let title: String
    var state: StartupSyncTaskState = .pending
    var detail: String = ""
}

private enum StartupSyncTaskKind: String, CaseIterable {
    case libraryIndex
    case libraryWorks
    case audio
    case video
    case videoCovers

    var title: String {
        switch self {
        case .libraryIndex: return "同步 v5.1 数据"
        case .libraryWorks: return "刷新书库"
        case .audio: return "同步音乐与封面"
        case .video: return "刷新视频"
        case .videoCovers: return "同步视频封面"
        }
    }
}

private enum StartupSyncTaskOutcome {
    case success(String)
    case failure(String)
}

@MainActor
final class OnboardingModel: ObservableObject {
    enum NextAfterApi {
        case qr
        case twoFactor
        case splash
    }

    @Published var stage: OnboardingStage = .loading
    @Published var apiIdText = ""
    @Published var apiHashText = ""
    @Published var proxyText = ""
    @Published var apiButtonState: CheckButtonVisualState = .idle
    @Published var passwordButtonState: CheckButtonVisualState = .idle
    @Published var passwordText = ""
    @Published var passwordHint: String?
    @Published var qrUrl: String?
    @Published var errorText: String?
    @Published var splashStatus: String?
    @Published var channels: [OnboardingChannelInfo] = []
    @Published var works: [OnboardingWorkInfo] = []
    @Published var coverPaths: [Int: String] = [:]
    @Published var downloadedUnits: [DownloadedUnit] = []
    @Published var readingProgress: [String: ReadingProgress] = MangaProgressStore.load()
    @Published var adultVisible: Bool = UserDefaults.standard.bool(forKey: "wenman.adultVisible") {
        didSet {
            UserDefaults.standard.set(adultVisible, forKey: "wenman.adultVisible")
        }
    }
    @Published var filmAxisMode: FilmAxisMode = FilmAxisMode(
        rawValue: UserDefaults.standard.string(forKey: "wenman.mangaReader.filmAxis.v1") ?? "auto"
    ) ?? .auto {
        didSet {
            UserDefaults.standard.set(filmAxisMode.rawValue, forKey: "wenman.mangaReader.filmAxis.v1")
        }
    }
    @Published var filmDense: Bool =
        (UserDefaults.standard.object(forKey: "wenman.mobileFilmDense") as? Bool) ?? true {
        didSet {
            UserDefaults.standard.set(filmDense, forKey: "wenman.mobileFilmDense")
        }
    }
    @Published var audioAlbums = 0
    @Published var audioTracks = 0
    @Published var audioAlbumList: [OnboardingAudioAlbum] = []
    @Published var audioTrackList: [OnboardingAudioTrack] = []
    @Published var audioLoaded = false
    @Published var audioLoadError: String?
    @Published var audioTracksLoaded = false
    @Published var audioTracksError: String?
    /// 音频列表版本号：每次 audioAlbumList / audioTrackList 被替换时递增，
    /// MusicHomeView 只在它变化时重建 MusicLibrarySnapshot。
    @Published private(set) var audioRevision = 0
    @Published var syncSummary: OnboardingSyncSummary?
    @Published var v5SyncNote: String?
    @Published var v5Status: V5SyncStatus?
    @Published var v5DeviceList: V5DeviceList?
    @Published private(set) var startupSyncTasks: [StartupSyncTaskItem] = []
    private var v5AuthKeyReady = false
    private var v5AutoTickTask: Task<Void, Never>?
    private var v5ProgressSignature = ""
    private var pendingCovers: Set<Int> = []
    private var coverQueue: [Int] = []
    private var coverRequestRunning = false
    @Published var userName: String?
    @Published var userUsername: String?
    @Published var userId: Int64?
    @Published var isOffline = false
    @Published var showProxySheet = false

    private var pollTask: Task<Void, Never>?
    private var nextAfterApi: NextAfterApi?
    private var channelModeHint = "search"
    private var didBootstrap = false
    private var startupRunning = false
    private var startupSyncRunner: Task<Void, Never>?
    private var startupVideoCoverIds: [Int] = []

    private let dataDirectory: String = {
        let fileManager = FileManager.default
        let base = fileManager.urls(for: .applicationSupportDirectory, in: .userDomainMask).first
            ?? fileManager.temporaryDirectory
        let directory = base.appendingPathComponent("WenmanEngine", isDirectory: true)
        try? fileManager.createDirectory(at: directory, withIntermediateDirectories: true)
        return directory.path
    }()

    // MARK: - App bootstrap

    func bootstrap() {
        guard !didBootstrap else { return }
        didBootstrap = true

        guard let settings = TelegramSettingsStore.load() else {
            stage = .apiEntry
            return
        }
        apiIdText = settings.apiId
        apiHashText = settings.apiHash
        proxyText = settings.proxyUrl
        guard let apiId = Int32(settings.apiId), apiId > 0, !settings.apiHash.isEmpty else {
            stage = .apiEntry
            return
        }

        let request: [String: Any] = [
            "action": "restore",
            "api_id": Int(apiId),
            "api_hash": settings.apiHash,
            "proxy_url": settings.proxyUrl,
            "data_dir": dataDirectory,
        ]
        Task { @MainActor [weak self] in
            guard let self else { return }
            let result = await TelegramEngineClient.call(
                request,
                as: OnboardingRestoreState.self
            )
            switch result {
            case .success(let restored):
                self.userName = restored.userName
                self.userUsername = restored.userUsername
                self.userId = restored.userId
                self.channels = restored.channels
                self.syncSummary = restored.sync
                self.channelModeHint = restored.channelMode
                    ?? (restored.channels.isEmpty ? "search" : "connect")
                await self.cleanupSessionCaches()
                if restored.loggedInHint {
                    withAnimation(.easeInOut(duration: 0.3)) {
                        self.stage = .splash
                    }
                    await self.runStartup()
                } else {
                    withAnimation(.easeInOut(duration: 0.3)) {
                        self.stage = .apiEntry
                    }
                }
            case .failure(let error):
                self.errorText = error.message
                self.stage = .apiEntry
            }
        }
    }

    // MARK: - API page

    func apiConfirmTapped() {
        switch apiButtonState {
        case .idle:
            validateApiAndPrepareQr()
        case .success:
            proceedAfterApi()
        case .checking:
            break
        }
    }

    func apiFieldsChanged() {
        guard apiButtonState != .checking else { return }
        if apiButtonState == .success {
            apiButtonState = .idle
            nextAfterApi = nil
            qrUrl = nil
            passwordHint = nil
            errorText = nil
        }
    }

    private func validateApiAndPrepareQr() {
        guard apiButtonState == .idle else { return }
        guard let settings = currentSettings() else { return }
        guard let apiId = Int(settings.apiId) else {
            errorText = "API ID 必须是正整数。"
            return
        }

        stopPolling()
        nextAfterApi = nil
        qrUrl = nil
        passwordHint = nil
        errorText = nil
        apiButtonState = .checking
        let started = Date()

        let configureRequest: [String: Any] = [
            "action": "configure",
            "api_id": apiId,
            "api_hash": settings.apiHash,
            "proxy_url": settings.proxyUrl,
            "data_dir": dataDirectory,
        ]
        Task { @MainActor [weak self] in
            guard let self else { return }
            let configure = await TelegramEngineClient.call(
                configureRequest,
                as: TelegramLoginState.self
            )
            switch configure {
            case .failure(let error):
                await self.minimumCheckDelay(started)
                self.apiButtonState = .idle
                self.errorText = error.message
                return
            case .success(let state) where state.stage == "signed_in":
                TelegramSettingsStore.save(settings)
                self.applyUser(state)
                await self.minimumCheckDelay(started)
                self.nextAfterApi = .splash
                self.apiButtonState = .success
                return
            case .success:
                break
            }

            let qr = await TelegramEngineClient.call(
                ["action": "qr_start"],
                as: TelegramLoginState.self
            )
            await self.minimumCheckDelay(started)
            switch qr {
            case .failure(let error):
                self.apiButtonState = .idle
                self.errorText = error.message
            case .success(let state):
                switch state.stage {
                case "qr":
                    TelegramSettingsStore.save(settings)
                    self.qrUrl = state.qrUrl
                    self.nextAfterApi = .qr
                    self.apiButtonState = .success
                case "password_required":
                    TelegramSettingsStore.save(settings)
                    self.passwordHint = state.passwordHint
                    self.nextAfterApi = .twoFactor
                    self.apiButtonState = .success
                case "signed_in":
                    TelegramSettingsStore.save(settings)
                    self.applyUser(state)
                    self.nextAfterApi = .splash
                    self.apiButtonState = .success
                default:
                    self.apiButtonState = .idle
                    self.errorText = state.message.isEmpty ? "无法开始 Telegram 登录。" : state.message
                }
            }
        }
    }

    private func proceedAfterApi() {
        guard let next = nextAfterApi else { return }
        switch next {
        case .qr:
            withAnimation(.easeInOut(duration: 0.35)) {
                stage = .qr
            }
            startQrPolling()
        case .twoFactor:
            prepareTwoFactor()
        case .splash:
            enterSplashAndStart()
        }
    }

    private func currentSettings() -> TelegramProbeSettings? {
        let apiId = apiIdText.trimmingCharacters(in: .whitespacesAndNewlines)
        guard let value = Int32(apiId), value > 0 else {
            errorText = "API ID 必须是 my.telegram.org 提供的正整数。"
            return nil
        }
        let apiHash = apiHashText.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !apiHash.isEmpty else {
            errorText = "API Hash 不能为空。"
            return nil
        }
        let proxy = proxyText.trimmingCharacters(in: .whitespacesAndNewlines)
        return TelegramProbeSettings(apiId: apiId, apiHash: apiHash, proxyUrl: proxy)
    }

    // MARK: - QR login

    private func startQrPolling() {
        stopPolling()
        pollTask = Task { @MainActor [weak self] in
            while !Task.isCancelled {
                try? await Task.sleep(nanoseconds: 2_500_000_000)
                if Task.isCancelled { return }
                guard let self, self.stage == .qr else { return }
                let result = await TelegramEngineClient.call(
                    ["action": "qr_poll"],
                    as: TelegramLoginState.self
                )
                switch result {
                case .success(let state):
                    switch state.stage {
                    case "qr":
                        if let qr = state.qrUrl {
                            self.qrUrl = qr
                        }
                    case "password_required":
                        self.passwordHint = state.passwordHint
                        self.passwordText = ""
                        self.passwordButtonState = .idle
                        self.errorText = nil
                        withAnimation(.spring(response: 0.55, dampingFraction: 0.85)) {
                            self.stage = .twoFactor
                        }
                        return
                    case "signed_in":
                        self.applyUser(state)
                        self.enterSplashAndStart()
                        return
                    default:
                        self.errorText = state.message
                    }
                case .failure(let error):
                    self.errorText = error.message
                    if !Self.looksLikeNetworkError(error.message) {
                        return
                    }
                }
            }
        }
    }

    private func stopPolling() {
        pollTask?.cancel()
        pollTask = nil
    }

    // MARK: - 2FA

    private func prepareTwoFactor() {
        passwordText = ""
        passwordButtonState = .idle
        errorText = nil
        withAnimation(.spring(response: 0.55, dampingFraction: 0.85)) {
            stage = .twoFactor
        }
    }

    func twoFactorConfirmTapped() {
        switch passwordButtonState {
        case .idle:
            submitTwoFactorPassword()
        case .success:
            enterSplashAndStart()
        case .checking:
            break
        }
    }

    private func submitTwoFactorPassword() {
        guard passwordButtonState == .idle else { return }
        let password = passwordText
        guard !password.isEmpty else {
            errorText = "请输入二级验证密码。"
            return
        }
        errorText = nil
        passwordButtonState = .checking
        let started = Date()
        Task { @MainActor [weak self] in
            guard let self else { return }
            let result = await TelegramEngineClient.call(
                ["action": "password_submit", "password": password],
                as: TelegramLoginState.self
            )
            await self.minimumCheckDelay(started)
            self.passwordText = ""
            switch result {
            case .success(let state):
                if state.stage == "signed_in" {
                    self.applyUser(state)
                    self.passwordButtonState = .success
                } else if state.stage == "password_required" {
                    self.passwordHint = state.passwordHint
                    self.passwordButtonState = .idle
                    self.errorText = state.message
                } else {
                    self.passwordButtonState = .idle
                    self.errorText = state.message.isEmpty ? "二级验证失败。" : state.message
                }
            case .failure(let error):
                self.passwordButtonState = .idle
                self.errorText = error.message
            }
        }
    }

    // MARK: - Startup splash

    private func enterSplashAndStart() {
        withAnimation(.easeInOut(duration: 0.35)) {
            stage = .splash
        }
        Task { @MainActor [weak self] in
            await self?.runStartup()
        }
    }

    private func runStartup() async {
        guard !startupRunning else { return }
        startupRunning = true
        defer { startupRunning = false }

        isOffline = false
        errorText = nil
        let shortVersion = Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String ?? "?"
        let buildVersion = Bundle.main.object(forInfoDictionaryKey: "CFBundleVersion") as? String ?? "?"
        logEvent("startup begin app=\(shortVersion) build=\(buildVersion)")
        _ = await ensureV5AuthKey()
        Task { await LocalAudioStore.shared.registerPendingRecords() }
        let willSearch = channels.isEmpty || channelModeHint == "search"
        withAnimation(.easeInOut(duration: 0.25)) {
            splashStatus = willSearch ? "正在检索频道" : "正在连接频道"
        }

        let prepare = await TelegramEngineClient.call(
            ["action": "prepare_channels"],
            as: OnboardingPrepareResult.self
        )
        switch prepare {
        case .failure(let error):
            await handleStartupFailure(error.message)
            return
        case .success(let result):
            channels = result.channels
            channelModeHint = result.mode
            withAnimation(.easeInOut(duration: 0.25)) {
                if result.success {
                    splashStatus = result.mode == "search" ? "成功检索频道" : "成功连接频道"
                } else {
                    splashStatus = "频道可用 \(result.readyCount)/\(result.totalCount)"
                }
            }
        }

        try? await Task.sleep(nanoseconds: 150_000_000)
        withAnimation(.easeInOut(duration: 0.25)) {
            splashStatus = "正在同步"
        }
        // 启动只做本地缓存装载和同步任务入队；真正联网同步放到后台任务列表，
        // 不再等 startup_sync / 音乐封面 / 视频扫描全部跑完才进入 App。
        await loadCachedStartupState()
        enqueueStartupSyncTasks()
        try? await Task.sleep(nanoseconds: 120_000_000)
        withAnimation(.easeInOut(duration: 0.4)) {
            splashStatus = nil
            stage = .channels
        }
        startV5AutoTick()
    }

    // MARK: - v5.1 同步

    private func logEvent(_ message: String) {
        DiagnosticsLog.append(message)
        onboardingLogger.info("\(message, privacy: .public)")
    }

    private func ensureV5AuthKey() async -> Bool {
        if v5AuthKeyReady { return true }
        let seed = V5DeviceKeyStore.loadOrCreateSeed()
        let result = await TelegramEngineClient.call(
            ["action": "v5_set_auth_key", "seed": seed],
            as: V5AuthKeyResponse.self
        )
        switch result {
        case .success:
            v5AuthKeyReady = true
            return true
        case .failure(let error):
            v5SyncNote = "v5.1 设备密钥初始化失败：\(error.message)"
            logEvent("v5 auth key failed: \(error.message)")
            return false
        }
    }

    private func v5Tick() async -> Result<V5TickResult, TelegramEngineError> {
        guard await ensureV5AuthKey() else {
            return .failure(TelegramEngineError("v5.1 设备密钥初始化失败"))
        }
        let result = await TelegramEngineClient.call(
            ["action": "v5_tick"],
            as: V5TickResult.self
        )
        switch result {
        case .success(let value):
            let note =
                "v5.1 已同步：发送 \(value.outboxSent ?? 0)，应用 \(value.tasksApplied ?? 0)"
            // 同一段文案重复赋值也会触发 @Published → 全 App 观察者重算；内容没变就不写。
            if v5SyncNote != note { v5SyncNote = note }
            logEvent(
                "v5 tick ok notices=\(value.noticesIngested ?? 0) outbox=\(value.outboxSent ?? 0) created=\(value.tasksCreated ?? 0) applied=\(value.tasksApplied ?? 0)"
            )
            return .success(value)
        case .failure(let error):
            let note = "v5.1 同步失败：\(error.message)"
            if v5SyncNote != note { v5SyncNote = note }
            logEvent("v5 tick failed: \(error.message)")
            return .failure(error)
        }
    }

    /// v5.1 多设备收敛：前台每 90 秒 tick 一次，并把本地业务库刷新到界面。
    private func startV5AutoTick() {
        guard v5AutoTickTask == nil else { return }
        v5AutoTickTask = Task { @MainActor [weak self] in
            while !Task.isCancelled {
                try? await Task.sleep(nanoseconds: 90_000_000_000)
                guard let self, !Task.isCancelled else { return }
                guard !self.isOffline else { continue }
                _ = await self.v5Tick()
                await self.reloadFromV5LocalStore()
            }
        }
    }

    /// 仅从本地业务库刷新列表；不触发网络（v5 tick 成功后调用）。
    ///
    /// 先用一次 `v5_revisions`（SQLite 聚合，开销极小）取 audio/library/video/ai
    /// 四个域的 revision，只重载 / 发布 / 通知真正变化的域。没变化时直接返回：
    /// 不重置 audioLoaded/audioTracksLoaded、不写任何 @Published、不发通知。
    func reloadFromV5LocalStore() async {
        let started = Date()
        var reloaded: [String] = []
        let result = await TelegramEngineClient.call(
            ["action": "v5_revisions"],
            as: V5Revisions.self
        )
        let revisions: V5Revisions?
        if case .success(let value) = result {
            revisions = value
        } else {
            revisions = nil
        }

        // 取不到 revision 时保守处理：照旧刷新一次，但不动版本号，下次还会再校验。
        let libraryChanged = revisions.map { $0.library != V5RevisionStore.shared.library } ?? true
        if libraryChanged {
            if await loadLibraryWorks() {
                if let revisions { V5RevisionStore.shared.setLibrary(revisions.library) }
                reloaded.append("library")
            }
        }

        let audioChanged = revisions.map { $0.audio != V5RevisionStore.shared.audio } ?? true
        if audioChanged {
            audioLoaded = false
            audioTracksLoaded = false
            await loadAudioLibraryIfNeeded()
            await loadAudioTracksIfNeeded()
            if let revisions, audioLoadError == nil, audioTracksError == nil {
                V5RevisionStore.shared.setAudio(revisions.audio)
            }
            reloaded.append("audio")
        }

        let videoChanged = revisions.map { $0.video != V5RevisionStore.shared.video } ?? true
        if videoChanged {
            let videoModel = RemoteVideoLibraryModel.shared
            await videoModel.reload()
            if let revisions, videoModel.listError == nil {
                V5RevisionStore.shared.setVideo(revisions.video)
            }
            reloaded.append("video")
        }

        let aiChanged = revisions.map { $0.ai != V5RevisionStore.shared.ai } ?? true
        if aiChanged {
            // 先更新内存 revision 再通知：书架收到通知后校验到的就是新值。
            if let revisions { V5RevisionStore.shared.setAi(revisions.ai) }
            NotificationCenter.default.post(name: .v5LocalAiChanged, object: nil)
            reloaded.append("ai")
        }

        if !reloaded.isEmpty {
            let ms = Int(Date().timeIntervalSince(started) * 1000)
            logEvent("v5 reload changed=\(reloaded.joined(separator: ",")) ms=\(ms)")
        }
    }

    /// 首次同步期间 v5_tick 要下载大量封面原图；这里记录业务库中已落地的条目数，
    /// 让用户能看出“数据在一步步过来”，而不是只看到“同步中”。
    private func logV5ProgressIfChanged() {
        let worksCount = works.count
        let albums = audioAlbumList.count
        let tracks = audioTrackList.count
        let videos = RemoteVideoLibraryModel.shared.items.count
        let signature = "\(worksCount)|\(albums)|\(tracks)|\(videos)"
        guard signature != v5ProgressSignature else { return }
        v5ProgressSignature = signature
        v5SyncNote = "v5.1 同步中：书库 \(worksCount) · 专辑 \(albums) · 曲目 \(tracks) · 视频 \(videos)"
        logEvent("v5 sync progress works=\(worksCount) albums=\(albums) tracks=\(tracks) videos=\(videos)")
    }

    // MARK: - v5.1 状态 / ACL

    func loadV5Status() async {
        let statusResult = await TelegramEngineClient.call(
            ["action": "v5_status"],
            as: V5SyncStatus.self
        )
        if case .success(let status) = statusResult {
            v5Status = status
        }
        let devicesResult = await TelegramEngineClient.call(
            ["action": "v5_devices"],
            as: V5DeviceList.self
        )
        if case .success(let devices) = devicesResult {
            v5DeviceList = devices
        }
    }

    func publishV5RootPolicy(requiredMinor: Int) async {
        let result = await TelegramEngineClient.call(
            [
                "action": "v5_publish_root_policy",
                "required_minor": requiredMinor,
            ],
            as: V5Ack.self
        )
        switch result {
        case .success:
            v5SyncNote = "RootPolicy 已发布（required_minor=\(requiredMinor)）"
        case .failure(let error):
            v5SyncNote = "发布 RootPolicy 失败：\(error.message)"
        }
        await loadV5Status()
    }

    func approveV5Device(_ deviceId: String) async {
        let result = await TelegramEngineClient.call(
            ["action": "v5_approve_device", "device_id": deviceId],
            as: V5Ack.self
        )
        switch result {
        case .success:
            v5SyncNote = "已批准设备 \(deviceId.prefix(8))"
        case .failure(let error):
            v5SyncNote = "批准设备失败：\(error.message)"
        }
        await loadV5Status()
    }

    func revokeV5Device(_ deviceId: String) async {
        let result = await TelegramEngineClient.call(
            ["action": "v5_revoke_device", "device_id": deviceId],
            as: V5Ack.self
        )
        switch result {
        case .success:
            v5SyncNote = "已撤销设备 \(deviceId.prefix(8))"
        case .failure(let error):
            v5SyncNote = "撤销设备失败：\(error.message)"
        }
        await loadV5Status()
    }

    func publishV5Manifest() async {
        let result = await TelegramEngineClient.call(
            ["action": "v5_publish_manifest"],
            as: V5Ack.self
        )
        switch result {
        case .success:
            v5SyncNote = "v5.1 同步总表已发布"
        case .failure(let error):
            v5SyncNote = "发布同步总表失败：\(error.message)"
        }
        await loadV5Status()
    }

    private func handleStartupFailure(_ message: String) async {
        logEvent("startup prepare failed: \(message)")
        if Self.looksLikeAuthError(message) {
            stopPolling()
            apiButtonState = .idle
            nextAfterApi = nil
            qrUrl = nil
            passwordHint = nil
            passwordButtonState = .idle
            errorText = "登录状态已失效，请重新校验并登录。"
            withAnimation(.easeInOut(duration: 0.25)) {
                stage = .apiEntry
            }
            return
        }
        await enterOfflineStartup()
    }

    private func enterOfflineStartup() async {
        isOffline = true
        Task { await LocalAudioStore.shared.registerPendingRecords() }
        // 离线启动没有网络可拉，但仍要把上次落盘的索引、音频和视频列表读出来。
        await loadCachedStartupState()
        withAnimation(.easeInOut(duration: 0.2)) {
            splashStatus = nil
        }
        try? await Task.sleep(nanoseconds: 350_000_000)
        withAnimation(.easeInOut(duration: 0.4)) {
            stage = .channels
        }
    }

    private func loadCachedStartupState() async {
        await loadLibraryWorks()
        await loadDownloadedUnits()
        await ensureMusicSpaceAudioReady()
    }

    var isStartupSyncing: Bool {
        startupSyncTasks.contains { task in
            task.state == .pending || task.state == .running
        }
    }

    var startupSyncHasFailure: Bool {
        startupSyncTasks.contains { $0.state == .failed }
    }

    /// 启动只把同步任务放进列表并立刻开始后台执行；不等待这些任务完成。
    private func enqueueStartupSyncTasks() {
        guard startupSyncRunner == nil else { return }
        startupVideoCoverIds = []
        startupSyncTasks = StartupSyncTaskKind.allCases.map { kind in
            StartupSyncTaskItem(id: kind.rawValue, title: kind.title)
        }
        startupSyncRunner = Task { @MainActor [weak self] in
            guard let self else { return }
            await self.runStartupSyncQueue()
        }
    }

    private func runStartupSyncQueue() async {
        for kind in StartupSyncTaskKind.allCases {
            updateStartupSyncTask(kind.rawValue) { $0.state = .running }
            logEvent("sync task start [\(kind.title)]")
            let result = await performStartupSyncTask(kind)
            switch result {
            case .success(let detail):
                updateStartupSyncTask(kind.rawValue) {
                    $0.state = .done
                    $0.detail = detail
                }
                logEvent("sync task ok [\(kind.title)] \(detail)")
            case .failure(let error):
                updateStartupSyncTask(kind.rawValue) {
                    $0.state = .failed
                    $0.detail = error
                }
                logEvent("sync task failed [\(kind.title)] \(error)")
            }
        }
        startupSyncRunner = nil
    }

    private func updateStartupSyncTask(
        _ id: String,
        _ update: (inout StartupSyncTaskItem) -> Void
    ) {
        guard let index = startupSyncTasks.firstIndex(where: { $0.id == id }) else {
            return
        }
        var updated = startupSyncTasks
        update(&updated[index])
        startupSyncTasks = updated
    }

    private func performStartupSyncTask(
        _ kind: StartupSyncTaskKind
    ) async -> StartupSyncTaskOutcome {
        switch kind {
        case .libraryIndex:
            await LocalAudioStore.shared.registerPendingRecords()
            v5ProgressSignature = ""
            // v5_tick 的桥接会持续写本地业务库；同步期间每 4 秒刷新一次列表，
            // 让书库/视频/AI/音频按落库顺序逐步出现，而不是等全部下载完才显示。
            let progressTask = Task { @MainActor [weak self] in
                while !Task.isCancelled {
                    try? await Task.sleep(nanoseconds: 4_000_000_000)
                    guard let self, !Task.isCancelled else { return }
                    await self.reloadFromV5LocalStore()
                    self.logV5ProgressIfChanged()
                }
            }
            let tick = await v5Tick()
            progressTask.cancel()
            await reloadFromV5LocalStore()
            logV5ProgressIfChanged()
            switch tick {
            case .success(let value):
                let applied = value.tasksApplied ?? 0
                let sent = value.outboxSent ?? 0
                return .success("v5.1 已同步：发送 \(sent)，应用 \(applied)")
            case .failure(let error):
                return .failure("v5.1 同步失败：\(error.message)")
            }

        case .libraryWorks:
            let oldIds = Set(works.map(\.workId))
            guard await loadLibraryWorks() else {
                return .failure("读取书库索引失败")
            }
            await syncDomainRevision("v5_library_revision") { V5RevisionStore.shared.setLibrary($0) }
            await loadDownloadedUnits()
            let newWorks = works.filter { !oldIds.contains($0.workId) }
            let newManga = newWorks.filter { $0.workType == "manga" }.count
            let newNovels = newWorks.filter { $0.workType == "novel" }.count
            if newManga == 0 && newNovels == 0 {
                return .success("没有新增漫画或小说")
            }
            return .success("新增漫画 \(newManga) 部，小说 \(newNovels) 部")

        case .audio:
            // 保留旧列表，避免同步过程中音乐库闪烁；标志置空后重新从新索引读取。
            audioLoaded = false
            audioTracksLoaded = false
            audioLoadError = nil
            audioTracksError = nil
            await loadAudioLibraryIfNeeded()
            await loadAudioTracksIfNeeded()
            if let error = audioLoadError {
                return .failure("音频库读取失败：\(error)")
            }
            if let error = audioTracksError {
                return .failure("音频曲目读取失败：\(error)")
            }
            await syncDomainRevision("v5_audio_revision") { V5RevisionStore.shared.setAudio($0) }
            return .success("\(audioAlbumList.count) 张专辑，\(audioTrackList.count) 首")

        case .video:
            let model = RemoteVideoLibraryModel.shared
            let oldItems = model.items
            if model.isLoading {
                while model.isLoading {
                    try? await Task.sleep(nanoseconds: 100_000_000)
                }
            } else {
                await model.reload()
            }
            if let error = model.listError {
                return .failure("视频列表同步失败：\(error)")
            }
            await syncDomainRevision("v5_video_revision") { V5RevisionStore.shared.setVideo($0) }
            let newItems = model.items
            let oldKeys = Set(oldItems.map(\.key))
            let added = newItems.filter { !oldKeys.contains($0.key) }.count
            var oldCoverById: [String: Int] = [:]
            for item in oldItems {
                if let coverId = item.coverMessageId {
                    oldCoverById[item.key] = coverId
                }
            }
            var changedCovers = Set<Int>()
            for item in newItems {
                guard let coverId = item.coverMessageId else { continue }
                if oldCoverById[item.key] != coverId {
                    changedCovers.insert(coverId)
                }
            }
            startupVideoCoverIds = changedCovers.sorted()
            return .success(
                "新增 \(added) 部，待更新封面 \(startupVideoCoverIds.count) 张"
            )

        case .videoCovers:
            let ids = startupVideoCoverIds
            startupVideoCoverIds = []
            guard !ids.isEmpty else {
                return .success("没有需要更新的视频封面")
            }
            var fetched = 0
            for id in ids {
                if await RemoteVideoCoverStore.shared.load(messageId: id) != nil {
                    fetched += 1
                }
            }
            let failed = ids.count - fetched
            if failed == ids.count {
                return .failure("视频封面更新失败：\(ids.count) 张")
            }
            if failed > 0 {
                return .success("视频封面已更新 \(fetched) 张，失败 \(failed) 张")
            }
            return .success("视频封面已更新 \(fetched) 张")
        }
    }

    @discardableResult
    private func loadLibraryWorks() async -> Bool {
        let result = await TelegramEngineClient.call(
            ["action": "v5_library_works"],
            as: OnboardingLibraryWorks.self
        )
        switch result {
        case .success(let library):
            works = library.works
            audioAlbums = library.audioAlbums
            audioTracks = library.audioTracks
            return true
        case .failure:
            return false
        }
    }

    /// 显式重载某个域后，把引擎最新 revision 写回内存版本号，避免下一次门控
    /// 把同一次变化误判为“又变了”再刷新一遍。
    private func syncDomainRevision(
        _ action: String,
        _ apply: (String) -> Void
    ) async {
        let result = await TelegramEngineClient.call(
            ["action": action],
            as: V5RevisionValue.self
        )
        if case .success(let value) = result {
            apply(value.revision)
        }
    }

    func refreshLibrary() async {
        let prepare = await TelegramEngineClient.call(
            ["action": "prepare_channels"],
            as: OnboardingPrepareResult.self
        )
        switch prepare {
        case .failure:
            isOffline = true
            await loadLibraryWorks()
            await loadDownloadedUnits()
            return
        case .success(let result):
            channels = result.channels
            channelModeHint = result.mode
            isOffline = false
        }

        syncSummary = nil
        let tick = await v5Tick()
        switch tick {
        case .failure:
            isOffline = true
        case .success:
            isOffline = false
        }
        await loadLibraryWorks()
        await loadDownloadedUnits()
        audioLoaded = false
        audioAlbumList = []
        audioTracksLoaded = false
        audioTrackList = []
        audioTracksError = nil
        await prepareMusicSpaceAudio()
    }

    func loadDownloadedUnits() async {
        let result = await TelegramEngineClient.call(
            ["action": "reader_downloaded_units"],
            as: [DownloadedUnit].self
        )
        if case .success(let units) = result {
            downloadedUnits = units
        }
    }

    func addDownloadedUnit(_ unit: DownloadedUnit) {
        var next = downloadedUnits
        next.removeAll { $0.id == unit.id }
        next.append(unit)
        downloadedUnits = next
    }

    func downloadedUnit(channelId: Int64, messageId: Int) -> DownloadedUnit? {
        let id = "\(channelId):\(messageId)"
        return downloadedUnits.first { $0.id == id }
    }

    func downloadedCount(for workId: String) -> Int {
        downloadedUnits.filter { $0.workId == workId }.count
    }

    func downloadChapter(
        workId: String,
        workTitle: String,
        chapter: OnboardingWorkChapter
    ) async -> Result<DownloadedUnit, TelegramEngineError> {
        var request: [String: Any] = [
            "action": "reader_download_unit",
            "channel_id": chapter.channelId,
            "message_id": chapter.messageId,
            "work_id": workId,
            "work_title": workTitle,
            "page_count": chapter.pageCount,
        ]
        if let volumeNo = chapter.volumeNo {
            request["volume_no"] = volumeNo
        }
        if let chapterNo = chapter.chapterNo {
            request["chapter_no"] = chapterNo
        }
        if let title = chapter.title, !title.isEmpty {
            request["chapter_title"] = title
        }
        let result = await TelegramEngineClient.call(
            request,
            as: DownloadedUnit.self
        )
        if case .success(let unit) = result {
            addDownloadedUnit(unit)
        }
        return result
    }

    func deleteDownload(id: String) async -> Bool {
        let result = await TelegramEngineClient.call(
            ["action": "reader_delete_download", "id": id],
            as: OnboardingDeleteDownloadResult.self
        )
        switch result {
        case .success:
            var next = downloadedUnits
            next.removeAll { $0.id == id }
            downloadedUnits = next
            return true
        case .failure:
            return false
        }
    }

    func loadStorageUsage() async -> OnboardingStorageUsage? {
        let result = await TelegramEngineClient.call(
            ["action": "reader_storage_usage"],
            as: OnboardingStorageUsage.self
        )
        if case .success(let usage) = result {
            return usage
        }
        return nil
    }

    /// 启动/进入后台的内容缓存维护。
    /// 默认 `maintenance`：引擎只按容量/时间做持久化 LRU 淘汰（remote_pages /
    /// video_chunks 不再整目录清空），小说消息缓存也只做过期/超量淘汰。
    /// `mode: "full"` 才是整目录清空，保留给显式的手动清理入口。
    /// 封面、书名/视频名索引和主动下载的离线漫画、视频备份不在这里删除。
    func cleanupSessionCaches(mode: String = "maintenance") async {
        let result = await TelegramEngineClient.call(
            ["action": "session_cache_cleanup", "mode": mode],
            as: OnboardingSessionCleanupResult.self
        )
        switch result {
        case .success(let info):
            NSLog(
                "[WenmanCleanup] engine mode=\(mode) page=\(info.pageCacheBytesRemoved ?? 0) video=\(info.videoCacheBytesRemoved ?? 0) videoSkipped=\(info.videoCacheSkipped ?? false)"
            )
        case .failure(let error):
            NSLog("[WenmanCleanup] engine cleanup failed: \(error.message)")
        }
        if mode == "full" {
            await NovelRemoteCache.shared.clearMessageCache()
            NSLog("[WenmanCleanup] novel message cache cleared (full)")
        } else {
            await NovelRemoteCache.shared.pruneMessageCache()
            NSLog("[WenmanCleanup] novel message cache pruned (maintenance)")
        }
        let perf = V5PerfCounters.snapshotLine()
        if !perf.isEmpty {
            logEvent("perf counters \(perf)")
        }
    }

    func recordProgress(
        workId: String,
        unitId: String,
        pageIndex: Int,
        pageCount: Int
    ) {
        var next = readingProgress
        next[workId] = ReadingProgress(
            unitId: unitId,
            pageIndex: max(0, pageIndex),
            pageCount: max(0, pageCount),
            updatedAt: Date().timeIntervalSince1970
        )
        readingProgress = next
        MangaProgressStore.save(next)
    }

    func progress(for workId: String) -> ReadingProgress? {
        readingProgress[workId]
    }

    func loadAudioLibraryIfNeeded() async {
        guard !audioLoaded else { return }
        audioLoaded = true
        let result = await TelegramEngineClient.call(
            ["action": "v5_audio_library"],
            as: OnboardingAudioLibrary.self
        )
        switch result {
        case .success(let library):
            audioAlbumList = library.albums
            audioLoadError = nil
            audioRevision += 1
        case .failure(let error):
            audioLoadError = error.message
        }
    }

    func loadAudioTracksIfNeeded() async {
        guard !audioTracksLoaded else { return }
        audioTracksLoaded = true
        let result = await TelegramEngineClient.call(
            ["action": "v5_audio_tracks"],
            as: [OnboardingAudioTrack].self
        )
        switch result {
        case .success(let tracks):
            audioTrackList = tracks
            audioTracksError = nil
            audioRevision += 1
        case .failure(let error):
            audioTracksError = error.message
        }
    }

    func prepareMusicSpaceAudio() async {
        // v5.1：音频列表/封面都来自本地业务库与本地原图文件，不再拉旧封面索引。
        audioLoaded = false
        audioTracksLoaded = false
        await loadAudioLibraryIfNeeded()
        await loadAudioTracksIfNeeded()
        await V5RevisionStore.shared.validateAudioRevision()
    }

    /// 进入音乐空间时的快速路径：启动同步时已经拉好远端索引和封面，
    /// 这里只把本机音频记录和内存缓存补齐，不主动发起网络请求。
    func ensureMusicSpaceAudioReady() async {
        LocalAudioStore.shared.loadIfNeeded()
        await loadAudioLibraryIfNeeded()
        await loadAudioTracksIfNeeded()
        await V5RevisionStore.shared.validateAudioRevision()
    }

    /// 音乐库菜单里的手动刷新：先更新书库索引/封面包指针，再重新拉音频封面和曲目。
    /// 日常进入音乐空间只读启动时准备好的缓存，这里只给需要强制重试封面时用。
    func reloadMusicSpaceAudio() async {
        _ = await v5Tick()
        audioLoaded = false
        audioTracksLoaded = false
        audioLoadError = nil
        audioTracksError = nil
        await loadAudioLibraryIfNeeded()
        await loadAudioTracksIfNeeded()
        await V5RevisionStore.shared.validateAudioRevision()
    }

    /// 本地曲目登记/删除后重新读 v5.1 业务库（不重新 tick，发送交给下一次同步）。
    func reloadAudioAfterLocalChange() async {
        audioLoaded = false
        audioTracksLoaded = false
        audioLoadError = nil
        audioTracksError = nil
        await loadAudioLibraryIfNeeded()
        await loadAudioTracksIfNeeded()
        await V5RevisionStore.shared.validateAudioRevision()
    }

    func requestCover(_ messageId: Int?) {
        guard let messageId else { return }
        guard coverPaths[messageId] == nil, !pendingCovers.contains(messageId) else {
            return
        }
        pendingCovers.insert(messageId)
        coverQueue.append(messageId)
        pumpCoverQueue()
    }

    private func pumpCoverQueue() {
        guard !coverRequestRunning, !coverQueue.isEmpty else { return }
        let messageId = coverQueue.removeFirst()
        coverRequestRunning = true
        Task { @MainActor [weak self] in
            guard let self else { return }
            let result = await TelegramEngineClient.call(
                ["action": "cover_fetch", "message_id": messageId],
                as: OnboardingCoverPath.self
            )
            if case .success(let cover) = result {
                self.coverPaths[messageId] = cover.path
            }
            self.pendingCovers.remove(messageId)
            self.coverRequestRunning = false
            self.pumpCoverQueue()
        }
    }

    // MARK: - Logout / helpers

    func logout() {
        stopPolling()
        v5AutoTickTask?.cancel()
        v5AutoTickTask = nil
        Task { @MainActor [weak self] in
            _ = await TelegramEngineClient.call(
                ["action": "logout"],
                as: TelegramLoginState.self
            )
            guard let self else { return }
            self.channels = []
            self.works = []
            self.coverPaths = [:]
            self.downloadedUnits = []
            self.pendingCovers = []
            self.coverQueue = []
            self.audioAlbums = 0
            self.audioTracks = 0
            self.audioAlbumList = []
            self.audioTrackList = []
            self.audioLoaded = false
            self.audioLoadError = nil
            self.audioTracksLoaded = false
            self.audioTracksError = nil
            self.audioRevision += 1
            V5RevisionStore.shared.apply(
                V5Revisions(audio: "", library: "", video: "", ai: "")
            )
            self.syncSummary = nil
            self.userName = nil
            self.userUsername = nil
            self.userId = nil
            self.channelModeHint = "search"
            self.isOffline = false
            self.qrUrl = nil
            self.passwordHint = nil
            self.passwordText = ""
            self.apiButtonState = .idle
            self.passwordButtonState = .idle
            self.errorText = nil
            self.splashStatus = nil
            withAnimation(.easeInOut(duration: 0.3)) {
                self.stage = .apiEntry
            }
        }
    }

    private func applyUser(_ state: TelegramLoginState) {
        userName = state.userName
        userUsername = state.userUsername
        userId = state.userId
    }

    private func minimumCheckDelay(_ started: Date) async {
        let elapsed = Date().timeIntervalSince(started)
        if elapsed < 0.45 {
            try? await Task.sleep(
                nanoseconds: UInt64((0.45 - elapsed) * 1_000_000_000)
            )
        }
    }

    private static func looksLikeNetworkError(_ message: String) -> Bool {
        let lower = message.lowercased()
        let markers = [
            "超时", "timeout", "timed out", "连接", "connection", "网络",
            "network", "proxy", "dns", "tls", "eof", "disconnected",
            "unavailable", "offline", "stack",
        ]
        return markers.contains { lower.contains($0) }
    }

    private static func looksLikeAuthError(_ message: String) -> Bool {
        let lower = message.lowercased()
        let markers = [
            "尚未登录", "未配置", "api_id_invalid", "auth_key", "session_",
            "user_deactivated", "登录已失效", "登录失败", "未登录",
        ]
        return markers.contains { lower.contains($0) }
    }
}
