import SwiftUI
import QuartzCore

enum MusicDebugFlags {
    /// 仅通过 `--wenman-fps-hud` 启动参数显示；正常安装不启用。
    static let showsFPSHUD = CommandLine.arguments.contains("--wenman-fps-hud")
}

final class MusicFPSMonitor: NSObject, ObservableObject {
    @Published private(set) var fps: Int = 0
    @Published private(set) var minFPS: Int = 0

    private var displayLink: CADisplayLink?
    private var frameCount = 0
    private var windowStart: CFTimeInterval = 0
    private var lastTimestamp: CFTimeInterval = 0
    private var recent: [Double] = []

    override init() {
        super.init()
        let link = CADisplayLink(target: self, selector: #selector(tick(_:)))
        link.add(to: .main, forMode: .common)
        displayLink = link
    }

    deinit {
        displayLink?.invalidate()
    }

    @objc private func tick(_ link: CADisplayLink) {
        let timestamp = link.timestamp
        lastTimestamp = timestamp
        frameCount += 1
        if windowStart == 0 {
            windowStart = timestamp
        }
        let elapsed = timestamp - windowStart
        guard elapsed >= 0.5 else { return }
        let value = Double(frameCount) / elapsed
        let rounded = Int(value.rounded())
        fps = rounded
        recent.append(value)
        if recent.count > 4 {
            recent.removeFirst()
        }
        minFPS = Int((recent.min() ?? value).rounded())
        frameCount = 0
        windowStart = timestamp
    }
}

struct MusicFPSDebugHUD: View {
    @StateObject private var monitor = MusicFPSMonitor()

    var body: some View {
        Text("FPS \(monitor.fps) · min \(monitor.minFPS)")
            .font(.system(size: 11, weight: .semibold).monospacedDigit())
            .foregroundStyle(.white)
            .padding(.horizontal, 8)
            .padding(.vertical, 4)
            .background(Color.black.opacity(0.72), in: Capsule())
            .accessibilityElement(children: .ignore)
            .accessibilityLabel("FPS \(monitor.fps), minimum \(monitor.minFPS)")
            .accessibilityIdentifier("musicFPSHUD")
    }
}
