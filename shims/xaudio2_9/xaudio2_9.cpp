// XAudio2_9.dll: a software-mixing XAudio2 2.9 shim with a raw-PCM capture sink.
//
// XMA2 (the console's hardware audio codec) is decoded through the vendored
// bx-xma crate, linked as a Rust staticlib. A source voice whose format tag is
// WAVE_FORMAT_XMA2 (0x0165, the Xbox XDK's tag; mingw-w64 does not define it)
// has its submitted packets decoded to interleaved i16 PCM, which then flows
// through the same mixer as PCM16. Each packet is decoded frame by frame on one
// Decoder, so the overlap between the frames *inside* a packet is carried; a
// fresh Decoder per buffer means the overlap from `flush()` is not carried
// *between* buffers. A packet whose header says other streams' packets come
// first, or that an earlier frame finishes inside it, is refused rather than
// played out of order.
//
// Scope of this file (M5 audio lane, first pass):
//
//   * A real, if small, IXAudio2 2.9 COM surface: XAudio2Create /
//     XAudio2CreateWithVersionInfo, CreateMasteringVoice, CreateSourceVoice,
//     StartEngine / StopEngine, and the source-voice buffer queue
//     (SubmitSourceBuffer / Start / Stop / FlushSourceBuffers / GetState /
//     SetFrequencyRatio). Every method this shim does not implement calls
//     BX_VTABLE_STUB_LOG and returns E_NOTIMPL (or zeroes a void out-parameter);
//     none silently pretends to work.
//   * A software mixer. StartEngine starts one mixing thread that renders
//     XAUDIO2_QUANTUM_DENOMINATOR (100) quanta per second of mastering-voice
//     audio, converts the queued PCM to interleaved float32, applies the voice
//     and mastering volumes, and mixes all started source voices into the
//     mastering voice. There is NO device I/O: no CoreAudio, no Metal, no
//     WaveOut. The mixed frames go to the capture sink below or are discarded,
//     exactly as they would be on a host with no audio device.
//   * BX_AUDIO_CAPTURE=<path> is a diagnostic sink. When set, the mixer writes
//     its output to <path> as raw little-endian IEEE-754 float32, interleaved,
//     with the mastering voice's channel count and sample rate, no header and no
//     container. Only quanta that produced at least one frame are written, so a
//     run with no queued audio leaves an empty file rather than silence. When
//     unset, the mixer consumes and discards its output.
//
// Deliberate limits, all documented in CHANGELOG.md:
//   * PCM16/PCM32/IEEE-float32, 1 or 2 channels, source rate equal to the
//     mastering rate. XMA2 (0x0165) decodes to PCM through the vendored bx-xma
//     crate; there is still no resampling, no WMA, no looping, no play regions,
//     submix voices, effect chains/APOs, filters, output matrices, per-channel
//     volumes, device selection or device enumeration.
//   * SetFrequencyRatio accepts only 1.0 and logs E_NOTIMPL otherwise.
//   * IXAudio2 2.9 has no GetDeviceCount / GetDeviceDetails / Initialize: those
//     were 2.7-only (Microsoft's IXAudio2 reference: "not present in the
//     Windows 8 version"). Implementing them would shift every slot after
//     RegisterForCallbacks and corrupt the vtable for real callers.
//   * XAudio2 voices are not IUnknown-derived (only IXAudio2 is); voices are
//     destroyed with DestroyVoice, which this shim implements. This header
//     declaration order is the one in the Windows SDK's xaudio2.h and in
//     mingw-w64's xaudio2.h, both generated from the same 2.9 contract.
#include <windows.h>
#include <xaudio2.h>

#include <atomic>
#include <cmath>
#include <cstdarg>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <new>

#include "bx_log.h"

// bx-xma: decode one XMA2 packet's frames to interleaved i16 PCM (see the file
// header). `samples_written` is the only size a caller may enqueue: the tail of
// `out` past it is untouched.
extern "C" int bx_xma_decode_packet(uint32_t channels, uint32_t sample_rate,
                                   const uint8_t* data, size_t data_len,
                                   int16_t* out, size_t out_capacity,
                                   size_t* samples_written);
extern "C" size_t bx_xma_frame_samples();

// One XMA2 packet. A submit must be a whole number of these.
constexpr size_t kXmaPacketBytes = 2048;

#ifndef WAVE_FORMAT_XMA2
#define WAVE_FORMAT_XMA2 0x0165
#endif


namespace {

constexpr const char* kSubsystem = "xaudio2_9";
constexpr const char* kCaptureEnv = "BX_AUDIO_CAPTURE";
constexpr uint32_t kMaxChannels = 2;
constexpr uint32_t kMinSampleRate = 8000;
constexpr uint32_t kMaxSampleRate = 192000;
constexpr uint32_t kMaxFramesPerQuantum = kMaxSampleRate / XAUDIO2_QUANTUM_DENOMINATOR;
constexpr uint32_t kMaxCallbackEvents = 32;
constexpr size_t kMaxQueuedBytesPerVoice = 64u * 1024u * 1024u;

// The two IIDs this shim answers on IXAudio2::QueryInterface. They are spelled
// out rather than taken from IID_IUnknown/__uuidof to avoid a link dependency on
// libuuid for a shim that needs no other COM helper.
const GUID kIIDUnknown = {0x00000000, 0x0000, 0x0000,
                          {0xc0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46}};
const GUID kIIDIXAudio2 = {0x2b02e3cf, 0x2e0b, 0x4ec3,
                           {0xbe, 0x45, 0x1b, 0x2a, 0x3f, 0xe7, 0x21, 0x0d}};

void log_warn(const char* event, const char* detail) {
    bx_log_emit(BX_LOG_WARN, kSubsystem, event, detail);
}

void log_format(const char* event, const char* fmt, ...) {
    char detail[512];
    va_list args;
    va_start(args, fmt);
    std::vsnprintf(detail, sizeof(detail), fmt, args);
    va_end(args);
    bx_log_emit(BX_LOG_INFO, kSubsystem, event, detail);
}

// A queued source buffer. The shim owns a copy of the PCM, so the caller may
// free or reuse its own memory as soon as SubmitSourceBuffer returns.
struct BufferNode {
    BufferNode* next = nullptr;
    uint8_t* data = nullptr;
    uint32_t bytes = 0;
    uint32_t offset = 0;
    uint32_t frame_bytes = 0;
    uint32_t flags = 0;
    void* context = nullptr;
};

struct EndedBuffer {
    IXAudio2VoiceCallback* callback = nullptr;
    void* context = nullptr;
    uint32_t flags = 0;
};

// Callbacks are collected under the engine lock and invoked after it is
// released, so a client callback may safely call back into the voice.
struct EndedList {
    EndedBuffer items[kMaxCallbackEvents];
    uint32_t count = 0;
    bool overflow = false;
};

struct VoiceFormat {
    uint16_t tag = 0;
    uint16_t channels = 0;
    uint32_t rate = 0;
    uint32_t bits = 0;
    uint32_t frame_bytes = 0;
};

class Engine;
class SourceVoice;
class MasteringVoice;

// Shared implementation of the 19 IXAudio2Voice slots. The slot numbers passed
// to BX_VTABLE_STUB_LOG are the real 2.9 offsets in the voice vtable (the base
// interface is not IUnknown-derived, so GetVoiceDetails is slot 0).
template <class Derived, class Interface>
class VoiceCommon : public Interface {
public:
    VoiceCommon(Engine* engine, const XAUDIO2_VOICE_DETAILS& details)
        : engine_(engine), details_(details) {}

    void STDMETHODCALLTYPE GetVoiceDetails(XAUDIO2_VOICE_DETAILS* out) override {
        if (out) *out = details_;
    }
    HRESULT STDMETHODCALLTYPE SetOutputVoices(const XAUDIO2_VOICE_SENDS*) override {
        BX_VTABLE_STUB_LOG("IXAudio2Voice", 1, "SetOutputVoices");
        return E_NOTIMPL;
    }
    HRESULT STDMETHODCALLTYPE SetEffectChain(const XAUDIO2_EFFECT_CHAIN*) override {
        BX_VTABLE_STUB_LOG("IXAudio2Voice", 2, "SetEffectChain");
        return E_NOTIMPL;
    }
    HRESULT STDMETHODCALLTYPE EnableEffect(UINT32, UINT32) override {
        BX_VTABLE_STUB_LOG("IXAudio2Voice", 3, "EnableEffect");
        return E_NOTIMPL;
    }
    HRESULT STDMETHODCALLTYPE DisableEffect(UINT32, UINT32) override {
        BX_VTABLE_STUB_LOG("IXAudio2Voice", 4, "DisableEffect");
        return E_NOTIMPL;
    }
    void STDMETHODCALLTYPE GetEffectState(UINT32, WINBOOL* enabled) override {
        BX_VTABLE_STUB_LOG("IXAudio2Voice", 5, "GetEffectState");
        if (enabled) *enabled = FALSE;
    }
    HRESULT STDMETHODCALLTYPE SetEffectParameters(UINT32, const void*, UINT32, UINT32) override {
        BX_VTABLE_STUB_LOG("IXAudio2Voice", 6, "SetEffectParameters");
        return E_NOTIMPL;
    }
    HRESULT STDMETHODCALLTYPE GetEffectParameters(UINT32, void*, UINT32) override {
        BX_VTABLE_STUB_LOG("IXAudio2Voice", 7, "GetEffectParameters");
        return E_NOTIMPL;
    }
    HRESULT STDMETHODCALLTYPE SetFilterParameters(const XAUDIO2_FILTER_PARAMETERS*, UINT32) override {
        BX_VTABLE_STUB_LOG("IXAudio2Voice", 8, "SetFilterParameters");
        return E_NOTIMPL;
    }
    void STDMETHODCALLTYPE GetFilterParameters(XAUDIO2_FILTER_PARAMETERS* out) override {
        BX_VTABLE_STUB_LOG("IXAudio2Voice", 9, "GetFilterParameters");
        if (out) std::memset(out, 0, sizeof(*out));
    }
    HRESULT STDMETHODCALLTYPE SetOutputFilterParameters(IXAudio2Voice*, const XAUDIO2_FILTER_PARAMETERS*, UINT32) override {
        BX_VTABLE_STUB_LOG("IXAudio2Voice", 10, "SetOutputFilterParameters");
        return E_NOTIMPL;
    }
    void STDMETHODCALLTYPE GetOutputFilterParameters(IXAudio2Voice*, XAUDIO2_FILTER_PARAMETERS* out) override {
        BX_VTABLE_STUB_LOG("IXAudio2Voice", 11, "GetOutputFilterParameters");
        if (out) std::memset(out, 0, sizeof(*out));
    }
    HRESULT STDMETHODCALLTYPE SetVolume(float volume, UINT32) override {
        if (!std::isfinite(volume) || volume < 0.0f || volume > XAUDIO2_MAX_VOLUME_LEVEL) {
            return E_INVALIDARG;
        }
        volume_ = volume;
        return S_OK;
    }
    void STDMETHODCALLTYPE GetVolume(float* out) override {
        if (out) *out = volume_;
    }
    HRESULT STDMETHODCALLTYPE SetChannelVolumes(UINT32, const float*, UINT32) override {
        BX_VTABLE_STUB_LOG("IXAudio2Voice", 14, "SetChannelVolumes");
        return E_NOTIMPL;
    }
    void STDMETHODCALLTYPE GetChannelVolumes(UINT32 channels, float* out) override {
        BX_VTABLE_STUB_LOG("IXAudio2Voice", 15, "GetChannelVolumes");
        if (out && channels <= 8) std::memset(out, 0, channels * sizeof(float));
    }
    HRESULT STDMETHODCALLTYPE SetOutputMatrix(IXAudio2Voice*, UINT32, UINT32, const float*, UINT32) override {
        BX_VTABLE_STUB_LOG("IXAudio2Voice", 16, "SetOutputMatrix");
        return E_NOTIMPL;
    }
    void STDMETHODCALLTYPE GetOutputMatrix(IXAudio2Voice*, UINT32 source_channels, UINT32 destination_channels, float* out) override {
        BX_VTABLE_STUB_LOG("IXAudio2Voice", 17, "GetOutputMatrix");
        const uint64_t elements = static_cast<uint64_t>(source_channels) * destination_channels;
        if (out && elements <= 64) std::memset(out, 0, static_cast<size_t>(elements) * sizeof(float));
    }
    void STDMETHODCALLTYPE DestroyVoice() override {
        static_cast<Derived*>(this)->destroy_from_engine();
    }

    float volume() const { return volume_.load(); }
    uint32_t channels() const { return details_.InputChannels; }
    uint32_t sample_rate() const { return details_.InputSampleRate; }

protected:
    Engine* engine_;
    XAUDIO2_VOICE_DETAILS details_{};
    std::atomic<float> volume_{1.0f};
};

class SourceVoice final : public VoiceCommon<SourceVoice, IXAudio2SourceVoice> {
public:
    SourceVoice(Engine* engine, const XAUDIO2_VOICE_DETAILS& details) : VoiceCommon(engine, details) {}
    ~SourceVoice() { free_queue(); }

    void set_format(const VoiceFormat& format) { format_ = format; }
    void set_callback(IXAudio2VoiceCallback* callback) { callback_ = callback; }
    void set_next(SourceVoice* next) { next_ = next; }
    SourceVoice* next() const { return next_; }
    bool started() const { return started_; }

    HRESULT STDMETHODCALLTYPE Start(UINT32 flags, UINT32) override;
    HRESULT STDMETHODCALLTYPE Stop(UINT32 flags, UINT32) override;
    HRESULT STDMETHODCALLTYPE SubmitSourceBuffer(const XAUDIO2_BUFFER* buffer,
                                                 const XAUDIO2_BUFFER_WMA* wma) override;
    HRESULT STDMETHODCALLTYPE FlushSourceBuffers() override;
    HRESULT STDMETHODCALLTYPE Discontinuity() override {
        BX_VTABLE_STUB_LOG("IXAudio2SourceVoice", 23, "Discontinuity");
        return E_NOTIMPL;
    }
    HRESULT STDMETHODCALLTYPE ExitLoop(UINT32) override {
        BX_VTABLE_STUB_LOG("IXAudio2SourceVoice", 24, "ExitLoop");
        return E_NOTIMPL;
    }
    void STDMETHODCALLTYPE GetState(XAUDIO2_VOICE_STATE* out, UINT32 flags) override;
    HRESULT STDMETHODCALLTYPE SetFrequencyRatio(float ratio, UINT32) override;
    void STDMETHODCALLTYPE GetFrequencyRatio(float* out) override {
        if (out) *out = 1.0f;
    }
    HRESULT STDMETHODCALLTYPE SetSourceSampleRate(UINT32 rate) override;

    // Mixes up to `frames` frames into an interleaved float32 destination that
    // already holds the other voices' contributions.
    uint32_t mix_into(float* out, uint32_t frames, uint32_t out_channels, float master_gain,
                      EndedList& ended);

    void destroy_from_engine();

private:
    void free_queue();
    void pop_head(EndedList& ended);
    void read_frame(const uint8_t* source, float* channels) const;

    BufferNode* head_ = nullptr;
    BufferNode* tail_ = nullptr;
    uint32_t queued_count_ = 0;
    size_t queued_bytes_ = 0;
    uint64_t samples_played_ = 0;
    bool started_ = false;
    IXAudio2VoiceCallback* callback_ = nullptr;
    SourceVoice* next_ = nullptr;
    VoiceFormat format_{};
};

class MasteringVoice final : public VoiceCommon<MasteringVoice, IXAudio2MasteringVoice> {
public:
    MasteringVoice(Engine* engine, const XAUDIO2_VOICE_DETAILS& details) : VoiceCommon(engine, details) {}

    HRESULT STDMETHODCALLTYPE GetChannelMask(DWORD* out) override {
        if (!out) return E_POINTER;
        // Mono is front-centre; stereo is front-left | front-right. There is no
        // device to ask, and this is the mask these two layouts always use.
        *out = details_.InputChannels == 1 ? 0x4u : 0x3u;
        return S_OK;
    }

    void destroy_from_engine();
};

class Engine final : public IXAudio2 {
public:
    Engine();
    ~Engine();

    HRESULT STDMETHODCALLTYPE QueryInterface(REFIID iid, void** out) override;
    ULONG STDMETHODCALLTYPE AddRef() override;
    ULONG STDMETHODCALLTYPE Release() override;

    HRESULT STDMETHODCALLTYPE RegisterForCallbacks(IXAudio2EngineCallback* callback) override;
    void STDMETHODCALLTYPE UnregisterForCallbacks(IXAudio2EngineCallback* callback) override;
    HRESULT STDMETHODCALLTYPE CreateSourceVoice(IXAudio2SourceVoice** out, const WAVEFORMATEX* format,
                                                UINT32 flags, float max_frequency_ratio,
                                                IXAudio2VoiceCallback* callback,
                                                const XAUDIO2_VOICE_SENDS* send_list,
                                                const XAUDIO2_EFFECT_CHAIN* effect_chain) override;
    HRESULT STDMETHODCALLTYPE CreateSubmixVoice(IXAudio2SubmixVoice**, UINT32, UINT32, UINT32, UINT32,
                                                const XAUDIO2_VOICE_SENDS*,
                                                const XAUDIO2_EFFECT_CHAIN*) override;
    HRESULT STDMETHODCALLTYPE CreateMasteringVoice(IXAudio2MasteringVoice** out, UINT32 input_channels,
                                                   UINT32 input_sample_rate, UINT32 flags,
                                                   LPCWSTR device_id, const XAUDIO2_EFFECT_CHAIN* effect_chain,
                                                   AUDIO_STREAM_CATEGORY category) override;
    HRESULT STDMETHODCALLTYPE StartEngine() override;
    void STDMETHODCALLTYPE StopEngine() override;
    HRESULT STDMETHODCALLTYPE CommitChanges(UINT32) override;
    void STDMETHODCALLTYPE GetPerformanceData(XAUDIO2_PERFORMANCE_DATA* out) override;
    void STDMETHODCALLTYPE SetDebugConfiguration(const XAUDIO2_DEBUG_CONFIGURATION*, void*) override;

    void destroy_source(SourceVoice* voice);
    void destroy_master(MasteringVoice* voice);
    void mix_quantum();
    void enter() { EnterCriticalSection(&lock_); }
    void leave() { LeaveCriticalSection(&lock_); }

private:
    static DWORD WINAPI thread_entry(LPVOID self);
    bool open_capture();
    void close_capture();
    void write_capture(const float* data, uint32_t frames, uint32_t channels);

    LONG refs_ = 1;
    CRITICAL_SECTION lock_{};
    bool lock_ready_ = false;
    SourceVoice* sources_ = nullptr;
    MasteringVoice* master_ = nullptr;
    std::atomic<IXAudio2EngineCallback*> callback_{nullptr};
    std::atomic<bool> running_{false};
    HANDLE thread_ = nullptr;
    HANDLE stop_event_ = nullptr;
    char capture_path_[1024] = {};
    HANDLE capture_ = INVALID_HANDLE_VALUE;
    bool capture_created_once_ = false;
    bool capture_error_logged_ = false;
    bool callback_overflow_logged_ = false;
    uint64_t mix_quanta_ = 0;
    uint64_t frames_mixed_ = 0;
    uint64_t capture_bytes_ = 0;
};

// ---------------------------------------------------------------- SourceVoice

void SourceVoice::destroy_from_engine() {
    engine_->destroy_source(this);
}

void SourceVoice::free_queue() {
    BufferNode* node = head_;
    while (node) {
        BufferNode* next = node->next;
        std::free(node->data);
        delete node;
        node = next;
    }
    head_ = nullptr;
    tail_ = nullptr;
    queued_count_ = 0;
    queued_bytes_ = 0;
}

void SourceVoice::pop_head(EndedList& ended) {
    BufferNode* node = head_;
    if (!node) return;
    head_ = node->next;
    if (!head_) tail_ = nullptr;
    if (queued_count_) --queued_count_;
    if (queued_bytes_ >= node->bytes) queued_bytes_ -= node->bytes;
    if (callback_) {
        if (ended.count < kMaxCallbackEvents) {
            ended.items[ended.count++] = EndedBuffer{callback_, node->context, node->flags};
        } else {
            ended.overflow = true;
        }
    }
    std::free(node->data);
    delete node;
}

void SourceVoice::read_frame(const uint8_t* source, float* channels) const {
    if (format_.tag == WAVE_FORMAT_IEEE_FLOAT) {
        for (uint16_t c = 0; c < format_.channels; ++c) {
            float value = 0.0f;
            std::memcpy(&value, source + static_cast<size_t>(c) * 4, sizeof(value));
            channels[c] = value;
        }
        return;
    }
    if (format_.bits == 16) {
        for (uint16_t c = 0; c < format_.channels; ++c) {
            int16_t value = 0;
            std::memcpy(&value, source + static_cast<size_t>(c) * 2, sizeof(value));
            channels[c] = static_cast<float>(value) / 32768.0f;
        }
        return;
    }
    // 32-bit PCM: the only other format CreateSourceVoice admits.
    for (uint16_t c = 0; c < format_.channels; ++c) {
        int32_t value = 0;
        std::memcpy(&value, source + static_cast<size_t>(c) * 4, sizeof(value));
        channels[c] = static_cast<float>(value) / 2147483648.0f;
    }
}

uint32_t SourceVoice::mix_into(float* out, uint32_t frames, uint32_t out_channels, float master_gain,
                               EndedList& ended) {
    BufferNode* node = head_;
    if (!node || frames == 0 || node->frame_bytes == 0) return 0;
    const uint32_t available = (node->bytes - node->offset) / node->frame_bytes;
    if (available == 0) {
        pop_head(ended);
        return 0;
    }
    const uint32_t count = frames < available ? frames : available;
    const float gain = volume_ * master_gain;
    for (uint32_t frame = 0; frame < count; ++frame) {
        float input[kMaxChannels] = {0.0f, 0.0f};
        read_frame(node->data + node->offset + static_cast<size_t>(frame) * node->frame_bytes, input);
        float* destination = out + static_cast<size_t>(frame) * out_channels;
        if (out_channels == 1) {
            const float mono = format_.channels == 1 ? input[0] : 0.5f * (input[0] + input[1]);
            destination[0] += mono * gain;
        } else if (format_.channels == 1) {
            destination[0] += input[0] * gain;
            destination[1] += input[0] * gain;
        } else {
            destination[0] += input[0] * gain;
            destination[1] += input[1] * gain;
        }
    }
    node->offset += count * node->frame_bytes;
    samples_played_ += count;
    if (node->offset >= node->bytes) pop_head(ended);
    return count;
}

HRESULT SourceVoice::Start(UINT32 flags, UINT32) {
    if (flags != 0) {
        BX_VTABLE_STUB_LOG("IXAudio2SourceVoice", 19, "Start(flags)");
        return E_NOTIMPL;
    }
    engine_->enter();
    started_ = true;
    engine_->leave();
    return S_OK;
}

HRESULT SourceVoice::Stop(UINT32 flags, UINT32) {
    if (flags != 0) {
        BX_VTABLE_STUB_LOG("IXAudio2SourceVoice", 20, "Stop(flags)");
        return E_NOTIMPL;
    }
    engine_->enter();
    started_ = false;
    engine_->leave();
    return S_OK;
}

HRESULT SourceVoice::SubmitSourceBuffer(const XAUDIO2_BUFFER* buffer, const XAUDIO2_BUFFER_WMA* wma) {
    if (!buffer) return E_POINTER;
    if (wma) {
        BX_VTABLE_STUB_LOG("IXAudio2SourceVoice", 21, "SubmitSourceBuffer(XAUDIO2_BUFFER_WMA)");
        return E_INVALIDARG;
    }
    if (buffer->AudioBytes == 0) return E_INVALIDARG;
    if (!buffer->pAudioData) return E_INVALIDARG;
    if (format_.frame_bytes == 0 || buffer->AudioBytes % format_.frame_bytes != 0) return E_INVALIDARG;
    const uint32_t total_frames = buffer->AudioBytes / format_.frame_bytes;
    if (buffer->LoopCount != 0) {
        BX_VTABLE_STUB_LOG("IXAudio2SourceVoice", 21, "SubmitSourceBuffer(LoopCount)");
        return E_NOTIMPL;
    }
    if (buffer->PlayBegin != 0 || (buffer->PlayLength != 0 && buffer->PlayLength != total_frames)) {
        BX_VTABLE_STUB_LOG("IXAudio2SourceVoice", 21, "SubmitSourceBuffer(play region)");
        return E_NOTIMPL;
    }
    uint8_t* data = nullptr;
    size_t data_bytes = buffer->AudioBytes;
    if (format_.tag == WAVE_FORMAT_XMA2) {
        // A packet's header says how many frames begin in it; size the
        // destination for exactly that, decode, and enqueue only the samples
        // the decoder reports. Sizing the played buffer from the allocation
        // instead would play uninitialised memory after the decoded frames.
        const uint8_t* packet = static_cast<const uint8_t*>(buffer->pAudioData);
        if (data_bytes < kXmaPacketBytes || data_bytes % kXmaPacketBytes != 0) {
            log_format("xma_decode_refused", "bytes=%u is not a whole %u-byte packet",
                       static_cast<unsigned>(data_bytes), kXmaPacketBytes);
            return E_INVALIDARG;
        }
        const uint32_t header =
            (uint32_t(packet[0]) << 24) | (uint32_t(packet[1]) << 16) |
            (uint32_t(packet[2]) << 8) | uint32_t(packet[3]);
        const uint32_t frames = header >> 26;
        const uint32_t skip = header & 0xffu;
        const uint32_t first_frame_bit = (header >> 11) & 0x7fffu;
        if (frames == 0 || skip != 0 || first_frame_bit != 0) {
            log_format("xma_decode_refused",
                       "frames=%u skip=%u first_frame_bit=%u (one stream, from its first "
                       "packet, only)", frames, skip, first_frame_bit);
            return E_NOTIMPL;
        }
        const size_t frame_samples = bx_xma_frame_samples();
        const size_t out_samples = size_t(frames) * frame_samples * format_.channels;
        const size_t out_bytes = out_samples * sizeof(int16_t);
        data = static_cast<uint8_t*>(std::malloc(out_bytes));
        if (!data) return E_OUTOFMEMORY;
        size_t written = 0;
        const HRESULT decode_hr = bx_xma_decode_packet(
            format_.channels, format_.rate, packet, data_bytes,
            reinterpret_cast<int16_t*>(data), out_samples, &written);
        if (FAILED(decode_hr) || written == 0) {
            std::free(data);
            log_format("xma_decode_failed", "bytes=%u frames=%u written=%zu hr=0x%08lx",
                       static_cast<unsigned>(data_bytes), frames, written,
                       static_cast<unsigned long>(SUCCEEDED(decode_hr) ? E_FAIL : decode_hr));
            return SUCCEEDED(decode_hr) ? E_FAIL : decode_hr;
        }
        // Only the decoded samples are real; the rest of the allocation is
        // uninitialised and must never be played.
        data_bytes = written * sizeof(int16_t);
    } else {
        data = static_cast<uint8_t*>(std::malloc(data_bytes));
        if (!data) return E_OUTOFMEMORY;
        std::memcpy(data, buffer->pAudioData, data_bytes);
    }
    auto* node = new (std::nothrow) BufferNode();
    if (!node) {
        std::free(data);
        return E_OUTOFMEMORY;
    }
    node->data = data;
    node->bytes = data_bytes;
    node->frame_bytes = format_.frame_bytes;
    node->flags = buffer->Flags;
    node->context = buffer->pContext;

    engine_->enter();
    if (queued_bytes_ + buffer->AudioBytes > kMaxQueuedBytesPerVoice) {
        engine_->leave();
        std::free(data);
        delete node;
        log_warn("buffer_rejected", "queue limit is 64 MiB per voice");
        return E_OUTOFMEMORY;
    }
    if (tail_) {
        tail_->next = node;
    } else {
        head_ = node;
    }
    tail_ = node;
    ++queued_count_;
    queued_bytes_ += buffer->AudioBytes;
    const uint32_t queued = queued_count_;
    engine_->leave();

    log_format("buffer_submitted", "bytes=%u frames=%u queued=%u loop_count=%u flags=0x%x",
               buffer->AudioBytes, total_frames, queued, buffer->LoopCount, buffer->Flags);
    return S_OK;
}

HRESULT SourceVoice::FlushSourceBuffers() {
    engine_->enter();
    free_queue();
    engine_->leave();
    return S_OK;
}

void SourceVoice::GetState(XAUDIO2_VOICE_STATE* out, UINT32 flags) {
    if (!out) return;
    engine_->enter();
    out->pCurrentBufferContext = head_ ? head_->context : nullptr;
    out->BuffersQueued = queued_count_;
    out->SamplesPlayed = (flags & XAUDIO2_VOICE_NOSAMPLESPLAYED) ? 0 : samples_played_;
    engine_->leave();
}

HRESULT SourceVoice::SetFrequencyRatio(float ratio, UINT32) {
    if (ratio == 1.0f) return S_OK;
    // The mixer has no resampler. Refuse rather than play at the wrong pitch.
    log_format("frequency_ratio_refused", "ratio=%.9g supported=1", ratio);
    BX_VTABLE_STUB_LOG("IXAudio2SourceVoice", 26, "SetFrequencyRatio(not 1.0)");
    return E_NOTIMPL;
}

HRESULT SourceVoice::SetSourceSampleRate(UINT32 rate) {
    if (rate == format_.rate) return S_OK;
    log_format("source_rate_refused", "requested=%u supported=%u (no resampler)", rate, format_.rate);
    BX_VTABLE_STUB_LOG("IXAudio2SourceVoice", 28, "SetSourceSampleRate(not the creation rate)");
    return E_NOTIMPL;
}

// ------------------------------------------------------------- MasteringVoice

void MasteringVoice::destroy_from_engine() {
    engine_->destroy_master(this);
}

// ---------------------------------------------------------------------- Engine

Engine::Engine() {
    InitializeCriticalSection(&lock_);
    lock_ready_ = true;
    const DWORD length = GetEnvironmentVariableA(kCaptureEnv, capture_path_, sizeof(capture_path_));
    if (length == 0 || length >= sizeof(capture_path_)) {
        capture_path_[0] = '\0';
        if (length >= sizeof(capture_path_)) {
            log_warn("capture_path_too_long", "BX_AUDIO_CAPTURE does not fit in 1024 bytes; capture disabled");
        }
    }
}

Engine::~Engine() {
    StopEngine();
    SourceVoice* sources = nullptr;
    MasteringVoice* master = nullptr;
    if (lock_ready_) {
        EnterCriticalSection(&lock_);
        sources = sources_;
        master = master_;
        sources_ = nullptr;
        master_ = nullptr;
        LeaveCriticalSection(&lock_);
    } else {
        sources = sources_;
        master = master_;
    }
    while (sources) {
        SourceVoice* next = sources->next();
        sources->set_next(nullptr);
        delete sources;
        sources = next;
    }
    delete master;
    if (lock_ready_) {
        DeleteCriticalSection(&lock_);
        lock_ready_ = false;
    }
}

HRESULT Engine::QueryInterface(REFIID iid, void** out) {
    if (!out) return E_POINTER;
    *out = nullptr;
    if (IsEqualGUID(iid, kIIDUnknown) || IsEqualGUID(iid, kIIDIXAudio2)) {
        AddRef();
        *out = this;
        return S_OK;
    }
    BX_VTABLE_STUB_LOG("IXAudio2", 0, "QueryInterface(unsupported iid)");
    return E_NOINTERFACE;
}

ULONG Engine::AddRef() {
    return static_cast<ULONG>(InterlockedIncrement(&refs_));
}

ULONG Engine::Release() {
    const LONG remaining = InterlockedDecrement(&refs_);
    if (remaining == 0) delete this;
    return static_cast<ULONG>(remaining);
}

HRESULT Engine::RegisterForCallbacks(IXAudio2EngineCallback* callback) {
    if (!callback) return E_INVALIDARG;
    callback_.store(callback);
    return S_OK;
}

void Engine::UnregisterForCallbacks(IXAudio2EngineCallback* callback) {
    IXAudio2EngineCallback* expected = callback;
    callback_.compare_exchange_strong(expected, nullptr);
}

HRESULT Engine::CreateSourceVoice(IXAudio2SourceVoice** out, const WAVEFORMATEX* format, UINT32 flags,
                                  float max_frequency_ratio, IXAudio2VoiceCallback* callback,
                                  const XAUDIO2_VOICE_SENDS* send_list,
                                  const XAUDIO2_EFFECT_CHAIN* effect_chain) {
    if (!out) return E_POINTER;
    *out = nullptr;
    if (!format) return E_INVALIDARG;
    EnterCriticalSection(&lock_);
    const bool have_master = master_ != nullptr;
    const uint32_t master_rate = master_ ? master_->sample_rate() : 0;
    LeaveCriticalSection(&lock_);
    if (!have_master) {
        log_warn("source_voice_refused", "no mastering voice exists");
        return XAUDIO2_E_INVALID_CALL;
    }
    if (send_list || effect_chain) {
        BX_VTABLE_STUB_LOG("IXAudio2", 5, "CreateSourceVoice(send list or effect chain)");
        return E_NOTIMPL;
    }
    if (flags != 0) {
        log_format("source_voice_refused", "flags=0x%x are not implemented", flags);
        BX_VTABLE_STUB_LOG("IXAudio2", 5, "CreateSourceVoice(flags)");
        return E_NOTIMPL;
    }
    if (format->wFormatTag != WAVE_FORMAT_PCM && format->wFormatTag != WAVE_FORMAT_IEEE_FLOAT &&
        format->wFormatTag != WAVE_FORMAT_XMA2) {
        log_format("source_voice_refused", "format_tag=0x%x (PCM, IEEE float and XMA2 only)",
                   format->wFormatTag);
        return E_INVALIDARG;
    }
    if (format->nChannels < 1 || format->nChannels > kMaxChannels) {
        log_format("source_voice_refused", "channels=%u (1 or 2 only)", format->nChannels);
        return E_INVALIDARG;
    }
    if (format->nSamplesPerSec != master_rate) {
        log_format("source_voice_refused",
                   "rate=%u master_rate=%u (no sample-rate conversion)", format->nSamplesPerSec,
                   master_rate);
        return E_INVALIDARG;
    }
    uint32_t bits = format->wBitsPerSample;
    if (format->wFormatTag == WAVE_FORMAT_XMA2) {
        // The shim decodes XMA2 to interleaved i16 PCM, so the voice's frame
        // size is the decoded one whatever the container declares.
        bits = 16;
    } else if (format->wFormatTag == WAVE_FORMAT_IEEE_FLOAT) {
        if (bits != 32) return E_INVALIDARG;
    } else if (bits != 16 && bits != 32) {
        log_format("source_voice_refused", "bits=%u PCM (16 or 32 only)", bits);
        return E_INVALIDARG;
    }
    const uint32_t frame_bytes = static_cast<uint32_t>(format->nChannels) * (bits / 8u);
    if (format->wFormatTag != WAVE_FORMAT_XMA2 && format->nBlockAlign != frame_bytes) {
        log_format("source_voice_refused", "block_align=%u expected=%u", format->nBlockAlign, frame_bytes);
        return E_INVALIDARG;
    }
    if (!std::isfinite(max_frequency_ratio) || max_frequency_ratio <= 0.0f) {
        return E_INVALIDARG;
    }

    XAUDIO2_VOICE_DETAILS details{};
    details.CreationFlags = flags;
    details.ActiveFlags = 0;
    details.InputChannels = format->nChannels;
    details.InputSampleRate = format->nSamplesPerSec;
    auto* voice = new (std::nothrow) SourceVoice(this, details);
    if (!voice) return E_OUTOFMEMORY;
    VoiceFormat stored{};
    stored.tag = format->wFormatTag;
    stored.channels = format->nChannels;
    stored.rate = format->nSamplesPerSec;
    stored.bits = bits;
    stored.frame_bytes = frame_bytes;
    voice->set_format(stored);
    voice->set_callback(callback);

    EnterCriticalSection(&lock_);
    voice->set_next(sources_);
    sources_ = voice;
    LeaveCriticalSection(&lock_);

    *out = voice;
    log_format("source_voice_create",
               "channels=%u rate=%u bits=%u format_tag=0x%x callback=%s max_frequency_ratio=%.9g",
               stored.channels, stored.rate, stored.bits, stored.tag, callback ? "yes" : "no",
               max_frequency_ratio);
    return S_OK;
}

HRESULT Engine::CreateSubmixVoice(IXAudio2SubmixVoice**, UINT32, UINT32, UINT32, UINT32,
                                  const XAUDIO2_VOICE_SENDS*, const XAUDIO2_EFFECT_CHAIN*) {
    BX_VTABLE_STUB_LOG("IXAudio2", 6, "CreateSubmixVoice");
    return E_NOTIMPL;
}

HRESULT Engine::CreateMasteringVoice(IXAudio2MasteringVoice** out, UINT32 input_channels,
                                     UINT32 input_sample_rate, UINT32 flags, LPCWSTR device_id,
                                     const XAUDIO2_EFFECT_CHAIN* effect_chain,
                                     AUDIO_STREAM_CATEGORY category) {
    (void)category;
    if (!out) return E_POINTER;
    *out = nullptr;
    if (device_id) {
        BX_VTABLE_STUB_LOG("IXAudio2", 7, "CreateMasteringVoice(device id)");
        return E_NOTIMPL;
    }
    if (effect_chain) {
        BX_VTABLE_STUB_LOG("IXAudio2", 7, "CreateMasteringVoice(effect chain)");
        return E_NOTIMPL;
    }
    if (flags != 0) {
        BX_VTABLE_STUB_LOG("IXAudio2", 7, "CreateMasteringVoice(flags)");
        return E_NOTIMPL;
    }
    if (input_channels < 1 || input_channels > kMaxChannels) {
        log_format("mastering_voice_refused", "channels=%u (1 or 2 only)", input_channels);
        return E_INVALIDARG;
    }
    if (input_sample_rate < kMinSampleRate || input_sample_rate > kMaxSampleRate) {
        log_format("mastering_voice_refused", "rate=%u (8000..192000)", input_sample_rate);
        return E_INVALIDARG;
    }

    XAUDIO2_VOICE_DETAILS details{};
    details.InputChannels = input_channels;
    details.InputSampleRate = input_sample_rate;
    auto* voice = new (std::nothrow) MasteringVoice(this, details);
    if (!voice) return E_OUTOFMEMORY;

    EnterCriticalSection(&lock_);
    if (master_) {
        LeaveCriticalSection(&lock_);
        delete voice;
        log_warn("mastering_voice_refused", "one mastering voice already exists");
        return XAUDIO2_E_INVALID_CALL;
    }
    master_ = voice;
    LeaveCriticalSection(&lock_);

    *out = voice;
    log_format("mastering_voice_create", "channels=%u rate=%u format=float32-le", input_channels,
               input_sample_rate);

    // The capture sink is a per-process diagnostic; log the one record naming its
    // exact layout once, even if a title creates several engines.
    static std::atomic<bool> capture_logged{false};
    if (capture_path_[0] && !capture_logged.exchange(true)) {
        log_format("capture_configured",
                   "path=%s format=float32-le interleaved sample_rate=%u channels=%u (raw, no header)",
                   capture_path_, input_sample_rate, input_channels);
    }
    return S_OK;
}

HRESULT Engine::StartEngine() {
    if (running_.load()) return S_OK;
    if (capture_path_[0] && !open_capture()) {
        // The capture sink is a diagnostic: a bad path must not fail the engine.
        // open_capture() logged the reason; mixing continues and is discarded.
    }
    stop_event_ = CreateEventW(nullptr, TRUE, FALSE, nullptr);
    if (!stop_event_) {
        const DWORD error = GetLastError();
        close_capture();
        return HRESULT_FROM_WIN32(error);
    }
    running_.store(true);
    thread_ = CreateThread(nullptr, 0, &Engine::thread_entry, this, 0, nullptr);
    if (!thread_) {
        const DWORD error = GetLastError();
        running_.store(false);
        CloseHandle(stop_event_);
        stop_event_ = nullptr;
        close_capture();
        return HRESULT_FROM_WIN32(error);
    }
    log_format("engine_start", "quantum=%u/%u per_second capture=%s",
               static_cast<unsigned>(XAUDIO2_QUANTUM_NUMERATOR),
               static_cast<unsigned>(XAUDIO2_QUANTUM_DENOMINATOR),
               capture_ != INVALID_HANDLE_VALUE ? "on" : "off");
    return S_OK;
}

void Engine::StopEngine() {
    if (!running_.exchange(false)) {
        close_capture();
        return;
    }
    if (stop_event_) SetEvent(stop_event_);
    if (thread_) {
        WaitForSingleObject(thread_, INFINITE);
        CloseHandle(thread_);
        thread_ = nullptr;
    }
    if (stop_event_) {
        CloseHandle(stop_event_);
        stop_event_ = nullptr;
    }
    close_capture();
    log_format("engine_stop", "quanta=%llu frames_mixed=%llu capture_bytes=%llu",
               static_cast<unsigned long long>(mix_quanta_),
               static_cast<unsigned long long>(frames_mixed_),
               static_cast<unsigned long long>(capture_bytes_));
}

HRESULT Engine::CommitChanges(UINT32) {
    // Every operation in this shim is applied immediately; there is nothing to
    // commit, so S_OK is the truthful answer rather than a stub.
    return S_OK;
}

void Engine::GetPerformanceData(XAUDIO2_PERFORMANCE_DATA* out) {
    BX_VTABLE_STUB_LOG("IXAudio2", 11, "GetPerformanceData");
    if (out) std::memset(out, 0, sizeof(*out));
}

void Engine::SetDebugConfiguration(const XAUDIO2_DEBUG_CONFIGURATION*, void*) {
    BX_VTABLE_STUB_LOG("IXAudio2", 12, "SetDebugConfiguration");
}

void Engine::destroy_source(SourceVoice* voice) {
    if (!lock_ready_ || !voice) return;
    EnterCriticalSection(&lock_);
    SourceVoice* previous = nullptr;
    SourceVoice* current = sources_;
    while (current && current != voice) {
        previous = current;
        current = current->next();
    }
    if (current == voice) {
        if (previous) {
            previous->set_next(current->next());
        } else {
            sources_ = current->next();
        }
    }
    LeaveCriticalSection(&lock_);
    delete voice;
}

void Engine::destroy_master(MasteringVoice* voice) {
    if (!voice) return;
    EnterCriticalSection(&lock_);
    if (master_ == voice) master_ = nullptr;
    LeaveCriticalSection(&lock_);
    delete voice;
}

DWORD WINAPI Engine::thread_entry(LPVOID self) {
    auto* engine = static_cast<Engine*>(self);
    while (WaitForSingleObject(engine->stop_event_, 10) == WAIT_TIMEOUT) {
        IXAudio2EngineCallback* callback = engine->callback_.load();
        if (callback) callback->OnProcessingPassStart();
        engine->mix_quantum();
        if (callback) callback->OnProcessingPassEnd();
    }
    return 0;
}

void Engine::mix_quantum() {
    EndedList ended{};
    float mix[kMaxChannels * kMaxFramesPerQuantum];
    uint32_t produced = 0;
    uint32_t channels = 0;

    EnterCriticalSection(&lock_);
    if (!master_) {
        LeaveCriticalSection(&lock_);
        return;
    }
    channels = master_->channels();
    uint32_t frames = master_->sample_rate() / XAUDIO2_QUANTUM_DENOMINATOR;
    if (frames == 0) frames = 1;
    if (frames > kMaxFramesPerQuantum) frames = kMaxFramesPerQuantum;
    std::memset(mix, 0, static_cast<size_t>(channels) * frames * sizeof(float));
    const float master_gain = master_->volume();

    for (SourceVoice* voice = sources_; voice; voice = voice->next()) {
        if (!voice->started()) continue;
        uint32_t offset = 0;
        while (offset < frames) {
            const uint32_t got = voice->mix_into(mix + static_cast<size_t>(offset) * channels,
                                                 frames - offset, channels, master_gain, ended);
            if (got == 0) break;
            offset += got;
        }
        if (offset > produced) produced = offset;
    }
    ++mix_quanta_;
    LeaveCriticalSection(&lock_);

    for (uint32_t i = 0; i < ended.count; ++i) {
        ended.items[i].callback->OnBufferEnd(ended.items[i].context);
        if (ended.items[i].flags & XAUDIO2_END_OF_STREAM) {
            ended.items[i].callback->OnStreamEnd();
        }
    }
    if (ended.overflow && !callback_overflow_logged_) {
        callback_overflow_logged_ = true;
        log_warn("callback_events_dropped",
                 "more than 32 buffers ended in one quantum; extra OnBufferEnd calls were skipped");
    }

    if (produced > 0) {
        write_capture(mix, produced, channels);
        frames_mixed_ += produced;
    }
}

bool Engine::open_capture() {
    if (!capture_path_[0]) return true;
    if (capture_ != INVALID_HANDLE_VALUE) return true;
    const DWORD disposition = capture_created_once_ ? OPEN_ALWAYS : CREATE_ALWAYS;
    capture_ = CreateFileA(capture_path_, GENERIC_WRITE, FILE_SHARE_READ, nullptr, disposition,
                           FILE_ATTRIBUTE_NORMAL, nullptr);
    capture_created_once_ = true;
    if (capture_ == INVALID_HANDLE_VALUE) {
        if (!capture_error_logged_) {
            capture_error_logged_ = true;
            char detail[512];
            std::snprintf(detail, sizeof(detail), "path=%s error=%lu", capture_path_, GetLastError());
            log_warn("capture_open_failed", detail);
        }
        return false;
    }
    if (disposition == OPEN_ALWAYS) {
        LARGE_INTEGER zero{};
        SetFilePointerEx(capture_, zero, nullptr, FILE_END);
    }
    return true;
}

void Engine::close_capture() {
    if (capture_ != INVALID_HANDLE_VALUE) {
        CloseHandle(capture_);
        capture_ = INVALID_HANDLE_VALUE;
    }
}

void Engine::write_capture(const float* data, uint32_t frames, uint32_t channels) {
    if (capture_ == INVALID_HANDLE_VALUE) return;
    const DWORD bytes = frames * channels * static_cast<DWORD>(sizeof(float));
    const auto* cursor = reinterpret_cast<const uint8_t*>(data);
    DWORD remaining = bytes;
    while (remaining > 0) {
        DWORD written = 0;
        if (!WriteFile(capture_, cursor, remaining, &written, nullptr) || written == 0) {
            if (!capture_error_logged_) {
                capture_error_logged_ = true;
                char detail[256];
                std::snprintf(detail, sizeof(detail), "path=%s error=%lu", capture_path_, GetLastError());
                log_warn("capture_write_failed", detail);
            }
            close_capture();
            return;
        }
        cursor += written;
        remaining -= written;
        capture_bytes_ += written;
    }
}

}  // namespace

// ------------------------------------------------------------------- exports

extern "C" HRESULT WINAPI XAudio2Create(IXAudio2** out, UINT32 flags,
                                        XAUDIO2_PROCESSOR processor) {
    if (!out) return E_POINTER;
    *out = nullptr;
    if (flags & ~static_cast<UINT32>(XAUDIO2_DEBUG_ENGINE)) {
        log_format("engine_refused", "flags=0x%x (only XAUDIO2_DEBUG_ENGINE is accepted)", flags);
        return E_INVALIDARG;
    }
    auto* engine = new (std::nothrow) Engine();
    if (!engine) return E_OUTOFMEMORY;
    *out = engine;
    log_format("engine_create", "flags=0x%x processor=0x%x", flags, processor);
    return S_OK;
}

extern "C" HRESULT WINAPI XAudio2CreateWithVersionInfo(IXAudio2** out, UINT32 flags,
                                                       XAUDIO2_PROCESSOR processor, DWORD version) {
    const HRESULT result = XAudio2Create(out, flags, processor);
    log_format("engine_create_with_version_info", "ntddversion=0x%lx result=0x%08lx",
               static_cast<unsigned long>(version), static_cast<unsigned long>(result));
    return result;
}
