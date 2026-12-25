import SwiftUI

struct MangaCacheManagerView: View {
    @ObservedObject var model: OnboardingModel
    @Environment(\.dismiss) private var dismiss

    @State private var usage: OnboardingStorageUsage?
    @State private var confirmingId: String?
    @State private var busyId: String?
    @State private var errorText: String?
    @State private var loading = true

    private var sortedUnits: [DownloadedUnit] {
        model.downloadedUnits.sorted { left, right in
            let byWork = left.workTitle.localizedStandardCompare(right.workTitle)
            if byWork != .orderedSame {
                return byWork == .orderedAscending
            }
            let leftVolume = left.volumeNo ?? Int.max
            let rightVolume = right.volumeNo ?? Int.max
            if leftVolume != rightVolume {
                return leftVolume < rightVolume
            }
            return (left.chapterNo ?? 0) < (right.chapterNo ?? 0)
        }
    }

    var body: some View {
        ZStack {
            Color.black.ignoresSafeArea()
            ScrollView {
                VStack(alignment: .leading, spacing: 14) {
                    topBar

                    VStack(alignment: .leading, spacing: 8) {
                        HStack {
                            Text("已下载")
                                .font(.footnote)
                                .foregroundStyle(.secondary)
                            Spacer()
                            Text("\(model.downloadedUnits.count) 项 · \(MangaFormat.bytes(usage?.downloadsBytes ?? 0))")
                                .font(.footnote)
                                .foregroundStyle(.white)
                        }
                        HStack {
                            Text("阅读页缓存")
                                .font(.footnote)
                                .foregroundStyle(.secondary)
                            Spacer()
                            Text(MangaFormat.bytes(usage?.pageCacheBytes ?? 0))
                                .font(.footnote)
                                .foregroundStyle(.white)
                        }
                        HStack {
                            Text("封面缓存")
                                .font(.footnote)
                                .foregroundStyle(.secondary)
                            Spacer()
                            Text(MangaFormat.bytes(usage?.coversBytes ?? 0))
                                .font(.footnote)
                                .foregroundStyle(.white)
                        }
                    }
                    .padding(16)
                    .background(.ultraThinMaterial, in: RoundedRectangle(cornerRadius: 16))

                    if let errorText {
                        Text(errorText)
                            .font(.footnote)
                            .foregroundStyle(.red)
                    }

                    if loading && model.downloadedUnits.isEmpty {
                        ProgressView()
                            .tint(.white)
                            .frame(maxWidth: .infinity)
                            .padding(.top, 30)
                    } else if sortedUnits.isEmpty {
                        Text("还没有下载任何卷/话。在作品详情里点下载后，会出现在这里，可以逐条释放。")
                            .font(.footnote)
                            .foregroundStyle(.secondary)
                            .padding(.top, 16)
                    } else {
                        VStack(spacing: 8) {
                            ForEach(sortedUnits) { unit in
                                unitRow(unit)
                            }
                        }
                    }

                    Text("释放只删除本机下载副本；云端的 Telegram 频道消息不会改动，之后仍可重新下载或在线阅读。")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .padding(.top, 6)
                }
                .padding(20)
                .padding(.bottom, 24)
            }
        }
        .statusBar(hidden: true)
        .persistentSystemOverlays(.hidden)
        .preferredColorScheme(.dark)
        .task {
            await reload()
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
            .accessibilityIdentifier("cacheManagerBackButton")
            Spacer()
            Text("缓存管理")
                .font(.headline)
                .foregroundStyle(.white)
            Spacer()
            Text("\(sortedUnits.count) 项")
                .font(.footnote)
                .foregroundStyle(.secondary)
        }
    }

    private func unitRow(_ unit: DownloadedUnit) -> some View {
        HStack(alignment: .center, spacing: 10) {
            VStack(alignment: .leading, spacing: 3) {
                Text(unit.workTitle)
                    .font(.footnote.bold())
                    .foregroundStyle(.white)
                    .lineLimit(1)
                Text("\(unitLabel(unit)) · \(MangaFormat.bytes(unit.bytes))\(unit.downloadedAt > 0 ? " · \(MangaFormat.date(unit.downloadedAt))" : "")")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
            }
            Spacer()
            if confirmingId == unit.id {
                HStack(spacing: 6) {
                    Button("取消") {
                        confirmingId = nil
                    }
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .buttonStyle(.plain)
                    Button(busyId == unit.id ? "释放中…" : "确认释放") {
                        Task {
                            await release(unit)
                        }
                    }
                    .font(.caption.bold())
                    .foregroundStyle(.white)
                    .padding(.horizontal, 8)
                    .padding(.vertical, 5)
                    .background(Color.red.opacity(0.72), in: Capsule())
                    .buttonStyle(.plain)
                    .disabled(busyId == unit.id)
                }
            } else {
                Button("释放") {
                    confirmingId = unit.id
                }
                .font(.caption)
                .foregroundStyle(.white)
                .padding(.horizontal, 10)
                .padding(.vertical, 5)
                .background(Color.white.opacity(0.12), in: Capsule())
                .buttonStyle(.plain)
            }
        }
        .padding(12)
        .background(.ultraThinMaterial, in: RoundedRectangle(cornerRadius: 12))
    }

    private func unitLabel(_ unit: DownloadedUnit) -> String {
        if let chapterNo = unit.chapterNo {
            let head = "第 \(MangaFormat.number(chapterNo)) 话"
            if let title = unit.chapterTitle, !title.isEmpty {
                return "\(head) · \(title)"
            }
            return head
        }
        if let volumeNo = unit.volumeNo {
            if let title = unit.chapterTitle, !title.isEmpty {
                return "第 \(volumeNo) 卷 · \(title)"
            }
            return "第 \(volumeNo) 卷"
        }
        if let title = unit.chapterTitle, !title.isEmpty {
            return title
        }
        return "单册"
    }

    private func reload() async {
        loading = true
        await model.loadDownloadedUnits()
        usage = await model.loadStorageUsage()
        loading = false
    }

    private func release(_ unit: DownloadedUnit) async {
        busyId = unit.id
        errorText = nil
        let success = await model.deleteDownload(id: unit.id)
        if !success {
            errorText = "释放失败，请稍后重试。"
        }
        busyId = nil
        confirmingId = nil
        usage = await model.loadStorageUsage()
    }
}
