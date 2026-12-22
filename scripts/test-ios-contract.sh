#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."

python3 - <<'PY'
import json, pathlib, subprocess, tempfile

store_src = pathlib.Path("ios/UnbezelIOS/UnbezelStore.swift").read_text(encoding="utf-8")
start = store_src.index("struct MobileUiSnapshot:")
end = store_src.index("struct LogEntry:")
models_src = store_src[start:end]

fixture_path = pathlib.Path("crates/unbezel-mobile/tests/fixtures/mobile_ui_snapshot_contract.json").resolve()
assert fixture_path.is_file(), f"Missing contract fixture: {fixture_path}"

harness = f"""
import Foundation

{models_src}

let url = URL(fileURLWithPath: {json.dumps(str(fixture_path))})
let data = try Data(contentsOf: url)
let snap = try JSONDecoder().decode(MobileUiSnapshot.self, from: data)

precondition(snap.engineId == 7, "engineId mismatch: \\(snap.engineId)")
precondition(snap.snapshotVersion >= 2, "snapshotVersion mismatch: \\(snap.snapshotVersion)")
precondition(snap.fingerprint == "1111-2222-3333", "fingerprint mismatch")
precondition(snap.personal.joined && snap.personal.canShare, "personal state mismatch")
precondition(snap.personal.removeMemberWarning.contains("本地文件"), "removeMemberWarning missing local-file retention")
precondition(snap.personal.leaveSpaceWarning.contains("本地文件"), "leaveSpaceWarning missing local-file retention")
precondition(snap.personal.members.first?.displayName == "Mac Studio", "member mismatch")
precondition(snap.nearbyPeers.first?.displayName == "iPad Pro", "nearby peer mismatch")
precondition(snap.clipboard.lastRemoteText == "hello world", "clipboard mismatch")
precondition(snap.files.fileTarget == "route-mac", "fileTarget mismatch")
precondition(snap.files.parkedItems.first?.payloadId == 42, "parked item mismatch")
precondition(snap.files.receivedFiles.first?.name == "photo.png", "received file mismatch")
precondition(snap.remote.interactive && snap.remote.frameSeq > 0, "remote confirmed frame mismatch")
precondition(snap.table.allPreviewKeys == ["card-1"], "allPreviewKeys mismatch")
precondition(snap.table.cards.first?.name == "design.png", "table card mismatch")
precondition(snap.table.loaded && snap.table.uploads.isEmpty, "table state mismatch")
precondition(snap.table.cards.first?.kind == "image" && snap.table.cards.first?.autoFetch == true, "table card kind mismatch")
precondition(snap.table.invitation?.name == "Alice", "table invitation mismatch")
print("iOS Swift MobileUiSnapshot contract test passed (engineId=\\(snap.engineId), version=\\(snap.snapshotVersion))")
"""

with tempfile.NamedTemporaryFile(suffix=".swift", mode="w", encoding="utf-8") as tmp:
    tmp.write(harness)
    tmp.flush()
    proc = subprocess.run(["swift", tmp.name], capture_output=True, text=True)
    if proc.stdout:
        print(proc.stdout, end="")
    if proc.returncode != 0:
        if proc.stderr:
            print(proc.stderr, end="")
        raise SystemExit(proc.returncode)
PY
