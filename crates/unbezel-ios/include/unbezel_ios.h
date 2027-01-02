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
/// When `manual` is false, rapid echo-backs of text just materialized by Unbezel are suppressed.
/// Returns true if a publish request was dispatched to the live engine.
bool unbezel_ios_push_clipboard(const char * _Nonnull text, bool manual);

/// Extracts an SMS verification code from raw text.
/// Returns JSON `{"found":true,"code":"...","sender":"..."}` or `{"found":false}`.
char * _Nonnull unbezel_ios_extract_otp(const char * _Nonnull text);

/// Sends a verification code through the currently running live engine.
/// Returns JSON `{"ok":true,"sent":N}` or `{"ok":false,"error":"..."}`.
char * _Nonnull unbezel_ios_push_otp(
    const char * _Nonnull code,
    const char * _Nullable sender
);

/// Publishes a privacy-first, metadata-only cross-device app notification (`summary` is omitted).
/// `unread_count == 0` omits the unread count; `timestamp_ms == 0` uses current wall-clock time.
/// Returns JSON `{"ok":true}` or `{"ok":false,"error":"..."}` (free with `unbezel_ios_free_string`).
char * _Nonnull unbezel_ios_publish_device_notification(
    const char * _Nonnull notification_id,
    const char * _Nonnull app_id,
    const char * _Nonnull app_name,
    uint32_t unread_count,
    uint64_t timestamp_ms
);

/// Dismisses a previously published cross-device app notification by ID and/or app ID.
/// Returns JSON `{"ok":true}` or `{"ok":false,"error":"..."}` (free with `unbezel_ios_free_string`).
char * _Nonnull unbezel_ios_dismiss_device_notification(
    const char * _Nullable notification_id,
    const char * _Nullable app_id,
    uint64_t timestamp_ms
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

/// Pulls the freshest desktop clipboard snapshot (screenshot image or plain text) via the live
/// engine if connected, or falls back to an ephemeral one-shot QUIC resume dial using cached and
/// discovered LAN addresses (for iOS Shortcuts `AppIntent` automations).
/// Image payloads are written atomically under `output_dir` and returned by `file_path` in JSON.
/// `known_digests_json` is an optional JSON object mapping lowercase hex peer fingerprint -> digest.
/// Returns JSON `{"ok":true,"status":"fetched|unchanged|empty|too_large|denied|offline|blocked",...}`
/// or `{"ok":false,"error":"..."}` (free with `unbezel_ios_free_string`).
char * _Nonnull unbezel_ios_fetch_desktop_clipboard_oneshot(
    const char * _Nonnull inbox_dir,
    const char * _Nonnull output_dir,
    const char * _Nonnull device_id,
    const char * _Nonnull device_name,
    const char * _Nullable preference,
    const char * _Nullable known_digests_json,
    const char * _Nullable target_query,
    const char * _Nullable nearby_json,
    const char * _Nullable exclude_fps_json,
    uint64_t max_bytes,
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

/// Lightweight binary USP frame-ready notification callback invoked from background Rust threads.
/// Swift should pull RGBA8 pixel bytes via `unbezel_ios_copy_latest_frame`.
typedef void (*UnbezelFrameCallback)(
    uint64_t session_id,
    uint32_t frame_id,
    uint32_t width,
    uint32_t height,
    uint32_t logical_width,
    uint32_t logical_height,
    void * _Nullable user_data
);

/// Registers or clears the binary USP frame-ready callback.
void unbezel_ios_set_frame_callback(
    UnbezelFrameCallback _Nullable callback,
    void * _Nullable user_data
);

/// Copies the latest decoded opaque RGBA8 USP frame into `out_rgba`.
/// Returns positive monotonic frame sequence on copy, `0` if no frame is available,
/// or `-1` when `out_rgba` is null / `out_capacity` is smaller than `*out_byte_len`.
int64_t unbezel_ios_copy_latest_frame(
    uint8_t * _Nullable out_rgba,
    size_t out_capacity,
    uint64_t * _Nullable out_session_id,
    uint32_t * _Nullable out_frame_id,
    uint32_t * _Nullable out_width,
    uint32_t * _Nullable out_height,
    uint32_t * _Nullable out_logical_width,
    uint32_t * _Nullable out_logical_height,
    size_t * _Nullable out_byte_len
);

/// Engages or releases remote window control (with optional hardware keyboard capture).
void unbezel_ios_set_remote_control(const char * _Nullable route, bool keyboard_capture);

/// Hot-path normalized pointer move (`0.0..=1.0`) bypassing JSON serialization.
void unbezel_ios_pointer_move(const char * _Nonnull route, float normalized_x, float normalized_y);

/// Hot-path normalized mouse button down/up (`0=Left, 1=Right, 2=Middle, 3=Back, 4=Forward`).
void unbezel_ios_mouse_button(
    const char * _Nonnull route,
    float normalized_x,
    float normalized_y,
    uint8_t button,
    bool down
);

/// Hot-path normalized two-axis scroll bypassing JSON serialization.
void unbezel_ios_scroll(
    const char * _Nonnull route,
    float normalized_x,
    float normalized_y,
    float dx,
    float dy
);

/// Hot-path hardware keyboard key down/up (`code` matches canonical `KeyCode` name).
void unbezel_ios_key(const char * _Nonnull route, const char * _Nonnull code, bool down);

/// Hot-path system shortcut chord (`modifiers_csv` is comma-separated `KeyCode` names).
void unbezel_ios_hotkey(
    const char * _Nonnull route,
    const char * _Nullable modifiers_csv,
    const char * _Nonnull key
);

/// Releases every held key and mouse button and clears remote control focus.
void unbezel_ios_release_all_input(void);

/// Attaches a `CAMetalLayer *` pointer for zero-copy Metal GPU hybrid presentation.
/// Passing NULL detaches synchronously and returns false.
bool unbezel_ios_attach_video_surface(
    void * _Nullable metal_layer_ptr,
    uint32_t width,
    uint32_t height,
    float scale
);

/// Updates drawable dimensions and content scale of the attached `CAMetalLayer`.
void unbezel_ios_resize_video_surface(uint32_t width, uint32_t height, float scale);

/// Synchronously drains in-flight GPU work and detaches the `CAMetalLayer` before returning
/// (`MobileLifecycle.tla::NoGpuSubmitAfterDetach`).
void unbezel_ios_detach_video_surface(void);

/// Updates GPU pinch-to-zoom, pan, and inline 2.2x magnifier uniforms for the attached surface.
void unbezel_ios_set_viewport_transform(
    float zoom,
    float pan_x,
    float pan_y,
    bool magnifier_active,
    float magnifier_x,
    float magnifier_y,
    float magnifier_zoom
);

/// Feeds a `CADisplayLink` `VBlank` relative lead time (`delta_us` until next VBlank) and refresh period (microseconds) to `VsyncPll`.
void unbezel_ios_report_vblank(uint64_t delta_us, uint64_t period_us);

/// Engages or releases relative pointer lock addressed by numeric `route_token`.
void unbezel_ios_set_relative_lock(uint64_t route_token, bool locked);

/// Zero-allocation token-addressed UU-style relative pointer delta (`DatagramFrame::PointerDelta`).
void unbezel_ios_pointer_delta(uint64_t route_token, float dx, float dy);

/// Zero-allocation token-addressed UU-style relative mouse button press/release.
void unbezel_ios_relative_mouse_button(uint64_t route_token, uint8_t button, bool down);

/// Zero-allocation token-addressed UU-style relative scroll delta.
void unbezel_ios_relative_scroll(uint64_t route_token, float dx, float dy);

/// Sends lease-governed UTF-8/IME text (`ControlMessage::InputText`) to the active remote target.
void unbezel_ios_input_text(const char * _Nonnull text_utf8);

/// Reads lightweight remote hardware cursor metadata (`x`, `y`, `visible`, `shape_id`) without
/// copying any cursor bitmap. Returns true when an active stream has reported a cursor update.
bool unbezel_ios_latest_cursor(
    float * _Nullable out_x,
    float * _Nullable out_y,
    bool * _Nullable out_visible,
    uint64_t * _Nullable out_shape_id
);

#ifdef __cplusplus
}
#endif

#endif /* UNBEZEL_IOS_H */
