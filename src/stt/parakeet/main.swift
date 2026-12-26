import FluidAudio
import Foundation

// Transcribes recordings with Parakeet while they are spoken. Bolo starts it once and keeps it
// (src/stt/parakeet.rs); scripts/build-parakeet.sh builds it.
//
//   bolo-parakeet <model folder>
//
// In, one JSON line for each message, with `bytes` of 16 kHz mono 16-bit sound right after it:
//   {"op":"begin","id":7,"bytes":0,"words":["Korvela"]}    words to listen for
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
    let words: [String]?
}

final class Recording {
    let id: Int
    var words: [String] = []
    /// Sound that the transcriber has not taken yet.
    var fresh: [Int16] = []
    var isOver = false

    // The rest is only for the transcriber.
    /// The sound after the pieces that are transcribed.
    var sound: [Int16] = []
    /// How many samples those pieces had.
    var done = 0
    var texts: [String] = []
    var tokens: [[Any]] = []
    var error: Error?

    init(id: Int) { self.id = id }
}

/// Between the thread that reads messages and the one that transcribes.
final class Inbox: @unchecked Sendable {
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
        recording.words = message.words ?? recording.words
        recording.fresh += samples
        recording.isOver = message.op == "finish"
        changed.signal()
    }

    /// Waits for a recording that has half a second of news or is over. Somebody waits for those.
    func next() -> Recording {
        changed.lock()
        defer { changed.unlock() }
        while true {
            let all = recordings.values.sorted { $0.id < $1.id }
            if let next = all.first(where: \.isOver) ?? all.first(where: { $0.fresh.count >= 8_000 }) {
                next.sound += next.fresh
                next.fresh = []
                if next.isOver { recordings[next.id] = nil }
                return next
            }
            changed.wait()
        }
    }
}

/// Where a recording is cut, so that each piece is transcribed once, while the user still speaks,
/// and its sound is forgotten.
enum Pieces {
    /// 20 ms.
    static let frame = 320
    /// In frames: 15 and 30 seconds.
    static let shortest = 750
    static let longest = 1500
    static let pause = 25

    /// How long the first piece of `sound` is. Nil: it goes on. It ends in the middle of the first
    /// pause, or where the last ten seconds are quietest if there is none. Only what was heard up
    /// to there matters, so the pieces are the same however the sound arrives.
    static func cut(_ sound: ArraySlice<Int16>) -> Int? {
        let frames = min(sound.count / frame, longest)
        guard frames > shortest else { return nil }
        let levels = (0..<frames).map { index in
            let from = sound.startIndex + index * frame
            let energy = sound[from..<from + frame].reduce(Float(0)) { $0 + Float($1) * Float($1) }
            return (energy / Float(frame)).squareRoot()
        }
        let speech = levels[..<shortest].sorted()[shortest * 9 / 10]
        let silence = max(100, speech / 10)
        var quiet = 0
        for index in (shortest - pause)..<frames {
            quiet = levels[index] < silence ? quiet + 1 : 0
            if quiet >= pause, index >= shortest { return (index + 1 - quiet / 2) * frame }
        }
        guard frames == longest else { return nil }
        let window = 10
        let quietest = (shortest + 250..<longest - window).min {
            levels[$0..<($0 + window)].reduce(0, +) < levels[$1..<($1 + window)].reduce(0, +)
        }!
        return (quietest + window / 2) * frame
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
var listeningFor: [String] = []
/// For scripts/parakeet-e2e, to see what cutting changes.
let neverCut = ProcessInfo.processInfo.environment["BOLO_PARAKEET_WHOLE"] != nil

/// Transcribes the next piece of a recording.
@MainActor
func transcribe(_ recording: Recording, _ sound: ArraySlice<Int16>) async throws {
    if recording.words != listeningFor {
        listeningFor = recording.words
        await engine.setCustomVocabulary(listeningFor.map { CustomVocabularyTerm(text: $0) })
    }
    var state = try TdtDecoderState(decoderLayers: await engine.decoderLayerCount)
    let result = try await engine.transcribe(sound.map { Float($0) / 32768 }, decoderState: &state)
    let start = Double(recording.done) / 16_000
    recording.done += sound.count
    if !result.text.isEmpty { recording.texts.append(result.text) }
    recording.tokens += (result.tokenTimings ?? []).map {
        [
            $0.token, hundredths(start + $0.startTime), hundredths(start + $0.endTime),
            hundredths(Double($0.confidence)),
        ] as [Any]
    }
}

// The first run is slower than all later ones.
try? await transcribe(Recording(id: 0), [Int16](repeating: 0, count: 16_000)[...])
let inbox = Inbox()
Thread { readMessages(into: inbox) }.start()
answer("ready", ["ms": milliseconds(since: started)])

while true {
    let recording = inbox.next()
    let start = ContinuousClock.now
    do {
        var rest = recording.sound[...]
        while !neverCut, let cut = Pieces.cut(rest) {
            try await transcribe(recording, rest.prefix(cut))
            rest = rest.dropFirst(cut)
        }
        if !recording.isOver {
            recording.sound = Array(rest)
            continue
        }
        if let error = recording.error { throw error }
        // Less than 0.3 s is too short for the model, and for a word.
        if recording.done == 0 || rest.count >= 4_800 { try await transcribe(recording, rest) }
        answer(
            "heard",
            [
                "id": recording.id, "text": recording.texts.joined(separator: " "), "tokens": recording.tokens,
                "ms": milliseconds(since: start), "peak_mb": peakMegabytes(),
            ])
    } catch {
        // Bolo hears of it when it waits for the text.
        recording.error = error
        recording.sound = []
        if recording.isOver { answer("failed", ["id": recording.id, "error": "\(error)"]) }
    }
}
