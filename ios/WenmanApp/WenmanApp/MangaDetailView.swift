import SwiftUI
import UIKit

struct MangaCoverView: View {
    @ObservedObject var model: OnboardingModel
    let messageId: Int?
    var coverPath: String? = nil
    let title: String
    let nsfw: Bool
    var cornerRadius: CGFloat = 12
    var fontSize: CGFloat = 34

    private var hidesAdult: Bool {
        nsfw && !model.adultVisible
    }

    var body: some View {
        ZStack {
            RoundedRectangle(cornerRadius: cornerRadius)
                .fill(coverGradient(title))

            if let coverPath,
                let url = WenmanDataPaths.localURL(coverPath),
                let image = UIImage(contentsOfFile: url.path)
            {
                Image(uiImage: image)
                    .resizable()
                    .scaledToFill()
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
                    .clipped()
            } else if let messageId, let path = model.coverPaths[messageId],
                let image = UIImage(contentsOfFile: path)
            {
                Image(uiImage: image)
                    .resizable()
                    .scaledToFill()
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
                    .clipped()
            } else {
                Text(coverInitial(title))
                    .font(.system(size: fontSize, weight: .bold))
                    .foregroundStyle(.white.opacity(0.88))
            }
        }
        .blur(radius: hidesAdult ? 14 : 0)
        .overlay(alignment: .topTrailing) {
            if hidesAdult {
                Text("R18")
                    .font(.caption2.bold())
                    .foregroundStyle(.white)
                    .padding(.horizontal, 7)
                    .padding(.vertical, 3)
                    .background(Color.red.opacity(0.9), in: Capsule())
                    .padding(8)
            }
        }
        .clipShape(RoundedRectangle(cornerRadius: cornerRadius))
        .animation(.easeInOut(duration: 0.2), value: model.adultVisible)
        .task(id: "\(messageId ?? -1)|\(coverPath ?? "")") {
            if coverPath == nil {
                model.requestCover(messageId)
            }
        }
    }

    private func coverInitial(_ title: String) -> String {
        let trimmed = title.trimmingCharacters(in: .whitespacesAndNewlines)
        return trimmed.isEmpty ? "文" : String(trimmed.prefix(1))
    }

    private func coverGradient(_ title: String) -> LinearGradient {
        let palettes: [[Color]] = [
            [Color(red: 0.22, green: 0.32, blue: 0.62), Color(red: 0.12, green: 0.16, blue: 0.35)],
            [Color(red: 0.35, green: 0.20, blue: 0.45), Color(red: 0.15, green: 0.09, blue: 0.28)],
            [Color(red: 0.18, green: 0.40, blue: 0.38), Color(red: 0.08, green: 0.19, blue: 0.22)],
            [Color(red: 0.45, green: 0.29, blue: 0.18), Color(red: 0.23, green: 0.12, blue: 0.08)],
        ]
        let seed = title.unicodeScalars.reduce(0) { ($0 + Int($1.value)) % palettes.count }
        return LinearGradient(
            colors: palettes[seed],
            startPoint: .topLeading,
            endPoint: .bottomTrailing
        )
    }
}

struct MangaVolumeGroup: Identifiable {
    let id: String
    let label: String
    let chapters: [OnboardingWorkChapter]
    let coverMessageId: Int?
    let directRead: Bool
    let pageCount: Int?
}

private struct MangaDownloadQueue {
    let total: Int
    var done: Int
}

struct MangaWorkDetailView: View {
    let work: OnboardingWorkInfo
    @ObservedObject var model: OnboardingModel
    @Environment(\.dismiss) private var dismiss

    @State private var detail: OnboardingWorkDetail?
    @State private var loadError: String?
    @State private var descOpen = false
    @State private var openGroups: Set<String> = []
    @State private var showAllGroups: Set<String> = []
    @State private var busyChapterId: String?
    @State private var queue: MangaDownloadQueue?
    @State private var downloadError: String?
    @State private var readingLaunch: ReaderLaunch?

    private var chapters: [OnboardingWorkChapter] {
        guard let detail else { return [] }
        return combinedChapters(detail)
    }

    private var groups: [MangaVolumeGroup] {
        guard let detail else { return [] }
        return makeGroups(detail)
    }

    private var readerUnits: [ReaderUnit] {
        makeReaderUnits()
    }

    private var offlineIds: Set<String> {
        Set(model.downloadedUnits.map(\.id))
    }

    private var pendingChapters: [OnboardingWorkChapter] {
        chapters.filter { !offlineIds.contains(chapterKey($0)) }
    }

    private var resumeInfo: (index: Int, page: Int)? {
        guard let progress = model.progress(for: work.workId) else {
            return nil
        }
        let units = readerUnits
        guard let index = units.firstIndex(where: { $0.id == progress.unitId }) else {
            return nil
        }
        let page = min(max(0, progress.pageIndex), max(0, units[index].pageCount - 1))
        return (index, page)
    }

    private var offlineCount: Int {
        chapters.filter { offlineIds.contains(chapterKey($0)) }.count
    }

    var body: some View {
        ZStack {
            Color.black.ignoresSafeArea()
            ScrollView {
                VStack(alignment: .leading, spacing: 16) {
                    topBar
                    header
                    if let detail {
                        descriptionSection(detail)
                        actionButtons
                        if let downloadError {
                            Text(downloadError)
                                .font(.footnote)
                                .foregroundStyle(.red)
                        }
                        if let queue {
                            Text("正在下载 \(queue.done)/\(queue.total) 话…")
                                .font(.footnote)
                                .foregroundStyle(.secondary)
                        }
                        chapterSection(detail)
                    } else if let loadError {
                        Text(loadError)
                            .font(.footnote)
                            .foregroundStyle(.red)
                            .padding(.top, 12)
                    } else {
                        ProgressView()
                            .tint(.white)
                            .frame(maxWidth: .infinity)
                            .padding(.top, 30)
                    }
                }
                .padding(20)
                .padding(.bottom, 24)
            }
        }
        .statusBar(hidden: true)
        .persistentSystemOverlays(.hidden)
        .preferredColorScheme(.dark)
        .task(id: work.workId) {
            await loadDetail()
        }
        .fullScreenCover(item: $readingLaunch) { launch in
            MangaReaderView(model: model, launch: launch)
        }
    }

    private var topBar: some View {
        HStack {
            Button {
                dismiss()
            } label: {
                Image(systemName: "chevron.left")
                    .font(.system(size: 18, weight: .semibold))
                    .foregroundStyle(.white)
                    .padding(8)
            }
            .buttonStyle(.plain)
            .accessibilityIdentifier("workDetailBackButton")
            Spacer()
            Text(work.typeLabel)
                .font(.footnote)
                .foregroundStyle(.secondary)
        }
    }

    private var header: some View {
        HStack(alignment: .top, spacing: 16) {
            MangaCoverView(
                model: model,
                messageId: work.coverMessageId,
                coverPath: detail?.coverPath ?? work.coverPath,
                title: work.title,
                nsfw: work.nsfw
            )
            .frame(width: 112, height: 160)
            .clipped()
            .clipShape(RoundedRectangle(cornerRadius: 12, style: .continuous))

            VStack(alignment: .leading, spacing: 8) {
                Text(detail?.title ?? work.title)
                    .font(.system(size: 22, weight: .bold))
                    .foregroundStyle(.white)
                    .fixedSize(horizontal: false, vertical: true)
                if let author = detail?.author ?? work.author, !author.isEmpty {
                    Text(author)
                        .font(.subheadline)
                        .foregroundStyle(.secondary)
                }
                if let year = detail?.year {
                    Text("\(year)")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
                let genres = (detail?.genres ?? []).filter { !$0.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty }
                if !genres.isEmpty {
                    Text(genres.prefix(4).joined(separator: " · ") + (genres.count > 4 ? " · +\(genres.count - 4)" : ""))
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                }
                Text(headerMeta)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
    }

    private var headerMeta: String {
        var parts: [String] = [work.typeLabel]
        if work.nsfw {
            parts.append("R18")
        }
        if let detail {
            let allChapters = chapters
            if allChapters.isEmpty {
                parts.append(detail.chapterMode ? "\(detail.chapterCount) 话" : "\(detail.volumeCount) 卷")
            } else if detail.chapterMode {
                parts.append("\(groups.count) 话")
            } else {
                parts.append("\(groups.count) 卷 · \(allChapters.count) 话")
            }
            parts.append("已离线 \(offlineCount) 话")
        } else {
            parts.append(work.countLabel)
        }
        return parts.joined(separator: " · ")
    }

    @ViewBuilder
    private func descriptionSection(_ detail: OnboardingWorkDetail) -> some View {
        if let description = detail.description, !description.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            VStack(alignment: .leading, spacing: 6) {
                Text(description)
                    .font(.footnote)
                    .foregroundStyle(.secondary)
                    .lineSpacing(4)
                    .lineLimit(descOpen ? nil : 5)
                Button(descOpen ? "收起" : "展开") {
                    descOpen.toggle()
                }
                .font(.caption)
                .foregroundStyle(.white)
                .buttonStyle(.plain)
            }
        }
    }

    private var actionButtons: some View {
        VStack(spacing: 10) {
            Button {
                startReading()
            } label: {
                HStack(spacing: 8) {
                    Image(systemName: "play.fill")
                        .font(.caption)
                    Text(primaryButtonTitle)
                        .font(.subheadline.bold())
                }
                .foregroundStyle(.white)
                .frame(maxWidth: .infinity)
                .frame(height: 48)
                .background(
                    primaryButtonEnabled ? WenmanPalette.green.opacity(0.78) : Color.white.opacity(0.12),
                    in: Capsule()
                )
            }
            .buttonStyle(.plain)
            .disabled(!primaryButtonEnabled)
            .accessibilityIdentifier("mangaStartReadingButton")

            Button {
                Task {
                    await downloadMany(chapters)
                }
            } label: {
                Text(downloadButtonTitle)
                    .font(.footnote)
                    .foregroundStyle(.white)
                    .frame(maxWidth: .infinity)
                    .frame(height: 42)
                    .background(Color.white.opacity(0.10), in: Capsule())
            }
            .buttonStyle(.plain)
            .disabled(queue != nil || busyChapterId != nil || pendingChapters.isEmpty)
            .opacity(queue != nil || busyChapterId != nil || pendingChapters.isEmpty ? 0.5 : 1)
            .accessibilityIdentifier("mangaDownloadAllButton")
        }
    }

    private var primaryButtonEnabled: Bool {
        !readerUnits.isEmpty
    }

    private var primaryButtonTitle: String {
        if let resumeInfo {
            return "继续阅读 · 第 \(resumeInfo.page + 1) 页"
        }
        return "开始阅读"
    }

    private var downloadButtonTitle: String {
        if let queue {
            return "正在下载 \(queue.done)/\(queue.total) 话…"
        }
        if pendingChapters.isEmpty {
            return "已全部缓存"
        }
        return "下载未缓存（\(pendingChapters.count) 话）"
    }

    @ViewBuilder
    private func chapterSection(_ detail: OnboardingWorkDetail) -> some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack(alignment: .firstTextBaseline) {
                Text(detail.chapterMode ? "话" : "卷")
                    .font(.headline)
                    .foregroundStyle(.white)
                Spacer()
                Text(detail.chapterMode ? "每话各自成册" : "点封面展开话")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            .padding(.top, 4)

            if groups.isEmpty {
                Text("暂无章节信息。")
                    .font(.subheadline)
                    .foregroundStyle(.secondary)
            } else {
                ForEach(groups) { group in
                    volumeGroupCard(group)
                }
            }
        }
    }

    private func volumeGroupCard(_ group: MangaVolumeGroup) -> some View {
        let expanded = openGroups.contains(group.id)
        let isDownloadedAll = group.chapters.allSatisfy { offlineIds.contains(chapterKey($0)) }
        let groupOffline = group.chapters.filter { offlineIds.contains(chapterKey($0)) }.count

        return VStack(spacing: 8) {
            HStack(alignment: .center, spacing: 12) {
                Button {
                    if group.directRead, let first = group.chapters.first {
                        openChapter(first)
                    } else {
                        if expanded {
                            openGroups.remove(group.id)
                        } else {
                            openGroups.insert(group.id)
                        }
                    }
                } label: {
                    HStack(alignment: .center, spacing: 12) {
                        MangaCoverView(
                            model: model,
                            messageId: group.coverMessageId ?? work.coverMessageId,
                            title: group.label,
                            nsfw: work.nsfw,
                            cornerRadius: 10,
                            fontSize: 22
                        )
                        .frame(width: 58, height: 80)
                        .clipped()
                        .clipShape(RoundedRectangle(cornerRadius: 10, style: .continuous))

                        VStack(alignment: .leading, spacing: 4) {
                            Text(group.label)
                                .font(.subheadline.bold())
                                .foregroundStyle(.white)
                                .lineLimit(2)
                                .multilineTextAlignment(.leading)
                            Text(groupSubtitle(group, offline: groupOffline))
                                .font(.caption)
                                .foregroundStyle(.secondary)
                                .lineLimit(1)
                        }
                        Spacer()
                        if !group.directRead {
                            Image(systemName: expanded ? "chevron.down" : "chevron.right")
                                .font(.caption.bold())
                                .foregroundStyle(.secondary)
                        }
                    }
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)

                Button {
                    Task {
                        await downloadMany(group.chapters)
                    }
                } label: {
                    if let busyChapterId, group.chapters.contains(where: { chapterKey($0) == busyChapterId }) {
                        ProgressView()
                            .tint(.white)
                            .frame(width: 38, height: 38)
                    } else {
                        Image(systemName: isDownloadedAll ? "checkmark.circle.fill" : "arrow.down.circle")
                            .font(.system(size: 22))
                            .foregroundStyle(isDownloadedAll ? WenmanPalette.green : .white)
                            .frame(width: 38, height: 38)
                    }
                }
                .buttonStyle(.plain)
                .disabled(
                    isDownloadedAll || queue != nil || busyChapterId != nil || group.chapters.isEmpty
                )
                .opacity(isDownloadedAll || queue != nil || busyChapterId != nil ? 0.6 : 1)
                .accessibilityIdentifier("downloadGroup-\(group.id)")
            }

            if expanded && !group.directRead {
                let shown = showAllGroups.contains(group.id)
                    ? group.chapters
                    : Array(group.chapters.prefix(30))
                VStack(spacing: 6) {
                    ForEach(shown) { chapter in
                        chapterRow(chapter)
                    }
                    if group.chapters.count > shown.count {
                        Button("显示全部 \(group.chapters.count) 话") {
                            showAllGroups.insert(group.id)
                        }
                        .font(.footnote)
                        .foregroundStyle(.white)
                        .padding(.top, 4)
                        .buttonStyle(.plain)
                    }
                }
                .padding(.top, 2)
            }
        }
        .padding(12)
        .background(.ultraThinMaterial, in: RoundedRectangle(cornerRadius: 14))
    }

    private func groupSubtitle(_ group: MangaVolumeGroup, offline: Int) -> String {
        if group.directRead {
            if let pageCount = group.pageCount, pageCount > 0 {
                return "\(pageCount) 页" + (offline > 0 ? " · 已离线" : "")
            }
            return offline > 0 ? "已离线" : "未缓存"
        }
        return "\(group.chapters.count) 话 · 已离线 \(offline) 话"
    }

    private func chapterRow(_ chapter: OnboardingWorkChapter) -> some View {
        let downloaded = offlineIds.contains(chapterKey(chapter))
        let busy = busyChapterId == chapterKey(chapter)
        return HStack(spacing: 10) {
            Button {
                openChapter(chapter)
            } label: {
                HStack(spacing: 8) {
                    Text(chapterLabel(chapter))
                        .font(.subheadline)
                        .foregroundStyle(.white)
                        .lineLimit(1)
                    Spacer()
                    Text("\(chapter.pageCount) 页" + (downloaded ? " · 已离线" : ""))
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                }
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)

            Button {
                Task {
                    await downloadOne(chapter)
                }
            } label: {
                if busy {
                    ProgressView()
                        .tint(.white)
                        .frame(width: 32, height: 32)
                } else {
                    Image(systemName: downloaded ? "checkmark.circle.fill" : "arrow.down.circle")
                        .font(.system(size: 20))
                        .foregroundStyle(downloaded ? WenmanPalette.green : .secondary)
                        .frame(width: 32, height: 32)
                }
            }
            .buttonStyle(.plain)
            .disabled(downloaded || busy || queue != nil || busyChapterId != nil)
            .accessibilityIdentifier("downloadChapter-\(chapterKey(chapter))")
        }
        .padding(.vertical, 2)
    }

    private func combinedChapters(_ detail: OnboardingWorkDetail) -> [OnboardingWorkChapter] {
        var result = detail.chapters
        for volume in detail.volumes where volume.messageId != 0 {
            if result.contains(where: {
                $0.channelId == volume.channelId && $0.messageId == volume.messageId
            }) {
                continue
            }
            result.append(OnboardingWorkChapter(
                chapterNo: nil,
                title: volume.title,
                volumeNo: volume.volumeNo,
                channelId: volume.channelId,
                messageId: volume.messageId,
                pageCount: volume.pageCount,
                size: volume.size,
                coverMessageId: volume.coverMessageId
            ))
        }
        return result.sorted { lhs, rhs in
            let leftVolume = lhs.volumeNo ?? Int.max
            let rightVolume = rhs.volumeNo ?? Int.max
            if leftVolume != rightVolume {
                return leftVolume < rightVolume
            }
            let leftChapter = lhs.chapterNo ?? Double.greatestFiniteMagnitude
            let rightChapter = rhs.chapterNo ?? Double.greatestFiniteMagnitude
            if leftChapter != rightChapter {
                return leftChapter < rightChapter
            }
            return lhs.messageId < rhs.messageId
        }
    }

    private func makeGroups(_ detail: OnboardingWorkDetail) -> [MangaVolumeGroup] {
        let allChapters = chapters
        if detail.chapterMode {
            return allChapters.map { chapter in
                MangaVolumeGroup(
                    id: "c:\(chapter.channelId):\(chapter.messageId)",
                    label: chapterLabel(chapter),
                    chapters: [chapter],
                    coverMessageId: chapter.coverMessageId,
                    directRead: true,
                    pageCount: chapter.pageCount
                )
            }
        }
        var byVolume: [Int?: [OnboardingWorkChapter]] = [:]
        for chapter in allChapters {
            byVolume[chapter.volumeNo, default: []].append(chapter)
        }
        var seen = Set<Int?>()
        var groups: [MangaVolumeGroup] = []
        for volume in detail.volumes {
            let key: Int? = volume.volumeNo
            seen.insert(key)
            let groupChapters = byVolume[key] ?? []
            let label = volumeLabel(volume: volume, detail: detail)
            groups.append(MangaVolumeGroup(
                id: "v:\(volume.volumeNo)",
                label: label,
                chapters: groupChapters,
                coverMessageId: volume.coverMessageId ?? groupChapters.first?.coverMessageId ?? work.coverMessageId,
                directRead: groupChapters.count <= 1,
                pageCount: groupChapters.first?.pageCount ?? volume.pageCount
            ))
        }
        let extraKeys = byVolume.keys.filter { !seen.contains($0) }.sorted { lhs, rhs in
            switch (lhs, rhs) {
            case let (left?, right?):
                return left < right
            case (nil, _):
                return false
            case (_, nil):
                return true
            }
        }
        for key in extraKeys {
            let groupChapters = byVolume[key] ?? []
            let label = key.map { "第 \($0) 卷" } ?? "未分卷"
            groups.append(MangaVolumeGroup(
                id: "v:\(key.map(String.init) ?? "none")",
                label: label,
                chapters: groupChapters,
                coverMessageId: groupChapters.first?.coverMessageId ?? work.coverMessageId,
                directRead: groupChapters.count <= 1,
                pageCount: groupChapters.first?.pageCount
            ))
        }
        return groups
    }

    private func volumeLabel(volume: OnboardingWorkVolume, detail: OnboardingWorkDetail) -> String {
        let title = volume.title?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        if !title.isEmpty, title != "第\(volume.volumeNo)卷", title != "第 \(volume.volumeNo) 卷" {
            return title
        }
        return "第 \(volume.volumeNo) 卷"
    }

    private func chapterLabel(_ chapter: OnboardingWorkChapter) -> String {
        var head: String
        if let chapterNo = chapter.chapterNo {
            head = "第 \(MangaFormat.number(chapterNo)) 话"
        } else if let volumeNo = chapter.volumeNo {
            head = "第 \(volumeNo) 卷"
        } else {
            head = "章节"
        }
        let title = chapter.title?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        if !title.isEmpty, title != work.title, !title.hasPrefix("第") {
            return "\(head) · \(title)"
        }
        if !title.isEmpty, chapter.chapterNo == nil, let volumeNo = chapter.volumeNo,
            title != "第\(volumeNo)卷", title != "第 \(volumeNo) 卷"
        {
            return "\(head) · \(title)"
        }
        return head
    }

    private func chapterKey(_ chapter: OnboardingWorkChapter) -> String {
        "\(chapter.channelId):\(chapter.messageId)"
    }

    private func makeReaderUnits() -> [ReaderUnit] {
        chapters.map { chapter in
            let key = chapterKey(chapter)
            let downloaded = model.downloadedUnits.first { $0.id == key }
            return ReaderUnit(
                id: key,
                workId: work.workId,
                channelId: chapter.channelId,
                messageId: chapter.messageId,
                volumeNo: chapter.volumeNo,
                chapterNo: chapter.chapterNo,
                title: chapterLabel(chapter),
                pageCount: chapter.pageCount,
                localPath: downloaded?.path
            )
        }
    }

    private func startReading() {
        if let resumeInfo {
            openReader(index: resumeInfo.index, page: resumeInfo.page)
        } else if !readerUnits.isEmpty {
            openReader(index: 0, page: 0)
        }
    }

    private func openChapter(_ chapter: OnboardingWorkChapter) {
        let units = readerUnits
        guard let index = units.firstIndex(where: {
            $0.channelId == chapter.channelId && $0.messageId == chapter.messageId
        }) else {
            return
        }
        var page = 0
        if let progress = model.progress(for: work.workId),
            progress.unitId == units[index].id,
            progress.pageIndex >= 0,
            progress.pageIndex < max(1, units[index].pageCount)
        {
            page = progress.pageIndex
        }
        openReader(index: index, page: page)
    }

    private func openReader(index: Int, page: Int) {
        let units = readerUnits
        guard units.indices.contains(index) else {
            return
        }
        readingLaunch = ReaderLaunch(
            workId: work.workId,
            workTitle: work.title,
            units: units,
            startIndex: index,
            startPage: page
        )
    }

    private func downloadOne(_ chapter: OnboardingWorkChapter) async {
        guard queue == nil, busyChapterId == nil else {
            return
        }
        downloadError = nil
        busyChapterId = chapterKey(chapter)
        defer { busyChapterId = nil }
        let result = await model.downloadChapter(
            workId: work.workId,
            workTitle: work.title,
            chapter: chapter
        )
        if case .failure(let error) = result {
            downloadError = error.message
        }
    }

    private func downloadMany(_ chaptersToDownload: [OnboardingWorkChapter]) async {
        guard queue == nil, busyChapterId == nil else {
            return
        }
        let pending = chaptersToDownload.filter { !offlineIds.contains(chapterKey($0)) }
        guard !pending.isEmpty else {
            return
        }
        downloadError = nil
        queue = MangaDownloadQueue(total: pending.count, done: 0)
        for chapter in pending {
            if offlineIds.contains(chapterKey(chapter)) {
                bumpQueue()
                continue
            }
            busyChapterId = chapterKey(chapter)
            let result = await model.downloadChapter(
                workId: work.workId,
                workTitle: work.title,
                chapter: chapter
            )
            busyChapterId = nil
            if case .failure(let error) = result {
                downloadError = error.message
                break
            }
            bumpQueue()
        }
        busyChapterId = nil
        queue = nil
    }

    private func bumpQueue() {
        guard var current = queue else {
            return
        }
        current.done += 1
        queue = current
    }

    private func loadDetail() async {
        await model.loadDownloadedUnits()
        let result = await TelegramEngineClient.call(
            ["action": "v5_library_work_detail", "work_id": work.workId],
            as: OnboardingWorkDetail.self
        )
        switch result {
        case .success(let value):
            detail = value
        case .failure(let error):
            loadError = error.message
        }
    }
}
