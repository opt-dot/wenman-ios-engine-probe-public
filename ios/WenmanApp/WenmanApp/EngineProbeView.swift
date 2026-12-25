import SwiftUI
import os

private let logger = Logger(subsystem: "com.wenman.engineprobe", category: "ffi")

struct EngineProbeView: View {
    @State private var engineVersion = "尚未调用"
    @State private var greeting = "等待 Rust FFI 调用"
    @State private var callCount = 0

    var body: some View {
        NavigationStack {
            VStack(alignment: .leading, spacing: 22) {
                Text("文漫 iOS")
                    .font(.system(size: 32, weight: .bold))
                    .frame(maxWidth: .infinity, alignment: .center)

                Text("Rust engine → C ABI → SwiftUI")
                    .font(.subheadline)
                    .foregroundStyle(.secondary)
                    .frame(maxWidth: .infinity, alignment: .center)

                Divider()

                Text("Rust 引擎版本")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                Text(engineVersion)
                    .font(.title3.monospaced())
                    .accessibilityIdentifier("engineVersionLabel")

                Text("Rust 问候结果")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                Text(greeting)
                    .font(.title3)
                    .accessibilityIdentifier("greetingLabel")

                Button {
                    callEngine(reason: "button")
                } label: {
                    Text("调用 Rust FFI")
                        .font(.headline)
                        .frame(maxWidth: .infinity)
                        .padding(.vertical, 8)
                }
                .buttonStyle(.borderedProminent)
                .accessibilityIdentifier("callButton")

                Text("调用次数：\(callCount)")
                    .font(.footnote.monospacedDigit())
                    .foregroundStyle(.secondary)
                    .accessibilityIdentifier("callCountLabel")

                Divider()

                Text("Phase 0B 最小骨架：目前只验证 FFI，不含 Telegram 登录或书库功能。")
                    .font(.footnote)
                    .foregroundStyle(.secondary)
            }
            .padding(24)
            .navigationTitle("文漫")
            .onAppear {
                callEngine(reason: "appear")
            }
        }
    }

    private func callEngine(reason: String) {
        engineVersion = WenmanEngine.version
        greeting = WenmanEngine.greet("文漫 iOS")
        callCount += 1
        logger.info("FFI call reason=\(reason, privacy: .public) count=\(callCount, privacy: .public) version=\(engineVersion, privacy: .public) greeting=\(greeting, privacy: .public)")
    }
}
