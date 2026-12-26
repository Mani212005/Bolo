// swift-tools-version: 6.0
import PackageDescription

// FluidAudio's own manifest also builds speech synthesis and downloads a text library.
// scripts/build-parakeet.sh puts this one in its place, with Bolo's helper.
let package = Package(
    name: "bolo-parakeet",
    platforms: [.macOS(.v14)],
    targets: [
        .target(
            name: "FluidAudio",
            dependencies: ["FastClusterWrapper", "MachTaskSelfWrapper"],
            path: "Sources/FluidAudio",
            exclude: ["ASR/Parakeet/Unified/benchmark.md"]),
        .target(name: "FastClusterWrapper", path: "Sources/FastClusterWrapper", publicHeadersPath: "include"),
        .target(name: "MachTaskSelfWrapper", path: "Sources/MachTaskSelfWrapper", publicHeadersPath: "include"),
        .executableTarget(
            name: "bolo-parakeet", dependencies: ["FluidAudio"], path: "Sources/bolo-parakeet",
            swiftSettings: [.swiftLanguageMode(.v5)]),
    ],
    cxxLanguageStandard: .cxx17
)
