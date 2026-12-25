import SwiftUI

enum WenmanPalette {
    static let green = Color(red: 55.0 / 255.0, green: 224.0 / 255.0, blue: 122.0 / 255.0)
}

struct GlassCapsuleFieldModifier: ViewModifier {
    func body(content: Content) -> some View {
        content
            .textFieldStyle(.plain)
            .padding(.horizontal, 22)
            .frame(height: 58)
            .foregroundStyle(Color.white)
            .tint(.white)
            .background(.regularMaterial, in: Capsule())
            .overlay(Capsule().stroke(Color.white.opacity(0.26), lineWidth: 2))
    }
}

extension View {
    func glassCapsuleField() -> some View {
        modifier(GlassCapsuleFieldModifier())
    }
}

/// 圆形毛玻璃确认按钮：
/// 同一根描边路径在“白色对号”和“白色圆环”之间连续插值，
/// 校验成功后圆环变成绿色，再沿同一路径变回绿色对号。
struct CheckCircleButton: View {
    @Binding var state: CheckButtonVisualState
    let accessibilityID: String
    let action: () -> Void

    @State private var morph: CGFloat = 0
    @State private var showLight = false

    private let lineWidth: CGFloat = 5.5

    var body: some View {
        Button(action: action) {
            ZStack {
                Circle()
                    .fill(.ultraThinMaterial)
                Circle()
                    .stroke(Color.white.opacity(0.32), lineWidth: 2)

                CheckMorphShape(progress: morph)
                    .stroke(
                        strokeColor,
                        style: StrokeStyle(
                            lineWidth: lineWidth,
                            lineCap: .round,
                            lineJoin: .round
                        )
                    )
                    .opacity(state == .checking && showLight ? 0.3 : 1)
                    .animation(.easeInOut(duration: 0.25), value: showLight)
                    .animation(.easeInOut(duration: 0.25), value: state)

                if state == .checking && showLight {
                    rotatingLight
                        .transition(.opacity)
                }
            }
            .frame(width: 78, height: 78)
            .contentShape(Circle())
        }
        .buttonStyle(.plain)
        .accessibilityIdentifier(accessibilityID)
        .task(id: state) {
            await animate(for: state)
        }
    }

    private var strokeColor: Color {
        state == .success ? WenmanPalette.green : .white
    }

    private var rotatingLight: some View {
        TimelineView(.animation) { timeline in
            let angle = timeline.date.timeIntervalSinceReferenceDate
                .truncatingRemainder(dividingBy: 2.0) * 180
            Circle()
                .trim(from: 0.08, to: 0.36)
                .stroke(
                    AngularGradient(
                        colors: [.white.opacity(0.05), .white, .white.opacity(0.05)],
                        center: .center
                    ),
                    style: StrokeStyle(lineWidth: 5, lineCap: .round)
                )
                .rotationEffect(.degrees(angle))
                .frame(width: 52, height: 52)
        }
        .animation(.easeInOut(duration: 0.2), value: showLight)
    }

    private func animate(for newState: CheckButtonVisualState) async {
        switch newState {
        case .idle:
            withAnimation(.easeInOut(duration: 0.34)) {
                morph = 0
                showLight = false
            }
        case .checking:
            withAnimation(.easeInOut(duration: 0.42)) {
                morph = 1
            }
            try? await Task.sleep(nanoseconds: 420_000_000)
            if Task.isCancelled { return }
            if state == .checking {
                withAnimation(.easeInOut(duration: 0.22)) {
                    showLight = true
                }
            }
        case .success:
            // 先保持完整圆环并变绿，再把同一路径收回为绿色对号。
            withAnimation(.easeInOut(duration: 0.18)) {
                morph = 1
                showLight = false
            }
            try? await Task.sleep(nanoseconds: 230_000_000)
            if Task.isCancelled { return }
            if state == .success {
                withAnimation(.easeInOut(duration: 0.44)) {
                    morph = 0
                }
            }
        }
    }
}

/// 把对号折线和圆环按相同数量的采样点做路径插值。
/// `progress = 0` 是粗对号，`progress = 1` 是圆环。
struct CheckMorphShape: Shape {
    var progress: CGFloat

    var animatableData: CGFloat {
        get { progress }
        set { progress = newValue }
    }

    func path(in rect: CGRect) -> Path {
        let sampleCount = 120
        let check = Self.checkPoints(in: rect, count: sampleCount)
        let ring = Self.ringPoints(in: rect, count: sampleCount)
        let t = min(max(progress, 0), 1)

        var path = Path()
        for index in 0..<sampleCount {
            let from = check[index]
            let to = ring[index]
            let point = CGPoint(
                x: from.x + (to.x - from.x) * t,
                y: from.y + (to.y - from.y) * t
            )
            if index == 0 {
                path.move(to: point)
            } else {
                path.addLine(to: point)
            }
        }
        return path
    }

    private static func checkPoints(in rect: CGRect, count: Int) -> [CGPoint] {
        let start = CGPoint(x: rect.minX + rect.width * 0.24, y: rect.minY + rect.height * 0.54)
        let corner = CGPoint(x: rect.minX + rect.width * 0.41, y: rect.minY + rect.height * 0.72)
        let end = CGPoint(x: rect.minX + rect.width * 0.77, y: rect.minY + rect.height * 0.29)

        let firstLength = hypot(corner.x - start.x, corner.y - start.y)
        let secondLength = hypot(end.x - corner.x, end.y - corner.y)
        let totalLength = max(firstLength + secondLength, 0.0001)

        var points: [CGPoint] = []
        points.reserveCapacity(count)
        for index in 0..<count {
            let ratio = count > 1 ? CGFloat(index) / CGFloat(count - 1) : 0
            let distance = ratio * totalLength
            if distance <= firstLength {
                let local = firstLength > 0 ? distance / firstLength : 0
                points.append(CGPoint(
                    x: start.x + (corner.x - start.x) * local,
                    y: start.y + (corner.y - start.y) * local
                ))
            } else {
                let local = secondLength > 0 ? (distance - firstLength) / secondLength : 0
                points.append(CGPoint(
                    x: corner.x + (end.x - corner.x) * local,
                    y: corner.y + (end.y - corner.y) * local
                ))
            }
        }
        return points
    }

    private static func ringPoints(in rect: CGRect, count: Int) -> [CGPoint] {
        let center = CGPoint(x: rect.midX, y: rect.midY)
        let radius = min(rect.width, rect.height) * 0.295
        let startAngle = CGFloat.pi * 0.92

        var points: [CGPoint] = []
        points.reserveCapacity(count)
        for index in 0..<count {
            let ratio = count > 1 ? CGFloat(index) / CGFloat(count - 1) : 0
            let angle = startAngle - ratio * 2 * .pi
            points.append(CGPoint(
                x: center.x + CGFloat(cos(Double(angle))) * radius,
                y: center.y + CGFloat(sin(Double(angle))) * radius
            ))
        }
        return points
    }
}
