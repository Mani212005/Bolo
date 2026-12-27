// Loaded into the scratch daemon by focus_e2e.py: the default microphone of this process is a
// made-up one that hums. No check may listen to the room. With BOLO_TEST_SPEECH it plays that
// file instead, 48 kHz mono 32-bit floats, from its start in every recording, and then silence.
//
// The daemon opens its input as an audio unit of the kind AUHAL. This process never gets a real
// one, only the stand-in below, so it cannot reach a real microphone. Its output (sound cues)
// is of another kind and stays real.
#include <AudioToolbox/AudioToolbox.h>
#include <CoreAudio/CoreAudio.h>
#include <mach/mach_time.h>
#include <math.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

enum { RATE = 48000, FRAMES = 480, DEVICE = 0x7E57 };

static const AudioStreamBasicDescription FORMAT = {
    .mSampleRate = RATE,
    .mFormatID = kAudioFormatLinearPCM,
    .mFormatFlags = kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked,
    .mBytesPerPacket = 4,
    .mFramesPerPacket = 1,
    .mBytesPerFrame = 4,
    .mChannelsPerFrame = 1,
    .mBitsPerChannel = 32,
};

static float *speech;
static size_t speech_frames;

__attribute__((constructor)) static void loaded(void) {
    // Not for the programs it starts: macOS's own cannot load this library, and where System
    // Integrity Protection is off, as on GitHub's Macs, they would not start.
    unsetenv("DYLD_INSERT_LIBRARIES");
    const char *path = getenv("BOLO_TEST_SPEECH");
    FILE *file = path ? fopen(path, "rb") : NULL;
    if (file) {
        fseek(file, 0, SEEK_END);
        speech_frames = ftell(file) / sizeof *speech;
        rewind(file);
        speech = calloc(speech_frames, sizeof *speech);
        speech_frames = fread(speech, sizeof *speech, speech_frames, file);
        fclose(file);
    }
    fprintf(stderr, "[test-sound] this process has no real microphone\n");
}

// Answers a question for a property, whose size the caller may have limited.
static OSStatus answer(UInt32 *size, void *out, const void *value, UInt32 length) {
    if (*size < length) return kAudioHardwareBadPropertySizeError;
    memcpy(out, value, length);
    *size = length;
    return noErr;
}

// The device

static OSStatus get(AudioObjectID object, const AudioObjectPropertyAddress *what, UInt32 q,
                    const void *qualifier, UInt32 *size, void *out) {
    if (object == kAudioObjectSystemObject &&
        what->mSelector == kAudioHardwarePropertyDefaultInputDevice) {
        AudioObjectID device = DEVICE;
        return answer(size, out, &device, sizeof device);
    }
    if (object != DEVICE) return AudioObjectGetPropertyData(object, what, q, qualifier, size, out);
    Float64 rate = RATE;
    CFStringRef name = CFSTR("Bolo test sound");
    switch (what->mSelector) {
    case kAudioDevicePropertyDeviceNameCFString: return answer(size, out, &name, sizeof name);
    case kAudioDevicePropertyStreamFormat: return answer(size, out, &FORMAT, sizeof FORMAT);
    case kAudioDevicePropertyNominalSampleRate: return answer(size, out, &rate, sizeof rate);
    default: return kAudioHardwareUnknownPropertyError;
    }
}

// The audio unit

typedef struct {
    AURenderCallbackStruct callback;
    AudioStreamBasicDescription format;
    pthread_t thread;
    atomic_bool running;
    UInt64 frame;
} Input;

static Input *inputs[64];
static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;

static Input *input(AudioUnit unit) {
    Input *found = NULL;
    pthread_mutex_lock(&lock);
    for (int i = 0; i < 64; i++)
        if (unit && inputs[i] == (Input *)unit) found = inputs[i];
    pthread_mutex_unlock(&lock);
    return found;
}

static OSStatus new_unit(AudioComponent component, AudioComponentInstance *out) {
    AudioComponentDescription kind;
    OSStatus status = AudioComponentGetDescription(component, &kind);
    if (status) return status;
    if (kind.componentSubType != kAudioUnitSubType_HALOutput)
        return AudioComponentInstanceNew(component, out);
    Input *made = calloc(1, sizeof *made);
    made->format = FORMAT;
    pthread_mutex_lock(&lock);
    int i = 0;
    while (i < 64 && inputs[i]) i++;
    if (i < 64) inputs[i] = made;
    pthread_mutex_unlock(&lock);
    if (i == 64) abort();
    *out = (AudioComponentInstance)made;
    return noErr;
}

// Every 10 ms, as a real microphone would.
static void *hum(void *unit) {
    Input *in = unit;
    const uint64_t began = clock_gettime_nsec_np(CLOCK_UPTIME_RAW);
    for (uint64_t ticks = 1; in->running; ticks++) {
        AudioUnitRenderActionFlags flags = 0;
        AudioTimeStamp now = {
            .mSampleTime = in->frame,
            .mHostTime = mach_absolute_time(),
            .mFlags = kAudioTimeStampSampleHostTimeValid,
        };
        in->callback.inputProc(in->callback.inputProcRefCon, &flags, &now, 1, FRAMES, NULL);
        in->frame += FRAMES;
        // By the clock: a pause after each would fall behind on a busy machine.
        const int64_t early = began + ticks * (1000000000ull / (RATE / FRAMES)) - clock_gettime_nsec_np(CLOCK_UPTIME_RAW);
        if (early > 0) usleep(early / 1000);
    }
    return NULL;
}

static OSStatus start(AudioUnit unit) {
    Input *in = input(unit);
    if (!in) return AudioOutputUnitStart(unit);
    if (!in->callback.inputProc) return kAudioUnitErr_Uninitialized;
    if (!atomic_exchange(&in->running, true)) pthread_create(&in->thread, NULL, hum, in);
    return noErr;
}

static OSStatus stop(AudioUnit unit) {
    Input *in = input(unit);
    if (!in) return AudioOutputUnitStop(unit);
    if (atomic_exchange(&in->running, false)) pthread_join(in->thread, NULL);
    return noErr;
}

static OSStatus dispose(AudioComponentInstance unit) {
    Input *in = input(unit);
    if (!in) return AudioComponentInstanceDispose(unit);
    stop(unit);
    pthread_mutex_lock(&lock);
    for (int i = 0; i < 64; i++)
        if (inputs[i] == in) inputs[i] = NULL;
    pthread_mutex_unlock(&lock);
    free(in);
    return noErr;
}

static OSStatus initialize(AudioUnit unit) {
    return input(unit) ? noErr : AudioUnitInitialize(unit);
}

static OSStatus uninitialize(AudioUnit unit) {
    return input(unit) ? noErr : AudioUnitUninitialize(unit);
}

static OSStatus set_property(AudioUnit unit, AudioUnitPropertyID id, AudioUnitScope scope,
                             AudioUnitElement element, const void *data, UInt32 size) {
    Input *in = input(unit);
    if (!in) return AudioUnitSetProperty(unit, id, scope, element, data, size);
    if (id == kAudioOutputUnitProperty_SetInputCallback) memcpy(&in->callback, data, size);
    if (id == kAudioUnitProperty_StreamFormat) memcpy(&in->format, data, size);
    return noErr;
}

static OSStatus get_property(AudioUnit unit, AudioUnitPropertyID id, AudioUnitScope scope,
                             AudioUnitElement element, void *out, UInt32 *size) {
    Input *in = input(unit);
    if (!in) return AudioUnitGetProperty(unit, id, scope, element, out, size);
    UInt32 frames = FRAMES;
    AudioValueRange range = {FRAMES, FRAMES};
    switch (id) {
    case kAudioUnitProperty_StreamFormat: return answer(size, out, &in->format, sizeof in->format);
    case kAudioDevicePropertyBufferFrameSize: return answer(size, out, &frames, sizeof frames);
    case kAudioDevicePropertyBufferFrameSizeRange: return answer(size, out, &range, sizeof range);
    default: return kAudioUnitErr_InvalidProperty;
    }
}

static OSStatus render(AudioUnit unit, AudioUnitRenderActionFlags *flags, const AudioTimeStamp *at,
                       UInt32 bus, UInt32 frames, AudioBufferList *out) {
    Input *in = input(unit);
    if (!in) return AudioUnitRender(unit, flags, at, bus, frames, out);
    float *samples = out->mBuffers[0].mData;
    for (UInt32 i = 0; i < frames; i++) {
        if (speech) {
            samples[i] = in->frame + i < speech_frames ? speech[in->frame + i] : 0;
            continue;
        }
        double t = (double)(in->frame + i) / RATE;
        // Louder and quieter four times a second, about as syllables are.
        samples[i] = 0.1 * (1 + sin(2 * M_PI * 4 * t)) * sin(2 * M_PI * 220 * t);
    }
    return noErr;
}

#define INTERPOSE(mine, theirs)                                                               \
    __attribute__((used, section("__DATA,__interpose"))) static struct {                      \
        const void *replacement, *original;                                                   \
    } interpose_##theirs = {(const void *)mine, (const void *)theirs};

INTERPOSE(get, AudioObjectGetPropertyData)
INTERPOSE(new_unit, AudioComponentInstanceNew)
INTERPOSE(dispose, AudioComponentInstanceDispose)
INTERPOSE(initialize, AudioUnitInitialize)
INTERPOSE(uninitialize, AudioUnitUninitialize)
INTERPOSE(set_property, AudioUnitSetProperty)
INTERPOSE(get_property, AudioUnitGetProperty)
INTERPOSE(start, AudioOutputUnitStart)
INTERPOSE(stop, AudioOutputUnitStop)
INTERPOSE(render, AudioUnitRender)
