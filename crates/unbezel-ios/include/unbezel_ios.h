#ifndef UNBEZEL_IOS_H
#define UNBEZEL_IOS_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/// Unified JSON event callback invoked from background Rust threads.
/// Swift MUST copy the UTF-8 string before returning.
typedef void (*UnbezelEventCallback)(const char * _Nonnull event_json, void * _Nullable user_data);

/// Frees a UTF-8 C string returned by any unbezel_ios_* function.
void unbezel_ios_free_string(char * _Nullable ptr);

/// Initializes (or re-initializes) the Rust Unbezel engine for iOS/iPadOS.
/// Returns a newly allocated JSON string (must be freed with unbezel_ios_free_string).
char * _Nonnull unbezel_ios_init(
    const char * _Nonnull device_id,
    const char * _Nonnull device_name,
    uint32_t width_px,
    uint32_t height_px,
    float phys_w_mm,
    float phys_h_mm,
    float scale_factor,
    const char * _Nonnull role,
    const char * _Nonnull inbox_dir,
    UnbezelEventCallback _Nullable callback,
    void * _Nullable user_data
);

/// Submit a signed personal-space command. Results arrive through the event callback.
char * _Nonnull unbezel_ios_personal(const char * _Nonnull request);

/// Dispatch a typed MobileAction JSON payload to the shared Rust UI projector & runtime.
char * _Nonnull unbezel_ios_dispatch_action(const char * _Nonnull action_json);

/// Read the latest authoritative MobileUiSnapshot JSON from Rust.
char * _Nonnull unbezel_ios_get_snapshot(void);

/// Updates local clipboard text cache and immediately publishes a lazy offer to the peer.
void unbezel_ios_push_clipboard(const char * _Nonnull text);

/// Extracts an SMS verification code from raw text.
/// Returns JSON `{"found":true,"code":"...","sender":"..."}` or `{"found":false}`.
char * _Nonnull unbezel_ios_extract_otp(const char * _Nonnull text);

/// Sends a verification code through the currently running live engine.
/// Returns JSON `{"ok":true,"sent":N}` or `{"ok":false,"error":"..."}`.
char * _Nonnull unbezel_ios_push_otp(
    const char * _Nonnull code,
    const char * _Nullable sender
);

/// Sends a verification code via the live engine if connected, or falls back to an
/// ephemeral one-shot QUIC resume dial using cached + discovered LAN addresses (for iOS Shortcuts).
/// `exclude_fps_json` is an optional JSON array of lowercase hex fingerprints already confirmed.
/// Returns JSON `{"ok":true,"sent":N,"confirmed_fps":[...],"remaining":M,"blocked":bool,"mode":"..."}`
/// or `{"ok":false,"error":"..."}`.
char * _Nonnull unbezel_ios_push_otp_oneshot(
    const char * _Nonnull inbox_dir,
    const char * _Nonnull device_id,
    const char * _Nonnull device_name,
    const char * _Nonnull code,
    const char * _Nullable sender,
    const char * _Nullable nearby_json,
    const char * _Nullable exclude_fps_json,
    uint32_t timeout_ms
);

/// Updates whether remote peers/AI agents may inspect state or capture this app's window.
void unbezel_ios_set_allow_agent(bool allow_agent);

/// Completes a pending `screenshot_request` from Swift with PNG bytes or an error message.
void unbezel_ios_complete_screenshot(
    uint64_t request_id,
    const uint8_t * _Nullable png_ptr,
    size_t png_len,
    uint32_t width,
    uint32_t height,
    const char * _Nullable error_msg
);

/// Detects the current LAN IPv4 address (returns JSON `{"ip":"192.168.x.x"}` or `{"ip":null}`).
char * _Nonnull unbezel_ios_detect_lan_ip(void);

#ifdef __cplusplus
}
#endif

#endif /* UNBEZEL_IOS_H */
