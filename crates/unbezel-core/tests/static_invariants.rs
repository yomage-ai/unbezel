//! Workspace-wide static invariant regression suite.
//!
//! Enforces cross-platform engineering guardrails documented in `AGENTS.md` directly inside
//! `cargo test --workspace` so regressions cannot slip past review:
//! 1. **Drop safety**: `impl ... Drop for ...` (and single-hop `self.<method>()` helpers invoked
//!    from `drop`) must never call `.lock()/.read()/.write()` followed by `.unwrap()`/`.expect()`.
//! 2. **Build portability**: `Cargo.toml`, `.cargo/config.toml`, `.github/workflows/*.yml`, and
//!    `build.rs` scripts must never hardcode `target-cpu=native` or non-universal SIMD flags.
//! 3. **Path isolation**: production persistence paths under `crates/` must converge on
//!    `unbezel_transport::storage::data_dir` (except explicitly justified, audited exceptions).
//! 4. **Cross-platform FFI & TLS boundaries**:
//!    - Windows `WDA_EXCLUDEFROMCAPTURE` requires runtime `RtlGetVersion` build gating (`>= 19041`)
//!      and fail-closed teardown before `ShowWindow`.
//!    - macOS Objective-C FFI bridges enforce `@autoreleasepool` / `AutoreleasePool`, `@try`/`@catch`
//!      (plus `catch_unwind` on Rust callbacks), typed `objc_msgSend` casts, `-fobjc-arc`, and
//!      AppKit/HIToolbox main-thread discipline.
//!    - Workspace `reqwest` dependencies and client builders consistently enforce `rustls-tls`
//!      and explicit minimum TLS version without `native-tls` or certificate-validation bypasses.
//! 5. **Mobile FFI panic & ABI contract + core crate layer isolation**:
//!    - Every exported `#[no_mangle]`/`#[unsafe(no_mangle)]` FFI entrypoint in `unbezel-ios` and
//!      `unbezel-android` must be guarded by `catch_unwind` so Rust panics never abort across FFI.
//!    - `crates/unbezel-ios/include/unbezel_ios.h` and `UnbezelNative.kt` must remain in 1-to-1
//!      symbol & arity sync with their Rust `extern "C"` / JNI exports.
//!    - Pure core & protocol crates (`unbezel-proto`, `unbezel-core`, `unbezel-relay-proto`,
//!      `unbezel-stream-proto`, `unbezel-stream-core`) must stay isolated from async/OS/UI crates.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

fn workspace_root() -> PathBuf {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let root = manifest_dir
        .parent()
        .and_then(Path::parent)
        .expect("unbezel-core must live under <workspace>/crates/unbezel-core")
        .to_path_buf();
    assert!(
        root.join("Cargo.toml").is_file() && root.join("crates").is_dir(),
        "unexpected workspace root: {}",
        root.display()
    );
    root
}

fn rel_path_unix(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

fn collect_files_with_ext(dir: &Path, exts: &[&str], out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut children: Vec<PathBuf> = entries.filter_map(Result::ok).map(|e| e.path()).collect();
    children.sort();
    for path in children {
        if path.is_dir() {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if matches!(name, "target" | ".git" | "dist" | "node_modules") {
                continue;
            }
            collect_files_with_ext(&path, exts, out);
        } else if path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| exts.contains(&e))
        {
            out.push(path);
        }
    }
}

fn read_utf8(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()))
}

fn line_number_at(src: &str, byte_offset: usize) -> usize {
    src[..byte_offset.min(src.len())]
        .bytes()
        .filter(|&b| b == b'\n')
        .count()
        + 1
}

/// Strips Rust comments (`//`, nested `/* ... */`) and optionally string/char literals while
/// preserving newlines and exact byte lengths so byte offsets map back to original line numbers.
fn sanitize_rust(src: &str, strip_strings: bool) -> String {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut out = vec![b' '; len];
    let mut i = 0usize;

    while i < len {
        let b = bytes[i];
        // Line comment
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Nested block comment
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            let mut depth = 1usize;
            i += 2;
            while i < len && depth > 0 {
                if bytes[i] == b'\n' {
                    out[i] = b'\n';
                    i += 1;
                } else if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && i + 1 < len && bytes[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        // Raw string literals: r"...", r#"..."#, br"...", cr"..."
        if let Some((prefix_end, hashes)) = detect_raw_string_start(bytes, i) {
            if !strip_strings {
                out[i..prefix_end].copy_from_slice(&bytes[i..prefix_end]);
            }
            i = prefix_end;
            while i < len {
                if bytes[i] == b'\n' {
                    out[i] = b'\n';
                } else if !strip_strings {
                    out[i] = bytes[i];
                }
                if bytes[i] == b'"' && has_n_hashes(bytes, i + 1, hashes) {
                    if !strip_strings {
                        out[i..=i + hashes].copy_from_slice(&bytes[i..=i + hashes]);
                    }
                    i += 1 + hashes;
                    break;
                }
                i += 1;
            }
            continue;
        }
        // Regular string literal (including b"..." and c"...")
        if b == b'"' {
            if !strip_strings {
                out[i] = b'"';
            }
            i += 1;
            while i < len {
                if bytes[i] == b'\\' && i + 1 < len {
                    if !strip_strings {
                        out[i] = bytes[i];
                        out[i + 1] = bytes[i + 1];
                    } else if bytes[i + 1] == b'\n' {
                        out[i + 1] = b'\n';
                    }
                    i += 2;
                    continue;
                }
                if bytes[i] == b'\n' {
                    out[i] = b'\n';
                } else if !strip_strings {
                    out[i] = bytes[i];
                }
                let done = bytes[i] == b'"';
                i += 1;
                if done {
                    break;
                }
            }
            continue;
        }
        // Char literal (distinguished from Rust lifetime `'a`, `'static`, `'_`)
        if b == b'\''
            && let Some(end) = detect_char_literal_end(bytes, i)
        {
            if !strip_strings {
                out[i..end].copy_from_slice(&bytes[i..end]);
            }
            i = end;
            continue;
        }
        out[i] = b;
        i += 1;
    }

    String::from_utf8(out).expect("sanitized Rust source preserves UTF-8 boundaries")
}

fn is_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn detect_raw_string_start(bytes: &[u8], i: usize) -> Option<(usize, usize)> {
    // Do not match `r` inside an identifier like `err"..."` (impossible in valid Rust, safe check).
    if i > 0 && is_ident_continue(bytes[i - 1]) {
        return None;
    }
    let mut p = i;
    if p < bytes.len() && matches!(bytes[p], b'b' | b'c') {
        p += 1;
    }
    if p >= bytes.len() || bytes[p] != b'r' {
        return None;
    }
    p += 1;
    let mut hashes = 0usize;
    while p < bytes.len() && bytes[p] == b'#' {
        hashes += 1;
        p += 1;
    }
    if p < bytes.len() && bytes[p] == b'"' {
        Some((p + 1, hashes))
    } else {
        None
    }
}

fn has_n_hashes(bytes: &[u8], start: usize, n: usize) -> bool {
    start + n <= bytes.len() && bytes[start..start + n].iter().all(|&b| b == b'#')
}

fn detect_char_literal_end(bytes: &[u8], start: usize) -> Option<usize> {
    let len = bytes.len();
    if start + 2 >= len || bytes[start] != b'\'' {
        return None;
    }
    if bytes[start + 1] == b'\\' {
        let mut p = start + 2;
        if p < len {
            p += 1;
        }
        while p < len && bytes[p] != b'\n' {
            if bytes[p] == b'\'' {
                return Some(p + 1);
            }
            p += 1;
        }
        return None;
    }
    // Single UTF-8 scalar char literal: `'x'`
    let rest = std::str::from_utf8(&bytes[start + 1..]).ok()?;
    let ch = rest.chars().next()?;
    if ch == '\n' || ch == '\'' {
        return None;
    }
    let close_idx = start + 1 + ch.len_utf8();
    if close_idx < len && bytes[close_idx] == b'\'' {
        Some(close_idx + 1)
    } else {
        None
    }
}

/// Strips C / Objective-C comments (`//`, `/* ... */`) and optionally string literals while
/// preserving newlines and byte offsets.
fn sanitize_c(src: &str, strip_strings: bool) -> String {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut out = vec![b' '; len];
    let mut i = 0usize;

    while i < len {
        let b = bytes[i];
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            i += 2;
            while i < len {
                if bytes[i] == b'\n' {
                    out[i] = b'\n';
                    i += 1;
                } else if bytes[i] == b'*' && i + 1 < len && bytes[i + 1] == b'/' {
                    i += 2;
                    break;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        if b == b'"' {
            if !strip_strings {
                out[i] = b'"';
            }
            i += 1;
            while i < len {
                if bytes[i] == b'\\' && i + 1 < len {
                    if !strip_strings {
                        out[i] = bytes[i];
                        out[i + 1] = bytes[i + 1];
                    } else if bytes[i + 1] == b'\n' {
                        out[i + 1] = b'\n';
                    }
                    i += 2;
                    continue;
                }
                if bytes[i] == b'\n' {
                    out[i] = b'\n';
                } else if !strip_strings {
                    out[i] = bytes[i];
                }
                let done = bytes[i] == b'"';
                i += 1;
                if done {
                    break;
                }
            }
            continue;
        }
        out[i] = b;
        i += 1;
    }
    String::from_utf8(out).expect("C sanitization preserves UTF-8")
}

/// Strips unquoted `# ...` comments in TOML / YAML while preserving line numbers.
fn strip_hash_comments(src: &str) -> String {
    let mut out = String::with_capacity(src.len());
    for line in src.lines() {
        let bytes = line.as_bytes();
        let mut in_single = false;
        let mut in_double = false;
        let mut i = 0usize;
        let mut cut = bytes.len();
        while i < bytes.len() {
            let b = bytes[i];
            if in_double {
                if b == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                if b == b'"' {
                    in_double = false;
                }
            } else if in_single {
                if b == b'\'' {
                    in_single = false;
                }
            } else if b == b'"' {
                in_double = true;
            } else if b == b'\'' {
                in_single = true;
            } else if b == b'#' {
                cut = i;
                break;
            }
            i += 1;
        }
        out.push_str(&line[..cut]);
        out.push('\n');
    }
    out
}

/// Finds the byte index of the closing `}` matching the `{` at `open_brace`, operating on code
/// whose comments and strings have already been stripped.
fn find_matching_brace(code: &str, open_brace: usize) -> Option<usize> {
    let bytes = code.as_bytes();
    if bytes.get(open_brace) != Some(&b'{') {
        return None;
    }
    let mut depth = 0usize;
    for (offset, &b) in bytes[open_brace..].iter().enumerate() {
        match b {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(open_brace + offset);
                }
            }
            _ => {}
        }
    }
    None
}

/// Returns `true` when the text between `#[cfg(test)]` and a top-level `,` looks like a struct
/// field declaration/initializer (rather than an item signature such as `struct Foo<A, B>`).
fn is_cfg_test_field_prefix(raw: &str) -> bool {
    let mut slice = raw.trim_start();
    // Skip any chained attributes like `#[allow(...)]` before the field/item.
    while let Some(rest) = slice.strip_prefix("#[") {
        let Some(close) = rest.find(']') else {
            break;
        };
        slice = rest[close + 1..].trim_start();
    }
    // Strip optional `pub` / `pub(...)` visibility prefix.
    if let Some(rest) = slice.strip_prefix("pub")
        && rest.bytes().next().is_none_or(|b| !is_ident_continue(b))
    {
        let rest = rest.trim_start();
        slice = if let Some(after_paren) = rest.strip_prefix('(')
            && let Some(close) = after_paren.find(')')
        {
            after_paren[close + 1..].trim_start()
        } else {
            rest
        };
    }
    let starts_like_item = [
        "fn", "async", "unsafe", "const", "static", "struct", "enum", "trait", "impl", "mod",
        "type", "use", "extern", "let", "if", "for", "while", "match", "loop",
    ]
    .iter()
    .any(|kw| {
        slice
            .strip_prefix(kw)
            .is_some_and(|rest| rest.bytes().next().is_none_or(|b| !is_ident_continue(b)))
    });
    !starts_like_item
}

/// Returns `true` when `<` at `pos` opens a generic argument list (immediately preceded by an
/// identifier or `:` and closed by a matching `>` before `;`/`{`/`}`/`\n`) rather than a binary
/// comparison operator such as `1 < 2`.
fn is_generic_angle_open(bytes: &[u8], pos: usize) -> bool {
    let preceded_by_ident_or_colon = pos
        .checked_sub(1)
        .is_some_and(|i| is_ident_continue(bytes[i]) || bytes[i] == b':');
    if !preceded_by_ident_or_colon {
        return false;
    }
    let mut depth = 0usize;
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut i = pos;
    while i < bytes.len() {
        match bytes[i] {
            b'(' => paren += 1,
            b')' if paren == 0 => return false,
            b')' => paren -= 1,
            b'[' => bracket += 1,
            b']' if bracket == 0 => return false,
            b']' => bracket -= 1,
            b'<' if paren == 0 && bracket == 0 => depth += 1,
            b'>' if paren == 0 && bracket == 0 => {
                let prev = i.checked_sub(1).map(|k| bytes[k]);
                if !matches!(prev, Some(b'-' | b'=')) {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return true;
                    }
                }
            }
            b';' | b'{' | b'}' | b'\n' if paren == 0 && bracket == 0 => return false,
            _ => {}
        }
        i += 1;
    }
    false
}

/// Masks out `#[cfg(test)]` items (modules, functions, impl blocks, and test-only struct fields)
/// from sanitized Rust source so production-only invariants ignore test-only fixtures without
/// swallowing subsequent production fields or enclosing braces.
fn mask_cfg_test_items(code: &str) -> String {
    let bytes = code.as_bytes();
    let mut out = bytes.to_vec();
    let mut pos = 0usize;

    while let Some(rel) = code[pos..].find("#[cfg(test)]") {
        let attr_start = pos + rel;
        let after_attr = attr_start + "#[cfg(test)]".len();
        // Skip additional attributes or doc lines until the annotated item's opening `{` or `;`.
        let mut scan = after_attr;
        let mut item_end = None;
        let mut paren_depth = 0usize;
        let mut bracket_depth = 0usize;
        let mut angle_depth = 0usize;
        while scan < bytes.len() {
            match bytes[scan] {
                b'(' => paren_depth += 1,
                b')' => paren_depth = paren_depth.saturating_sub(1),
                b'[' => bracket_depth += 1,
                b']' => bracket_depth = bracket_depth.saturating_sub(1),
                b'<' if paren_depth == 0
                    && bracket_depth == 0
                    && is_generic_angle_open(bytes, scan) =>
                {
                    angle_depth += 1;
                }
                b'>' if paren_depth == 0 && bracket_depth == 0 && angle_depth > 0 => {
                    let prev = scan.checked_sub(1).map(|i| bytes[i]);
                    if !matches!(prev, Some(b'-' | b'=')) {
                        angle_depth -= 1;
                    }
                }
                b'{' if paren_depth == 0 && bracket_depth == 0 => {
                    if let Some(close) = find_matching_brace(code, scan) {
                        item_end = Some(close + 1);
                    }
                    break;
                }
                b';' if paren_depth == 0 && bracket_depth == 0 => {
                    item_end = Some(scan + 1);
                    break;
                }
                b'}' if paren_depth == 0 && bracket_depth == 0 => {
                    item_end = Some(scan);
                    break;
                }
                b',' if paren_depth == 0
                    && bracket_depth == 0
                    && angle_depth == 0
                    && is_cfg_test_field_prefix(&code[after_attr..scan]) =>
                {
                    item_end = Some(scan + 1);
                    break;
                }
                _ => {}
            }
            scan += 1;
        }
        if let Some(end) = item_end {
            for b in &mut out[attr_start..end] {
                if *b != b'\n' {
                    *b = b' ';
                }
            }
            pos = end;
        } else {
            pos = after_attr;
        }
    }

    String::from_utf8(out).expect("masked Rust remains UTF-8")
}

// ============================================================================
// 1. Drop Implementation Safety
// ============================================================================

#[derive(Debug)]
struct DropBlock {
    type_name: String,
    start: usize,
    body_start: usize,
    body_end: usize,
}

fn find_drop_blocks(clean: &str) -> Vec<DropBlock> {
    let mut blocks = Vec::new();
    let bytes = clean.as_bytes();
    let mut pos = 0usize;

    while let Some(rel) = clean[pos..].find("impl") {
        let start = pos + rel;
        let before_ok = start == 0 || !is_ident_continue(bytes[start - 1]);
        let after_idx = start + 4;
        let after_ok = after_idx < bytes.len() && !is_ident_continue(bytes[after_idx]);
        if !before_ok || !after_ok {
            pos = start + 4;
            continue;
        }

        // Find the header opening `{` (skipping any generic `<...>` and `where ...`), stopping if `;` appears first.
        let Some(brace_rel) = clean[after_idx..].find(['{', ';']) else {
            break;
        };
        let brace_pos = after_idx + brace_rel;
        if bytes[brace_pos] == b';' {
            pos = brace_pos + 1;
            continue;
        }

        let header = &clean[start..brace_pos];
        if let Some(type_name) = parse_drop_target_type(header)
            && let Some(close) = find_matching_brace(clean, brace_pos)
        {
            blocks.push(DropBlock {
                type_name,
                start,
                body_start: brace_pos,
                body_end: close + 1,
            });
            pos = close + 1;
            continue;
        }
        pos = after_idx;
    }

    blocks
}

fn parse_drop_target_type(header: &str) -> Option<String> {
    // Strip generic parameter list immediately after `impl`, e.g. `impl<T: Foo> Drop for Bar<T>`.
    let rest = header.strip_prefix("impl")?.trim_start();
    let after_generics = if rest.starts_with('<') {
        let mut depth = 0usize;
        let mut end = None;
        for (idx, ch) in rest.char_indices() {
            match ch {
                '<' => depth += 1,
                '>' => {
                    depth -= 1;
                    if depth == 0 {
                        end = Some(idx + 1);
                        break;
                    }
                }
                _ => {}
            }
        }
        rest[end?..].trim_start()
    } else {
        rest
    };

    // Accept `Drop`, `ops::Drop`, `std::ops::Drop`, `core::ops::Drop`.
    let after_drop = after_generics
        .strip_prefix("std::ops::Drop")
        .or_else(|| after_generics.strip_prefix("core::ops::Drop"))
        .or_else(|| after_generics.strip_prefix("ops::Drop"))
        .or_else(|| after_generics.strip_prefix("Drop"))?;
    if !after_drop.starts_with(char::is_whitespace) {
        return None;
    }
    let after_for = after_drop.trim_start().strip_prefix("for")?;
    if !after_for.starts_with(char::is_whitespace) {
        return None;
    }
    let target = after_for.trim_start();
    let ident: String = target
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect();
    (!ident.is_empty()).then_some(ident)
}

fn find_forbidden_lock_unwraps(code: &str, base_offset: usize, full_src: &str) -> Vec<(usize, &'static str)> {
    const FORBIDDEN: &[&str] = &[
        ".lock().unwrap(",
        ".read().unwrap(",
        ".write().unwrap(",
        ".lock().expect(",
        ".read().expect(",
        ".write().expect(",
    ];

    // Build compact (whitespace-free) view paired with original byte offsets.
    let mut compact = String::with_capacity(code.len());
    let mut orig_offsets = Vec::with_capacity(code.len());
    for (idx, ch) in code.char_indices() {
        if !ch.is_whitespace() {
            compact.push(ch);
            for _ in 0..ch.len_utf8() {
                orig_offsets.push(base_offset + idx);
            }
        }
    }

    let mut hits = Vec::new();
    for &needle in FORBIDDEN {
        let mut search_from = 0usize;
        while let Some(rel) = compact[search_from..].find(needle) {
            let hit_idx = search_from + rel;
            let orig_byte = orig_offsets[hit_idx];
            hits.push((line_number_at(full_src, orig_byte), needle));
            search_from = hit_idx + needle.len();
        }
    }
    hits.sort_unstable();
    hits.dedup();
    hits
}

fn extract_self_method_calls(drop_body: &str) -> BTreeSet<String> {
    let mut methods = BTreeSet::new();
    let bytes = drop_body.as_bytes();
    let mut pos = 0usize;
    while let Some(rel) = drop_body[pos..].find("self.") {
        let start = pos + rel;
        let before_ok = start == 0 || !is_ident_continue(bytes[start - 1]);
        if before_ok {
            let after_dot = &drop_body[start + 5..];
            let name: String = after_dot
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            let after_name = after_dot[name.len()..].trim_start();
            if !name.is_empty() && after_name.starts_with('(') {
                methods.insert(name);
            }
        }
        pos = start + 5;
    }
    methods
}

fn find_inherent_impl_method_bodies(
    clean: &str,
    type_name: &str,
    method_name: &str,
) -> Vec<(usize, usize)> {
    let mut bodies = Vec::new();
    let bytes = clean.as_bytes();
    let mut pos = 0usize;

    while let Some(rel) = clean[pos..].find("impl") {
        let start = pos + rel;
        let before_ok = start == 0 || !is_ident_continue(bytes[start - 1]);
        let after_idx = start + 4;
        let after_ok = after_idx < bytes.len() && !is_ident_continue(bytes[after_idx]);
        if !before_ok || !after_ok {
            pos = start + 4;
            continue;
        }
        let Some(brace_rel) = clean[after_idx..].find(['{', ';']) else {
            break;
        };
        let brace_pos = after_idx + brace_rel;
        if bytes[brace_pos] == b';' {
            pos = brace_pos + 1;
            continue;
        }
        let header = &clean[start..brace_pos];
        let Some(close) = find_matching_brace(clean, brace_pos) else {
            break;
        };

        // Match inherent `impl ... TypeName` (excluding trait impls containing ` for `).
        if is_inherent_impl_for_type(header, type_name) {
            let impl_slice = &clean[brace_pos..=close];
            let needle = format!("fn {method_name}");
            let mut mpos = 0usize;
            while let Some(mrel) = impl_slice[mpos..].find(&needle) {
                let fn_abs = brace_pos + mpos + mrel;
                let after_fn_name = fn_abs + needle.len();
                let next_byte = clean.as_bytes().get(after_fn_name).copied();
                let boundary_ok =
                    next_byte.is_some_and(|b| b == b'(' || b == b'<' || b.is_ascii_whitespace());
                if boundary_ok
                    && let Some(fb_rel) = clean[after_fn_name..=close].find(['{', ';'])
                {
                    let fb_abs = after_fn_name + fb_rel;
                    if clean.as_bytes()[fb_abs] == b'{'
                        && let Some(fn_close) = find_matching_brace(clean, fb_abs)
                    {
                        bodies.push((fb_abs, fn_close + 1));
                    }
                }
                mpos += mrel + needle.len();
            }
        }
        pos = after_idx;
    }

    bodies
}

fn is_inherent_impl_for_type(header: &str, type_name: &str) -> bool {
    // Reject trait impls (`impl Trait for Type`).
    if header.split_whitespace().any(|tok| tok == "for") {
        return false;
    }
    let Some(rest) = header.strip_prefix("impl") else {
        return false;
    };
    let rest = rest.trim_start();
    let after_generics = if rest.starts_with('<') {
        let mut depth = 0usize;
        let mut end = None;
        for (idx, ch) in rest.char_indices() {
            match ch {
                '<' => depth += 1,
                '>' => {
                    depth -= 1;
                    if depth == 0 {
                        end = Some(idx + 1);
                        break;
                    }
                }
                _ => {}
            }
        }
        let Some(end) = end else {
            return false;
        };
        rest[end..].trim_start()
    } else {
        rest
    };
    let ident: String = after_generics
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect();
    ident == type_name
}

fn scan_drop_safety_in_source(rel_path: &str, src: &str) -> Vec<String> {
    let clean = sanitize_rust(src, true);
    let mut violations = Vec::new();

    for blk in find_drop_blocks(&clean) {
        let body = &clean[blk.body_start..blk.body_end];
        for (line, pat) in find_forbidden_lock_unwraps(body, blk.body_start, src) {
            violations.push(format!(
                "{rel_path}:{line}: `impl Drop for {}` calls `{pat}` (use `unwrap_or_else(PoisonError::into_inner)` or `if let Ok(...)` to prevent abort on double-panic)",
                blk.type_name
            ));
        }

        // Also check single-hop `self.<method>()` helpers invoked inside `Drop::drop`.
        for method in extract_self_method_calls(body) {
            for (h_start, h_end) in find_inherent_impl_method_bodies(&clean, &blk.type_name, &method) {
                let helper_body = &clean[h_start..h_end];
                for (line, pat) in find_forbidden_lock_unwraps(helper_body, h_start, src) {
                    violations.push(format!(
                        "{rel_path}:{line}: `{}::{method}()` (called from `Drop` at line {}) calls `{pat}`",
                        blk.type_name,
                        line_number_at(src, blk.start)
                    ));
                }
            }
        }
    }

    violations
}

#[test]
fn drop_impls_never_unwrap_or_expect_locks() {
    let root = workspace_root();
    let mut rs_files = Vec::new();
    collect_files_with_ext(&root.join("crates"), &["rs"], &mut rs_files);
    assert!(!rs_files.is_empty(), "expected Rust sources under crates/");

    let mut total_drop_impls = 0usize;
    let mut violations = Vec::new();

    for path in rs_files {
        let rel = rel_path_unix(&root, &path);
        let src = read_utf8(&path);
        let clean = sanitize_rust(&src, true);
        total_drop_impls += find_drop_blocks(&clean).len();
        violations.extend(scan_drop_safety_in_source(&rel, &src));
    }

    assert!(
        total_drop_impls >= 40,
        "sanity check: expected >= 40 Drop impls in workspace, found {total_drop_impls}"
    );
    assert!(
        violations.is_empty(),
        "Drop safety violations detected (lock unwrap/expect in Drop can abort during unwinding):\n  - {}",
        violations.join("\n  - ")
    );
}

// ============================================================================
// 2. Build Portability
// ============================================================================

fn scan_build_portability(rel_path: &str, content: &str, is_rust: bool) -> Vec<String> {
    // `(needle, allow_alnum_suffix, reason)`
    const FORBIDDEN_PATTERNS: &[(&str, bool, &str)] = &[
        ("target-cpu=native", false, "hardcoded native CPU target"),
        ("target-cpu = native", false, "hardcoded native CPU target"),
        ("-march=native", false, "hardcoded native C/ObjC march flag"),
        ("-mtune=native", false, "hardcoded native C/ObjC mtune flag"),
        ("+avx512", true, "non-universal AVX-512 SIMD target feature"),
        ("+avx2", false, "non-universal AVX2 SIMD target feature"),
        ("+avx", false, "non-universal AVX SIMD target feature"),
        ("+fma", false, "non-universal FMA SIMD target feature"),
        ("+bmi1", false, "non-universal BMI1 target feature"),
        ("+bmi2", false, "non-universal BMI2 target feature"),
        ("+sse4.1", false, "non-universal SSE4.1 SIMD target feature"),
        ("+sse4.2", false, "non-universal SSE4.2 SIMD target feature"),
        ("+ssse3", false, "non-universal SSSE3 SIMD target feature"),
        ("+popcnt", false, "non-universal POPCNT target feature"),
        ("+sve", true, "non-universal ARM SVE target feature"),
        ("-mavx512", true, "non-universal C/ObjC AVX-512 flag"),
        ("-mavx2", false, "non-universal C/ObjC AVX2 flag"),
        ("-mavx", false, "non-universal C/ObjC AVX flag"),
        ("-msse4", true, "non-universal C/ObjC SSE4 flag"),
    ];

    let stripped = if is_rust {
        sanitize_rust(content, false)
    } else {
        strip_hash_comments(content)
    };
    let lower = stripped.to_ascii_lowercase();
    let mut violations = Vec::new();

    for (line_idx, line) in lower.lines().enumerate() {
        for &(needle, allow_suffix, reason) in FORBIDDEN_PATTERNS {
            if let Some(pos) = line.find(needle) {
                let end = pos + needle.len();
                let next_ok = allow_suffix
                    || line
                        .as_bytes()
                        .get(end)
                        .is_none_or(|&b| !b.is_ascii_alphanumeric() && b != b'_');
                if next_ok {
                    violations.push(format!(
                        "{rel_path}:{}: forbidden `{needle}` ({reason})",
                        line_idx + 1
                    ));
                    break;
                }
            }
        }
    }

    violations
}

#[test]
fn build_configs_forbid_non_portable_cpu_and_simd_flags() {
    let root = workspace_root();
    let mut targets: Vec<(PathBuf, bool)> = Vec::new();

    // Root Cargo.toml + .cargo/config(.toml)
    targets.push((root.join("Cargo.toml"), false));
    for cfg in [".cargo/config.toml", ".cargo/config"] {
        let p = root.join(cfg);
        if p.is_file() {
            targets.push((p, false));
        }
    }

    // All crate manifests and build scripts
    let mut crate_files = Vec::new();
    collect_files_with_ext(&root.join("crates"), &["toml", "rs"], &mut crate_files);
    for p in crate_files {
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if name == "Cargo.toml" {
            targets.push((p, false));
        } else if name == "build.rs" {
            targets.push((p, true));
        }
    }

    // GitHub Actions workflows
    let mut workflow_files = Vec::new();
    collect_files_with_ext(&root.join(".github/workflows"), &["yml", "yaml"], &mut workflow_files);
    for p in workflow_files {
        targets.push((p, false));
    }

    assert!(
        targets.len() >= 10,
        "sanity check: expected >= 10 build/workflow config files, found {}",
        targets.len()
    );

    let mut violations = Vec::new();
    for (path, is_rust) in targets {
        let rel = rel_path_unix(&root, &path);
        let content = read_utf8(&path);
        violations.extend(scan_build_portability(&rel, &content, is_rust));
    }

    assert!(
        violations.is_empty(),
        "Build portability violations detected:\n  - {}",
        violations.join("\n  - ")
    );
}

// ============================================================================
// 3. Path Isolation Constraint (`storage::data_dir`)
// ============================================================================

struct PathWhitelistEntry {
    rel_path: &'static str,
    required_anchor: &'static str,
    reason: &'static str,
}

/// Exhaustive, reviewed whitelist of production files allowed to read OS home / app-data paths
/// directly instead of routing exclusively through `unbezel_transport::storage::data_dir`.
const PATH_ISOLATION_WHITELIST: &[PathWhitelistEntry] = &[
    PathWhitelistEntry {
        rel_path: "crates/unbezel-transport/src/storage.rs",
        required_anchor: "pub fn data_dir()",
        reason: "canonical implementation of `storage::data_dir()` honoring `UNBEZEL_HOME` first",
    },
    PathWhitelistEntry {
        rel_path: "crates/unbezel-app/src/config.rs",
        required_anchor: "std::env::var_os(DATA_DIR_ENV)",
        reason: "`default_inbox_dir()` defaults to ~/Downloads/Unbezel for normal runs while isolating to `data_dir().join(\"inbox\")` whenever `UNBEZEL_HOME` is set",
    },
    PathWhitelistEntry {
        rel_path: "crates/unbezel-runtime/src/ssh.rs",
        required_anchor: "pub fn default_ssh_config_path()",
        reason: "read-only discovery of the user's existing OpenSSH `~/.ssh/config`; not Unbezel persistence",
    },
    PathWhitelistEntry {
        rel_path: "crates/unbezel-platform/src/win_elevated.rs",
        required_anchor: "fn protected_helper_dir()",
        reason: "Windows High-IL Scheduled Task / LocalSystem security boundary requires kernel-derived `<SystemDrive>\\ProgramData\\Unbezel\\elevated` (Admin-only DACL) and per-SID `%LOCALAPPDATA%` transient handshake/diagnostic handoff across processes that do not inherit `UNBEZEL_HOME`",
    },
];

fn scan_direct_user_dir_accesses(rel_path: &str, src: &str) -> Vec<String> {
    const ENV_PATH_KEYS: &[&str] = &[
        "\"HOME\"",
        "\"USERPROFILE\"",
        "\"HOMEPATH\"",
        "\"HOMEDRIVE\"",
        "\"APPDATA\"",
        "\"LOCALAPPDATA\"",
        "\"XDG_CONFIG_HOME\"",
        "\"XDG_DATA_HOME\"",
        "\"XDG_CACHE_HOME\"",
        "\"XDG_STATE_HOME\"",
        "\"PROGRAMDATA\"",
        "\"ProgramData\"",
        "\"Application Support\"",
    ];

    const DIR_APIS: &[&str] = &[
        "env::home_dir(",
        "dirs::",
        "dirs_next::",
        "directories::",
        "directories_next::",
        "homedir::",
        "SHGetKnownFolderPath",
        "SHGetFolderPath",
        "NSHomeDirectory",
        "NSSearchPathForDirectoriesInDomains",
    ];

    // Strip Rust comments (keeping strings so `"HOME"` / `"LOCALAPPDATA"` are visible), then mask
    // `#[cfg(test)]` modules so unit tests do not cause false positives.
    let no_comments = sanitize_rust(src, false);
    let prod = mask_cfg_test_items(&no_comments);

    let mut hits = Vec::new();
    for (idx, line) in prod.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        for &key in ENV_PATH_KEYS {
            if line.contains(key) {
                hits.push(format!("{rel_path}:{}: direct user/app-dir key {key}", idx + 1));
            }
        }
        for &api in DIR_APIS {
            if line.contains(api) {
                hits.push(format!("{rel_path}:{}: direct OS user/app-dir API `{api}`", idx + 1));
            }
        }
    }
    hits
}

#[test]
fn business_persistence_paths_converge_to_storage_data_dir() {
    let root = workspace_root();
    let mut rs_files = Vec::new();
    collect_files_with_ext(&root.join("crates"), &["rs"], &mut rs_files);

    let mut violations = Vec::new();
    let mut seen_whitelisted = BTreeSet::new();

    for path in rs_files {
        let rel = rel_path_unix(&root, &path);
        // Integration test binaries under `crates/*/tests/` are test harnesses, not production code.
        if rel.contains("/tests/") || rel.ends_with("/build.rs") {
            continue;
        }

        let src = read_utf8(&path);
        let hits = scan_direct_user_dir_accesses(&rel, &src);
        if hits.is_empty() {
            continue;
        }

        if let Some(entry) = PATH_ISOLATION_WHITELIST.iter().find(|e| e.rel_path == rel) {
            seen_whitelisted.insert(entry.rel_path);
            let prod = mask_cfg_test_items(&sanitize_rust(&src, false));
            assert!(
                prod.contains(entry.required_anchor),
                "whitelisted path-isolation exception `{}` ({}) is missing required anchor `{}`",
                entry.rel_path,
                entry.reason,
                entry.required_anchor
            );
        } else {
            violations.extend(hits);
        }
    }

    // Also forbid unreviewed directory-discovery crates in workspace manifests.
    let mut manifests = vec![root.join("Cargo.toml")];
    collect_files_with_ext(&root.join("crates"), &["toml"], &mut manifests);
    for manifest in manifests {
        if manifest.file_name().and_then(|n| n.to_str()) != Some("Cargo.toml") {
            continue;
        }
        let rel = rel_path_unix(&root, &manifest);
        let stripped = strip_hash_comments(&read_utf8(&manifest));
        for (idx, line) in stripped.lines().enumerate() {
            let key = line.split(['=', '.']).next().unwrap_or("").trim();
            if matches!(
                key,
                "dirs" | "dirs-next" | "directories" | "directories-next" | "homedir"
            ) {
                violations.push(format!(
                    "{rel}:{}: unapproved home/app-dir dependency `{key}` (use `unbezel_transport::storage::data_dir`)",
                    idx + 1
                ));
            }
        }
    }

    // Ensure whitelist stays tight and non-stale.
    for entry in PATH_ISOLATION_WHITELIST {
        assert!(
            seen_whitelisted.contains(entry.rel_path),
            "stale PATH_ISOLATION_WHITELIST entry `{}` no longer matches any direct user-dir read; remove it",
            entry.rel_path
        );
    }

    assert!(
        violations.is_empty(),
        "Path isolation violations (business persistence must use `storage::data_dir()` so `UNBEZEL_HOME` isolates instances):\n  - {}",
        violations.join("\n  - ")
    );
}

// ============================================================================
// 4. GPU Textures Shared Between D3D11 Devices
// ============================================================================

/// The only file that may hand a texture from one D3D11 device to another.
const SHARED_TEXTURE_MODULE: &str = "crates/unbezel-stream-hw/src/win_shared.rs";

/// `Flush` only submits work; a second device that opens the texture by handle can still read the
/// previous frame. Every raw handle therefore stays in the module that pairs it with a fence.
fn scan_raw_shared_textures(rel_path: &str, src: &str) -> Vec<String> {
    const RAW_APIS: &[&str] = &[
        "GetSharedHandle",
        "CreateSharedHandle",
        "OpenSharedResource",
        "D3D11_RESOURCE_MISC_SHARED",
    ];
    if rel_path == SHARED_TEXTURE_MODULE {
        return Vec::new();
    }
    let code = sanitize_rust(src, true);
    RAW_APIS
        .iter()
        .flat_map(|api| code.match_indices(api))
        .map(|(at, api)| {
            format!(
                "{rel_path}:{}: `{api}` bypasses `SharedTexture`, which makes readers wait for the writer's GPU work",
                line_number_at(&code, at)
            )
        })
        .collect()
}

#[test]
fn textures_cross_d3d11_devices_only_through_shared_texture() {
    let root = workspace_root();
    let mut rs_files = Vec::new();
    collect_files_with_ext(&root.join("crates"), &["rs"], &mut rs_files);
    let this_file = Path::new(file!()).file_name();
    let violations: Vec<String> = rs_files
        .iter()
        .filter(|path| path.file_name() != this_file)
        .flat_map(|path| scan_raw_shared_textures(&rel_path_unix(&root, path), &read_utf8(path)))
        .collect();
    assert!(violations.is_empty(), "{}", violations.join("\n"));

    let module = read_utf8(&root.join(SHARED_TEXTURE_MODULE));
    assert!(
        !scan_raw_shared_textures("elsewhere.rs", &module).is_empty(),
        "the detector no longer recognizes the calls it guards"
    );
}

// ============================================================================
// 4a. Windows High-Version API Runtime Guards & Safe Degradation
// ============================================================================

fn scan_windows_high_version_api(rel: &str, src: &str) -> (usize, Vec<String>) {
    let prod = mask_cfg_test_items(&sanitize_rust(src, false));
    let mut violations = Vec::new();
    let mut wda_callsites = 0usize;

    // Manifest-spoofable `GetVersionExA`/`GetVersionExW` must never be used for OS gating.
    for bad_api in ["GetVersionExA", "GetVersionExW"] {
        if prod.contains(bad_api) {
            violations.push(format!(
                "{rel}: uses manifest-spoofable `{bad_api}` instead of `ntdll.dll!RtlGetVersion`"
            ));
        }
    }

    if prod.contains("SetWindowDisplayAffinity") && prod.contains("WDA_EXCLUDEFROMCAPTURE") {
        wda_callsites += 1;
        if !prod.contains("RtlGetVersion") {
            violations.push(format!(
                "{rel}: calls `SetWindowDisplayAffinity(..., WDA_EXCLUDEFROMCAPTURE)` without querying kernel build via `RtlGetVersion`"
            ));
        }
        if !prod.contains("windows_supports_exclude_from_capture")
            && !prod.contains("WIN10_2004_MIN_BUILD")
            && !prod.contains("19_041")
            && !prod.contains("19041")
        {
            violations.push(format!(
                "{rel}: missing Windows 10 2004 (build >= 19041) version check before `WDA_EXCLUDEFROMCAPTURE`"
            ));
        }

        // Ensure `SetWindowDisplayAffinity` happens before `ShowWindow`, and failures destroy
        // the window (`DestroyWindow`).
        let set_pos = prod.find("SetWindowDisplayAffinity(");
        let show_pos = prod.find("ShowWindow(");
        if let (Some(set_p), Some(show_p)) = (set_pos, show_pos)
            && set_p > show_p
        {
            violations.push(format!(
                "{rel}: `ShowWindow` appears before `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)` (risks flashing black frame into capture)"
            ));
        }
        if !prod.contains("DestroyWindow(") {
            violations.push(format!(
                "{rel}: missing `DestroyWindow` cleanup on `WDA_EXCLUDEFROMCAPTURE` failure"
            ));
        }
    }

    (wda_callsites, violations)
}

#[test]
fn windows_high_version_api_guards_and_degradation() {
    let root = workspace_root();
    let mut rs_files = Vec::new();
    collect_files_with_ext(&root.join("crates"), &["rs"], &mut rs_files);

    let mut violations = Vec::new();
    let mut wda_callsites = 0usize;

    for path in rs_files {
        let rel = rel_path_unix(&root, &path);
        if rel.contains("/tests/") {
            continue;
        }
        let src = read_utf8(&path);
        let (count, errs) = scan_windows_high_version_api(&rel, &src);
        wda_callsites += count;
        violations.extend(errs);
    }

    // Verify canonical Win10 2004 predicate exists in cross-platform `privacy.rs`.
    let privacy_src = sanitize_rust(
        &read_utf8(&root.join("crates/unbezel-platform/src/privacy.rs")),
        false,
    );
    assert!(
        privacy_src.contains("WIN10_2004_MIN_BUILD: u32 = 19_041")
            && privacy_src.contains("pub const fn windows_supports_exclude_from_capture"),
        "crates/unbezel-platform/src/privacy.rs must define `WIN10_2004_MIN_BUILD = 19_041` and `windows_supports_exclude_from_capture`"
    );

    assert!(
        wda_callsites >= 1,
        "sanity check: expected at least one `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)` callsite"
    );
    assert!(
        violations.is_empty(),
        "Windows high-version API boundary violations:\n  - {}",
        violations.join("\n  - ")
    );
}

// ============================================================================
// 4b. macOS Objective-C / Platform Bridge Boundaries
// ============================================================================

#[derive(Debug)]
struct ObjcExportedFn {
    name: String,
    start_line: usize,
    body: String,
}

fn extract_objc_exported_unbezel_fns(clean_with_str: &str, clean_no_str: &str) -> Vec<ObjcExportedFn> {
    let mut fns = Vec::new();
    // Use `split('\n')` instead of `lines()` so byte offsets remain exact on CRLF Windows checkouts.
    let lines: Vec<&str> = clean_with_str.split('\n').collect();
    let mut byte_offsets = Vec::with_capacity(lines.len());
    let mut acc = 0usize;
    for line in &lines {
        byte_offsets.push(acc);
        acc += line.len() + 1;
    }

    let mut brace_depth = 0usize;
    let mut i = 0usize;
    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim_start();
        if brace_depth == 0
            && !trimmed.starts_with("static ")
            && !trimmed.starts_with("extern ")
            && !trimmed.starts_with("typedef ")
            && !trimmed.starts_with('#')
            && trimmed.contains("unbezel_")
            && let Some(name_start_rel) = line.find("unbezel_")
        {
            let fn_name: String = line[name_start_rel..]
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            let after_name = line[name_start_rel + fn_name.len()..].trim_start();
            let before_ok = line[..name_start_rel].trim().chars().last().is_some_and(|c| {
                c.is_ascii_alphanumeric() || c == '_' || c == '*'
            });
            if before_ok
                && after_name.starts_with('(')
                && let abs_start = byte_offsets[i] + name_start_rel
                && let Some(delim_rel) = clean_no_str[abs_start..].find(['{', ';'])
            {
                let delim_abs = abs_start + delim_rel;
                if clean_no_str.as_bytes()[delim_abs] == b'{'
                    && let Some(close) = find_matching_brace(clean_no_str, delim_abs)
                {
                    fns.push(ObjcExportedFn {
                        name: fn_name,
                        start_line: i + 1,
                        body: clean_with_str[delim_abs..=close].to_owned(),
                    });
                    i = line_number_at(clean_no_str, close);
                    brace_depth = 0;
                    continue;
                }
            }
        }

        // Track brace depth on the string-stripped view so nested function bodies are skipped.
        let line_start = byte_offsets[i];
        let line_end = (line_start + line.len()).min(clean_no_str.len());
        for &b in &clean_no_str.as_bytes()[line_start..line_end] {
            match b {
                b'{' => brace_depth += 1,
                b'}' => brace_depth = brace_depth.saturating_sub(1),
                _ => {}
            }
        }
        i += 1;
    }

    fns
}

fn scan_objc_bridge_file(rel_path: &str, src: &str) -> (usize, Vec<String>) {
    const OBJC_MARKERS: &[&str] = &[
        "@\"",
        "@selector",
        "@autoreleasepool",
        "@try",
        "NSString",
        "NSArray",
        "NSMutableArray",
        "NSDictionary",
        "NSError",
        "NSException",
        "NSLock",
        "NSThread",
        "NSApp",
        "NSWindow",
        "NSView",
        "NSCursor",
        "NSImage",
        "NSWorkspace",
        "NSFilePromiseProvider",
        "NSFileManager",
        "NSNotificationCenter",
        "NSClassFromString",
        "SCStream",
        "SCShareableContent",
        "SCContentFilter",
        "SCScreenshotManager",
        "MTLDevice",
        "MTLCreateSystemDefaultDevice",
        "MTLTexture",
        "CFBridgingRetain",
        "CFBridgingRelease",
        "UTType",
        "__bridge",
    ];
    const APPKIT_MAIN_THREAD_MARKERS: &[&str] = &[
        "NSWindow",
        "NSView",
        "NSApp",
        "NSCursor",
        "NSFilePromiseProvider",
        "NSWorkspace",
        "RegisterEventHotKey",
        "UnregisterEventHotKey",
        "show_curtain_on_main",
        "teardown_curtain_on_main",
    ];

    let clean = sanitize_c(src, false);
    let clean_no_str = sanitize_c(src, true);
    let mut violations = Vec::new();

    // Never dispatch_sync onto the main queue (deadlock risk if already on main thread or lock-held).
    let compact_all: String = clean_no_str.chars().filter(|c| !c.is_whitespace()).collect();
    if compact_all.contains("dispatch_sync(dispatch_get_main_queue()") {
        violations.push(format!(
            "{rel_path}: forbids `dispatch_sync(dispatch_get_main_queue(), ...)` (deadlock hazard)"
        ));
    }

    let exported = extract_objc_exported_unbezel_fns(&clean, &clean_no_str);
    let mut checked_objc_fns = 0usize;

    for f in exported {
        let uses_objc = OBJC_MARKERS.iter().any(|tok| f.body.contains(tok));
        if !uses_objc {
            continue;
        }
        checked_objc_fns += 1;

        if !f.body.contains("@autoreleasepool") {
            violations.push(format!(
                "{rel_path}:{}: Objective-C FFI entrypoint `{}` missing `@autoreleasepool` memory boundary",
                f.start_line, f.name
            ));
        }
        if !(f.body.contains("@try") && f.body.contains("@catch")) {
            violations.push(format!(
                "{rel_path}:{}: Objective-C FFI entrypoint `{}` missing `@try/@catch` exception boundary (ObjC exceptions must never unwind into Rust `extern \"C\"`)",
                f.start_line, f.name
            ));
        }

        let touches_appkit = APPKIT_MAIN_THREAD_MARKERS.iter().any(|tok| f.body.contains(tok));
        if touches_appkit && !f.body.contains("isMainThread") {
            violations.push(format!(
                "{rel_path}:{}: AppKit/HIToolbox FFI entrypoint `{}` missing `[NSThread isMainThread]` guard",
                f.start_line, f.name
            ));
        }

        // Any `[NSApp isRunning]` call inside an exported entrypoint must only execute after a
        // `[NSThread isMainThread]` check (never call AppKit methods directly off the main thread).
        if let Some(running_pos) = f.body.find("[NSApp isRunning]") {
            let main_pos = f.body.find("isMainThread");
            if main_pos.is_none_or(|mp| mp > running_pos) {
                violations.push(format!(
                    "{rel_path}:{}: `{}` calls `[NSApp isRunning]` before checking `[NSThread isMainThread]`",
                    f.start_line, f.name
                ));
            }
        }
    }

    (checked_objc_fns, violations)
}

fn check_rust_mac_objc_bridge(root: &Path, violations: &mut Vec<String>) {
    let mac_rel = "crates/unbezel-platform/src/mac.rs";
    let mac_src = read_utf8(&root.join(mac_rel));
    let mac_prod = mask_cfg_test_items(&sanitize_rust(&mac_src, false));

    // 1. `objc_msgSend` must never be invoked directly (arm64 requires exact non-variadic cast).
    for (idx, line) in mac_prod.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.contains("objc_msgSend(") && !trimmed.starts_with("fn objc_msgSend(") {
            violations.push(format!(
                "{mac_rel}:{}: direct variadic `objc_msgSend(...)` call forbidden (cast to exact non-variadic `extern \"C\" fn` signature)",
                idx + 1
            ));
        }
    }

    // 2. AppKit UI entrypoints in `mac.rs` must enforce both `AutoreleasePool::push()` and `isMainThread`.
    let mac_clean_no_str = mask_cfg_test_items(&sanitize_rust(&mac_src, true));
    for fn_sig in ["fn start_drag(", "pub fn elevate_window_above_dock("] {
        let Some(pos) = mac_prod.find(fn_sig) else {
            violations.push(format!("{mac_rel}: expected AppKit bridge `{fn_sig}` not found"));
            continue;
        };
        let Some(brace_rel) = mac_clean_no_str[pos..].find('{') else {
            continue;
        };
        let brace_abs = pos + brace_rel;
        if let Some(close) = find_matching_brace(&mac_clean_no_str, brace_abs) {
            let body = &mac_prod[brace_abs..=close];
            if !body.contains("AutoreleasePool::push()") {
                violations.push(format!(
                    "{mac_rel}: `{fn_sig}` missing `AutoreleasePool::push()` memory boundary"
                ));
            }
            if !body.contains("isMainThread") {
                violations.push(format!(
                    "{mac_rel}: `{fn_sig}` missing `NSThread isMainThread` guard"
                ));
            }
        }
    }

    // 3. `NSPasteboard` entrypoints in `mac.rs` must route through `locked_pasteboard::PasteboardAccess`
    // (which enforces both process-global `PASTEBOARD_LOCK` and `AutoreleasePool::push()`).
    check_mac_pasteboard_encapsulation(mac_rel, &mac_prod, &mac_clean_no_str, violations);

    // 4. Rust `extern "C"` callbacks invoked by Objective-C must catch panics.
    for cb_sig in [
        "extern \"C\" fn prepare_promise(",
        "extern \"C\" fn release_promise(",
        "extern \"C\" fn append_clip_path(",
        "extern \"C\" fn on_drag_refresh_done(",
        "extern \"C\" fn on_write_reconcile(",
        "extern \"C\" fn release_write_reconcile_ctx(",
        "extern \"C\" fn on_install_reconcile(",
        "extern \"C\" fn release_install_reconcile_ctx(",
        "extern \"C\" fn peer_drag_step(",
        "extern \"C\" fn peer_drag_finish(",
        "extern \"C\" fn unbezel_drag_source_ended(",
    ] {
        let Some(pos) = mac_prod.find(cb_sig) else {
            violations.push(format!(
                "{mac_rel}: expected C callback `{cb_sig}` not found"
            ));
            continue;
        };
        if let Some(brace_rel) = mac_clean_no_str[pos..].find('{') {
            let brace_abs = pos + brace_rel;
            if let Some(close) = find_matching_brace(&mac_clean_no_str, brace_abs) {
                let body = &mac_prod[brace_abs..=close];
                if !body.contains("catch_unwind") {
                    violations.push(format!(
                        "{mac_rel}: `{cb_sig}` C callback missing `std::panic::catch_unwind`"
                    ));
                }
            }
        }
    }
}

#[test]
fn macos_objc_ffi_exception_memory_and_main_thread_boundaries() {
    let root = workspace_root();
    let mut m_files = Vec::new();
    collect_files_with_ext(&root.join("crates"), &["m", "mm"], &mut m_files);
    assert!(
        m_files.len() >= 5,
        "sanity check: expected >= 5 macOS Objective-C bridge files, found {}",
        m_files.len()
    );

    let mut violations = Vec::new();
    let mut total_objc_entrypoints = 0usize;

    for path in m_files {
        let rel = rel_path_unix(&root, &path);
        let src = read_utf8(&path);
        let (count, errs) = scan_objc_bridge_file(&rel, &src);
        total_objc_entrypoints += count;
        violations.extend(errs);
    }

    assert!(
        total_objc_entrypoints >= 14,
        "sanity check: expected >= 14 Objective-C FFI entrypoints across `.m` files, found {total_objc_entrypoints}"
    );

    // Check build.rs scripts that compile Objective-C `.m` files always enable ARC (`-fobjc-arc`).
    for build_rel in [
        "crates/unbezel-platform/build.rs",
        "crates/unbezel-stream-hw/build.rs",
    ] {
        let src = sanitize_rust(&read_utf8(&root.join(build_rel)), false);
        if !src.contains("-fobjc-arc") {
            violations.push(format!(
                "{build_rel}: compiling `.m` Objective-C bridges without `-fobjc-arc`"
            ));
        }
    }

    check_rust_mac_objc_bridge(&root, &mut violations);

    assert!(
        violations.is_empty(),
        "macOS Objective-C FFI boundary violations:\n  - {}",
        violations.join("\n  - ")
    );
}

fn check_mac_fg_callbacks(
    fg_rel: &str,
    fg_prod: &str,
    fg_no_str: &str,
    violations: &mut Vec<String>,
) {
    // Search in `fg_prod` (string literals intact so `"C"` is preserved) and match braces in
    // `fg_no_str` (same byte offsets, string braces stripped).
    let mut checked_callbacks = 0usize;
    let mut search_pos = 0usize;
    while let Some(rel_idx) = fg_prod[search_pos..].find("extern \"C\" fn ") {
        let abs_idx = search_pos + rel_idx;
        search_pos = abs_idx + "extern \"C\" fn ".len();
        let Some(delim_rel) = fg_no_str[abs_idx..].find(['{', ';']) else {
            continue;
        };
        let delim_abs = abs_idx + delim_rel;
        if fg_no_str.as_bytes()[delim_abs] != b'{' {
            continue;
        }
        checked_callbacks += 1;
        if let Some(close) = find_matching_brace(fg_no_str, delim_abs) {
            let body = &fg_prod[delim_abs..=close];
            if !body.contains("catch_unwind") {
                violations.push(format!(
                    "{fg_rel}:{}: `extern \"C\" fn` callback missing `catch_unwind`",
                    line_number_at(fg_no_str, abs_idx)
                ));
            }
        }
    }
    if checked_callbacks == 0 {
        violations.push(format!(
            "{fg_rel}: expected at least one `extern \"C\" fn` observer callback protected by `catch_unwind`"
        ));
    }
}

fn is_fn_declaration_at(src: &str, name_start: usize) -> bool {
    let before = src[..name_start].trim_end();
    before
        .strip_suffix("fn")
        .is_some_and(|prefix| prefix.bytes().last().is_none_or(|b| !is_ident_continue(b)))
}

fn check_mac_fg_copy_attr_calls(
    fg_rel: &str,
    fg_no_str: &str,
    mod_range: Option<(usize, usize)>,
    external_impl_range: Option<(usize, usize)>,
    violations: &mut Vec<String>,
) {
    // `copy_attr_raw_ptr` must remain private inside `mod external_ax` (never `pub` / `pub(...)`)
    // so no caller outside `mod external_ax` can pass an unvalidated raw `AXUIElementRef`.
    if let Some(pos) = fg_no_str.find("fn copy_attr_raw_ptr(") {
        let line_start = fg_no_str[..pos].rfind('\n').map_or(0, |n| n + 1);
        let prefix = fg_no_str[line_start..pos].trim();
        if prefix.contains("pub") {
            violations.push(format!(
                "{fg_rel}:{}: `copy_attr_raw_ptr` must stay private inside `mod external_ax` (found `{prefix}`)",
                line_number_at(fg_no_str, pos)
            ));
        }
    }

    // `AXUIElementCopyAttributeValue(` calls (excluding `extern "C"` declarations) must occur
    // exclusively inside `mod external_ax` -> `impl ExternalAxElement`.
    let mut copy_attr_calls = 0usize;
    let mut copy_pos = 0usize;
    while let Some(rel_idx) = fg_no_str[copy_pos..].find("AXUIElementCopyAttributeValue(") {
        let abs_idx = copy_pos + rel_idx;
        copy_pos = abs_idx + "AXUIElementCopyAttributeValue(".len();
        if is_fn_declaration_at(fg_no_str, abs_idx) {
            continue;
        }
        copy_attr_calls += 1;
        let inside_external_ax = mod_range
            .is_some_and(|(m_open, m_close)| abs_idx > m_open && abs_idx < m_close)
            && external_impl_range
                .is_some_and(|(i_open, i_close)| abs_idx > i_open && abs_idx < i_close);
        if !inside_external_ax {
            violations.push(format!(
                "{fg_rel}:{}: `AXUIElementCopyAttributeValue` must only be called inside `mod external_ax` -> `impl ExternalAxElement`",
                line_number_at(fg_no_str, abs_idx)
            ));
        }
    }
    if copy_attr_calls != 1 {
        violations.push(format!(
            "{fg_rel}: expected exactly 1 `AXUIElementCopyAttributeValue` call inside `impl ExternalAxElement`, found {copy_attr_calls}"
        ));
    }
}

fn check_mac_fg_external_ax_encapsulation(
    fg_rel: &str,
    fg_prod: &str,
    fg_no_str: &str,
    violations: &mut Vec<String>,
) {
    let mod_range = fg_no_str.find("mod external_ax").and_then(|pos| {
        let open = pos + fg_no_str[pos..].find('{')?;
        let close = find_matching_brace(fg_no_str, open)?;
        Some((open, close))
    });
    if mod_range.is_none() {
        violations.push(format!(
            "{fg_rel}: missing private `mod external_ax` submodule encapsulating AX handle FFI"
        ));
    }

    let external_impl_range = fg_no_str.find("impl ExternalAxElement").and_then(|pos| {
        let open = pos + fg_no_str[pos..].find('{')?;
        let close = find_matching_brace(fg_no_str, open)?;
        Some((open, close))
    });
    if external_impl_range.is_none() {
        violations.push(format!(
            "{fg_rel}: missing `impl ExternalAxElement` encapsulation for external-PID Accessibility queries"
        ));
    }

    let ctor_body_range = fg_no_str.find("fn for_external_app(").and_then(|pos| {
        let open = pos + fg_no_str[pos..].find('{')?;
        let close = find_matching_brace(fg_no_str, open)?;
        Some((open, close))
    });

    // `AXUIElementCreateApplication(<arg>)` calls (excluding `extern "C"` declarations) must occur
    // exclusively inside `mod external_ax` -> `ExternalAxElement::for_external_app`, and the exact
    // argument `<arg>` passed to `AXUIElementCreateApplication` must NOT be `self_pid` and must be
    // compared against `self_pid` (alongside `std::process::id()`) inside the function body prior
    // to the call.
    let mut create_calls = 0usize;
    let mut create_pos = 0usize;
    while let Some(rel_idx) = fg_no_str[create_pos..].find("AXUIElementCreateApplication(") {
        let abs_idx = create_pos + rel_idx;
        let arg_start = abs_idx + "AXUIElementCreateApplication(".len();
        create_pos = arg_start;
        if is_fn_declaration_at(fg_no_str, abs_idx) {
            continue;
        }
        create_calls += 1;
        let arg_expr = fg_no_str[arg_start..]
            .find(')')
            .map_or("", |end| fg_no_str[arg_start..arg_start + end].trim());
        match (mod_range, external_impl_range, ctor_body_range) {
            (
                Some((mod_open, mod_close)),
                Some((impl_open, impl_close)),
                Some((ctor_open, ctor_close)),
            ) if abs_idx > mod_open
                && abs_idx < mod_close
                && abs_idx > impl_open
                && abs_idx < impl_close
                && abs_idx > ctor_open
                && abs_idx < ctor_close =>
            {
                let compact: String = fg_prod[ctor_open..abs_idx]
                    .chars()
                    .filter(|c| !c.is_whitespace())
                    .collect();
                let arg_is_safe_ident = !arg_expr.is_empty()
                    && arg_expr != "self_pid"
                    && arg_expr
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_');
                let compares_exact_arg_to_self = arg_is_safe_ident
                    && (compact.contains(&format!("{arg_expr}==self_pid"))
                        || compact.contains(&format!("{arg_expr}!=self_pid"))
                        || compact.contains(&format!("self_pid=={arg_expr}"))
                        || compact.contains(&format!("self_pid!={arg_expr}")));
                let checks_process_id = compact.contains("std::process::id()");
                if !compares_exact_arg_to_self || !checks_process_id {
                    violations.push(format!(
                        "{fg_rel}:{}: `AXUIElementCreateApplication({arg_expr})` inside `for_external_app` missing explicit `{arg_expr}` vs `self_pid` and `std::process::id()` body guard before call",
                        line_number_at(fg_no_str, abs_idx)
                    ));
                }
            }
            _ => {
                violations.push(format!(
                    "{fg_rel}:{}: `AXUIElementCreateApplication` may only be called inside `mod external_ax` -> `ExternalAxElement::for_external_app`",
                    line_number_at(fg_no_str, abs_idx)
                ));
            }
        }
    }
    if create_calls != 1 {
        violations.push(format!(
            "{fg_rel}: expected exactly 1 `AXUIElementCreateApplication` call inside `ExternalAxElement::for_external_app`, found {create_calls}"
        ));
    }

    check_mac_fg_copy_attr_calls(
        fg_rel,
        fg_no_str,
        mod_range,
        external_impl_range,
        violations,
    );
}

fn scan_macos_ax_poller_invariants(
    prod_files: &[(&str, &str)],
    fg_rel: &str,
    fg_raw: &str,
) -> Vec<String> {
    let mut violations = Vec::new();

    for &(rel, raw) in prod_files {
        let prod = if Path::new(rel)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("rs"))
        {
            mask_cfg_test_items(&sanitize_rust(raw, false))
        } else {
            sanitize_c(raw, false)
        };

        // Calling `AXUIElementCopyAttributeValue` on `AXUIElementCreateSystemWide()` from a
        // non-main thread (e.g. `AXFocusedApplication`) short-circuits in-process inside
        // HIServices when Unbezel itself is frontmost, synchronously invoking AppKit's
        // `-[NSWindow accessibilityFocusedUIElement]` -> `accesskit_macos::subclass::focus()`
        // on the worker thread. That races with the main thread's non-Sync `RefCell` and aborts
        // across `extern "C"` with `SIGABRT` ("RefCell already borrowed").
        for (idx, line) in prod.lines().enumerate() {
            if line.contains("AXUIElementCreateSystemWide") {
                violations.push(format!(
                    "{rel}:{}: forbids `AXUIElementCreateSystemWide` (short-circuits into local AppKit/AccessKit off main thread when self is frontmost; resolve frontmost PID without AX and use `AXUIElementCreateApplication(pid)` only for `pid != self_pid`)",
                    idx + 1
                ));
            }
        }
    }

    let fg_prod = mask_cfg_test_items(&sanitize_rust(fg_raw, false));
    let fg_no_str = mask_cfg_test_items(&sanitize_rust(fg_raw, true));
    check_mac_fg_callbacks(fg_rel, &fg_prod, &fg_no_str, &mut violations);
    check_mac_fg_external_ax_encapsulation(fg_rel, &fg_prod, &fg_no_str, &mut violations);
    violations
}

#[test]
fn macos_ax_background_pollers_forbid_system_wide_and_self_pid_queries() {
    let root = workspace_root();
    let mut files = Vec::new();
    collect_files_with_ext(&root.join("crates"), &["rs", "m", "mm"], &mut files);

    let mut owned_files = Vec::new();
    for path in files {
        let rel = rel_path_unix(&root, &path);
        if rel.contains("/tests/") || rel.contains("/benches/") {
            continue;
        }
        owned_files.push((rel, read_utf8(&path)));
    }
    let refs: Vec<(&str, &str)> = owned_files
        .iter()
        .map(|(rel, content)| (rel.as_str(), content.as_str()))
        .collect();

    let fg_rel = "crates/unbezel-platform/src/mac_foreground.rs";
    let fg_raw = read_utf8(&root.join(fg_rel));
    let violations = scan_macos_ax_poller_invariants(&refs, fg_rel, &fg_raw);

    assert!(
        violations.is_empty(),
        "macOS Accessibility background poller invariant violations:\n  - {}",
        violations.join("\n  - ")
    );
}

#[test]
fn macos_ax_poller_detector_catches_synthetic_violations() {
    let valid_fg = r#"
        // Comments mentioning AXUIElementCreateSystemWide() must be ignored.
        unsafe extern "C" fn on_change(_pid: i32) {
            let _ = std::panic::catch_unwind(|| {});
        }
        mod external_ax {
            unsafe extern "C" {
                fn AXUIElementCreateApplication(pid: i32) -> *const core::ffi::c_void;
                fn AXUIElementCopyAttributeValue(el: *const core::ffi::c_void, attr: *const core::ffi::c_void, out: *mut *const core::ffi::c_void) -> i32;
            }
            pub(super) struct ExternalAxElement(*const core::ffi::c_void);
            impl ExternalAxElement {
                pub(super) fn for_external_app(target_pid: i32, self_pid: i32) -> Option<Self> {
                    let actual = i32::try_from(std::process::id()).unwrap_or(-1);
                    if target_pid <= 0 || target_pid == self_pid || target_pid == actual {
                        return None;
                    }
                    Some(Self(unsafe { AXUIElementCreateApplication(target_pid) }))
                }
                fn copy_attr_raw_ptr(el: *const core::ffi::c_void) -> i32 {
                    let mut out = core::ptr::null();
                    unsafe { AXUIElementCopyAttributeValue(el, core::ptr::null(), &raw mut out) }
                }
            }
        }
    "#;
    assert!(
        scan_macos_ax_poller_invariants(
            &[("mac_foreground.rs", valid_fg)],
            "mac_foreground.rs",
            valid_fg,
        )
        .is_empty(),
        "valid synthetic sample must pass cleanly"
    );

    let assert_violation = |src: &str, needle: &str, label: &str| {
        let errs = scan_macos_ax_poller_invariants(
            &[("mac_foreground.rs", src)],
            "mac_foreground.rs",
            src,
        );
        assert!(
            errs.iter().any(|e| e.contains(needle)),
            "expected {label} violation, got: {errs:?}"
        );
    };

    // 1. System-wide AX call in production code must fail.
    let with_system_wide =
        format!("{valid_fg}\nfn bad() {{ unsafe {{ AXUIElementCreateSystemWide() }}; }}");
    assert_violation(
        &with_system_wide,
        "AXUIElementCreateSystemWide",
        "system-wide AX",
    );

    // 2. Removing `catch_unwind` from `extern "C" fn` callback must fail.
    let missing_catch = valid_fg.replace("let _ = std::panic::catch_unwind(|| {});", "");
    assert_violation(
        &missing_catch,
        "missing `catch_unwind`",
        "missing catch_unwind",
    );

    // 3. Removing `== self_pid` body check while keeping `self_pid: i32` parameter must fail.
    let missing_self_cmp = valid_fg.replace("|| target_pid == self_pid ", "");
    assert_violation(
        &missing_self_cmp,
        "body guard before call",
        "missing self_pid body check",
    );

    // 4. Passing `self_pid` directly to `AXUIElementCreateApplication(self_pid)` must fail.
    let wrong_arg = valid_fg.replace(
        "AXUIElementCreateApplication(target_pid)",
        "AXUIElementCreateApplication(self_pid)",
    );
    assert_violation(
        &wrong_arg,
        "body guard before call",
        "wrong-argument AXUIElementCreateApplication(self_pid)",
    );

    // 5. Exposing `copy_attr_raw_ptr` with `pub` visibility outside `mod external_ax` must fail.
    let pub_raw_helper =
        valid_fg.replace("fn copy_attr_raw_ptr(", "pub(super) fn copy_attr_raw_ptr(");
    assert_violation(
        &pub_raw_helper,
        "copy_attr_raw_ptr` must stay private",
        "public copy_attr_raw_ptr",
    );

    // 6. Direct `AXUIElementCopyAttributeValue` outside `mod external_ax` must fail.
    let bypass_copy = format!(
        "{valid_fg}\nfn leak(el: *const core::ffi::c_void) {{ let mut o = core::ptr::null(); unsafe {{ AXUIElementCopyAttributeValue(el, core::ptr::null(), &raw mut o); }} }}"
    );
    assert_violation(
        &bypass_copy,
        "must only be called inside `mod external_ax`",
        "AXUIElementCopyAttributeValue bypass",
    );
}

fn collect_impl_pasteboard_access_ranges(
    mac_no_str: &str,
    mod_range: (usize, usize),
) -> Vec<(usize, usize)> {
    let (m_open, m_close) = mod_range;
    let mut ranges = Vec::new();
    let mut pos = m_open;
    while pos < m_close
        && let Some(rel) = mac_no_str[pos..m_close].find("impl ")
    {
        let abs = pos + rel;
        pos = abs + 5;
        let Some(open_rel) = mac_no_str[abs..m_close].find('{') else {
            continue;
        };
        let header = &mac_no_str[abs..abs + open_rel];
        if !header.contains("PasteboardAccess") {
            continue;
        }
        let open = abs + open_rel;
        if let Some(close) = find_matching_brace(mac_no_str, open) {
            ranges.push((open, close));
            pos = close + 1;
        }
    }
    ranges
}

fn has_self_receiver(params: &str) -> bool {
    let first = params.split(',').next().unwrap_or("").trim();
    if first.is_empty() {
        return false;
    }
    let head = first.split(':').next().unwrap_or("").trim();
    head == "self" || head.ends_with(" self") || head.ends_with("&self")
}

fn collect_pasteboard_access_method_ranges(
    mac_no_str: &str,
    mod_range: (usize, usize),
) -> Vec<(usize, usize)> {
    let mut method_ranges = Vec::new();
    for (i_open, i_close) in collect_impl_pasteboard_access_ranges(mac_no_str, mod_range) {
        let mut pos = i_open + 1;
        let mut depth = 0usize;
        let bytes = mac_no_str.as_bytes();
        while pos < i_close {
            match bytes[pos] {
                b'{' => {
                    depth += 1;
                    pos += 1;
                }
                b'}' => {
                    depth = depth.saturating_sub(1);
                    pos += 1;
                }
                _ if depth == 0 && mac_no_str[pos..i_close].starts_with("fn ") => {
                    let prev_ok = pos == 0
                        || !bytes[pos - 1].is_ascii_alphanumeric() && bytes[pos - 1] != b'_';
                    if !prev_ok {
                        pos += 1;
                        continue;
                    }
                    let Some(paren_rel) = mac_no_str[pos..i_close].find('(') else {
                        pos += 3;
                        continue;
                    };
                    let paren_open = pos + paren_rel;
                    let mut p_depth = 0usize;
                    let mut paren_close = None;
                    for (idx, b) in bytes[paren_open..i_close].iter().enumerate() {
                        match *b {
                            b'(' => p_depth += 1,
                            b')' => {
                                p_depth = p_depth.saturating_sub(1);
                                if p_depth == 0 {
                                    paren_close = Some(paren_open + idx);
                                    break;
                                }
                            }
                            _ => {}
                        }
                    }
                    let Some(p_close) = paren_close else {
                        pos += 3;
                        continue;
                    };
                    let params = &mac_no_str[paren_open + 1..p_close];
                    let Some(body_rel) = mac_no_str[p_close..i_close].find('{') else {
                        pos = p_close + 1;
                        continue;
                    };
                    let body_open = p_close + body_rel;
                    let Some(body_close) = find_matching_brace(mac_no_str, body_open) else {
                        pos = body_open + 1;
                        continue;
                    };
                    if has_self_receiver(params) {
                        method_ranges.push((body_open, body_close));
                    }
                    pos = body_close + 1;
                }
                _ => pos += 1,
            }
        }
    }
    method_ranges
}

fn check_locked_pasteboard_op_calls(
    mac_rel: &str,
    mac_prod: &str,
    mac_no_str: &str,
    mod_range: (usize, usize),
    method_ranges: &[(usize, usize)],
    violations: &mut Vec<String>,
) {
    let (m_open, m_close) = mod_range;
    // Every native pasteboard operation FFI call inside `mod locked_pasteboard` must happen inside
    // a guard-bearing `&self` / `&mut self` method on `impl PasteboardAccess` (never in an
    // associated function without `self` or an arbitrary unlocked helper).
    for op_call in [
        "unbezel_mac_pb_change_count(",
        "unbezel_mac_pb_read_meta(",
        "unbezel_mac_pb_read_bytes(",
        "unbezel_mac_pb_write_bytes(",
        "unbezel_mac_pb_write_sensitive_text(",
        "unbezel_mac_pb_read_files(",
        "unbezel_mac_pb_install_file_promises(",
        "unbezel_mac_pb_drag_snapshot(",
        "unbezel_mac_pb_read_drag_files(",
        "unbezel_mac_pb_read_drag_if_changed(",
    ] {
        let mut pos = m_open;
        while pos < m_close
            && let Some(rel) = mac_no_str[pos..m_close].find(op_call)
        {
            let abs = pos + rel;
            pos = abs + op_call.len();
            if is_fn_declaration_at(mac_no_str, abs) {
                continue;
            }
            let inside_guard_method = method_ranges.iter().any(|&(s, e)| abs > s && abs < e);
            if !inside_guard_method {
                violations.push(format!(
                    "{mac_rel}:{}: `{op_call}` inside `mod locked_pasteboard` must only be invoked in a `&self` method on `impl PasteboardAccess`",
                    line_number_at(mac_no_str, abs)
                ));
            }
        }
    }

    // `unbezel_mac_pb_drag_refresh_async(` is the sole lock-free async dispatch exception: it must
    // only be invoked inside private `fn trigger_drag_refresh_async(` guarded by `DRAG_REFRESH_INFLIGHT`.
    let async_helper_range = mac_no_str[m_open..m_close]
        .find("fn trigger_drag_refresh_async(")
        .and_then(|rel| {
            let abs = m_open + rel;
            let line_start = mac_no_str[..abs].rfind('\n').map_or(0, |n| n + 1);
            if mac_no_str[line_start..abs].trim().contains("pub") {
                violations.push(format!(
                    "{mac_rel}:{}: `fn trigger_drag_refresh_async(` must stay private inside `mod locked_pasteboard`",
                    line_number_at(mac_no_str, abs)
                ));
            }
            let open = abs + mac_no_str[abs..m_close].find('{')?;
            let close = find_matching_brace(mac_no_str, open)?;
            let body = &mac_prod[open..=close];
            if !body.contains("DRAG_REFRESH_INFLIGHT") || !body.contains("on_drag_refresh_done") {
                violations.push(format!(
                    "{mac_rel}:{}: `trigger_drag_refresh_async` must coalesce via `DRAG_REFRESH_INFLIGHT` and `on_drag_refresh_done`",
                    line_number_at(mac_no_str, abs)
                ));
            }
            Some((open, close))
        });
    let mut pos = m_open;
    while pos < m_close
        && let Some(rel) = mac_no_str[pos..m_close].find("unbezel_mac_pb_drag_refresh_async(")
    {
        let abs = pos + rel;
        pos = abs + "unbezel_mac_pb_drag_refresh_async(".len();
        if is_fn_declaration_at(mac_no_str, abs) {
            continue;
        }
        let inside_helper = async_helper_range.is_some_and(|(s, e)| abs > s && abs < e);
        if !inside_helper {
            violations.push(format!(
                "{mac_rel}:{}: `unbezel_mac_pb_drag_refresh_async(` may only be invoked inside private `fn trigger_drag_refresh_async(`",
                line_number_at(mac_no_str, abs)
            ));
        }
    }
}

fn check_locked_pasteboard_constructors_and_exports(
    mac_rel: &str,
    mac_prod: &str,
    mac_no_str: &str,
    mod_range: (usize, usize),
    acquire_range: Option<(usize, usize)>,
    violations: &mut Vec<String>,
) {
    let (m_open, m_close) = mod_range;
    let method_ranges = collect_pasteboard_access_method_ranges(mac_no_str, mod_range);
    check_locked_pasteboard_op_calls(
        mac_rel,
        mac_prod,
        mac_no_str,
        mod_range,
        &method_ranges,
        violations,
    );
    let mut ctor_literals = 0usize;
    for needle in ["Self {", "PasteboardAccess {"] {
        let mut pos = m_open;
        while pos < m_close
            && let Some(rel) = mac_no_str[pos..m_close].find(needle)
        {
            let abs = pos + rel;
            pos = abs + needle.len();
            if mac_no_str[..abs].trim_end().ends_with("->") {
                continue;
            }
            let Some(close) = find_matching_brace(mac_no_str, abs + needle.len() - 1) else {
                continue;
            };
            let lit = &mac_no_str[abs..=close];
            if !lit.contains("_pool:") || !lit.contains("_lock:") {
                continue;
            }
            ctor_literals += 1;
            let inside_acquire =
                acquire_range.is_some_and(|(a_open, a_close)| abs > a_open && abs < a_close);
            if !inside_acquire {
                violations.push(format!(
                    "{mac_rel}:{}: `PasteboardAccess` may only be constructed inside `fn acquire_locked(`",
                    line_number_at(mac_no_str, abs)
                ));
            }
        }
    }
    if ctor_literals != 1 {
        violations.push(format!(
            "{mac_rel}: expected exactly 1 `PasteboardAccess` constructor literal inside `fn acquire_locked(`, found {ctor_literals}"
        ));
    }

    let mut fn_pos = m_open;
    while fn_pos < m_close
        && let Some(rel) = mac_no_str[fn_pos..m_close].find("fn ")
    {
        let abs = fn_pos + rel;
        fn_pos = abs + 3;
        let line_start = mac_no_str[..abs].rfind('\n').map_or(0, |n| n + 1);
        let prefix = mac_no_str[line_start..abs].trim();
        if !prefix.starts_with("pub") {
            continue;
        }
        let Some(brace_rel) = mac_no_str[abs..m_close].find('{') else {
            continue;
        };
        let sig = &mac_no_str[abs..abs + brace_rel];
        let Some(paren_open) = sig.find('(') else {
            continue;
        };
        let mut depth = 0usize;
        let mut paren_close = None;
        for (idx, b) in sig.as_bytes()[paren_open..].iter().enumerate() {
            match *b {
                b'(' => depth += 1,
                b')' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        paren_close = Some(paren_open + idx);
                        break;
                    }
                }
                _ => {}
            }
        }
        if let Some(after_params) = paren_close.map(|c| &sig[c + 1..])
            && let Some(ret_idx) = after_params.find("->")
        {
            let ret_ty = &after_params[ret_idx + 2..];
            if ret_ty.contains("ObjcId")
                || ret_ty.contains("*mut c_void")
                || ret_ty.contains("*const c_void")
            {
                violations.push(format!(
                    "{mac_rel}:{}: `pub` function inside `mod locked_pasteboard` must not expose raw `ObjcId` / pointer (`{}`)",
                    line_number_at(mac_no_str, abs),
                    sig.trim()
                ));
            }
        }
    }
}

fn check_locked_pasteboard_module(
    mac_rel: &str,
    mac_prod: &str,
    mac_no_str: &str,
    mod_range: (usize, usize),
    violations: &mut Vec<String>,
) {
    let (m_open, m_close) = mod_range;
    let mod_body = &mac_prod[m_open..=m_close];
    let compact_mod: String = mod_body.chars().filter(|c| !c.is_whitespace()).collect();
    for lock_name in ["GENERAL_PASTEBOARD_LOCK", "DRAG_PASTEBOARD_LOCK"] {
        let plain = format!("static{lock_name}:Mutex<()>=Mutex::new(())");
        let full = format!("static{lock_name}:std::sync::Mutex<()>=std::sync::Mutex::new(())");
        if !compact_mod.contains(&plain) && !compact_mod.contains(&full) {
            violations.push(format!(
                "{mac_rel}: `mod locked_pasteboard` missing process-global `static {lock_name}: Mutex<()>`"
            ));
        }
    }

    // `struct PasteboardAccess` must declare `_pool: AutoreleasePool` BEFORE `_lock: ...MutexGuard`
    // so Rust's declaration-order field drop drains autoreleased AppKit objects BEFORE unlocking.
    let struct_range = mod_body.find("struct PasteboardAccess").and_then(|pos| {
        let abs = m_open + pos;
        let open = abs + mac_no_str[abs..].find('{')?;
        let close = find_matching_brace(mac_no_str, open)?;
        Some((open, close))
    });
    match struct_range {
        Some((s_open, s_close)) => {
            let s_body = &mac_prod[s_open..=s_close];
            let pool_pos = s_body.find("AutoreleasePool");
            let lock_pos = s_body.find("MutexGuard");
            match (pool_pos, lock_pos) {
                (Some(p), Some(l)) if p < l => {}
                _ => violations.push(format!(
                    "{mac_rel}: `struct PasteboardAccess` must declare its `AutoreleasePool` field before `MutexGuard` so the pool drains while the pasteboard lock is held"
                )),
            }
            for line in s_body.lines() {
                let trimmed = line.trim();
                if trimmed.contains("pb:") && trimmed.starts_with("pub") {
                    violations.push(format!(
                        "{mac_rel}: `PasteboardAccess::pb` must remain private inside `mod locked_pasteboard`"
                    ));
                }
            }
        }
        None => violations.push(format!(
            "{mac_rel}: missing `struct PasteboardAccess` RAII guard inside `mod locked_pasteboard`"
        )),
    }

    // `acquire_locked` must acquire the domain lock BEFORE pushing `AutoreleasePool::push()`,
    // and both MUST precede constructing `Self { ... }`.
    let acquire_range = mod_body.find("fn acquire_locked").and_then(|pos| {
        let abs = m_open + pos;
        let open = abs + mac_no_str[abs..].find('{')?;
        let close = find_matching_brace(mac_no_str, open)?;
        Some((open, close))
    });
    match acquire_range {
        Some((a_open, a_close)) => {
            let a_body = &mac_prod[a_open..=a_close];
            let lock_call_pos = a_body.find(".lock()");
            let pool_pos = a_body.find("AutoreleasePool::push()");
            let ctor_pos = a_body
                .find("Self {")
                .or_else(|| a_body.find("PasteboardAccess {"));
            match (lock_call_pos, pool_pos, ctor_pos) {
                (Some(l), Some(p), Some(c)) if l < p && p < c => {}
                _ => violations.push(format!(
                    "{mac_rel}: `acquire_locked` must execute `.lock()` before `AutoreleasePool::push()` before constructing `PasteboardAccess`"
                )),
            }
        }
        None => violations.push(format!(
            "{mac_rel}: missing `fn acquire_locked(` inside `mod locked_pasteboard`"
        )),
    }

    check_locked_pasteboard_constructors_and_exports(
        mac_rel,
        mac_prod,
        mac_no_str,
        mod_range,
        acquire_range,
        violations,
    );
}

fn check_mac_pasteboard_encapsulation(
    mac_rel: &str,
    mac_prod: &str,
    mac_no_str: &str,
    violations: &mut Vec<String>,
) {
    let mod_range = mac_no_str.find("mod locked_pasteboard").and_then(|pos| {
        let line_start = mac_no_str[..pos].rfind('\n').map_or(0, |n| n + 1);
        let prefix = mac_no_str[line_start..pos].trim();
        if prefix.contains("pub") {
            violations.push(format!(
                "{mac_rel}:{}: `mod locked_pasteboard` must stay private (found `{prefix}`)",
                line_number_at(mac_no_str, pos)
            ));
        }
        let open = pos + mac_no_str[pos..].find('{')?;
        let close = find_matching_brace(mac_no_str, open)?;
        Some((open, close))
    });
    if let Some(range) = mod_range {
        check_locked_pasteboard_module(mac_rel, mac_prod, mac_no_str, range, violations);
    } else {
        violations.push(format!(
            "{mac_rel}: missing private `mod locked_pasteboard` encapsulating macOS NSPasteboard access"
        ));
    }

    // `MacClipboardBackend` must not keep an instance-local `pasteboard_lock` field.
    if let Some(pos) = mac_no_str.find("struct MacClipboardBackend")
        && let Some(open_rel) = mac_no_str[pos..].find('{')
        && let Some(close) = find_matching_brace(mac_no_str, pos + open_rel)
    {
        let body = &mac_no_str[pos + open_rel..=close];
        if body.contains("pasteboard_lock") {
            violations.push(format!(
                "{mac_rel}: `MacClipboardBackend` must serialize via process-global locks in `mod locked_pasteboard`, not an instance-local `pasteboard_lock` field"
            ));
        }
    }

    // No raw `NSPasteboard` ObjC runtime calls may exist in Rust production code (all pasteboard
    // Objective-C access must go through `mac_pasteboard.m` with `@try/@catch` and main-thread executor).
    for forbidden in [
        "c\"NSPasteboard\"",
        "NSPasteboard\\0",
        "generalPasteboard",
        "sel_general_pasteboard",
        "NSPasteboardTypePNG",
        "NSPasteboardTypeString",
        "NSPasteboardTypeFileURL",
        "NSPasteboardNameDrag",
        "pasteboardWithName:",
        "unbezel_clip_read(",
        "unbezel_clip_write(",
    ] {
        if let Some(idx) = mac_prod.find(forbidden) {
            violations.push(format!(
                "{mac_rel}:{}: raw pasteboard symbol `{forbidden}` is forbidden in Rust (route via `mac_pasteboard.m` + `mod locked_pasteboard`)",
                line_number_at(mac_prod, idx)
            ));
        }
    }

    // All `unbezel_mac_pb_*` FFI symbols in `mac.rs` must stay strictly inside `mod locked_pasteboard`.
    let mut search = 0usize;
    while let Some(rel_idx) = mac_prod[search..].find("unbezel_mac_pb_") {
        let abs_idx = search + rel_idx;
        search = abs_idx + "unbezel_mac_pb_".len();
        let inside_mod =
            mod_range.is_some_and(|(m_open, m_close)| abs_idx > m_open && abs_idx < m_close);
        if !inside_mod {
            violations.push(format!(
                "{mac_rel}:{}: `unbezel_mac_pb_*` FFI symbol must be encapsulated inside private `mod locked_pasteboard`",
                line_number_at(mac_prod, abs_idx)
            ));
        }
    }

    // Every macOS pasteboard entrypoint must route through `locked_pasteboard` / `PasteboardAccess`.
    for fn_sig in [
        "pub fn drag_pasteboard_token(",
        "pub fn invalidate_drag_pasteboard_baseline(",
        "pub fn refresh_drag_pasteboard_token(",
        "pub fn read_drag_if_changed(",
        "pub fn drag_pasteboard_has_files(",
        "pub(crate) fn read_drag(",
        "fn file_clipboard_sequence(",
        "fn read_local_files(",
        "fn install_file_clipboard(",
        "fn install_tracked_file_clipboard(",
        "fn read_local_meta(",
        "fn read_local_bytes(",
        "fn write_local_bytes(",
        "fn write_local_text(",
    ] {
        let Some(pos) = mac_prod.find(fn_sig) else {
            violations.push(format!(
                "{mac_rel}: expected pasteboard entrypoint `{fn_sig}` not found"
            ));
            continue;
        };
        let Some(brace_rel) = mac_no_str[pos..].find('{') else {
            continue;
        };
        let brace_abs = pos + brace_rel;
        if let Some(close) = find_matching_brace(mac_no_str, brace_abs) {
            let body = &mac_prod[brace_abs..=close];
            if !body.contains("locked_pasteboard::") && !body.contains("self.acquire_pasteboard(") {
                violations.push(format!(
                    "{mac_rel}:{}: `{fn_sig}` must route through `locked_pasteboard` / `PasteboardAccess`",
                    line_number_at(mac_prod, pos)
                ));
            }
        }
    }
}

fn check_mac_pasteboard_objc_bridge(
    rel: &str,
    raw: &str,
    clean: &str,
    violations: &mut Vec<String>,
) {
    // Inside `mac_pasteboard.m`, `generalPasteboard` and `pasteboardWithName:` must only
    // appear inside `resolve_target_pasteboard(...)`.
    let resolve_range = clean.find("resolve_target_pasteboard(").and_then(|pos| {
        let open = pos + clean[pos..].find('{')?;
        let close = find_matching_brace(clean, open)?;
        Some((open, close))
    });
    if resolve_range.is_none() {
        violations.push(format!(
            "{rel}: missing `resolve_target_pasteboard` helper encapsulating NSPasteboard lookups"
        ));
    }
    for needle in [
        "generalPasteboard",
        "pasteboardWithName:",
        "NSPasteboardNameDrag",
    ] {
        let mut search = 0usize;
        while let Some(rel_idx) = clean[search..].find(needle) {
            let abs_idx = search + rel_idx;
            search = abs_idx + needle.len();
            let inside = resolve_range.is_some_and(|(s, e)| abs_idx > s && abs_idx < e);
            if !inside {
                violations.push(format!(
                    "{rel}:{}: `{needle}` must only appear inside `resolve_target_pasteboard`",
                    line_number_at(clean, abs_idx)
                ));
            }
        }
    }
    if !clean.contains("run_on_pb_executor(") || !clean.contains("unbezel_mac_pb_in_provider(") {
        violations.push(format!(
            "{rel}: missing `run_on_pb_executor` / `unbezel_mac_pb_in_provider` executor & re-entrancy guard"
        ));
    }
    // `unbezel_mac_pb_drag_refresh_async` is invoked without a Rust mutex guard, so its
    // pasteboard lookup MUST execute asynchronously on `dispatch_get_main_queue()`.
    if let Some(pos) = clean.find("unbezel_mac_pb_drag_refresh_async(")
        && let Some(open_rel) = clean[pos..].find('{')
        && let Some(close) = find_matching_brace(clean, pos + open_rel)
    {
        let body = &clean[pos + open_rel..=close];
        let compact_body: String = body.chars().filter(|c| !c.is_whitespace()).collect();
        let dispatch_pos = compact_body.find("dispatch_async(dispatch_get_main_queue()");
        let lookup_pos = compact_body.find("resolve_target_pasteboard(");
        match (dispatch_pos, lookup_pos) {
            (Some(d), Some(l)) if d < l => {}
            _ => violations.push(format!(
                "{rel}:{}: `unbezel_mac_pb_drag_refresh_async` must perform `resolve_target_pasteboard(` inside `dispatch_async(dispatch_get_main_queue(), ...)`",
                line_number_at(clean, pos)
            )),
        }
    } else {
        violations.push(format!(
            "{rel}: missing `unbezel_mac_pb_drag_refresh_async` implementation"
        ));
    }
    // No exported `unbezel_mac_pb_*` function may call `init_pb_state_once()` before `@try`.
    let clean_no_str = sanitize_c(raw, true);
    for f in extract_objc_exported_unbezel_fns(clean, &clean_no_str) {
        if let Some(init_pos) = f.body.find("init_pb_state_once(") {
            let try_pos = f.body.find("@try");
            if try_pos.is_none_or(|t| init_pos < t) {
                violations.push(format!(
                    "{rel}:{}: `{}` calls `init_pb_state_once()` outside `@try/@catch` boundary",
                    f.start_line, f.name
                ));
            }
        }
    }
}

fn check_objc_pasteboard_allowlist(prod_files: &[(&str, &str)], violations: &mut Vec<String>) {
    const PB_BRIDGE: &str = "crates/unbezel-platform/src/mac_pasteboard.m";
    const PROMISE_BRIDGE: &str = "crates/unbezel-platform/src/mac_file_promise.m";

    for &(rel, raw) in prod_files {
        let ext = Path::new(rel)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("");
        if !ext.eq_ignore_ascii_case("m") && !ext.eq_ignore_ascii_case("mm") {
            continue;
        }
        let clean = sanitize_c(raw, false);
        if rel == PB_BRIDGE {
            check_mac_pasteboard_objc_bridge(rel, raw, &clean, violations);
            continue;
        }

        if rel == PROMISE_BRIDGE {
            for forbidden in [
                "generalPasteboard",
                "NSPasteboardNameDrag",
                "pasteboardWithName:",
            ] {
                if let Some(idx) = clean.find(forbidden) {
                    violations.push(format!(
                        "{rel}:{}: `{forbidden}` must not be queried directly in `{PROMISE_BRIDGE}` (receive `NSPasteboard *` from `{PB_BRIDGE}`)",
                        line_number_at(&clean, idx)
                    ));
                }
            }
            continue;
        }

        for forbidden in [
            "NSPasteboard",
            "generalPasteboard",
            "NSPasteboardNameDrag",
            "pasteboardWithName:",
        ] {
            if let Some(idx) = clean.find(forbidden) {
                violations.push(format!(
                    "{rel}:{}: Objective-C file outside pasteboard allowlist (`{PB_BRIDGE}`) must not access `{forbidden}`",
                    line_number_at(&clean, idx)
                ));
            }
        }
    }
}

fn scan_macos_pasteboard_invariants(
    prod_files: &[(&str, &str)],
    mac_rel: &str,
    mac_raw: &str,
) -> Vec<String> {
    let mut violations = Vec::new();

    for &(rel, raw) in prod_files {
        if rel == mac_rel
            || !Path::new(rel)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("rs"))
        {
            continue;
        }
        let prod = mask_cfg_test_items(&sanitize_rust(raw, false));
        for needle in [
            "NSPasteboard",
            "pasteboardWithName:",
            "generalPasteboard",
            "NSPasteboardNameDrag",
            "unbezel_clip_read",
            "unbezel_clip_write",
            "unbezel_mac_pb_",
        ] {
            for (idx, line) in prod.lines().enumerate() {
                if line.contains(needle) {
                    violations.push(format!(
                        "{rel}:{}: direct macOS NSPasteboard symbol `{needle}` outside `{mac_rel}` `mod locked_pasteboard`",
                        idx + 1
                    ));
                }
            }
        }
    }

    check_objc_pasteboard_allowlist(prod_files, &mut violations);

    let mac_prod = mask_cfg_test_items(&sanitize_rust(mac_raw, false));
    let mac_no_str = mask_cfg_test_items(&sanitize_rust(mac_raw, true));
    check_mac_pasteboard_encapsulation(mac_rel, &mac_prod, &mac_no_str, &mut violations);
    violations
}

#[test]
fn macos_pasteboard_access_is_globally_serialized_and_pool_guarded() {
    let root = workspace_root();
    let mut files = Vec::new();
    collect_files_with_ext(&root.join("crates"), &["rs", "m", "mm"], &mut files);

    let mut owned_files = Vec::new();
    for path in files {
        let rel = rel_path_unix(&root, &path);
        if rel.contains("/tests/") || rel.contains("/benches/") {
            continue;
        }
        owned_files.push((rel, read_utf8(&path)));
    }
    let refs: Vec<(&str, &str)> = owned_files
        .iter()
        .map(|(rel, content)| (rel.as_str(), content.as_str()))
        .collect();

    let mac_rel = "crates/unbezel-platform/src/mac.rs";
    let mac_raw = read_utf8(&root.join(mac_rel));
    let violations = scan_macos_pasteboard_invariants(&refs, mac_rel, &mac_raw);

    assert!(
        violations.is_empty(),
        "macOS NSPasteboard serialization invariant violations:\n  - {}",
        violations.join("\n  - ")
    );
}

const VALID_SYNTHETIC_MAC_PASTEBOARD: &str = r#"
    mod locked_pasteboard {
        static GENERAL_PASTEBOARD_LOCK: Mutex<()> = Mutex::new(());
        static DRAG_PASTEBOARD_LOCK: Mutex<()> = Mutex::new(());
        unsafe extern "C" {
            fn unbezel_mac_pb_read_files(pb: *mut c_void) -> i32;
        }
        pub(super) struct PasteboardAccess<'a> {
            pb: *mut c_void,
            _pool: AutoreleasePool,
            _lock: std::sync::MutexGuard<'a, ()>,
        }
        impl PasteboardAccess<'static> {
            fn acquire_locked() -> Result<Self, ()> {
                let lock = GENERAL_PASTEBOARD_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                let pool = AutoreleasePool::push();
                Ok(Self { pb: core::ptr::null_mut(), _pool: pool, _lock: lock })
            }
        }
        impl PasteboardAccess<'_> {
            pub(super) fn read_files(&self) -> i32 {
                unsafe { unbezel_mac_pb_read_files(self.pb) }
            }
        }
    }
    struct MacClipboardBackend {
        seq: AtomicU64,
    }
    pub fn drag_pasteboard_token() -> Option<u64> { locked_pasteboard::drag_token_nonblocking() }
    pub fn invalidate_drag_pasteboard_baseline() { locked_pasteboard::invalidate_drag_baseline(); }
    pub fn refresh_drag_pasteboard_token() -> Option<u64> { let _ = locked_pasteboard::PasteboardAccess::drag()?; None }
    pub fn read_drag_if_changed(baseline: u64) -> Option<(u64, Vec<()>)> { let _ = locked_pasteboard::PasteboardAccess::drag()?; let _ = baseline; None }
    pub fn drag_pasteboard_has_files() -> bool { locked_pasteboard::drag_has_files_nonblocking() }
    pub(crate) fn read_drag() -> Vec<()> { let _ = locked_pasteboard::PasteboardAccess::drag(); Vec::new() }
    impl MacClipboardBackend {
        fn file_clipboard_sequence(&self) -> Option<u64> { let _ = self.acquire_pasteboard(); None }
        fn read_local_files(&self) -> Result<(), ()> { let _ = self.acquire_pasteboard(); Ok(()) }
        fn install_file_clipboard(&self) -> Result<(), ()> { let _ = self.acquire_pasteboard(); Ok(()) }
        fn install_tracked_file_clipboard(&self) -> Result<(), ()> { let _ = self.acquire_pasteboard(); Ok(()) }
        fn read_local_meta(&self) -> Result<(), ()> { let _ = self.acquire_pasteboard(); Ok(()) }
        fn read_local_bytes(&self) -> Result<(), ()> { let _ = self.acquire_pasteboard(); Ok(()) }
        fn write_local_bytes(&self) -> Result<(), ()> { let _ = self.acquire_pasteboard(); Ok(()) }
        fn write_local_text(&self) -> Result<(), ()> { let _ = self.acquire_pasteboard(); Ok(()) }
    }
"#;

#[test]
fn macos_pasteboard_detector_catches_synthetic_violations() {
    let valid_mac = VALID_SYNTHETIC_MAC_PASTEBOARD;
    let valid_errs =
        scan_macos_pasteboard_invariants(&[("mac.rs", valid_mac)], "mac.rs", valid_mac);
    assert!(
        valid_errs.is_empty(),
        "valid synthetic pasteboard module must pass cleanly, got: {valid_errs:?}"
    );

    let assert_violation = |src: &str, needle: &str, label: &str| {
        let errs = scan_macos_pasteboard_invariants(&[("mac.rs", src)], "mac.rs", src);
        assert!(
            errs.iter().any(|e| e.contains(needle)),
            "expected {label} violation, got: {errs:?}"
        );
    };

    // 1. Raw `unbezel_clip_read(` or `generalPasteboard` anywhere in Rust must fail.
    assert_violation(
        &format!("{valid_mac}\nfn bad() {{ unsafe {{ unbezel_clip_read(pb); }} }}"),
        "raw pasteboard symbol `unbezel_clip_read(` is forbidden in Rust",
        "raw unbezel_clip_read in Rust",
    );

    // 2. Unlocked `unbezel_mac_pb_read_files(` inside `mod locked_pasteboard` outside `&self`
    //    methods on `impl PasteboardAccess` must fail (including associated functions without `self`).
    assert_violation(
        &valid_mac.replace(
            "        impl PasteboardAccess<'_> {",
            "        fn sneaky() { unsafe { unbezel_mac_pb_read_files(core::ptr::null_mut()); } }\n        impl PasteboardAccess<'_> {",
        ),
        "must only be invoked in a `&self` method on `impl PasteboardAccess`",
        "unlocked FFI call inside locked_pasteboard",
    );
    assert_violation(
        &valid_mac.replace(
            "            pub(super) fn read_files(&self) -> i32 {",
            "            pub(super) fn assoc_bypass() -> i32 { unsafe { unbezel_mac_pb_read_files(core::ptr::null_mut()) } }\n            pub(super) fn read_files(&self) -> i32 {",
        ),
        "must only be invoked in a `&self` method on `impl PasteboardAccess`",
        "associated function without self receiver inside impl PasteboardAccess",
    );
    assert_violation(
        &valid_mac.replace(
            "        impl PasteboardAccess<'_> {",
            "        fn rogue_refresh() { unsafe { unbezel_mac_pb_drag_refresh_async(0, on_drag_refresh_done); } }\n        impl PasteboardAccess<'_> {",
        ),
        "`unbezel_mac_pb_drag_refresh_async(` may only be invoked inside private `fn trigger_drag_refresh_async(`",
        "unbezel_mac_pb_drag_refresh_async outside trigger_drag_refresh_async",
    );

    // 3. Dropping `PasteboardAccess` acquisition from `read_local_files` must fail.
    assert_violation(
        &valid_mac.replace(
            "fn read_local_files(&self) -> Result<(), ()> { let _ = self.acquire_pasteboard(); Ok(()) }",
            "fn read_local_files(&self) -> Result<(), ()> { Ok(()) }",
        ),
        "fn read_local_files(` must route through `locked_pasteboard`",
        "unlocked read_local_files",
    );

    // 4. Reversing `_lock` before `_pool` in `struct PasteboardAccess` (wrong drop order) must fail.
    assert_violation(
        &valid_mac.replace(
            "_pool: AutoreleasePool,\n            _lock: std::sync::MutexGuard<'a, ()>,",
            "_lock: std::sync::MutexGuard<'a, ()>,\n            _pool: AutoreleasePool,",
        ),
        "declare its `AutoreleasePool` field before `MutexGuard`",
        "reversed drop order",
    );

    // 5. Pushing `AutoreleasePool` before calling `.lock()` must fail.
    assert_violation(
        &valid_mac.replace(
            "let lock = GENERAL_PASTEBOARD_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);\n                let pool = AutoreleasePool::push();",
            "let pool = AutoreleasePool::push();\n                let lock = GENERAL_PASTEBOARD_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);",
        ),
        "must execute `.lock()` before `AutoreleasePool::push()`",
        "pool pushed before lock",
    );

    // 6. Re-introducing an instance-local `pasteboard_lock` on `MacClipboardBackend` must fail.
    assert_violation(
        &valid_mac.replace(
            "struct MacClipboardBackend {\n        seq: AtomicU64,\n    }",
            "struct MacClipboardBackend {\n        seq: AtomicU64,\n        pasteboard_lock: Mutex<()>,\n    }",
        ),
        "not an instance-local `pasteboard_lock` field",
        "instance-local pasteboard_lock",
    );

    // 7. Making `mod locked_pasteboard` public or leaking raw pointers must fail.
    assert_violation(
        &valid_mac.replace("mod locked_pasteboard", "pub mod locked_pasteboard"),
        "must stay private",
        "public locked_pasteboard",
    );
    assert_violation(
        &valid_mac.replace(
            "pub(super) fn read_files(&self) -> i32 {",
            "pub(super) fn raw_handle(&self) -> *mut c_void { self.pb }\n            pub(super) fn read_files(&self) -> i32 {",
        ),
        "must not expose raw `ObjcId`",
        "public raw pointer accessor",
    );

    // 8. Constructing `PasteboardAccess` outside `acquire_locked` must fail.
    assert_violation(
        &valid_mac.replace(
            "        impl PasteboardAccess<'_> {",
            "        fn unlocked() -> PasteboardAccess<'static> { PasteboardAccess { pb: core::ptr::null_mut(), _pool: AutoreleasePool::push(), _lock: GENERAL_PASTEBOARD_LOCK.lock().unwrap() } }\n        impl PasteboardAccess<'_> {",
        ),
        "may only be constructed inside `fn acquire_locked(`",
        "second PasteboardAccess constructor",
    );
}

#[test]
fn macos_pasteboard_detector_catches_cross_file_and_objc_violations() {
    let valid_mac = VALID_SYNTHETIC_MAC_PASTEBOARD;
    // Cross-file `.rs` (including `NSPasteboard` and `pasteboardWithName:`) and rogue `.m`
    // pasteboard accesses (including non-main-queue async drag refresh) must fail.
    let cross_errs = scan_macos_pasteboard_invariants(
        &[
            ("mac.rs", valid_mac),
            ("other.rs", "fn foo() { let _ = \"generalPasteboard\"; }"),
            (
                "other_class.rs",
                "fn cls() { let _ = objc_getClass(c\"NSPasteboard\".as_ptr()); }",
            ),
            (
                "other_sel.rs",
                "fn sel() { let _ = \"pasteboardWithName:\"; }",
            ),
            (
                "crates/unbezel-platform/src/rogue.m",
                "void f() { [NSPasteboard generalPasteboard]; }",
            ),
            (
                "crates/unbezel-platform/src/mac_pasteboard.m",
                "static id resolve_target_pasteboard(void *t, bool d) { return [NSPasteboard generalPasteboard]; }\nstatic void run_on_pb_executor(void) { unbezel_mac_pb_in_provider(); }\nvoid unbezel_mac_pb_drag_refresh_async(uint64_t g, void *cb) { @autoreleasepool { @try { resolve_target_pasteboard(NULL, true); } @catch (id e) {} } }",
            ),
        ],
        "mac.rs",
        valid_mac,
    );
    assert!(
        cross_errs
            .iter()
            .any(|e| e.contains("other.rs") && e.contains("generalPasteboard")),
        "expected cross-file Rust generalPasteboard violation, got: {cross_errs:?}"
    );
    assert!(
        cross_errs
            .iter()
            .any(|e| e.contains("other_class.rs") && e.contains("NSPasteboard")),
        "expected cross-file Rust NSPasteboard violation, got: {cross_errs:?}"
    );
    assert!(
        cross_errs
            .iter()
            .any(|e| e.contains("other_sel.rs") && e.contains("pasteboardWithName:")),
        "expected cross-file Rust pasteboardWithName: violation, got: {cross_errs:?}"
    );
    assert!(
        cross_errs
            .iter()
            .any(|e| e.contains("rogue.m") && e.contains("NSPasteboard")),
        "expected rogue Objective-C NSPasteboard violation, got: {cross_errs:?}"
    );
    assert!(
        cross_errs.iter().any(|e| {
            e.contains("mac_pasteboard.m") && e.contains("unbezel_mac_pb_drag_refresh_async")
        }),
        "expected mac_pasteboard.m synchronous drag_refresh_async violation, got: {cross_errs:?}"
    );
}

#[test]
fn mask_cfg_test_items_preserves_production_fields_after_comparisons_and_generics() {
    let sample = r"
        struct Demo {
            #[cfg(test)]
            flag_cmp: bool,
            prod_after_simple: usize,
            #[cfg(test)]
            map: HashMap<String, usize>,
            prod_after_generic: usize,
        }
        fn make() -> Demo {
            Demo {
                #[cfg(test)]
                flag_cmp: 1 < 2,
                prod_after_simple: 10,
                #[cfg(test)]
                flag_cmp2: 1 < 2 && 3 > 1,
                prod_after_generic: 20,
            }
        }
    ";
    let masked = mask_cfg_test_items(&sanitize_rust(sample, false));
    assert!(masked.contains("prod_after_simple: usize"));
    assert!(masked.contains("prod_after_generic: usize"));
    assert!(masked.contains("prod_after_simple: 10"));
    assert!(masked.contains("prod_after_generic: 20"));
    assert!(!masked.contains("flag_cmp"));
}

// ============================================================================
// 4c. Workspace `reqwest` TLS Configuration Consistency
// ============================================================================

fn scan_reqwest_manifest(rel_path: &str, toml_content: &str) -> Vec<String> {
    let stripped = strip_hash_comments(toml_content);
    let mut violations = Vec::new();

    for (idx, line) in stripped.lines().enumerate() {
        let trimmed = line.trim();
        let dep_name = trimmed.split(['=', '.']).next().unwrap_or("").trim();

        if matches!(dep_name, "native-tls" | "openssl" | "openssl-sys") {
            violations.push(format!(
                "{rel_path}:{}: forbids `{dep_name}` dependency (workspace standardizes on `rustls` + `ring`)",
                idx + 1
            ));
        }

        if dep_name == "reqwest" {
            for bad in ["native-tls", "default-tls"] {
                if trimmed.contains(bad) {
                    violations.push(format!(
                        "{rel_path}:{}: `reqwest` must not enable `{bad}` (use `rustls-tls`)",
                        idx + 1
                    ));
                }
            }
            if !trimmed.contains(".workspace") && !trimmed.contains("workspace = true") {
                if !trimmed.contains("default-features = false") {
                    violations.push(format!(
                        "{rel_path}:{}: direct `reqwest` dependency must set `default-features = false`",
                        idx + 1
                    ));
                }
                if !trimmed.contains("rustls-tls") {
                    violations.push(format!(
                        "{rel_path}:{}: direct `reqwest` dependency must enable a `rustls-tls*` feature",
                        idx + 1
                    ));
                }
            }
        }
    }

    violations
}

fn scan_reqwest_source(rel_path: &str, src: &str) -> (usize, Vec<String>) {
    let prod = mask_cfg_test_items(&sanitize_rust(src, false));
    if !prod.contains("reqwest") {
        return (0, Vec::new());
    }
    let compact: String = prod.chars().filter(|c| !c.is_whitespace()).collect();
    let mut violations = Vec::new();

    for (bad, reason) in [
        (
            "reqwest::Client::new(",
            "bypasses explicit TLS backend and timeout configuration; use `reqwest::Client::builder().use_rustls_tls().min_tls_version(...)`",
        ),
        (
            "reqwest::get(",
            "bypasses explicit TLS backend and timeout configuration",
        ),
        (
            ".use_native_tls(",
            "conflicts with workspace `rustls` TLS standardization",
        ),
        (
            ".danger_accept_invalid_certs(true)",
            "forbids disabling TLS certificate verification",
        ),
        (
            ".danger_accept_invalid_hostnames(true)",
            "forbids disabling TLS hostname verification",
        ),
    ] {
        if compact.contains(bad) {
            violations.push(format!("{rel_path}: forbidden `{bad}` ({reason})"));
        }
    }
    // Also catch bare `Client::new(` when `reqwest::Client` is imported.
    if (compact.contains("usereqwest::Client") || compact.contains("usereqwest::{"))
        && compact.contains("Client::new(")
        && !compact.contains("reqwest::Client::new(")
    {
        violations.push(format!(
            "{rel_path}: forbidden `Client::new(` in file importing `reqwest` (use `Client::builder().use_rustls_tls().min_tls_version(...)`)"
        ));
    }

    // Every `reqwest::Client::builder()` / `reqwest::ClientBuilder::new()` (or imported bare
    // `Client::builder()` / `ClientBuilder::new()`) chain must explicitly pin `.use_rustls_tls()`
    // and `.min_tls_version(` so Cargo feature unification cannot silently alter the TLS backend.
    let mut builder_count = 0usize;
    let mut seen_starts = BTreeSet::new();
    let needles: &[&str] = if compact.contains("usereqwest::") {
        &[
            "reqwest::Client::builder(",
            "reqwest::ClientBuilder::new(",
            "Client::builder(",
            "ClientBuilder::new(",
        ]
    } else {
        &["reqwest::Client::builder(", "reqwest::ClientBuilder::new("]
    };

    for &needle in needles {
        let mut pos = 0usize;
        while let Some(rel) = prod[pos..].find(needle) {
            let start = pos + rel;
            pos = start + needle.len();
            // Avoid double-counting `Client::builder(` inside `reqwest::Client::builder(`.
            let before_ident = start > 0 && is_ident_continue(prod.as_bytes()[start - 1]);
            let prefixed_by_reqwest = !needle.starts_with("reqwest::")
                && prod[..start].ends_with("reqwest::");
            if before_ident || prefixed_by_reqwest || !seen_starts.insert(start) {
                continue;
            }
            builder_count += 1;
            let line = line_number_at(src, start);
            let tail = &prod[start..];
            let end = tail
                .find(".build()")
                .map(|off| off + ".build()".len())
                .or_else(|| tail.find(';'))
                .unwrap_or_else(|| tail.len().min(600));
            let chain: String = tail[..end].chars().filter(|c| !c.is_whitespace()).collect();

            if !chain.contains(".use_rustls_tls()") {
                violations.push(format!(
                    "{rel_path}:{line}: `reqwest` client builder must explicitly call `.use_rustls_tls()`"
                ));
            }
            if !chain.contains(".min_tls_version(") {
                violations.push(format!(
                    "{rel_path}:{line}: `reqwest` client builder must explicitly enforce `.min_tls_version(reqwest::tls::Version::TLS_1_2)`"
                ));
            }
        }
    }

    (builder_count, violations)
}

#[test]
fn workspace_reqwest_tls_configuration_is_consistent() {
    let root = workspace_root();
    let mut violations = Vec::new();

    // 1. Validate Cargo.toml manifests (root + all crates)
    let mut manifests = vec![root.join("Cargo.toml")];
    collect_files_with_ext(&root.join("crates"), &["toml"], &mut manifests);
    let mut root_has_reqwest = false;
    for manifest in manifests {
        if manifest.file_name().and_then(|n| n.to_str()) != Some("Cargo.toml") {
            continue;
        }
        let rel = rel_path_unix(&root, &manifest);
        let content = read_utf8(&manifest);
        if rel == "Cargo.toml" && content.contains("reqwest =") {
            root_has_reqwest = true;
        }
        violations.extend(scan_reqwest_manifest(&rel, &content));
    }
    assert!(
        root_has_reqwest,
        "sanity check: expected workspace `reqwest` dependency in root Cargo.toml"
    );

    // 2. Validate all Rust client construction sites
    let mut rs_files = Vec::new();
    collect_files_with_ext(&root.join("crates"), &["rs"], &mut rs_files);
    let mut total_builders = 0usize;
    for path in rs_files {
        let rel = rel_path_unix(&root, &path);
        if rel.contains("/tests/") {
            continue;
        }
        let src = read_utf8(&path);
        let (cnt, errs) = scan_reqwest_source(&rel, &src);
        total_builders += cnt;
        violations.extend(errs);
    }

    assert!(
        total_builders >= 1,
        "sanity check: expected at least one `reqwest::Client::builder()` callsite in workspace"
    );
    assert!(
        violations.is_empty(),
        "reqwest TLS consistency violations:\n  - {}",
        violations.join("\n  - ")
    );
}

// ============================================================================
// 5. Mobile FFI Panic Guards, C/JNI ABI Sync & Core Layer Isolation
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
struct RustExportedFn {
    name: String,
    param_count: usize,
    start_line: usize,
    body: String,
}

fn find_matching_paren(code: &str, open_paren: usize) -> Option<usize> {
    let bytes = code.as_bytes();
    if bytes.get(open_paren) != Some(&b'(') {
        return None;
    }
    let mut depth = 0usize;
    for (offset, &b) in bytes[open_paren..].iter().enumerate() {
        match b {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(open_paren + offset);
                }
            }
            _ => {}
        }
    }
    None
}

fn count_top_level_params(raw_params: &str, c_style: bool) -> usize {
    let trimmed = raw_params.trim();
    if trimmed.is_empty() || (c_style && trimmed == "void") {
        return 0;
    }
    let mut count = 0usize;
    let mut angle = 0usize;
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut current_non_ws = false;

    for ch in trimmed.chars() {
        match ch {
            '<' => {
                angle += 1;
                current_non_ws = true;
            }
            '>' => angle = angle.saturating_sub(1),
            '(' => {
                paren += 1;
                current_non_ws = true;
            }
            ')' => paren = paren.saturating_sub(1),
            '[' => {
                bracket += 1;
                current_non_ws = true;
            }
            ']' => bracket = bracket.saturating_sub(1),
            ',' if angle == 0 && paren == 0 && bracket == 0 => {
                if current_non_ws {
                    count += 1;
                    current_non_ws = false;
                }
            }
            c if !c.is_whitespace() => current_non_ws = true,
            _ => {}
        }
    }
    if current_non_ws {
        count += 1;
    }
    count
}

fn extract_rust_no_mangle_exports(src: &str) -> Vec<RustExportedFn> {
    let prod_with_str = mask_cfg_test_items(&sanitize_rust(src, false));
    let prod_no_str = mask_cfg_test_items(&sanitize_rust(src, true));
    let mut out = Vec::new();
    let mut pos = 0usize;

    while pos < prod_no_str.len() {
        let next_unsafe = prod_no_str[pos..].find("#[unsafe(no_mangle)]");
        let next_plain = prod_no_str[pos..].find("#[no_mangle]");
        let Some((rel, attr_len)) = (match (next_unsafe, next_plain) {
            (Some(a), Some(b)) => {
                if a <= b {
                    Some((a, "#[unsafe(no_mangle)]".len()))
                } else {
                    Some((b, "#[no_mangle]".len()))
                }
            }
            (Some(a), None) => Some((a, "#[unsafe(no_mangle)]".len())),
            (None, Some(b)) => Some((b, "#[no_mangle]".len())),
            (None, None) => None,
        }) else {
            break;
        };

        let attr_abs = pos + rel;
        let search_from = attr_abs + attr_len;
        let Some(fn_rel) = prod_no_str[search_from..].find(" fn ") else {
            pos = search_from;
            continue;
        };
        let fn_abs = search_from + fn_rel + 4;
        let name: String = prod_no_str[fn_abs..]
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        let after_name = fn_abs + name.len();
        let Some(open_rel) = prod_no_str[after_name..].find('(') else {
            pos = after_name;
            continue;
        };
        let open_abs = after_name + open_rel;
        let Some(close_paren) = find_matching_paren(&prod_no_str, open_abs) else {
            pos = open_abs + 1;
            continue;
        };
        let params_slice = &prod_no_str[open_abs + 1..close_paren];
        let param_count = count_top_level_params(params_slice, false);

        let Some(brace_rel) = prod_no_str[close_paren + 1..].find('{') else {
            pos = close_paren + 1;
            continue;
        };
        let brace_abs = close_paren + 1 + brace_rel;
        let Some(close_brace) = find_matching_brace(&prod_no_str, brace_abs) else {
            pos = brace_abs + 1;
            continue;
        };

        out.push(RustExportedFn {
            name,
            param_count,
            start_line: line_number_at(src, attr_abs),
            body: prod_with_str[brace_abs..=close_brace].to_owned(),
        });
        pos = close_brace + 1;
    }

    out
}

fn find_catch_unwind_helpers(src: &str) -> BTreeSet<String> {
    let prod = mask_cfg_test_items(&sanitize_rust(src, true));
    let mut helpers = BTreeSet::new();
    let mut pos = 0usize;

    while let Some(rel) = prod[pos..].find("fn ") {
        let fn_start = pos + rel;
        let before_ok = fn_start == 0 || !is_ident_continue(prod.as_bytes()[fn_start - 1]);
        let name_start = fn_start + 3;
        if !before_ok {
            pos = name_start;
            continue;
        }
        let name: String = prod[name_start..]
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        let after_name = name_start + name.len();
        let Some(delim_rel) = prod[after_name..].find(['{', ';']) else {
            break;
        };
        let delim_abs = after_name + delim_rel;
        if prod.as_bytes()[delim_abs] == b'{'
            && let Some(close) = find_matching_brace(&prod, delim_abs)
        {
            let body = &prod[delim_abs..=close];
            if !name.is_empty() && body.contains("catch_unwind") {
                helpers.insert(name);
            }
            pos = close + 1;
            continue;
        }
        pos = delim_abs + 1;
    }

    helpers
}

fn scan_mobile_ffi_panic_guards(rel_path: &str, src: &str) -> (usize, Vec<String>) {
    let helpers = find_catch_unwind_helpers(src);
    let exports = extract_rust_no_mangle_exports(src);
    let mut violations = Vec::new();

    for exp in &exports {
        let direct = exp.body.contains("catch_unwind");
        let via_helper = helpers
            .iter()
            .any(|h| exp.body.contains(&format!("{h}(")));
        if !direct && !via_helper {
            violations.push(format!(
                "{rel_path}:{}: exported FFI function `{}` lacks `catch_unwind` panic boundary",
                exp.start_line, exp.name
            ));
        }
    }

    (exports.len(), violations)
}

#[test]
fn mobile_ffi_entrypoints_always_catch_unwind() {
    let root = workspace_root();
    let mut violations = Vec::new();

    let (ios_count, ios_errs) = scan_mobile_ffi_panic_guards(
        "crates/unbezel-ios/src/lib.rs",
        &read_utf8(&root.join("crates/unbezel-ios/src/lib.rs")),
    );
    violations.extend(ios_errs);
    assert!(
        ios_count >= 20,
        "sanity check: expected >= 20 iOS FFI exports, found {ios_count}"
    );

    let (android_count, android_errs) = scan_mobile_ffi_panic_guards(
        "crates/unbezel-android/src/lib.rs",
        &read_utf8(&root.join("crates/unbezel-android/src/lib.rs")),
    );
    violations.extend(android_errs);
    assert!(
        android_count >= 28,
        "sanity check: expected >= 28 Android JNI exports, found {android_count}"
    );

    assert!(
        violations.is_empty(),
        "Mobile FFI panic-boundary violations (panics across extern \"C\"/\"system\" abort the mobile app):\n  - {}",
        violations.join("\n  - ")
    );
}

fn extract_c_header_unbezel_ios_decls(header_src: &str) -> BTreeMap<String, usize> {
    let clean = sanitize_c(header_src, true);
    let mut decls = BTreeMap::new();
    let mut pos = 0usize;

    while let Some(rel) = clean[pos..].find("unbezel_ios_") {
        let start = pos + rel;
        let before_ok = start == 0 || !is_ident_continue(clean.as_bytes()[start - 1]);
        let name: String = clean[start..]
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        let after_name = start + name.len();
        let rest = clean[after_name..].trim_start();
        let offset_ws = clean[after_name..].len() - rest.len();
        if before_ok && rest.starts_with('(') {
            let open_paren = after_name + offset_ws;
            if let Some(close_paren) = find_matching_paren(&clean, open_paren) {
                let after_paren = clean[close_paren + 1..].trim_start();
                if after_paren.starts_with(';') {
                    let params = &clean[open_paren + 1..close_paren];
                    decls.insert(name, count_top_level_params(params, true));
                    pos = close_paren + 1;
                    continue;
                }
            }
        }
        pos = after_name;
    }

    decls
}

fn extract_kotlin_external_funs(kt_src: &str) -> BTreeMap<String, usize> {
    let clean = sanitize_c(kt_src, true);
    let mut decls = BTreeMap::new();
    let mut pos = 0usize;

    while let Some(rel) = clean[pos..].find("external fun ") {
        let name_start = pos + rel + "external fun ".len();
        let name: String = clean[name_start..]
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        let after_name = name_start + name.len();
        let Some(open_rel) = clean[after_name..].find('(') else {
            pos = after_name;
            continue;
        };
        let open_paren = after_name + open_rel;
        let Some(close_paren) = find_matching_paren(&clean, open_paren) else {
            pos = open_paren + 1;
            continue;
        };
        let params = &clean[open_paren + 1..close_paren];
        decls.insert(name, count_top_level_params(params, false));
        pos = close_paren + 1;
    }

    decls
}

#[test]
fn ios_c_header_and_rust_ffi_exports_stay_in_sync() {
    let root = workspace_root();
    let header_path = root.join("crates/unbezel-ios/include/unbezel_ios.h");
    let rust_path = root.join("crates/unbezel-ios/src/lib.rs");

    let header_decls = extract_c_header_unbezel_ios_decls(&read_utf8(&header_path));
    let rust_exports: BTreeMap<String, usize> = extract_rust_no_mangle_exports(&read_utf8(&rust_path))
        .into_iter()
        .map(|f| (f.name, f.param_count))
        .collect();

    assert!(
        header_decls.len() >= 20,
        "sanity check: expected >= 20 declarations in unbezel_ios.h, found {}",
        header_decls.len()
    );

    let mut diffs = Vec::new();
    for (name, h_arity) in &header_decls {
        match rust_exports.get(name) {
            None => diffs.push(format!("declared in unbezel_ios.h but missing in Rust: `{name}`")),
            Some(r_arity) if r_arity != h_arity => diffs.push(format!(
                "parameter count mismatch for `{name}`: unbezel_ios.h has {h_arity}, Rust has {r_arity}"
            )),
            Some(_) => {}
        }
    }
    for name in rust_exports.keys() {
        if !header_decls.contains_key(name) {
            diffs.push(format!(
                "exported in crates/unbezel-ios/src/lib.rs but missing from unbezel_ios.h: `{name}`"
            ));
        }
    }

    assert!(
        diffs.is_empty(),
        "iOS C-ABI contract drift detected:\n  - {}",
        diffs.join("\n  - ")
    );
}

#[test]
fn android_kotlin_jni_declarations_and_rust_exports_stay_in_sync() {
    const JNI_PREFIX: &str = "Java_com_yomage_unbezel_UnbezelNative_";
    let root = workspace_root();
    let kt_path = root.join("android/app/src/main/java/com/yomage/unbezel/UnbezelNative.kt");
    let rust_path = root.join("crates/unbezel-android/src/lib.rs");

    let kt_decls = extract_kotlin_external_funs(&read_utf8(&kt_path));
    let rust_exports: BTreeMap<String, usize> = extract_rust_no_mangle_exports(&read_utf8(&rust_path))
        .into_iter()
        .map(|f| (f.name, f.param_count))
        .collect();

    assert!(
        kt_decls.len() >= 28,
        "sanity check: expected >= 28 external funs in UnbezelNative.kt, found {}",
        kt_decls.len()
    );

    let mut diffs = Vec::new();
    for (kt_name, kt_arity) in &kt_decls {
        let jni_symbol = format!("{JNI_PREFIX}{kt_name}");
        match rust_exports.get(&jni_symbol) {
            None => diffs.push(format!(
                "Kotlin `UnbezelNative.{kt_name}` missing Rust JNI export `{jni_symbol}`"
            )),
            Some(r_arity) if *r_arity != kt_arity + 2 => diffs.push(format!(
                "JNI arity mismatch for `{kt_name}`: Kotlin has {kt_arity} args (expects {} Rust params incl. JNIEnv+JClass), Rust has {r_arity}",
                kt_arity + 2
            )),
            Some(_) => {}
        }
    }
    for rust_sym in rust_exports.keys() {
        if let Some(kt_name) = rust_sym.strip_prefix(JNI_PREFIX) {
            if !kt_decls.contains_key(kt_name) {
                diffs.push(format!(
                    "Rust JNI export `{rust_sym}` has no matching `external fun {kt_name}` in UnbezelNative.kt"
                ));
            }
        } else {
            diffs.push(format!(
                "unexpected #[no_mangle] symbol in unbezel-android without `{JNI_PREFIX}` prefix: `{rust_sym}`"
            ));
        }
    }

    assert!(
        diffs.is_empty(),
        "Android JNI contract drift detected:\n  - {}",
        diffs.join("\n  - ")
    );
}

fn scan_runtime_dependencies_in_manifest(
    rel_path: &str,
    toml_content: &str,
    forbidden: &[&str],
) -> Vec<String> {
    let stripped = strip_hash_comments(toml_content);
    let mut violations = Vec::new();
    let mut section = String::new();

    for (idx, line) in stripped.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            trimmed
                .trim_matches(['[', ']'])
                .trim()
                .clone_into(&mut section);
            continue;
        }
        let is_prod_dep = section == "dependencies"
            || (section.starts_with("target.") && section.ends_with(".dependencies"));
        if !is_prod_dep {
            continue;
        }
        let dep_name = trimmed.split(['=', '.']).next().unwrap_or("").trim();
        if forbidden.contains(&dep_name) {
            violations.push(format!(
                "{rel_path}:{}: pure core/protocol crate must not depend on `{dep_name}` in [{section}]",
                idx + 1
            ));
        }
    }

    violations
}

#[test]
fn core_and_protocol_crates_preserve_layer_isolation() {
    const PURE_CRATES: &[&str] = &[
        "crates/unbezel-proto/Cargo.toml",
        "crates/unbezel-core/Cargo.toml",
        "crates/unbezel-relay-proto/Cargo.toml",
        "crates/unbezel-stream-proto/Cargo.toml",
        "crates/unbezel-stream-core/Cargo.toml",
    ];
    const FORBIDDEN_DEPS: &[&str] = &[
        "tokio",
        "quinn",
        "reqwest",
        "windows-sys",
        "cpui",
        "cpui-desktop",
        "jni",
        "rfd",
        "mdns-sd",
        "unbezel-platform",
        "unbezel-runtime",
        "unbezel-transport",
    ];

    let root = workspace_root();
    let mut violations = Vec::new();
    for rel in PURE_CRATES {
        let content = read_utf8(&root.join(rel));
        violations.extend(scan_runtime_dependencies_in_manifest(
            rel,
            &content,
            FORBIDDEN_DEPS,
        ));
    }

    assert!(
        violations.is_empty(),
        "Architecture layer isolation violations:\n  - {}",
        violations.join("\n  - ")
    );
}

// ============================================================================
// 6. Ordered Lock Coverage (`unbezel-runtime` & `unbezel-mobile`)
// ============================================================================

fn scan_raw_std_locks(rel_path: &str, src: &str) -> (usize, Vec<String>) {
    let prod = mask_cfg_test_items(&sanitize_rust(src, true));
    // Files using `tokio::sync::{Mutex, RwLock}` intentionally manage async locks (enforced
    // separately by `clippy::await_holding_lock = "deny"`).
    if prod.contains("tokio::sync::")
        && (prod.contains("tokio::sync::RwLock")
            || prod.contains("tokio::sync::Mutex")
            || prod.contains("RwLock") && prod.contains(".read().await"))
    {
        return (0, Vec::new());
    }

    let ordered_count =
        prod.matches("OrderedMutex::new").count() + prod.matches("OrderedRwLock::new").count();

    let mut violations = Vec::new();
    for needle in [
        "Mutex::new(",
        "Mutex::default(",
        "RwLock::new(",
        "RwLock::default(",
    ] {
        let mut pos = 0usize;
        while let Some(rel) = prod[pos..].find(needle) {
            let abs = pos + rel;
            pos = abs + needle.len();
            // Skip `OrderedMutex::new(` and `OrderedRwLock::new(` as well as `loom::sync::Mutex::new(`.
            let prefix = &prod[..abs];
            if prefix.ends_with("Ordered") || prefix.ends_with("loom::sync::") {
                continue;
            }
            let line = line_number_at(src, abs);
            violations.push(format!(
                "{rel_path}:{line}: raw `{needle}` in production runtime/mobile code; use `unbezel_core::OrderedMutex` / `OrderedRwLock` with an explicit `LockRank`"
            ));
        }
    }
    (ordered_count, violations)
}

#[test]
fn runtime_and_mobile_sync_locks_use_ordered_wrappers() {
    let root = workspace_root();
    let mut rs_files = Vec::new();
    collect_files_with_ext(
        &root.join("crates/unbezel-runtime/src"),
        &["rs"],
        &mut rs_files,
    );
    collect_files_with_ext(
        &root.join("crates/unbezel-mobile/src"),
        &["rs"],
        &mut rs_files,
    );

    let mut total_ordered = 0usize;
    let mut violations = Vec::new();
    for path in rs_files {
        let rel = rel_path_unix(&root, &path);
        // Skip test-only helper submodules mounted under `#[cfg(test)]`.
        if rel.contains("/tests/")
            || rel.ends_with("/tests.rs")
            || rel.ends_with("/revocation.rs")
            || rel.ends_with("/sender_commit.rs")
            || rel.ends_with("/contracts.rs")
        {
            continue;
        }
        let src = read_utf8(&path);
        let (cnt, errs) = scan_raw_std_locks(&rel, &src);
        total_ordered += cnt;
        violations.extend(errs);
    }

    assert!(
        total_ordered >= 35,
        "sanity check: expected >= 35 OrderedMutex/OrderedRwLock locks across runtime+mobile, found {total_ordered}"
    );
    assert!(
        violations.is_empty(),
        "Unranked std::sync::Mutex/RwLock detected in runtime/mobile:\n  - {}",
        violations.join("\n  - ")
    );
}

// ============================================================================
// Self-tests proving detectors catch synthetic regressions with zero false positives
// ============================================================================

#[test]
#[allow(clippy::too_many_lines)]
fn invariant_detectors_catch_synthetic_violations_and_ignore_comments() {
    // 1. Drop safety detector
    let bad_drop = r#"
        impl Drop for BadGuard {
            fn drop(&mut self) {
                let _g = self.state
                    .lock()
                    .unwrap();
            }
        }
        impl Drop for IndirectGuard {
            fn drop(&mut self) {
                self.cleanup();
            }
        }
        impl IndirectGuard {
            fn cleanup(&self) {
                let _w = self.inner.write().expect("boom");
            }
        }
    "#;
    let drop_errs = scan_drop_safety_in_source("synthetic.rs", bad_drop);
    assert_eq!(drop_errs.len(), 2, "expected 2 drop errors, got {drop_errs:?}");

    let safe_drop = r#"
        impl Drop for SafeGuard<'_> {
            fn drop(&mut self) {
                // self.state.lock().unwrap();
                let _s = ".read().unwrap()";
                let _g = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        }
    "#;
    assert!(scan_drop_safety_in_source("safe.rs", safe_drop).is_empty());

    // 2. Build portability detector
    let bad_cfg = r#"
        # -C target-cpu=native in a comment is fine
        [build]
        rustflags = ["-C", "target-cpu=native", "-C", "target-feature=+avx512f"]
    "#;
    let build_errs = scan_build_portability(".cargo/config.toml", bad_cfg, false);
    assert!(!build_errs.is_empty(), "expected portability error");
    assert!(
        !scan_build_portability("build.rs", "clang.arg(\"-msse4.2\");", true).is_empty(),
        "expected C/ObjC SIMD flag error"
    );

    let safe_cfg = "# Never pass -C target-cpu=native or +avx2\n[alias]\ncheck = \"test\"\n";
    assert!(scan_build_portability(".cargo/config.toml", safe_cfg, false).is_empty());

    // 3. Path isolation detector
    let bad_path = r#"
        fn save_secret() {
            let _ = std::env::var_os("APPDATA");
        }
        #[cfg(test)]
        mod tests {
            fn ok_in_tests() { let _ = std::env::var_os("HOME"); }
        }
    "#;
    let path_errs = scan_direct_user_dir_accesses("synthetic.rs", bad_path);
    assert_eq!(path_errs.len(), 1, "expected 1 path error, got {path_errs:?}");

    // 4a. Windows high-version API detector
    let bad_win = r"
        fn bad_curtain() {
            SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
        }
    ";
    let (wda_cnt, win_errs) = scan_windows_high_version_api("bad_win.rs", bad_win);
    assert_eq!(wda_cnt, 1);
    assert!(
        win_errs.len() >= 2,
        "expected missing RtlGetVersion + version gate + DestroyWindow, got {win_errs:?}"
    );

    // 4b. Objective-C FFI boundary detector
    let bad_objc = r#"
        int32_t unbezel_bad_bridge(void) {
            if (![NSApp isRunning]) { return 1; }
            if (![NSThread isMainThread]) { dispatch_sync(dispatch_get_main_queue(), ^{}); }
            NSString *s = @"oops";
            return (int32_t)s.length;
        }
    "#;
    let (cnt, objc_errs) = scan_objc_bridge_file("bad.m", bad_objc);
    assert_eq!(cnt, 1);
    assert!(
        objc_errs.len() >= 4,
        "expected dispatch_sync + @autoreleasepool + @try/@catch + off-main NSApp errors, got {objc_errs:?}"
    );

    // 5. reqwest TLS detector
    let bad_req = r"
        fn make() {
            let _ = reqwest::Client::builder().build();
            let _ = reqwest::Client::new();
        }
    ";
    let (bcnt, req_errs) = scan_reqwest_source("bad_http.rs", bad_req);
    assert_eq!(bcnt, 1);
    assert!(
        req_errs.len() >= 3,
        "expected Client::new + missing use_rustls_tls + missing min_tls_version, got {req_errs:?}"
    );

    // 6. Mobile FFI panic-boundary & layer-isolation detectors
    let bad_ffi = r#"
        #[unsafe(no_mangle)]
        pub extern "C" fn unbezel_ios_unguarded(x: u32) -> u32 {
            x + 1
        }
    "#;
    let (ffi_cnt, ffi_errs) = scan_mobile_ffi_panic_guards("bad_ffi.rs", bad_ffi);
    assert_eq!(ffi_cnt, 1);
    assert_eq!(ffi_errs.len(), 1, "expected unguarded FFI error, got {ffi_errs:?}");

    let bad_manifest = r#"
        [dependencies]
        tokio = "1"
        [dev-dependencies]
        quinn = "0.11"
    "#;
    let layer_errs =
        scan_runtime_dependencies_in_manifest("bad/Cargo.toml", bad_manifest, &["tokio", "quinn"]);
    assert_eq!(
        layer_errs.len(),
        1,
        "expected only prod dependency violation (ignoring dev-dependencies), got {layer_errs:?}"
    );

    // 7. Ordered lock coverage detector
    let bad_lock = r#"
        fn make() {
            let _a = OrderedMutex::new(1, LockRank::LEAF, "ok");
            let _b = Mutex::new(2);
            let _c = RwLock::default();
        }
        #[cfg(test)]
        mod tests {
            fn ok_in_tests() { let _t = Mutex::new(3); }
        }
    "#;
    let (ord_cnt, lock_errs) = scan_raw_std_locks("bad_lock.rs", bad_lock);
    assert_eq!(ord_cnt, 1);
    assert_eq!(
        lock_errs.len(),
        2,
        "expected 2 raw lock errors, got {lock_errs:?}"
    );
}
