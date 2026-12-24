// swift-tools-version:5.9
// The module's logic alone, for its tests on a Mac: `swift test` here. The app builds it through TrunkerAudio.podspec.
import PackageDescription

let package = Package(
    name: "TrunkerAudioLogic",
    platforms: [.macOS(.v13)],
    targets: [
        .target(name: "TrunkerAudioLogic", path: "Logic"),
        .testTarget(name: "TrunkerAudioLogicTests", dependencies: ["TrunkerAudioLogic"]),
    ]
)
