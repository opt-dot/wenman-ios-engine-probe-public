import SwiftUI

enum MusicMotion {
    static let quick = Animation.easeInOut(duration: 0.18)
    static let standard = Animation.easeInOut(duration: 0.24)
    static let lyrics = Animation.easeInOut(duration: 0.3)
    static let lyricsSpring = Animation.spring(
        response: 0.52,
        dampingFraction: 0.78,
        blendDuration: 0.16
    )
    static let press = Animation.spring(response: 0.28, dampingFraction: 0.72)
    static let spring = Animation.spring(response: 0.42, dampingFraction: 0.84)
    static let gentleSpring = Animation.spring(response: 0.5, dampingFraction: 0.88)
}

struct MusicPressButtonStyle: ButtonStyle {
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    var scale: CGFloat = 0.97
    var opacity: CGFloat = 0.9

    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .scaleEffect(reduceMotion ? 1 : (configuration.isPressed ? scale : 1))
            .opacity(reduceMotion ? 1 : (configuration.isPressed ? opacity : 1))
            .animation(reduceMotion ? nil : MusicMotion.press, value: configuration.isPressed)
    }
}

enum MusicHeroID {
    static let nowPlayingArtwork = "wenman.music.hero.nowPlaying"

    static func albumCover(_ albumId: String) -> String {
        "wenman.music.hero.album.\(albumId)"
    }

    static func trackArtwork(_ trackId: String) -> String {
        "wenman.music.hero.track.\(trackId)"
    }
}
