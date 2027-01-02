"""Require a named contract and a matching regression for USP boundary changes."""
from __future__ import annotations

import os
from pathlib import Path
import re
import subprocess

ROOT = Path(__file__).resolve().parents[1]
# Match changed source lines AND their enclosing Rust item, including removals.
# Each row points to a property checked by TLC and its implementation replay.
RX = "crates/unbezel-stream/src/receiver/tests/pipeline.rs"
TX = "crates/unbezel-stream/src/sender/tests/commit.rs"
RUNTIME = "crates/unbezel-runtime/src/usp_stream/pipeline.rs"
PUMP = "crates/unbezel-stream-transport/src/fallback.rs"
MOBILE_GESTURE_REPLAY = "crates/unbezel-core/tests/mobile_gesture_contract.rs"
MOBILE_LIFECYCLE_REPLAY = "crates/unbezel-runtime/tests/tlc_mobile_lifecycle.rs"
PRIVACY_CURTAIN_REPLAY = "crates/unbezel-runtime/src/hub/tests/privacy_curtain.rs"
RULES = {
    "HybridRoi": ("Canvas", RX, {
        "stream/src/receiver.rs": r"roi|video_region|compositor_sharp|deferred_video|finish_decoded_video",
        "stream/src/sender.rs": r"roi|video_region",
        "stream-proto/src/payload.rs": r"VideoRegionRect|reset_regions|clear_all|region_count",
    }),
    "EncoderRecovery": ("CleanSkip", TX, {
        "stream/src/sender.rs": r"video_attempt|encode_and_transmit_video|vbv|pending_hybrid_keyframe|keyframe|ltr",
        "stream-hw/src/traits.rs": r"HardwareVideoEncoder|encode_frame|drop|ltr",
        "stream-hw/src/mac.rs": r"encode_frame|clean_rate_control_drop|frame_dropped",
        "stream-hw/src/mac_vt.m": r"FrameDropped|LowLatencyRateControl|ExpectedFrameRate",
    }),
    "VideoRecovery": ("Escalate", RX, {
        "stream/src/receiver.rs": r"video_recovery|recover_from_video|retransmit_hint|unrecoverable_pending",
    }),
    "PriorityReorder": ("NoFalseLoss", RX, {
        "stream/src/receiver.rs": r"urgent|deferred_seq|sack|preempt|loss_tracker",
        "stream-transport/src/udp.rs": r"priority|preempt|TxPriority|PriorityTxQueue",
        "stream-proto/src/header.rs": r"packet_seq|PacketType",
    }),
    "ClockDomain": ("SameEpoch", "crates/unbezel-stream-hw/src/clock_domain.rs", {
        "stream-hw/src/clock_domain.rs": r"sck_uptime_ts_to_monotonic_us",
        "stream-hw/src/mac.rs": r"capture_ts_us|sck_uptime|sck_now_us",
        "stream-hw/src/mac_vt.m": r"capture_ts_us|CLOCK_UPTIME_RAW|monotonic_now_us",
        "stream-hw/src/types.rs": r"monotonic_now_us|capture_ts_us",
        "stream/src/sender.rs": r"tick_pending_settle|capture_ts_us",
    }),
    "CongestionLoop": ("LocalOnly", TX, {
        "stream-core/src/cc.rs": r"UspCc|SendTimestampTracker|feedback|rate_control|pacer|queue|control_step|target_bitrate",
        "stream-transport/src/fallback.rs": r"pump|quinn_buffer|pacer|QuicPacedTxConfig",
        "stream/src/sender.rs": r"feedback_ack|pacer|twcc|queue_wait|bitrate",
        "runtime/src/usp_stream/types.rs": r"PEER_QUIC|pacer|bitrate_bps|tx_queue_wait",
        "runtime/src/usp_stream/transport_dialer.rs": r"PEER_QUIC|pacer|bitrate_bps|tx_queue_wait",
        "runtime/src/usp_stream/sender_pipeline.rs": r"PEER_QUIC|pacer|bitrate_bps|tx_queue_wait",
        "runtime/src/usp_stream/worker_stop.rs": r"tx_queue|pacer",
    }),
    "EdgeResistance": ("Direction", RUNTIME, {
        "platform/src/win_elevated.rs": r"compute_win_unlocked_pointer_delta",
        "platform/src/win.rs": r"compute_win_unlocked_pointer_delta|GetCursorPos|last_[xy]\b",
        "core/src/resistance.rs": r"dwell|push|evaluate|resistance",
        "core/src/engine.rs": r"edge_push|resistance|inward_delta",
    }),
    "Presentation": ("Visible", RUNTIME, {
        "runtime/src/usp_stream/presentation.rs": r"presented_pixels|presentation|gpu_surface|compositor_rgba|PreparedVisualFrame|PresentedPixels",
        "runtime/src/usp_stream/receiver_pipeline.rs": r"presented_pixels|presentation|gpu_surface|compositor_rgba|PreparedVisualFrame|PresentedPixels",
        "app/src/remote_viewer.rs": r"mac_gpu_layer|sync_surface|gpu_surface",
        "stream-hw/src/mac_vt.m": r"video_layer|iosurface|TransferFunction|colorSpaceName",
        "stream-hw/src/win.rs": r"ColorSpace|AutoProcessingMode",
        "stream-hw/src/win_nvenc.rs": r"ColorSpace|AutoProcessingMode",
        "stream-hybrid/src/classifier.rs": r"settle|classify_frame",
    }),
    "MobileLifecycle": ("NoGpuSubmitAfterDetach", MOBILE_LIFECYCLE_REPLAY, {
        "stream-hw/src/mobile.rs": r"MobileSurfacePresenter|MobileGpuPresenter|HeadlessMobilePresenter|attach_surface|detach_sync|present_hybrid|present_rgba_dirty|ViewportTransform|HardwareCursorOverlay|VsyncClockBridge",
        "stream-hw/src/ios.rs": r"IosMetalPresenter|attach_surface|detach_sync|present_hybrid|present_rgba_dirty|VideoToolbox|IosHardwareDecoder",
        "stream-hw/src/ios_vt_metal.m": r"detach|waitUntilCompleted|present|CAMetalLayer|CVPixelBuffer|IOSurface|CADisplayLink|VTDecompression",
        "stream-hw/src/android.rs": r"AndroidMediaCodecDecoder|AMediaCodec|ANativeWindow|SurfaceTexture|new_with_surface|oes_readback",
        "stream-hw/src/android_gles.rs": r"AndroidGlesPresenter|attach_surface|detach_sync|present_hybrid|present_rgba_dirty|eglMakeCurrent|eglDestroySurface|glFinish",
        "runtime/src/mobile_space.rs": r"app_foreground|handle_app_foreground|handle_network_changed|first_frame|attach_video_surface|detach_video_surface|rebind_udp|RelayRebind|ForegroundProbe|suspended_stream",
    }),
    "MobileGesture": ("ZeroStuckButtonsOnInterrupt", MOBILE_GESTURE_REPLAY, {
        "core/src/mobile_gesture.rs": r"MobileGestureMachine|GestureMode|GestureState|GestureAction|GestureInterrupt|StickyModifiers|disambig|view_only|drag|pinch|scroll|right_click",
    }),
    "PrivacyCurtain": ("SameSpaceHandoffNeverLocks", PRIVACY_CURTAIN_REPLAY, {
        "runtime/src/hub/workspace.rs": r"privacy_curtain|PrivacyCurtain|teardown_privacy_curtain|lock_on_disconnect|locally_escaped|trigger_lock_screen",
        "runtime/src/hub.rs": r"teardown_privacy_curtain|has_other_active_same_space_controller|handle_privacy_curtain|lock_on_remote_disconnect|allow_privacy_curtain",
    }),
}
# New wire or state fields can have names unknown to today's classifiers.
STATE = {
    "stream/src/sender.rs": ("UspSender", "EncoderRecovery"),
    "stream/src/receiver.rs": ("UspReceiver", "HybridRoi"),
    "stream-hw/src/types.rs": ("EncodedSlice", "EncoderRecovery"),
    "stream-hw/src/mobile.rs": ("HeadlessMobilePresenter", "MobileLifecycle"),
    "stream-transport/src/udp.rs": ("PriorityTxState", "PriorityReorder"),
    "stream-core/src/cc.rs": ("UspCc", "CongestionLoop"),
    "stream-transport/src/fallback.rs": ("QuicPacedTxConfig", "CongestionLoop"),
    "core/src/mobile_gesture.rs": ("MobileGestureMachine", "MobileGesture"),
}
ITEM = re.compile(r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:(?:async|unsafe|const)\s+)*(fn|struct|enum|trait)\s+(\w+)")
HUNK = re.compile(r"^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@")
PREFIX = "crates/unbezel-"


def git(*args):
    return subprocess.check_output(["git", *args], cwd=ROOT, text=True, encoding="utf-8", input="")


def relevant(line):
    return line.strip() and not line.lstrip().startswith(("//", r"\*", "#[", "/*", "* "))


def changed_items(lines, indexes, include_tests=False):
    kind = item = ""
    for number, line in enumerate(lines, 1):
        if not include_tests and line.startswith("mod tests {"):
            break
        match = ITEM.match(line)
        if match:
            kind, item = match.groups()
        if number in indexes and relevant(line):
            yield kind, item, line
        if line.startswith("}"):
            kind = item = ""


def affected(file, items):
    models = set()
    for kind, item, line in items:
        if item.startswith("tlc_"):
            continue
        matches = {model for model, (_, _, files) in RULES.items()
                   if file in files and re.search(files[file], item + " " + line, re.I)}
        if not matches and file in STATE and STATE[file][0] == item:
            matches.add(STATE[file][1])
        if not matches and file.startswith("stream-proto/src/") and kind in ("enum", "struct"):
            # A new wire variant needs an explicit mapping if no rule fits.
            if re.search(r"^\s*(?:pub\s+)?(?:enum |struct |\w+\s*:|[A-Z]\w*\s*[,({=])", line):
                matches.add("unmapped wire field")
        models.update(matches)
    return models


def replay_name(model):
    return "tlc" + re.sub(r"([A-Z])", r"_\1", model).lower()


def violations(models, edits):
    for model in sorted(models):
        if model not in RULES:
            yield f"{model}: register the wire field in scripts/usp_coverage.py"
            continue
        prop, test, _ = RULES[model]
        spec = f"formal/usp/{model}.tla"
        # An unchanged abstraction requires a new rationale with the named property.
        review = any(line.startswith(f"- {model}.{prop} ") and line.split(" ", 2)[-1].strip()
                     for line in edits.get("formal/usp/coverage.md", ()))
        replay = replay_name(model)
        tested = replay in edits.get(test, ())
        if model == "HybridRoi":
            tested |= "roi" in edits.get(test, ())
        if model == "CongestionLoop":
            tested |= replay in edits.get(PUMP, ()) or replay in edits.get(RUNTIME, ())
        if not (edits.get(spec) or review) or not tested:
            yield f"{model}.{prop} needs a model change or review in coverage.md and a regression in {test}::{replay}"


def check():
    base = os.environ.get("USP_COVERAGE_BASE") or "HEAD"
    if set(base) == {"0"}:
        base = git("hash-object", "-t", "tree", "--stdin").strip()
    if not re.fullmatch(r"HEAD|[0-9a-f]{40,64}", base):
        raise SystemExit("invalid USP_COVERAGE_BASE")
    if not (ROOT / ".git").exists() and base == "HEAD" and not os.environ.get("CI"):
        print("USP coverage: source export without git metadata, diff check unavailable")
        return
    tracked = set(git("diff", "--no-renames", "--name-only", base, "--", "crates", "formal/usp").splitlines())
    new = set(git("ls-files", "--others", "--exclude-standard", "--", "crates", "formal/usp").splitlines())
    watched = {PREFIX + f for _, _, files in RULES.values() for f in files}
    evidence = {test for _, test, _ in RULES.values()} | {"formal/usp/coverage.md", PUMP}
    evidence.update(f"formal/usp/{m}.tla" for m in RULES)
    models, edits = set(), {}
    for file in sorted(tracked | new):
        if file not in watched | evidence and not file.startswith(PREFIX + "stream-proto/src/"):
            continue
        path = ROOT / file
        after = path.read_text(encoding="utf-8").splitlines() if path.is_file() else []
        removed, added = set(), set()
        if file in new:
            added.update(range(1, len(after) + 1))
        else:
            for line in git("diff", "--no-renames", "--unified=0", base, "--", file).splitlines():
                h = HUNK.match(line)
                if h:
                    for idx, side in [(1, removed), (3, added)]:
                        start = int(h[idx])
                        side.update(range(start, start + int(h[idx+1] or 1)))
        if file in evidence:
            if file.endswith(".rs"):
                edits[file] = {item for kind, item, line in changed_items(after, added, include_tests=True)
                               if kind == "fn" and re.search(r"\w", line)}
            else:
                edits[file] = [after[i-1] for i in added if relevant(after[i-1])]
        if file not in watched and not file.startswith(PREFIX + "stream-proto/src/"):
            continue
        short = file[len(PREFIX):]
        models.update(affected(short, changed_items(after, added)))
        if removed:
            before = git("show", f"{base}:{file}").splitlines()
            models.update(affected(short, changed_items(before, removed)))
    failures = list(violations(models, edits))
    if failures:
        raise SystemExit("USP contract coverage failed\n" + "\n".join(failures))
    print("USP contract coverage:", ", ".join(sorted(models)) or "no boundary changes", flush=True)


if __name__ == "__main__":
    check()
