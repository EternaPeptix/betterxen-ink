// test_audio_playback: end-to-end PCM through BetterXen's XAudio2_9 software mixer.
//
// The fixture generates a synthetic 440 Hz sine (48 kHz, mono, 16-bit PCM,
// 512 samples), submits it to an IXAudio2SourceVoice, starts the engine and the
// voice, and lets the shim's mixing thread render it. BX_AUDIO_CAPTURE is set by
// this fixture (before XAudio2Create, because the shim reads it when the engine
// is created) to a fresh temp file; the shim writes raw little-endian float32,
// interleaved, at the mastering voice's 48 kHz / 2 channels, with no header.
//
// The captured file is then checked independently:
//   * exact byte length: 512 frames * 2 channels * 4 bytes = 4096;
//   * every sample equals 0.5*sin(2*pi*440*n/48000) within 1e-4 (the PCM16
//     source is quantised, so the bound is the quantiser's, not the mixer's);
//   * peak amplitude is 0.5 within 1e-3 and the file is not all zeros;
//   * both channels carry the identical mono signal.
//
// A final gate measures lifecycle memory: eight create -> submit 32768 frames
// -> drain -> stop -> destroy -> release cycles copy 512 KiB of PCM in total,
// and process private usage must grow by less than 256 KiB while every cycle
// ends with BuffersQueued=0 and a rewritten 262144-byte capture.
//
// Exit: 0 pass, 1 verification failed, 3 API/usage error.
#include <windows.h>
#include <psapi.h>
#include <xaudio2.h>

#include <cmath>
#include <cstdarg>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <cwchar>
#include <vector>

namespace {

constexpr uint32_t kChannels = 2;
constexpr uint32_t kRate = 48000;
constexpr uint32_t kFrames = 512;
constexpr double kFrequency = 440.0;
constexpr double kAmplitude = 0.5;
constexpr float kEpsilon = 1e-4f;
constexpr size_t kCaptureBytes = static_cast<size_t>(kFrames) * kChannels * sizeof(float);

// The bounded-memory loop copies this many bytes of PCM through the queue in
// total (8 cycles * 32768 mono PCM16 frames); the limit is deliberately smaller
// than that, so a queue that is never released fails the gate.
constexpr uint32_t kMemoryCycles = 8;
constexpr uint32_t kMemoryFrames = 32768;
constexpr size_t kMemoryBytesPerCycle = static_cast<size_t>(kMemoryFrames) * 2;
constexpr size_t kMemoryCaptureBytes = static_cast<size_t>(kMemoryFrames) * kChannels * sizeof(float);
constexpr size_t kMemoryLimit = 256u * 1024u;

const GUID kIIDUnknown = {0x00000000, 0x0000, 0x0000,
                          {0xc0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46}};
const GUID kIIDIXAudio2 = {0x2b02e3cf, 0x2e0b, 0x4ec3,
                           {0xbe, 0x45, 0x1b, 0x2a, 0x3f, 0xe7, 0x21, 0x0d}};

using CreateFn = HRESULT(WINAPI*)(IXAudio2**, UINT32, XAUDIO2_PROCESSOR);
CreateFn g_create = nullptr;

int g_failures = 0;

void gate(const char* name, bool ok, const char* fmt, ...) {
    std::printf("gate %s %s ", name, ok ? "pass" : "FAIL");
    va_list args;
    va_start(args, fmt);
    std::vprintf(fmt, args);
    va_end(args);
    std::printf("\n");
    std::fflush(stdout);
    if (!ok) ++g_failures;
}

void fail_api(const char* what, HRESULT hr) {
    std::printf("FAIL: test_audio_playback: %s (hr=0x%08lx)\n", what,
                static_cast<unsigned long>(hr));
}

double expected_sample(uint32_t frame) {
    return kAmplitude * std::sin(2.0 * 3.14159265358979323846 * kFrequency * frame / kRate);
}

int16_t quantise(uint32_t frame) {
    const double scaled = expected_sample(frame) * 32768.0;
    long value = std::lrint(scaled);
    if (value > 32767) value = 32767;
    if (value < -32768) value = -32768;
    return static_cast<int16_t>(value);
}

HANDLE open_capture(const char* path, DWORD access, DWORD creation) {
    return CreateFileA(path, access, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, nullptr,
                       creation, FILE_ATTRIBUTE_NORMAL, nullptr);
}

bool file_size(const char* path, uint64_t* out) {
    HANDLE file = open_capture(path, GENERIC_READ, OPEN_EXISTING);
    if (file == INVALID_HANDLE_VALUE) return false;
    LARGE_INTEGER size{};
    const bool ok = GetFileSizeEx(file, &size) != 0;
    CloseHandle(file);
    if (ok) *out = static_cast<uint64_t>(size.QuadPart);
    return ok;
}

bool wait_for_size(const char* path, uint64_t expected, uint32_t timeout_ms) {
    const uint64_t start = GetTickCount64();
    for (;;) {
        uint64_t size = 0;
        if (file_size(path, &size) && size >= expected) return true;
        if (GetTickCount64() - start >= timeout_ms) return false;
        Sleep(5);
    }
}

// Wine reports PrivateUsage as 0 (measured: PROCESS_MEMORY_COUNTERS_EX.PrivateUsage=0 on
// CrossOver 26.3), so the bounded-memory gate walks the process heaps instead. Busy-block
// bytes include the shim's queue copies (malloc) and the engine/voice objects, and are read
// only after StopEngine has joined the mixing thread, so the heap is quiescent.
size_t heap_bytes() {
    HANDLE heaps[64]{};
    const DWORD count = GetProcessHeaps(64, heaps);
    if (count == 0 || count > 64) return 0;
    size_t total = 0;
    for (DWORD i = 0; i < count; ++i) {
        if (!HeapLock(heaps[i])) continue;
        PROCESS_HEAP_ENTRY entry{};
        while (HeapWalk(heaps[i], &entry)) {
            if (entry.wFlags & PROCESS_HEAP_ENTRY_BUSY) total += entry.cbData;
        }
        HeapUnlock(heaps[i]);
    }
    return total;
}

bool drain(IXAudio2SourceVoice* voice, XAUDIO2_VOICE_STATE* state, uint32_t timeout_ms) {
    const uint64_t start = GetTickCount64();
    for (;;) {
        voice->GetState(state, 0);
        if (state->BuffersQueued == 0) return true;
        if (GetTickCount64() - start >= timeout_ms) return false;
        Sleep(5);
    }
}

// One complete engine lifecycle. Used by the bounded-memory gate with a large
// buffer; the first playback path above is deliberately kept separate so its
// gate details describe the measured sine run, not a loop average.
bool lifecycle_cycle(const char* capture, uint32_t frames, bool expect_capture, size_t* capture_bytes,
                     uint32_t* queued_after, HRESULT* failure) {
    *capture_bytes = 0;
    *queued_after = 0xFFFFFFFFu;
    *failure = S_OK;

    IXAudio2* engine = nullptr;
    HRESULT hr = g_create ? g_create(&engine, 0, XAUDIO2_DEFAULT_PROCESSOR) : E_FAIL;
    if (FAILED(hr) || !engine) {
        *failure = hr;
        return false;
    }
    IXAudio2MasteringVoice* master = nullptr;
    hr = engine->CreateMasteringVoice(&master, kChannels, kRate, 0, nullptr, nullptr,
                                      AudioCategory_GameEffects);
    if (FAILED(hr) || !master) {
        *failure = hr;
        engine->Release();
        return false;
    }
    WAVEFORMATEX format{};
    format.wFormatTag = WAVE_FORMAT_PCM;
    format.nChannels = 1;
    format.nSamplesPerSec = kRate;
    format.wBitsPerSample = 16;
    format.nBlockAlign = 2;
    format.nAvgBytesPerSec = kRate * 2;
    IXAudio2SourceVoice* voice = nullptr;
    hr = engine->CreateSourceVoice(&voice, &format, 0, 1.0f, nullptr, nullptr, nullptr);
    if (FAILED(hr) || !voice) {
        *failure = hr;
        master->DestroyVoice();
        engine->Release();
        return false;
    }

    std::vector<int16_t> pcm(frames);
    for (uint32_t frame = 0; frame < frames; ++frame) pcm[frame] = quantise(frame % kFrames);

    XAUDIO2_BUFFER buffer{};
    buffer.AudioBytes = static_cast<UINT32>(pcm.size() * sizeof(int16_t));
    buffer.pAudioData = reinterpret_cast<const BYTE*>(pcm.data());
    buffer.Flags = XAUDIO2_END_OF_STREAM;
    hr = voice->SubmitSourceBuffer(&buffer, nullptr);
    if (FAILED(hr)) {
        *failure = hr;
        voice->DestroyVoice();
        master->DestroyVoice();
        engine->Release();
        return false;
    }
    hr = engine->StartEngine();
    if (FAILED(hr)) {
        *failure = hr;
        voice->DestroyVoice();
        master->DestroyVoice();
        engine->Release();
        return false;
    }
    hr = voice->Start(0, XAUDIO2_COMMIT_NOW);
    if (FAILED(hr)) {
        *failure = hr;
        engine->StopEngine();
        voice->DestroyVoice();
        master->DestroyVoice();
        engine->Release();
        return false;
    }

    XAUDIO2_VOICE_STATE state{};
    const bool drained = drain(voice, &state, 5000);
    *queued_after = state.BuffersQueued;
    engine->StopEngine();
    voice->DestroyVoice();
    master->DestroyVoice();

    uint64_t size = 0;
    if (!file_size(capture, &size)) size = 0;
    *capture_bytes = static_cast<size_t>(size);
    engine->Release();
    const size_t expected_capture = expect_capture ? kMemoryCaptureBytes : 0;
    return drained && state.BuffersQueued == 0 && state.SamplesPlayed == frames &&
           *capture_bytes == expected_capture;
}

}  // namespace

int main() {
    std::setvbuf(stdout, nullptr, _IONBF, 0);

    // The fixture configures its own diagnostic capture sink. The shim reads the
    // variable when the engine is created, so it must be set before
    // XAudio2Create -- and the file must not exist from an earlier run.
    char temp_dir[MAX_PATH]{};
    if (GetTempPathA(MAX_PATH, temp_dir) == 0) {
        std::printf("FAIL: test_audio_playback: GetTempPathA failed\n");
        return 3;
    }
    char capture[MAX_PATH]{};
    std::snprintf(capture, sizeof(capture), "%sbx-audio-playback-%lu-%llu.pcm", temp_dir,
                  static_cast<unsigned long>(GetCurrentProcessId()),
                  static_cast<unsigned long long>(GetTickCount64()));
    DeleteFileA(capture);
    if (!SetEnvironmentVariableA("BX_AUDIO_CAPTURE", capture)) {
        std::printf("FAIL: test_audio_playback: SetEnvironmentVariableA(BX_AUDIO_CAPTURE) failed\n");
        return 3;
    }
    std::printf("capture: %s format=float32-le interleaved rate=%u channels=%u raw\n", capture, kRate,
                kChannels);

    // Load the shim from beside this executable by absolute path, and prove that
    // the loaded module really is this file (the bottle also contains Wine's
    // xaudio2_9.dll builtin stub).
    wchar_t exe_path[MAX_PATH]{};
    if (GetModuleFileNameW(nullptr, exe_path, MAX_PATH) == 0) {
        std::printf("FAIL: test_audio_playback: GetModuleFileNameW failed\n");
        return 3;
    }
    wchar_t* separator = wcsrchr(exe_path, L'\\');
    if (!separator) {
        std::printf("FAIL: test_audio_playback: executable path has no directory\n");
        return 3;
    }
    separator[1] = L'\0';
    wchar_t dll_path[MAX_PATH]{};
    lstrcpynW(dll_path, exe_path, MAX_PATH);
    lstrcatW(dll_path, L"XAudio2_9.dll");

    HMODULE module = LoadLibraryW(dll_path);
    wchar_t loaded_path[MAX_PATH]{};
    const bool loaded_expected = module &&
        GetModuleFileNameW(module, loaded_path, MAX_PATH) != 0 &&
        lstrcmpiW(loaded_path, dll_path) == 0;
    CreateFn create = module
        ? reinterpret_cast<CreateFn>(reinterpret_cast<void*>(GetProcAddress(module, "XAudio2Create")))
        : nullptr;
    g_create = create;
    using CreateVersionFn = HRESULT(WINAPI*)(IXAudio2**, UINT32, XAUDIO2_PROCESSOR, DWORD);
    CreateVersionFn create_version = module
        ? reinterpret_cast<CreateVersionFn>(
              reinterpret_cast<void*>(GetProcAddress(module, "XAudio2CreateWithVersionInfo")))
        : nullptr;
    const bool has_version_export = create_version != nullptr;
    if (!module || !create || !has_version_export || !loaded_expected) {
        std::printf("FAIL: test_audio_playback: XAudio2_9.dll unavailable (module=%p create=%p "
                    "version_export=%d loaded=%ls expected=%ls error=%lu)\n",
                    static_cast<void*>(module), reinterpret_cast<void*>(create), has_version_export ? 1 : 0,
                    loaded_path, dll_path, GetLastError());
        return 3;
    }

    IXAudio2* engine = nullptr;
    HRESULT hr = create(&engine, 0, XAUDIO2_DEFAULT_PROCESSOR);
    const HRESULT create_hr = hr;
    bool init_ok = SUCCEEDED(hr) && engine != nullptr;
    bool qi_ok = false;
    HRESULT version_hr = E_FAIL;
    bool version_ok = false;
    if (init_ok) {
        IXAudio2* version_engine = nullptr;
        version_hr = create_version(&version_engine, 0, XAUDIO2_DEFAULT_PROCESSOR, 0x000A0000);
        version_ok = SUCCEEDED(version_hr) && version_engine != nullptr;
        if (version_engine) version_engine->Release();

        IXAudio2* same = nullptr;
        const HRESULT qi = engine->QueryInterface(kIIDIXAudio2, reinterpret_cast<void**>(&same));
        qi_ok = SUCCEEDED(qi) && same == engine;
        if (same) same->Release();
        IXAudio2* unknown = nullptr;
        const HRESULT qi_unknown = engine->QueryInterface(kIIDUnknown, reinterpret_cast<void**>(&unknown));
        if (SUCCEEDED(qi_unknown) && unknown) unknown->Release();
        qi_ok = qi_ok && SUCCEEDED(qi_unknown);
        const ULONG refs = engine->AddRef();
        engine->Release();
        qi_ok = qi_ok && refs == 2;
    }
    if (!init_ok) {
        fail_api("XAudio2Create", create_hr);
        gate("audio.engine_init", false, "XAudio2Create hr=0x%08lx",
             static_cast<unsigned long>(create_hr));
        std::printf("FAIL: test_audio_playback gates=5 failures=%d\n", g_failures);
        return 1;
    }

    IXAudio2MasteringVoice* master = nullptr;
    hr = engine->CreateMasteringVoice(&master, kChannels, kRate, 0, nullptr, nullptr,
                                      AudioCategory_GameEffects);
    XAUDIO2_VOICE_DETAILS master_details{};
    DWORD channel_mask = 0;
    const bool master_ok = SUCCEEDED(hr) && master != nullptr;
    if (master_ok) {
        master->GetVoiceDetails(&master_details);
        master->GetChannelMask(&channel_mask);
    }
    const bool engine_gate = master_ok && master_details.InputChannels == kChannels &&
        master_details.InputSampleRate == kRate && channel_mask == 0x3u;
    gate("audio.engine_init", engine_gate && qi_ok && version_ok,
         "module=%ls exports=2 create_hr=0x%08lx version_hr=0x%08lx qi=1 master_hr=0x%08lx "
         "master=%uch/%uHz mask=0x%lx",
         loaded_path, static_cast<unsigned long>(create_hr), static_cast<unsigned long>(version_hr),
         static_cast<unsigned long>(hr), master_details.InputChannels,
         master_details.InputSampleRate, static_cast<unsigned long>(channel_mask));
    if (!engine_gate) {
        if (master) master->DestroyVoice();
        engine->Release();
        std::printf("FAIL: test_audio_playback gates=5 failures=%d\n", g_failures);
        return 1;
    }

    WAVEFORMATEX format{};
    format.wFormatTag = WAVE_FORMAT_PCM;
    format.nChannels = 1;
    format.nSamplesPerSec = kRate;
    format.wBitsPerSample = 16;
    format.nBlockAlign = 2;
    format.nAvgBytesPerSec = kRate * 2;

    IXAudio2SourceVoice* voice = nullptr;
    hr = engine->CreateSourceVoice(&voice, &format, 0, 1.0f, nullptr, nullptr, nullptr);
    if (FAILED(hr) || !voice) {
        fail_api("CreateSourceVoice", hr);
        gate("audio.voice_submit", false, "CreateSourceVoice hr=0x%08lx", static_cast<unsigned long>(hr));
        master->DestroyVoice();
        engine->Release();
        std::printf("FAIL: test_audio_playback gates=5 failures=%d\n", g_failures);
        return 1;
    }

    const HRESULT ratio_ok = voice->SetFrequencyRatio(1.0f, XAUDIO2_COMMIT_NOW);
    const HRESULT ratio_refused = voice->SetFrequencyRatio(1.5f, XAUDIO2_COMMIT_NOW);
    float ratio = 0.0f;
    voice->GetFrequencyRatio(&ratio);
    float volume = 0.0f;
    voice->SetVolume(0.25f, XAUDIO2_COMMIT_NOW);
    voice->GetVolume(&volume);
    const bool volume_ok = volume == 0.25f;
    voice->SetVolume(1.0f, XAUDIO2_COMMIT_NOW);

    int16_t pcm[kFrames]{};
    double peak_expected = 0.0;
    for (uint32_t frame = 0; frame < kFrames; ++frame) {
        pcm[frame] = quantise(frame);
        const double magnitude = std::fabs(expected_sample(frame));
        if (magnitude > peak_expected) peak_expected = magnitude;
    }

    XAUDIO2_BUFFER buffer{};
    buffer.AudioBytes = sizeof(pcm);
    buffer.pAudioData = reinterpret_cast<const BYTE*>(pcm);
    buffer.Flags = XAUDIO2_END_OF_STREAM;
    buffer.pContext = const_cast<char*>("sine-440");
    hr = voice->SubmitSourceBuffer(&buffer, nullptr);
    XAUDIO2_VOICE_STATE state{};
    voice->GetState(&state, 0);
    const bool submit_ok = SUCCEEDED(hr) && state.BuffersQueued == 1 && state.SamplesPlayed == 0 &&
        ratio_ok == S_OK && ratio_refused == E_NOTIMPL && ratio == 1.0f && volume_ok;
    gate("audio.voice_submit", submit_ok,
         "voices=2 bytes=%u frames=%u queued=%u samples_played=%llu format=pcm16/%uHz/1ch "
         "freq_ratio_ok=0x%08lx freq_ratio_refused=0x%08lx get_freq_ratio=%.1f volume_set_get=%d",
         buffer.AudioBytes, kFrames, state.BuffersQueued,
         static_cast<unsigned long long>(state.SamplesPlayed), kRate,
         static_cast<unsigned long>(ratio_ok), static_cast<unsigned long>(ratio_refused), ratio,
         volume_ok ? 1 : 0);
    if (!submit_ok) {
        voice->DestroyVoice();
        master->DestroyVoice();
        engine->Release();
        std::printf("FAIL: test_audio_playback gates=5 failures=%d\n", g_failures);
        return 1;
    }

    const uint64_t playback_start = GetTickCount64();
    hr = engine->StartEngine();
    const HRESULT start_voice = SUCCEEDED(hr) ? voice->Start(0, XAUDIO2_COMMIT_NOW) : hr;
    bool drained = false;
    if (SUCCEEDED(start_voice)) {
        drained = drain(voice, &state, 5000);
    }
    const uint64_t drained_ms = GetTickCount64() - playback_start;
    const bool capture_complete = wait_for_size(capture, kCaptureBytes, 2000);
    engine->StopEngine();
    uint64_t mix_capture_bytes = 0;
    file_size(capture, &mix_capture_bytes);
    const bool mix_ok = SUCCEEDED(hr) && SUCCEEDED(start_voice) && drained &&
        state.BuffersQueued == 0 && state.SamplesPlayed == kFrames && capture_complete &&
        mix_capture_bytes == kCaptureBytes;
    gate("audio.mix_produced", mix_ok,
         "engine_start=0x%08lx voice_start=0x%08lx frames=%llu queued=%u capture_bytes=%llu "
         "expected_bytes=%zu wall_ms=%llu",
         static_cast<unsigned long>(hr), static_cast<unsigned long>(start_voice),
         static_cast<unsigned long long>(state.SamplesPlayed), state.BuffersQueued,
         static_cast<unsigned long long>(mix_capture_bytes), kCaptureBytes,
         static_cast<unsigned long long>(drained_ms));

    // Read the capture and compare it with the sine the fixture generated.
    std::vector<float> captured;
    uint64_t captured_size = 0;
    bool read_ok = false;
    if (file_size(capture, &captured_size) && captured_size == kCaptureBytes) {
        captured.resize(static_cast<size_t>(captured_size) / sizeof(float));
        HANDLE file = open_capture(capture, GENERIC_READ, OPEN_EXISTING);
        if (file != INVALID_HANDLE_VALUE) {
            DWORD total = 0;
            read_ok = true;
            while (total < captured_size) {
                DWORD got = 0;
                if (!ReadFile(file, reinterpret_cast<BYTE*>(captured.data()) + total,
                              static_cast<DWORD>(captured_size) - total, &got, nullptr) ||
                    got == 0) {
                    read_ok = false;
                    break;
                }
                total += got;
            }
            CloseHandle(file);
        }
    }

    float max_delta = 0.0f;
    float peak = 0.0f;
    uint32_t nonzero = 0;
    uint32_t stereo_mismatches = 0;
    uint32_t over_epsilon = 0;
    if (read_ok) {
        for (uint32_t frame = 0; frame < kFrames; ++frame) {
            const float expected = static_cast<float>(expected_sample(frame));
            for (uint32_t channel = 0; channel < kChannels; ++channel) {
                const float actual = captured[static_cast<size_t>(frame) * kChannels + channel];
                const float delta = std::fabs(actual - expected);
                if (delta > max_delta) max_delta = delta;
                if (delta > kEpsilon) ++over_epsilon;
                if (actual != 0.0f) ++nonzero;
                const float magnitude = std::fabs(actual);
                if (magnitude > peak) peak = magnitude;
            }
            if (captured[static_cast<size_t>(frame) * kChannels] !=
                captured[static_cast<size_t>(frame) * kChannels + 1]) {
                ++stereo_mismatches;
            }
        }
    }
    const bool amplitude_ok = std::fabs(peak - static_cast<float>(peak_expected)) <= 1e-3f;
    const bool capture_ok = read_ok && max_delta <= kEpsilon && amplitude_ok && nonzero > 0 &&
        stereo_mismatches == 0;
    gate("audio.capture_matches", capture_ok,
         "frames=%u channels=%u bytes=%llu expected_bytes=%zu max_delta=%.9g epsilon=%.1g "
         "peak=%.9g expected_peak=%.9g nonzero=%u/%u stereo_mismatches=%u over_epsilon=%u",
         kFrames, kChannels, static_cast<unsigned long long>(captured_size), kCaptureBytes, max_delta,
         kEpsilon, peak, static_cast<float>(peak_expected), nonzero, kFrames * kChannels,
         stereo_mismatches, over_epsilon);

    voice->DestroyVoice();
    master->DestroyVoice();
    const ULONG released = engine->Release();

    // Lifecycle memory: eight full create/submit/drain/stop/destroy/release
    // cycles copy 512 KiB of PCM through the queue. Process private usage must
    // stay below the 256 KiB limit, every cycle must drain to zero queued
    // buffers, and each cycle's capture must be exactly one 32768-frame file.
    size_t cycle_capture = 0;
    uint32_t cycle_queued = 0xFFFFFFFFu;
    HRESULT cycle_failure = S_OK;
    // Warm-up cycle so allocator growth from first use is not counted.
    lifecycle_cycle(capture, 16, true, &cycle_capture, &cycle_queued, &cycle_failure);
    const size_t memory_start = heap_bytes();
    bool memory_ok = memory_start != 0;
    size_t last_capture = 0;
    uint32_t last_queued = 0xFFFFFFFFu;
    for (uint32_t cycle = 0; cycle < kMemoryCycles && memory_ok; ++cycle) {
        cycle_failure = S_OK;
        const bool ok = lifecycle_cycle(capture, kMemoryFrames, true, &cycle_capture, &cycle_queued,
                                        &cycle_failure);
        if (!ok) {
            memory_ok = false;
            break;
        }
        last_capture = cycle_capture;
        last_queued = cycle_queued;
    }
    const size_t memory_end = heap_bytes();
    const size_t growth = memory_end > memory_start ? memory_end - memory_start : 0;

    // Unset capture is the "silent host" path: the mixer must consume and discard
    // exactly the same audio without creating a file.
    SetEnvironmentVariableA("BX_AUDIO_CAPTURE", "");
    DeleteFileA(capture);
    size_t discard_capture = 1;
    uint32_t discard_queued = 0xFFFFFFFFu;
    HRESULT discard_failure = S_OK;
    const bool discard_ok = lifecycle_cycle(capture, kFrames, false, &discard_capture, &discard_queued,
                                            &discard_failure) &&
        discard_capture == 0;
    SetEnvironmentVariableA("BX_AUDIO_CAPTURE", capture);

    memory_ok = memory_ok && memory_end != 0 && growth <= kMemoryLimit &&
        last_capture == kMemoryCaptureBytes && last_queued == 0 && discard_ok;
    gate("audio.bounded_memory", memory_ok,
         "cycles=%u submitted_bytes=%zu heap_start=%zu heap_end=%zu growth=%zu limit=%zu "
         "last_capture_bytes=%zu expected_capture_bytes=%zu buffers_queued=%u "
         "discard_capture_bytes=%zu discard_queued=%u discard_failure=0x%08lx failure=0x%08lx",
         kMemoryCycles, static_cast<size_t>(kMemoryCycles) * kMemoryBytesPerCycle, memory_start,
         memory_end, growth, kMemoryLimit, last_capture, kMemoryCaptureBytes, last_queued,
         discard_capture, discard_queued, static_cast<unsigned long>(discard_failure),
         static_cast<unsigned long>(cycle_failure));

    DeleteFileA(capture);
    if (released != 0) {
        std::printf("FAIL: test_audio_playback: engine Release returned %lu, expected 0\n",
                    static_cast<unsigned long>(released));
        ++g_failures;
    }
    if (g_failures != 0) {
        std::printf("FAIL: test_audio_playback gates=5 failures=%d\n", g_failures);
        return 1;
    }
    std::printf("PASS test_audio_playback gates=5 frames=%u rate=%u channels=%u max_delta=%.9g "
                "capture=%s\n",
                kFrames, kRate, kChannels, max_delta, capture);
    return 0;
}
