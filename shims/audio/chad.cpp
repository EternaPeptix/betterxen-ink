/*
 * chad.dll: the XDSP (convolution/DSP hardware) client API, with the prototypes of the authorized
 * GDK header xdspaudio.h (#776):
 *
 *   XDspConnectWithMaximumStreamLimit(float* baseBuffer, uint32_t baseBufferLength,
 *       uint32_t aggregateImpulseResponseInSeconds, uint32_t maximumStreamCount,
 *       uint32_t maximumChannelCount, XDspClientHandle* handle)
 *   XDspDisconnect(XDspClientHandle)
 *   XDspActivate(XDspClientHandle, XDspActivationParameters*, XDspStatus** status,
 *       XDspStreamHandle* streamHandle)
 *   XDspDeactivate(XDspStreamHandle)
 *   XDspSubmitCommand(XDspStreamHandle, XDspCommand*, uint32_t* commandSequence)
 *
 * BetterXen does not model the DSP. A title asserts when connecting fails (the target build stops
 * a few seconds after a refused connect), so connecting succeeds: the client handle is a
 * placeholder that stands for "connected, nothing modelled", and the call is logged with
 * BX_STUB_LOG so `bx-cli trace` still lists it. Activating a stream on it is refused with
 * E_NOTIMPL, the documented outputs set to NULL. No stream handle can exist, so Deactivate and
 * SubmitCommand answer E_HANDLE with their outputs cleared. XDspDisconnect accepts the placeholder
 * while a connection is open. Nothing else of the caller's memory is written. The earlier exports
 * had a BetterXen-defined shape ((max_streams, out) for connect); called with the documented
 * argument list, connect wrote its handle to the address given by baseBufferLength.
 */
#include <windows.h>

#include <cstdint>
#include <cstdio>
#include <atomic>

#include "bx_log.h"

struct XDspClient;   // XDspClientHandle: opaque in the GDK header
struct XDspStream;   // XDspStreamHandle: opaque in the GDK header
struct XDspStatus;   // only ever handed out as NULL here

namespace {
// The placeholder client handle: its address is all that is handed out.
struct XDspClientPlaceholder {
    uint32_t unused;
} g_client;
std::atomic<long> g_connections{0};

XDspClient* placeholder_client() { return reinterpret_cast<XDspClient*>(&g_client); }
} // namespace

extern "C" {

HRESULT WINAPI XDspConnectWithMaximumStreamLimit(float* base_buffer, uint32_t base_buffer_length,
                                                 uint32_t aggregate_impulse_response_seconds,
                                                 uint32_t maximum_stream_count, uint32_t maximum_channel_count,
                                                 XDspClient** handle) {
    if (!handle) return E_POINTER;
    *handle = placeholder_client();
    const long open = ++g_connections;
    char detail[224];
    std::snprintf(detail, sizeof(detail),
                  "connected without a DSP model (streams are refused): base_buffer=%s length=%u "
                  "impulse_response_s=%u max_streams=%u max_channels=%u open=%ld",
                  base_buffer ? "set" : "null", base_buffer_length, aggregate_impulse_response_seconds,
                  maximum_stream_count, maximum_channel_count, open);
    bx_log_emit(BX_LOG_WARN, "chad", "XDspConnectWithMaximumStreamLimit", detail);
    BX_STUB_LOG("chad.dll", "XDspConnectWithMaximumStreamLimit");
    return S_OK;
}

HRESULT WINAPI XDspDisconnect(XDspClient* client) {
    BX_STUB_LOG("chad.dll", "XDspDisconnect");
    if (client != placeholder_client()) return E_HANDLE;
    long open = g_connections.load();
    while (open > 0 && !g_connections.compare_exchange_weak(open, open - 1)) {
    }
    return open > 0 ? S_OK : E_HANDLE;
}

HRESULT WINAPI XDspActivate(XDspClient* client, const void* /*XDspActivationParameters*/, XDspStatus** status,
                            XDspStream** stream_handle) {
    if (status) *status = nullptr;
    if (stream_handle) *stream_handle = nullptr;
    BX_STUB_LOG("chad.dll", "XDspActivate");
    if (client != placeholder_client() || g_connections.load() <= 0) return E_HANDLE;
    return E_NOTIMPL;   // streams are not modelled
}

HRESULT WINAPI XDspDeactivate(XDspStream*) {
    BX_STUB_LOG("chad.dll", "XDspDeactivate");
    return E_HANDLE;
}

HRESULT WINAPI XDspSubmitCommand(XDspStream*, const void* /*XDspCommand*/, uint32_t* command_sequence) {
    if (command_sequence) *command_sequence = 0;
    BX_STUB_LOG("chad.dll", "XDspSubmitCommand");
    return E_HANDLE;
}

} // extern "C"
