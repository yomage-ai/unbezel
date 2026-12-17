use unbezel_proto::{KeyCode, KeyState, Platform};

/// Policy for translating shortcuts across Windows/Linux and macOS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeymapConfig {
    /// Swap `Ctrl` and `Meta/Cmd` when crossing between Windows/Linux and macOS.
    pub swap_ctrl_meta_win_mac: bool,
    /// Foreground macOS apps where `Ctrl` is kept raw (so `Ctrl+C` interrupts terminal jobs).
    pub ctrl_passthrough_apps: Vec<String>,
}

impl Default for KeymapConfig {
    fn default() -> Self {
        Self {
            swap_ctrl_meta_win_mac: true,
            ctrl_passthrough_apps: vec![
                "Terminal".to_owned(),
                "iTerm2".to_owned(),
                "Ghostty".to_owned(),
                "WezTerm".to_owned(),
                "Alacritty".to_owned(),
                "kitty".to_owned(),
                "Warp".to_owned(),
            ],
        }
    }
}

/// Stateful key translator that guarantees every `KeyUp` releases the exact
/// translated key emitted on `KeyDown`, even if foreground apps change mid-press.
///
/// Uses a preallocated small vector map so normal typing performs zero heap allocations.
#[derive(Debug, Clone)]
pub struct KeyTranslator {
    config: KeymapConfig,
    /// Maps physical source key -> translated remote key currently held down.
    active_translations: Vec<(KeyCode, KeyCode)>,
}

impl KeyTranslator {
    pub fn new(config: KeymapConfig) -> Self {
        Self {
            config,
            active_translations: Vec::with_capacity(16),
        }
    }

    pub fn translate(
        &mut self,
        physical_code: KeyCode,
        state: KeyState,
        source_platform: Platform,
        target_platform: Platform,
        target_foreground_app: Option<&str>,
    ) -> KeyCode {
        match state {
            KeyState::Down => {
                if let Some(&(_, existing)) = self
                    .active_translations
                    .iter()
                    .find(|(k, _)| *k == physical_code)
                {
                    return existing;
                }
                let translated = self.compute_translation(
                    physical_code,
                    source_platform,
                    target_platform,
                    target_foreground_app,
                );
                self.active_translations.push((physical_code, translated));
                translated
            }
            KeyState::Up => {
                if let Some(idx) = self
                    .active_translations
                    .iter()
                    .position(|(k, _)| *k == physical_code)
                {
                    self.active_translations.swap_remove(idx).1
                } else {
                    self.compute_translation(
                        physical_code,
                        source_platform,
                        target_platform,
                        target_foreground_app,
                    )
                }
            }
        }
    }

    /// Drains all currently held translated keys into `out` without reallocating the internal buffer.
    pub fn drain_active_translated_into(&mut self, mut visit: impl FnMut(KeyCode)) {
        for (_, translated) in self.active_translations.drain(..) {
            visit(translated);
        }
    }

    pub fn active_count(&self) -> usize {
        self.active_translations.len()
    }

    fn compute_translation(
        &self,
        code: KeyCode,
        source_platform: Platform,
        target_platform: Platform,
        target_foreground_app: Option<&str>,
    ) -> KeyCode {
        if !self.config.swap_ctrl_meta_win_mac {
            return code;
        }
        let cross_family = source_platform.uses_meta_as_primary_shortcut()
            != target_platform.uses_meta_as_primary_shortcut();
        if !cross_family {
            return code;
        }

        if target_platform.uses_meta_as_primary_shortcut()
            && code.is_control()
            && self.is_ctrl_passthrough_app(target_foreground_app)
        {
            return code;
        }

        code.swap_ctrl_meta()
    }

    fn is_ctrl_passthrough_app(&self, foreground_app: Option<&str>) -> bool {
        let Some(app) = foreground_app else {
            return false;
        };
        self.config
            .ctrl_passthrough_apps
            .iter()
            .any(|pattern| contains_ascii_ignore_case(app, pattern))
    }
}

/// Zero-allocation case-insensitive ASCII substring search.
fn contains_ascii_ignore_case(haystack: &str, needle: &str) -> bool {
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    if n.is_empty() {
        return true;
    }
    if n.len() > h.len() {
        return false;
    }
    h.windows(n.len()).any(|w| w.eq_ignore_ascii_case(n))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn swaps_ctrl_to_cmd_on_mac_normal_app_but_keeps_ctrl_in_terminal() {
        let mut translator = KeyTranslator::new(KeymapConfig::default());

        // In Mac Finder: Win Ctrl -> Mac Meta (Cmd).
        assert_eq!(
            translator.translate(
                KeyCode::ControlLeft,
                KeyState::Down,
                Platform::Windows,
                Platform::MacOs,
                Some("Finder")
            ),
            KeyCode::MetaLeft
        );
        // Even if foreground app switches to Ghostty before release, KeyUp still releases MetaLeft!
        assert_eq!(
            translator.translate(
                KeyCode::ControlLeft,
                KeyState::Up,
                Platform::Windows,
                Platform::MacOs,
                Some("Ghostty")
            ),
            KeyCode::MetaLeft
        );

        // Fresh press in Mac Ghostty: Win Ctrl stays raw Ctrl so Ctrl+C sends SIGINT!
        assert_eq!(
            translator.translate(
                KeyCode::ControlLeft,
                KeyState::Down,
                Platform::Windows,
                Platform::MacOs,
                Some("Ghostty")
            ),
            KeyCode::ControlLeft
        );
        assert_eq!(
            translator.translate(
                KeyCode::ControlLeft,
                KeyState::Up,
                Platform::Windows,
                Platform::MacOs,
                Some("Ghostty")
            ),
            KeyCode::ControlLeft
        );
    }
}
