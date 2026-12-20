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

/// Starts QUIC listener mode on `port` (0 = auto ephemeral port).
char * _Nonnull unbezel_ios_start_listen(
    uint16_t port,
    const char * _Nonnull side,
    bool allow_agent
);

/// Connects to a peer at `ip:port` with automatic reconnect.
char * _Nonnull unbezel_ios_connect(
    const char * _Nonnull target_addr,
    const char * _Nonnull side,
    bool allow_agent
);

/// Stops active listener or connection cleanly.
char * _Nonnull unbezel_ios_connect_verified(
    const char * _Nonnull target, const char * _Nonnull side, bool allow_agent,
    const char * _Nonnull expected_id, const char * _Nonnull expected_fp, int64_t attempt_id);
void unbezel_ios_check_connection(void);
void unbezel_ios_stop(void);

/// Updates local clipboard text cache and immediately publishes a lazy offer to the peer.
void unbezel_ios_push_clipboard(const char * _Nonnull text);

/// Requests and materializes the peer's latest lazy clipboard text.
void unbezel_ios_request_remote_paste(void);

/// Sends a file at `path` into the Spatial Shelf for the connected peer.
char * _Nonnull unbezel_ios_send_file(const char * _Nonnull path);

/// Takes (downloads & BLAKE3-verifies) a parked Spatial Shelf item by payload_id.
void unbezel_ios_mobile_table(const char * _Nonnull request);
void unbezel_ios_take_shelf_item(uint64_t payload_id);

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

/// Requests a screenshot of the connected remote peer (delivered asynchronously via `remote_screenshot` event).
char * _Nonnull unbezel_ios_request_remote_screenshot(uint32_t max_width);

/// Sends a remote pointer move to absolute logical pixel coordinates on the connected peer.
char * _Nonnull unbezel_ios_remote_move(float x_px, float y_px);

/// Sends a remote mouse click (button: 0=left, 1=right, 2=middle) at logical coordinates on the connected peer.
char * _Nonnull unbezel_ios_remote_click(float x_px, float y_px, uint8_t button, uint8_t count);

/// Sends a remote scroll event on the connected peer.
char * _Nonnull unbezel_ios_remote_scroll(float dx, float dy);

/// Sends text to type on the connected remote peer.
char * _Nonnull unbezel_ios_remote_type_text(const char * _Nonnull text);

/// Sends an arbitrary JSON-encoded `unbezel_proto::AgentAction` to the connected remote peer.
char * _Nonnull unbezel_ios_send_remote_action_json(const char * _Nonnull action_json);

/// Detects the current LAN IPv4 address (returns JSON `{"ip":"192.168.x.x"}` or `{"ip":null}`).
char * _Nonnull unbezel_ios_detect_lan_ip(void);

#ifdef __cplusplus
}
#endif

#endif /* UNBEZEL_IOS_H */
