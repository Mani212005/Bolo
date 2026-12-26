// swift-tools-version: 6.0
import PackageDescription

// FluidAudio's own manifest also builds speech synthesis and downloads a text library.
// scripts/build-parakeet.sh puts this one in its place: speech recognition and Bolo's helper.
let package = Package(
    name: "bolo-parakeet",
    platforms: [.macOS(.v14)],
    targets: [
        .target(
            name: "FluidAudio",
            dependencies: ["MachTaskSelfWrapper"],
            path: "Sources/FluidAudio",
            exclude: [
                "ASR/Canary", "ASR/Cohere", "ASR/LFM3Audio", "ASR/NemotronTranscribeLite", "ASR/Paraformer",
                "ASR/SenseVoice", "ASR/Parakeet/Unified/benchmark.md", "Decision", "Diarizer", "Enhancement",
                "ITN", "Speaker", "TTS", "VAD",
            ]),
        .target(name: "MachTaskSelfWrapper", path: "Sources/MachTaskSelfWrapper", publicHeadersPath: "include"),
        .executableTarget(
            name: "bolo-parakeet", dependencies: ["FluidAudio"], path: "Sources/bolo-parakeet",
            swiftSettings: [.swiftLanguageMode(.v5)]),
    ]
)
