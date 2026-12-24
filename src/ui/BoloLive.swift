// bolo-live: live words for the pill, from Apple's on-device speech recognition.
//
// Reads what the microphone hears on stdin (16 kHz mono 16-bit samples) and writes one JSON
// object per line on stdout whenever the words change: {"text": "...", "ended": false}.
// "ended" marks the last word on a stretch of speech: the next text starts from nothing.
// The daemon starts one for each dictation and kills it when the recording stops, so nothing
// that goes wrong here can reach the dictation itself.
//
//   bolo-live         recognise stdin until it closes
//   bolo-live --ask   ask macOS for permission if it was never asked, print the answer
//
// The audio stays on this Mac: every request demands on-device recognition, and without an
// on-device model this program neither asks for permission nor listens.
//
// It is an app bundle because macOS then ties the permission to what is signed, not to the
// folder: a copy keeps it. scripts/build-live.sh builds it, always byte for byte the same, so
// installing again does not ask again unless this file or its Info.plist changed.

import AVFoundation
import Speech

func fail(_ message: String) -> Never {
    FileHandle.standardError.write(Data("[bolo-live] \(message)\n".utf8))
    exit(1)
}

/// macOS judges a permission by the program it holds responsible: for a child of the daemon
/// that is whatever started the daemon, a terminal or launchd, which has no usage text, and
/// macOS kills a program that asks without one. So this program starts itself again as its own
/// responsible program, in the same process.
func standOnItsOwn() {
    let mark = "BOLO_LIVE_RESPONSIBLE"
    guard getenv(mark) == nil else { return }
    typealias Disclaim = @convention(c) (UnsafeMutablePointer<posix_spawnattr_t?>, Int32) -> Int32
    let anywhere = UnsafeMutableRawPointer(bitPattern: -2)  // RTLD_DEFAULT
    guard let symbol = dlsym(anywhere, "responsibility_spawnattrs_setdisclaim"),
        let path = Bundle.main.executablePath
    else { fail("this macOS cannot start a program on its own") }
    setenv(mark, "1", 1)
    var attributes: posix_spawnattr_t?
    posix_spawnattr_init(&attributes)
    posix_spawnattr_setflags(&attributes, Int16(POSIX_SPAWN_SETEXEC))
    _ = unsafeBitCast(symbol, to: Disclaim.self)(&attributes, 1)
    var arguments = CommandLine.arguments.map { strdup($0) } + [nil]
    let error = posix_spawn(nil, path, nil, &attributes, &arguments, environ)
    fail("cannot start again: \(String(cString: strerror(error)))")  // SETEXEC only returns on failure
}

func ask() -> Never {
    guard recognizer() != nil else { fail("no on-device speech recognition for this language") }
    SFSpeechRecognizer.requestAuthorization { status in
        print(status == .authorized ? "allowed" : "denied")
        exit(0)
    }
    dispatchMain()
}

/// The Mac's own language when it has an on-device model, else US English.
func recognizer() -> SFSpeechRecognizer? {
    [Locale.current, Locale(identifier: "en-US")].lazy
        .compactMap { SFSpeechRecognizer(locale: $0) }
        .first { $0.supportsOnDeviceRecognition }
}

/// Everything runs on the main queue.
final class Listener {
    private let recognizer: SFSpeechRecognizer
    private var request = SFSpeechAudioBufferRecognitionRequest()
    private var task: SFSpeechRecognitionTask?
    private var said = ""
    private var started = Date.distantPast
    private var failures = 0

    init(_ recognizer: SFSpeechRecognizer) {
        self.recognizer = recognizer
        recognizer.defaultTaskHint = .dictation
        listen()
    }

    func hear(_ buffer: AVAudioPCMBuffer) { request.append(buffer) }

    private func say(_ text: String, ended: Bool) {
        said = ended ? "" : text
        var line = try! JSONSerialization.data(withJSONObject: ["text": text, "ended": ended])
        line.append(0x0a)
        FileHandle.standardOutput.write(line)
    }

    private func listen() {
        // Checked every time: the model can be removed while Bolo runs.
        guard recognizer.supportsOnDeviceRecognition else { fail("on-device speech recognition is gone") }
        request = SFSpeechAudioBufferRecognitionRequest()
        request.requiresOnDeviceRecognition = true
        request.shouldReportPartialResults = true
        request.addsPunctuation = true
        started = Date()
        let current = request
        task = recognizer.recognitionTask(with: request) { [weak self] result, error in
            DispatchQueue.main.async {
                guard let self = self, current === self.request else { return }
                if let result = result {
                    // The metadata comes with the last result of a stretch of speech.
                    let ended = result.isFinal || result.speechRecognitionMetadata != nil
                    self.say(result.bestTranscription.formattedString, ended: ended)
                }
                if error != nil || result?.isFinal == true { self.again() }
            }
        }
    }

    /// macOS ends a request on its own, after a long silence for one. Keep what was said and
    /// go on with a new request, unless it cannot even start.
    private func again() {
        if !said.isEmpty { say(said, ended: true) }
        failures = Date().timeIntervalSince(started) < 1 ? failures + 1 : 0
        guard failures < 3 else { fail("speech recognition does not start") }
        listen()
    }
}

standOnItsOwn()
if CommandLine.arguments.dropFirst().first == "--ask" { ask() }
guard SFSpeechRecognizer.authorizationStatus() == .authorized else { fail("not allowed") }
guard let speech = recognizer() else { fail("no on-device speech recognition for this language") }
signal(SIGPIPE, SIG_IGN)
let listener = Listener(speech)
let format = AVAudioFormat(commonFormat: .pcmFormatFloat32, sampleRate: 16_000, channels: 1, interleaved: false)!
Thread.detachNewThread {
    let input = FileHandle.standardInput
    while true {
        let data = input.readData(ofLength: 3200)  // 100 ms
        if data.isEmpty { exit(0) }
        let count = data.count / 2
        let buffer = AVAudioPCMBuffer(pcmFormat: format, frameCapacity: AVAudioFrameCount(count))!
        buffer.frameLength = AVAudioFrameCount(count)
        data.withUnsafeBytes { raw in
            let samples = raw.bindMemory(to: Int16.self)
            for i in 0..<count { buffer.floatChannelData![0][i] = Float(samples[i]) / 32768 }
        }
        DispatchQueue.main.async { listener.hear(buffer) }
    }
}
dispatchMain()
