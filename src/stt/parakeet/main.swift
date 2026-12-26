import FluidAudio
import Foundation

// Transcribes recordings with Parakeet while they are spoken. Bolo starts it once and keeps it
// (src/stt/parakeet.rs); scripts/build-parakeet.sh builds it.
//
//   bolo-parakeet <model folder>
//
// In, one JSON line for each message, with `bytes` of 16 kHz mono 16-bit sound right after it:
//   {"op":"audio","id":7,"bytes":1024}
//   {"op":"finish","id":7,"bytes":320}    the rest of the recording; asks for its text
//   {"op":"cancel","id":7,"bytes":0}
// Out, one JSON line each:
//   {"ready":{"ms":412}}
//   {"heard":{"id":7,"text":"...","tokens":[[" Hi",0.32,0.4,0.98]],"ms":48,"peak_mb":71}}
//   {"failed":{"id":7,"error":"..."}}
// A token is its text, start and end in seconds, and how sure the model is of it.
//
// What was said is only ever written to standard output, never to the log.

struct Message: Decodable {
    let op: String
    let id: Int
    let bytes: Int
}

final class Recording {
    let id: Int
    /// Sound that the transcriber has not taken yet.
    var fresh: [Int16] = []
    var isOver = false
    var sound: [Float] = []
    /// The finished windows of `sound`. There is nothing in it before the first pass.
    var windows: BatchWindowReuseContext?

    init(id: Int) { self.id = id }
}

/// Between the thread that reads messages and the one that transcribes.
final class Inbox: @unchecked Sendable {
    /// While a recording goes on it is transcribed again whenever this much was added. Windows
    /// that are finished are not decoded again, so only the end is left when the user stops.
    static let step = 5 * 16_000

    private let changed = NSCondition()
    private var recordings: [Int: Recording] = [:]

    func receive(_ message: Message, _ samples: [Int16]) {
        changed.lock()
        defer { changed.unlock() }
        if message.op == "cancel" {
            recordings[message.id] = nil
            return
        }
        let recording = recordings[message.id] ?? Recording(id: message.id)
        recordings[message.id] = recording
        recording.fresh += samples
        recording.isOver = message.op == "finish"
        changed.signal()
    }

    /// Waits for a recording that needs work. Somebody waits for the ones that are over.
    func next() -> Recording {
        changed.lock()
        defer { changed.unlock() }
        while true {
            let all = recordings.values.sorted { $0.id < $1.id }
            if let next = all.first(where: \.isOver) ?? all.first(where: { $0.fresh.count >= Self.step }) {
                next.sound += next.fresh.lazy.map { Float($0) / 32768 }
                next.fresh = []
                if next.isOver { recordings[next.id] = nil }
                return next
            }
            changed.wait()
        }
    }
}

func readMessages(into inbox: Inbox) {
    var line: UnsafeMutablePointer<CChar>?
    var capacity = 0
    while true {
        let length = getline(&line, &capacity, stdin)
        guard length > 0, let line,
            let message = try? JSONDecoder().decode(Message.self, from: Data(bytes: line, count: length))
        else { break }
        var samples = [Int16](repeating: 0, count: message.bytes / 2)
        guard fread(&samples, 2, samples.count, stdin) == samples.count else { break }
        inbox.receive(message, samples)
    }
    exit(0)  // Bolo is gone.
}

func answer(_ kind: String, _ content: [String: Any]) {
    guard var line = try? JSONSerialization.data(withJSONObject: [kind: content]) else { return }
    line.append(10)
    FileHandle.standardOutput.write(line)
}

func milliseconds(since start: ContinuousClock.Instant) -> Int {
    Int((ContinuousClock.now - start) / .milliseconds(1))
}

/// The most memory this process ever had, as Activity Monitor counts it.
func peakMegabytes() -> Int {
    var usage = rusage_info_v4()
    _ = withUnsafeMutablePointer(to: &usage) {
        $0.withMemoryRebound(to: rusage_info_t?.self, capacity: 1) {
            proc_pid_rusage(getpid(), RUSAGE_INFO_V4, $0)
        }
    }
    return Int(usage.ri_lifetime_max_phys_footprint >> 20)
}

func hundredths(_ value: Double) -> Double { (value * 100).rounded() / 100 }

guard CommandLine.arguments.count == 2 else {
    FileHandle.standardError.write(Data("usage: bolo-parakeet <model folder>\n".utf8))
    exit(2)
}
let started = ContinuousClock.now
let model: AsrModels
do {
    model = try AsrModels.loadLocal(from: URL(fileURLWithPath: CommandLine.arguments[1]), version: .v3)
} catch {
    FileHandle.standardError.write(Data("[parakeet] cannot load the model: \(error)\n".utf8))
    exit(1)
}
let engine = AsrManager(models: model)

func transcribe(_ sound: [Float], _ windows: BatchWindowReuseContext?) async throws -> ASRResult {
    var state = try TdtDecoderState(decoderLayers: await engine.decoderLayerCount)
    return try await engine.transcribe(sound, decoderState: &state, reuse: windows)
}

// The first run is slower than all later ones.
_ = try? await transcribe([Float](repeating: 0, count: 16_000), nil)
let inbox = Inbox()
Thread { readMessages(into: inbox) }.start()
answer("ready", ["ms": milliseconds(since: started)])

while true {
    let recording = inbox.next()
    guard recording.isOver else {
        // More than an hour of windows: each costs only the tokens in it.
        let windows = recording.windows ?? BatchWindowReuseContext(maximumEntries: 4096)
        recording.windows = windows
        _ = try? await transcribe(recording.sound, windows)
        continue
    }
    let start = ContinuousClock.now
    do {
        let result = try await transcribe(recording.sound, recording.windows)
        let tokens = (result.tokenTimings ?? []).map {
            [$0.token, hundredths($0.startTime), hundredths($0.endTime), hundredths(Double($0.confidence))] as [Any]
        }
        answer(
            "heard",
            [
                "id": recording.id, "text": result.text, "tokens": tokens,
                "ms": milliseconds(since: start), "peak_mb": peakMegabytes(),
            ])
    } catch {
        answer("failed", ["id": recording.id, "error": "\(error)"])
    }
}
