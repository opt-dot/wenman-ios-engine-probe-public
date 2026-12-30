import AVFoundation
import Combine
import Foundation
import MediaPlayer
import UIKit

@MainActor
final class AudioPlaybackProgress: ObservableObject {
    @Published var currentTime: Double = 0
    @Published var duration: Double = 0
    @Published var isBuffering = false
}

/// 只暴露曲库/迷你播放器真正需要的少数状态（当前曲目 id、是否在播、最近播放）。
/// 曲库行、网格、迷你播放器的当前态小视图观察它，而不是观察整个
/// AudioPlayerController：lyricsText / currentVersions / queue 等发布不再带动整页重算。
@MainActor
final class MusicPlaybackStateRelay: ObservableObject {
    @Published var currentID: String?
    @Published var isPlaying = false
    @Published var recentTracks: [MusicTrack] = []
}

private struct PersistedPlaybackContext: Codable {
    let current: MusicTrack
    let queueIDs: [String]
    let queueIndex: Int
    let originalQueueIDs: [String]
}

private struct PendingPlaybackQueue: Equatable {
    let currentID: String
    let queueIDs: [String]
    let queueIndex: Int
    let originalQueueIDs: [String]
}

private enum AudioPlaybackStorage {
    static let contextKey = "wenman.audio.playbackContext.v1"
    static let legacyPositionsKey = "wenman.audio.positions.v1"
}

@MainActor
final class AudioPlayerController: NSObject, ObservableObject {
    static let shared = AudioPlayerController()

    @Published private(set) var current: MusicTrack? {
        didSet { syncPlaybackStateRelay() }
    }
    @Published private(set) var queue: [MusicTrack] = []
    @Published private(set) var queueIndex = 0
    @Published private(set) var isPlaying = false {
        didSet { syncPlaybackStateRelay() }
    }
    @Published private(set) var repeatMode: AudioRepeatMode = .off
    @Published private(set) var isShuffle = false
    @Published private(set) var lyricsText: String?
    @Published private(set) var errorText: String?
    @Published private(set) var recentTracks: [MusicTrack] = [] {
        didSet { syncPlaybackStateRelay() }
    }
    /// 当前逻辑歌曲的全部可播放版本（播放页“源文件”菜单用）。
    @Published private(set) var currentVersions: [MusicTrack] = []
    private var versionCatalog: [String: [MusicTrack]] = [:]
    private var versionCatalogSignature: Int?

    let progress = AudioPlaybackProgress()
    /// 细粒度观察入口（只关心 currentID/isPlaying/recentTracks 的小视图使用）。
    let playbackState = MusicPlaybackStateRelay()

    private func syncPlaybackStateRelay() {
        if playbackState.currentID != current?.id {
            playbackState.currentID = current?.id
        }
        if playbackState.isPlaying != isPlaying {
            playbackState.isPlaying = isPlaying
        }
        if playbackState.recentTracks != recentTracks {
            playbackState.recentTracks = recentTracks
        }
    }

    var currentTime: Double {
        get { progress.currentTime }
        set { progress.currentTime = newValue }
    }

    var duration: Double {
        get { progress.duration }
        set { progress.duration = newValue }
    }

    var isBuffering: Bool {
        get { progress.isBuffering }
        set { progress.isBuffering = newValue }
    }

    private let player = AVPlayer()
    private var originalQueue: [MusicTrack] = []
    private var isRestoringContext = false
    private var pendingPlaybackQueue: PendingPlaybackQueue?
    private let persistenceQueue = DispatchQueue(
        label: "com.wenman.music.playback-persistence",
        qos: .utility
    )
    private var sourceTask: Task<Void, Never>?
    private var lyricsTask: Task<Void, Never>?
    private var artworkTask: Task<Void, Never>?
    private var streamPrefetchTask: Task<Void, Never>?
    private var sourceToken = UUID()
    private var currentItem: AVPlayerItem?
    private var statusObservation: NSKeyValueObservation?
    private var endObserver: NSObjectProtocol?
    private var timeControlObservation: NSKeyValueObservation?
    private var timeObserver: Any?
    private var interruptionObserver: NSObjectProtocol?
    private var routeChangeObserver: NSObjectProtocol?
    private var resignObserver: NSObjectProtocol?
    private var hasStartedCurrentItem = false
    private var pendingSeekPosition: Double = 0
    private var audioStreamGeneration: UInt64 = 0
    private var nowPlayingArtwork: MPMediaItemArtwork?
    private var nowPlayingArtworkKey: String?
    private var lastNowPlayingUpdate: TimeInterval = 0
    private var wasPlayingBeforeInterruption = false
    private var commandTokens: [Any] = []

    private override init() {
        super.init()
        loadPersistedState()
        configureAudioSession()
        configureRemoteCommands()
        installObservers()
    }

    // MARK: - Public controls

    func play(track: MusicTrack, queue: [MusicTrack]) {
        pendingPlaybackQueue = nil
        let chosen = preferredVersion(for: track)
        var baseQueue = queue.map { entry in
            entry.id == track.id ? chosen : entry
        }
        if !baseQueue.contains(where: { $0.id == chosen.id }) {
            baseQueue.insert(chosen, at: 0)
        }
        originalQueue = baseQueue
        if isShuffle {
            self.queue = [chosen] + baseQueue.filter { $0.id != chosen.id }.shuffled()
            queueIndex = 0
        } else {
            self.queue = baseQueue
            queueIndex = baseQueue.firstIndex(where: { $0.id == chosen.id }) ?? 0
        }
        if current?.id == chosen.id, player.currentItem != nil {
            if !isPlaying {
                resume()
            }
            persistPlaybackContext()
            return
        }
        startCurrentTrack()
    }

    /// 曲库加载完后把全库曲目登记成版本目录；播放时据此默认选 FLAC。
    func updateVersionCatalog(_ tracks: [MusicTrack]) {
        // 目录签名没变就不重建、不刷新 currentVersions，避免重复 @Published。
        var hasher = Hasher()
        hasher.combine(tracks.count)
        for track in tracks {
            hasher.combine(track.id)
            hasher.combine(track.songKey)
            hasher.combine(track.sourcePreferred)
            hasher.combine(track.format)
            hasher.combine(track.bitDepth)
            hasher.combine(track.sampleRate)
            hasher.combine(track.bitrateKbps)
            hasher.combine(track.remoteMessageId)
        }
        let signature = hasher.finalize()
        if versionCatalogSignature == signature { return }
        versionCatalogSignature = signature
        var groups: [String: [MusicTrack]] = [:]
        for track in tracks {
            guard let key = MusicVersioning.groupKey(for: track) else { continue }
            groups[key, default: []].append(track)
        }
        versionCatalog = groups
        refreshCurrentVersions()
    }

    /// 恢复播放队列专用的完整曲目表（含本地曲目）；曲库异步加载完成后再解析队列 ID。
    func updatePlaybackResolutionCatalog(_ tracks: [MusicTrack]) {
        resolvePendingPlaybackQueue(using: tracks)
    }

    func preferredVersion(for track: MusicTrack) -> MusicTrack {
        guard let key = MusicVersioning.groupKey(for: track),
            let versions = versionCatalog[key],
            !versions.isEmpty
        else {
            return track
        }
        return MusicVersioning.preferred(from: versions) ?? track
    }

    /// 手动切换源：尽量保持同一播放位置，队列里当前槽位替换成新版本。
    func switchVersion(to track: MusicTrack) {
        guard let old = current, old.id != track.id else { return }
        let position = currentTime
        if queue.indices.contains(queueIndex) {
            queue[queueIndex] = track
        }
        if let index = originalQueue.firstIndex(where: { $0.id == old.id }) {
            originalQueue[index] = track
        } else if originalQueue.isEmpty {
            originalQueue = [track]
        }
        startCurrentTrack(startAt: position)
    }

    private func refreshCurrentVersions() {
        guard let current else {
            currentVersions = []
            return
        }
        let key = MusicVersioning.groupKey(for: current)
        let versions = key.flatMap { versionCatalog[$0] } ?? []
        var list = MusicVersioning.playableVersions(versions)
        if !list.contains(where: { $0.id == current.id }) {
            list.insert(current, at: 0)
        }
        currentVersions = list
    }

    func playFromQueue(at index: Int) {
        guard queue.indices.contains(index) else { return }
        if queueIndex == index, current?.id == queue[index].id {
            if !isPlaying { resume() }
            return
        }
        queueIndex = index
        startCurrentTrack()
    }

    func togglePlayPause() {
        if current == nil {
            if !queue.isEmpty {
                startCurrentTrack()
            }
            return
        }
        if isPlaying {
            pause()
        } else {
            resume()
        }
    }

    func pause() {
        player.pause()
        isPlaying = false
    }

    func resume() {
        guard current != nil else { return }
        guard player.currentItem != nil else {
            startCurrentTrack(startAt: currentTime)
            return
        }
        if errorText != nil {
            errorText = nil
            startCurrentTrack()
            return
        }
        try? AVAudioSession.sharedInstance().setActive(true)
        if duration > 0, currentTime >= duration - 0.25 {
            seek(to: 0)
        }
        player.play()
        isPlaying = true
    }

    func nextTrack() {
        advance(automatic: false)
    }

    func previousTrack() {
        guard current != nil else { return }
        if queueIndex > 0 {
            queueIndex -= 1
            startCurrentTrack()
        } else if repeatMode == .all, !queue.isEmpty {
            queueIndex = queue.count - 1
            startCurrentTrack()
        } else {
            seek(to: 0)
        }
    }

    func seek(to seconds: Double) {
        let upper = max(duration, 0)
        let target = min(max(seconds, 0), upper)
        currentTime = target
        guard player.currentItem != nil else {
            pendingSeekPosition = target
            updateNowPlayingInfo(force: true)
            return
        }
        player.seek(
            to: CMTime(seconds: target, preferredTimescale: 600),
            toleranceBefore: .zero,
            toleranceAfter: .zero
        )
        updateNowPlayingInfo(force: true)
    }

    func toggleShuffle() {
        isShuffle.toggle()
        savePreferences()
        guard let current else { return }
        if isShuffle {
            let rest = originalQueue.filter { $0.id != current.id }.shuffled()
            queue = [current] + rest
            queueIndex = 0
        } else {
            queue = originalQueue
            queueIndex = originalQueue.firstIndex(where: { $0.id == current.id }) ?? 0
        }
        persistPlaybackContext()
    }

    func cycleRepeatMode() {
        switch repeatMode {
        case .off: repeatMode = .all
        case .all: repeatMode = .one
        case .one: repeatMode = .off
        }
        savePreferences()
    }

    func stop() {
        pendingPlaybackQueue = nil
        player.pause()
        player.replaceCurrentItem(with: nil)
        sourceTask?.cancel()
        sourceTask = nil
        lyricsTask?.cancel()
        lyricsTask = nil
        artworkTask?.cancel()
        artworkTask = nil
        streamPrefetchTask?.cancel()
        streamPrefetchTask = nil
        clearItemObservers()
        current = nil
        queue = []
        originalQueue = []
        queueIndex = 0
        currentTime = 0
        duration = 0
        isPlaying = false
        isBuffering = false
        lyricsText = nil
        errorText = nil
        currentVersions = []
        nowPlayingArtwork = nil
        nowPlayingArtworkKey = nil
        MPNowPlayingInfoCenter.default().nowPlayingInfo = nil
        let request: [String: Any] = ["action": "audio_stream_close"]
        persistPlaybackContext()
        Task {
            _ = await TelegramEngineClient.call(request, as: [String: Bool].self)
        }
    }

    func persistCurrentPosition() {
        persistPlaybackContext()
    }

    func retryCurrentTrack() {
        guard current != nil else { return }
        errorText = nil
        startCurrentTrack(startAt: currentTime)
    }

    func isCurrent(_ track: MusicTrack) -> Bool {
        current?.id == track.id
    }

    // MARK: - Playback plumbing

    private func startCurrentTrack(startAt: Double = 0) {
        guard queue.indices.contains(queueIndex) else { return }
        let track = queue[queueIndex]
        current = track
        refreshCurrentVersions()
        duration = max(track.durationSecs, 0)
        persistPlaybackContext()
        let startPosition = max(0, startAt)
        currentTime = startPosition
        pendingSeekPosition = startPosition
        lyricsText = nil
        errorText = nil
        isPlaying = false
        isBuffering = true
        hasStartedCurrentItem = false
        recordRecent(track)
        prepareNowPlayingArtwork(for: track)
        fetchLyrics(for: track)
        updateNowPlayingInfo(force: true)

        sourceTask?.cancel()
        streamPrefetchTask?.cancel()
        streamPrefetchTask = nil
        let token = UUID()
        sourceToken = token
        audioStreamGeneration &+= 1
        let generation = audioStreamGeneration
        player.pause()
        player.replaceCurrentItem(with: nil)
        clearItemObservers()

        sourceTask = Task { @MainActor [weak self] in
            guard let self else { return }
            do {
                let url = try await self.resolvePlaybackURL(
                    for: track,
                    generation: generation
                )
                guard !Task.isCancelled, token == self.sourceToken else { return }
                self.installPlayerItem(url: url, track: track, token: token)
                self.scheduleStreamPrefetch()
            } catch {
                guard token == self.sourceToken else { return }
                self.isBuffering = false
                self.isPlaying = false
                self.errorText = error.localizedDescription
            }
        }
    }

    private func resolvePlaybackURL(
        for track: MusicTrack,
        generation: UInt64
    ) async throws -> URL {
        if let localURL = track.localURL {
            guard FileManager.default.fileExists(atPath: localURL.path) else {
                throw AudioPlaybackError("本地文件不存在，可能已被移动或删除。")
            }
            return localURL
        }
        guard let channelId = track.remoteChannelId, let messageId = track.remoteMessageId else {
            throw AudioPlaybackError("这首歌还没有可播放的云端文件。")
        }
        let request: [String: Any] = [
            "action": "audio_stream_open",
            "channel_id": channelId,
            "message_id": messageId,
            "file_name": track.fileName,
            "generation": Int(generation),
        ]
        let result = await TelegramEngineClient.call(request, as: OnboardingAudioStreamInfo.self)
        switch result {
        case .success(let info):
            guard let url = URL(string: info.url) else {
                throw AudioPlaybackError("音频流地址无效。")
            }
            return url
        case .failure(let error):
            throw AudioPlaybackError(error.message)
        }
    }

    private func installPlayerItem(url: URL, track: MusicTrack, token: UUID) {
        guard token == sourceToken else { return }
        let item = AVPlayerItem(url: url)
        item.preferredForwardBufferDuration = 5
        player.automaticallyWaitsToMinimizeStalling = true
        currentItem = item
        endObserver = NotificationCenter.default.addObserver(
            forName: .AVPlayerItemDidPlayToEndTime,
            object: item,
            queue: .main
        ) { [weak self] _ in
            Task { @MainActor [weak self] in
                self?.handleTrackEnd(token: token)
            }
        }
        player.replaceCurrentItem(with: item)
        statusObservation = item.observe(\.status, options: [.new]) { [weak self] item, _ in
            Task { @MainActor [weak self] in
                self?.handleItemStatus(item, token: token)
            }
        }
        if item.status == .readyToPlay {
            handleItemStatus(item, token: token)
        }
        if let seconds = Optional(item.duration.seconds), seconds.isFinite, seconds > 0 {
            duration = seconds
        }
        updateNowPlayingInfo(force: true)
    }

    private func handleItemStatus(_ item: AVPlayerItem, token: UUID) {
        guard token == sourceToken, item === currentItem else { return }
        switch item.status {
        case .readyToPlay:
            isBuffering = false
            let itemDuration = item.duration.seconds
            if itemDuration.isFinite, itemDuration > 0 {
                duration = itemDuration
            }
            guard !hasStartedCurrentItem else { return }
            hasStartedCurrentItem = true
            let target = min(
                max(pendingSeekPosition, 0),
                max(duration - 0.25, 0)
            )
            if target > 1 {
                player.seek(
                    to: CMTime(seconds: target, preferredTimescale: 600),
                    toleranceBefore: .zero,
                    toleranceAfter: .zero
                ) { [weak self] _ in
                    Task { @MainActor [weak self] in
                        guard let self, token == self.sourceToken else { return }
                        self.player.play()
                        self.isPlaying = true
                    }
                }
            } else {
                player.play()
                isPlaying = true
            }
        case .failed:
            isBuffering = false
            isPlaying = false
            errorText = item.error?.localizedDescription ?? "音频无法播放。"
        case .unknown:
            break
        @unknown default:
            break
        }
    }

    private func handleTrackEnd(token: UUID) {
        guard token == sourceToken else { return }
        if repeatMode == .one {
            seek(to: 0)
            player.play()
            isPlaying = true
            return
        }
        advance(automatic: true)
    }

    private func advance(automatic: Bool) {
        guard !queue.isEmpty else { return }
        if queueIndex + 1 < queue.count {
            queueIndex += 1
            startCurrentTrack()
            return
        }
        if repeatMode == .all {
            queueIndex = 0
            startCurrentTrack()
            return
        }
        if automatic {
            isPlaying = false
            currentTime = duration
            updateNowPlayingInfo(force: true)
        }
    }

    private func clearItemObservers() {
        statusObservation?.invalidate()
        statusObservation = nil
        if let endObserver {
            NotificationCenter.default.removeObserver(endObserver)
            self.endObserver = nil
        }
        currentItem = nil
    }

    private func installObservers() {
        timeObserver = player.addPeriodicTimeObserver(
            forInterval: CMTime(seconds: 0.5, preferredTimescale: 600),
            queue: .main
        ) { [weak self] time in
            Task { @MainActor [weak self] in
                self?.handleTimeUpdate(time)
            }
        }
        timeControlObservation = player.observe(\.timeControlStatus, options: [.new]) { [weak self] player, _ in
            Task { @MainActor [weak self] in
                guard let self else { return }
                switch player.timeControlStatus {
                case .playing:
                    self.isPlaying = true
                    self.isBuffering = false
                case .waitingToPlayAtSpecifiedRate:
                    self.isBuffering = true
                case .paused:
                    self.isPlaying = false
                @unknown default:
                    break
                }
            }
        }
        interruptionObserver = NotificationCenter.default.addObserver(
            forName: AVAudioSession.interruptionNotification,
            object: AVAudioSession.sharedInstance(),
            queue: .main
        ) { [weak self] note in
            Task { @MainActor [weak self] in
                self?.handleInterruption(note)
            }
        }
        routeChangeObserver = NotificationCenter.default.addObserver(
            forName: AVAudioSession.routeChangeNotification,
            object: AVAudioSession.sharedInstance(),
            queue: .main
        ) { [weak self] note in
            Task { @MainActor [weak self] in
                self?.handleRouteChange(note)
            }
        }
        resignObserver = NotificationCenter.default.addObserver(
            forName: UIApplication.willResignActiveNotification,
            object: nil,
            queue: .main
        ) { [weak self] _ in
            Task { @MainActor [weak self] in
                self?.persistCurrentPosition()
            }
        }
    }

    private func handleTimeUpdate(_ time: CMTime) {
        guard current != nil else { return }
        let seconds = time.seconds
        if seconds.isFinite, seconds >= 0 {
            currentTime = seconds
        }
        if let item = currentItem {
            let itemDuration = item.duration.seconds
            if itemDuration.isFinite, itemDuration > 0 {
                duration = itemDuration
            }
        }
        let now = ProcessInfo.processInfo.systemUptime
        if now - lastNowPlayingUpdate >= 0.8 {
            lastNowPlayingUpdate = now
            updateNowPlayingInfo()
        }
    }

    private func handleInterruption(_ note: Notification) {
        guard let info = note.userInfo,
            let rawType = info[AVAudioSessionInterruptionTypeKey] as? UInt,
            let type = AVAudioSession.InterruptionType(rawValue: rawType)
        else { return }
        switch type {
        case .began:
            wasPlayingBeforeInterruption = isPlaying
            pause()
        case .ended:
            let options = info[AVAudioSessionInterruptionOptionKey] as? UInt ?? 0
            if wasPlayingBeforeInterruption,
                options & AVAudioSession.InterruptionOptions.shouldResume.rawValue != 0
            {
                resume()
            }
            wasPlayingBeforeInterruption = false
        @unknown default:
            break
        }
    }

    private func fetchLyrics(for track: MusicTrack) {
        lyricsTask?.cancel()
        lyricsTask = nil
        lyricsText = nil
        if let localLyricsURL = track.localLyricsURL {
            let attrs = try? FileManager.default.attributesOfItem(atPath: localLyricsURL.path)
            let mtime = (attrs?[.modificationDate] as? Date)?.timeIntervalSince1970 ?? 0
            let localKey = "local|\(localLyricsURL.path)|\(Int64(mtime))"
            if let cached = MusicLyricsCache.shared.cached(trackId: localKey, revision: "local") {
                V5PerfCounters.bump("lyrics_local_cache_hit")
                lyricsText = cached.isEmpty ? nil : cached
                return
            }
            lyricsTask = Task { @MainActor [weak self] in
                let text = await Task.detached(priority: .utility) {
                    try? String(contentsOf: localLyricsURL, encoding: .utf8)
                }.value
                guard !Task.isCancelled, let self, self.current?.id == track.id else { return }
                let resolved = text ?? ""
                MusicLyricsCache.shared.store(resolved, trackId: localKey, revision: "local")
                self.lyricsText = resolved.isEmpty ? nil : resolved
            }
            return
        }
        // 下载副本（本地记录）没有 albumId/trackIndex，但 sourceTrackId 仍指向远端曲目；
        // 用 v5TrackUid / uid / sourceTrackId 任意一个都能按 track_id 取歌词。
        let fallbackId = [track.v5TrackUid, track.uid, track.sourceTrackId]
            .compactMap { $0?.trimmingCharacters(in: .whitespacesAndNewlines) }
            .first { !$0.isEmpty }
        let trackId: String
        if let fallbackId {
            trackId = fallbackId
        } else if track.albumId != nil, track.trackIndex != nil {
            trackId = track.id
        } else {
            return
        }
        // 歌词缓存 key = trackId + 当前 audio revision；同歌重复播放/切回立即显示。
        let revision = V5RevisionStore.shared.audio
        if let cached = MusicLyricsCache.shared.cached(trackId: trackId, revision: revision) {
            V5PerfCounters.bump("lyrics_cache_hit")
            lyricsText = cached.isEmpty ? nil : cached
            return
        }
        V5PerfCounters.bump("lyrics_engine_fetch")
        lyricsTask = Task { @MainActor [weak self] in
            var request: [String: Any] = [
                "action": "v5_audio_lyrics",
                "track_id": trackId,
            ]
            if let albumId = track.albumId { request["album_id"] = albumId }
            if let trackIndex = track.trackIndex { request["track_index"] = trackIndex }
            let result = await TelegramEngineClient.call(
                request,
                as: OnboardingAudioLyrics.self
            )
            guard !Task.isCancelled, let self, self.current?.id == track.id else { return }
            if case .success(let value) = result {
                let text = value.lyrics ?? ""
                MusicLyricsCache.shared.store(text, trackId: trackId, revision: revision)
                self.lyricsText = value.lyrics
            }
        }
    }

    private func handleRouteChange(_ note: Notification) {
        guard let info = note.userInfo,
            let rawReason = info[AVAudioSessionRouteChangeReasonKey] as? UInt,
            let reason = AVAudioSession.RouteChangeReason(rawValue: rawReason)
        else { return }
        if reason == .oldDeviceUnavailable {
            pause()
        }
    }

    private func recordRecent(_ track: MusicTrack) {
        recentTracks.removeAll { $0.id == track.id }
        recentTracks.insert(track, at: 0)
        if recentTracks.count > 30 {
            recentTracks.removeLast(recentTracks.count - 30)
        }
        let snapshot = recentTracks
        persistenceQueue.async {
            if let data = try? JSONEncoder().encode(snapshot) {
                UserDefaults.standard.set(data, forKey: "wenman.audio.recent.v1")
            }
        }
    }

    private func loadPersistedState() {
        // 1.0 的逐曲续播位置是旧行为：升级后不再读取，顺手清掉旧数据。
        UserDefaults.standard.removeObject(forKey: AudioPlaybackStorage.legacyPositionsKey)
        if let raw = UserDefaults.standard.string(forKey: "wenman.audio.repeat.v1"),
            let value = AudioRepeatMode(rawValue: raw)
        {
            repeatMode = value
        }
        isShuffle = UserDefaults.standard.bool(forKey: "wenman.audio.shuffle.v1")
        if let data = UserDefaults.standard.data(forKey: "wenman.audio.recent.v1"),
            let tracks = try? JSONDecoder().decode([MusicTrack].self, from: data)
        {
            recentTracks = tracks
        }
        restorePlaybackContext()
        persistPlaybackContext()
    }

    private func savePreferences() {
        UserDefaults.standard.set(repeatMode.rawValue, forKey: "wenman.audio.repeat.v1")
        UserDefaults.standard.set(isShuffle, forKey: "wenman.audio.shuffle.v1")
    }

    /// 冷启动后恢复上次的曲目、专辑/队列上下文；不恢复播放秒数。
    private func restorePlaybackContext() {
        isRestoringContext = true
        defer { isRestoringContext = false }

        if let data = UserDefaults.standard.data(forKey: AudioPlaybackStorage.contextKey),
            let context = try? JSONDecoder().decode(PersistedPlaybackContext.self, from: data)
        {
            // 冷启动先只恢复当前曲目，队列只保存 ID，等曲库加载完成后再解析。
            // 这样启动时不会在主线程解码包含封面大字段的整份队列。
            queue = [context.current]
            originalQueue = [context.current]
            queueIndex = 0
            current = context.current
            duration = max(context.current.durationSecs, 0)
            currentTime = 0
            pendingSeekPosition = 0
            pendingPlaybackQueue = PendingPlaybackQueue(
                currentID: context.current.id,
                queueIDs: context.queueIDs.isEmpty ? [context.current.id] : context.queueIDs,
                queueIndex: context.queueIndex,
                originalQueueIDs: context.originalQueueIDs
            )
            refreshCurrentVersions()
            prepareNowPlayingArtwork(for: context.current)
            return
        }

        // 旧版本只保存了最近播放：升级后的第一次启动用最近第一首兜底。
        if let last = recentTracks.first {
            queue = [last]
            originalQueue = [last]
            queueIndex = 0
            current = last
            duration = max(last.durationSecs, 0)
            currentTime = 0
            pendingSeekPosition = 0
            refreshCurrentVersions()
            prepareNowPlayingArtwork(for: last)
        }
    }

    /// 保存上次曲目和专辑/队列上下文；位置只保留在当前会话内，不跨启动保存。
    private func persistPlaybackContext() {
        guard !isRestoringContext else { return }
        let context: PersistedPlaybackContext?
        if let pendingPlaybackQueue, let current {
            // 队列尚未解析完（或还没遇到曲库更新）时，保持原来保存的队列 ID，
            // 避免把临时只有当前曲目的队列写回并丢掉上下文。
            context = PersistedPlaybackContext(
                current: current,
                queueIDs: pendingPlaybackQueue.queueIDs,
                queueIndex: pendingPlaybackQueue.queueIndex,
                originalQueueIDs: pendingPlaybackQueue.originalQueueIDs
            )
        } else {
            context = current.map {
                PersistedPlaybackContext(
                    current: $0,
                    queueIDs: queue.map(\.id),
                    queueIndex: queueIndex,
                    originalQueueIDs: originalQueue.map(\.id)
                )
            }
        }
        persistenceQueue.async {
            if let context {
                if let data = try? JSONEncoder().encode(context) {
                    UserDefaults.standard.set(data, forKey: AudioPlaybackStorage.contextKey)
                }
            } else {
                UserDefaults.standard.removeObject(forKey: AudioPlaybackStorage.contextKey)
            }
        }
    }

    /// 曲库加载完成后，把保存的队列 ID 还原成完整曲目对象。
    private func resolvePendingPlaybackQueue(using tracks: [MusicTrack]) {
        guard let pending = pendingPlaybackQueue,
            let snapshot = current,
            snapshot.id == pending.currentID,
            !tracks.isEmpty
        else { return }

        let byID = Dictionary(
            tracks.map { ($0.id, $0) },
            uniquingKeysWith: { first, _ in first }
        )
        var restoredQueue = pending.queueIDs.compactMap { byID[$0] }
        if restoredQueue.isEmpty {
            restoredQueue = [snapshot]
        } else if !restoredQueue.contains(where: { $0.id == snapshot.id }) {
            let insertion = min(max(pending.queueIndex, 0), restoredQueue.count)
            restoredQueue.insert(snapshot, at: insertion)
        }

        var restoredOriginal = pending.originalQueueIDs.compactMap { byID[$0] }
        if restoredOriginal.isEmpty {
            restoredOriginal = restoredQueue
        } else if !restoredOriginal.contains(where: { $0.id == snapshot.id }) {
            let insertion = min(max(pending.queueIndex, 0), restoredOriginal.count)
            restoredOriginal.insert(snapshot, at: insertion)
        }

        let resolvedCurrent = restoredQueue.first(where: { $0.id == snapshot.id }) ?? snapshot
        let resolvedIndex =
            restoredQueue.firstIndex(where: { $0.id == snapshot.id }) ?? 0

        isRestoringContext = true
        queue = restoredQueue
        originalQueue = restoredOriginal
        queueIndex = resolvedIndex
        current = resolvedCurrent
        pendingPlaybackQueue = nil
        if player.currentItem == nil {
            duration = max(resolvedCurrent.durationSecs, 0)
        }
        isRestoringContext = false
        refreshCurrentVersions()
        persistPlaybackContext()
    }

    private func configureAudioSession() {
        let session = AVAudioSession.sharedInstance()
        try? session.setCategory(.playback, mode: .default, options: [])
        try? session.setActive(true)
        UIApplication.shared.beginReceivingRemoteControlEvents()
    }

    private func configureRemoteCommands() {
        let center = MPRemoteCommandCenter.shared()
        center.playCommand.isEnabled = true
        center.pauseCommand.isEnabled = true
        center.togglePlayPauseCommand.isEnabled = true
        center.nextTrackCommand.isEnabled = true
        center.previousTrackCommand.isEnabled = true
        center.changePlaybackPositionCommand.isEnabled = true

        commandTokens.append(center.playCommand.addTarget { [weak self] _ in
            Task { @MainActor [weak self] in self?.resume() }
            return .success
        })
        commandTokens.append(center.pauseCommand.addTarget { [weak self] _ in
            Task { @MainActor [weak self] in self?.pause() }
            return .success
        })
        commandTokens.append(center.togglePlayPauseCommand.addTarget { [weak self] _ in
            Task { @MainActor [weak self] in self?.togglePlayPause() }
            return .success
        })
        commandTokens.append(center.nextTrackCommand.addTarget { [weak self] _ in
            Task { @MainActor [weak self] in self?.nextTrack() }
            return .success
        })
        commandTokens.append(center.previousTrackCommand.addTarget { [weak self] _ in
            Task { @MainActor [weak self] in self?.previousTrack() }
            return .success
        })
        commandTokens.append(center.changePlaybackPositionCommand.addTarget { [weak self] event in
            guard let event = event as? MPChangePlaybackPositionCommandEvent else {
                return .commandFailed
            }
            Task { @MainActor [weak self] in self?.seek(to: event.positionTime) }
            return .success
        })
    }

    private func prepareNowPlayingArtwork(for track: MusicTrack) {
        guard nowPlayingArtworkKey != track.id else { return }
        nowPlayingArtworkKey = track.id
        nowPlayingArtwork = nil
        artworkTask?.cancel()
        prefetchNeighborArtwork(around: track)
        artworkTask = Task { @MainActor [weak self] in
            async let smallImage = MusicArtworkLoader.shared.load(
                coverThumb: track.coverThumb,
                localURL: track.localArtworkURL,
                maxPixel: 512,
                priority: .high
            )
            async let largeImage = MusicArtworkLoader.shared.load(
                coverThumb: track.coverThumb,
                localURL: track.localArtworkURL,
                maxPixel: 1024,
                priority: .high
            )
            async let backdropImage = MusicArtworkLoader.shared.loadBackdrop(
                coverThumb: track.coverThumb,
                localURL: track.localArtworkURL,
                priority: .high
            )
            let image = await smallImage
            guard let self, !Task.isCancelled, self.nowPlayingArtworkKey == track.id else {
                return
            }
            if let image {
                self.nowPlayingArtwork = MPMediaItemArtwork(boundsSize: image.size) { _ in image }
                self.updateNowPlayingInfo(force: true)
            }

            // 提前准备播放页的大封面和预模糊背景，避免打开播放页时在主线程/转场过程中解码。
            _ = await largeImage
            _ = await backdropImage
        }
    }

    /// 预取上一首/下一首的封面变体与模糊背景，切歌时封面直接命中缓存。
    private func prefetchNeighborArtwork(around track: MusicTrack) {
        guard queue.count > 1,
            let index = queue.firstIndex(where: { $0.id == track.id })
        else { return }
        var indices = [index - 1, index + 1]
        if repeatMode == .all, queue.count > 2 {
            indices = indices.map { (($0 % queue.count) + queue.count) % queue.count }
        }
        for neighbor in indices where queue.indices.contains(neighbor) && neighbor != index {
            let item = queue[neighbor]
            // 邻曲只预热 512 + backdrop（.low 后台队列）；1024 只给当前曲目，
            // 避免切歌瞬间同时起 9~11 个大图解码/编码任务抢 CPU。
            MusicArtworkLoader.shared.prefetch(
                coverThumb: item.coverThumb,
                localURL: item.localArtworkURL,
                maxPixel: 512,
                priority: .low
            )
            MusicArtworkLoader.shared.prefetchBackdrop(
                coverThumb: item.coverThumb,
                localURL: item.localArtworkURL,
                priority: .low
            )
        }
    }

    /// 让引擎在当前流之外提前打开上一首/下一首的本地 HTTP 音频流。
    /// 引擎侧 `audio_stream_prefetch` 会保留最多 3 个预取流；真正切歌时
    /// `audio_stream_open` 命中同曲目会直接提升预取流，省掉一次 Telegram
    /// 取消息 + 建服务的等待，同时不会打断正在播放的当前流。
    private func scheduleStreamPrefetch() {
        streamPrefetchTask?.cancel()
        streamPrefetchTask = nil
        guard queue.count > 1, queue.indices.contains(queueIndex) else { return }
        let current = queue[queueIndex]
        var indices: [Int] = []
        if queueIndex + 1 < queue.count {
            indices.append(queueIndex + 1)
        } else if repeatMode == .all, !queue.isEmpty {
            indices.append(0)
        }
        if queueIndex > 0 {
            indices.append(queueIndex - 1)
        } else if repeatMode == .all, queue.count > 1 {
            indices.append(queue.count - 1)
        }
        var seen = Set<String>([current.id])
        let targets: [MusicTrack] = indices.compactMap { index in
            guard queue.indices.contains(index) else { return nil }
            let item = queue[index]
            guard seen.insert(item.id).inserted else { return nil }
            guard item.localURL == nil,
                item.remoteChannelId != nil,
                item.remoteMessageId != nil
            else { return nil }
            return item
        }
        guard !targets.isEmpty else { return }
        streamPrefetchTask = Task.detached(priority: .utility) {
            for item in targets {
                guard !Task.isCancelled,
                    let channelId = item.remoteChannelId,
                    let messageId = item.remoteMessageId
                else { continue }
                let request: [String: Any] = [
                    "action": "audio_stream_prefetch",
                    "channel_id": channelId,
                    "message_id": messageId,
                    "file_name": item.fileName,
                ]
                _ = await TelegramEngineClient.call(
                    request,
                    as: OnboardingAudioStreamInfo.self
                )
            }
        }
    }

    private func updateNowPlayingInfo(force: Bool = false) {
        guard let track = current else {
            MPNowPlayingInfoCenter.default().nowPlayingInfo = nil
            return
        }
        let now = ProcessInfo.processInfo.systemUptime
        if !force, now - lastNowPlayingUpdate < 0.8 {
            return
        }
        lastNowPlayingUpdate = now
        var info: [String: Any] = [
            MPMediaItemPropertyTitle: track.title,
            MPMediaItemPropertyArtist: track.displayArtist,
            MPMediaItemPropertyAlbumTitle: track.displayAlbum,
            MPMediaItemPropertyPlaybackDuration: duration,
            MPNowPlayingInfoPropertyElapsedPlaybackTime: currentTime,
            MPNowPlayingInfoPropertyPlaybackRate: isPlaying ? 1.0 : 0.0,
            MPNowPlayingInfoPropertyDefaultPlaybackRate: 1.0,
        ]
        if let nowPlayingArtwork {
            info[MPMediaItemPropertyArtwork] = nowPlayingArtwork
        }
        if queue.count > 0 {
            info[MPNowPlayingInfoPropertyPlaybackQueueIndex] = queueIndex
            info[MPNowPlayingInfoPropertyPlaybackQueueCount] = queue.count
        }
        MPNowPlayingInfoCenter.default().nowPlayingInfo = info
    }
}

private struct AudioPlaybackError: LocalizedError {
    let message: String
    init(_ message: String) { self.message = message }
    var errorDescription: String? { message }
}
