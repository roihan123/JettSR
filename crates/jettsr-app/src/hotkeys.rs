//! Global Windows hotkeys for instant start/stop and active-window capture.

use anyhow::{Context, Result};
use global_hotkey::GlobalHotKeyManager;
use global_hotkey::hotkey::{Code, HotKey, Modifiers};
use tracing::warn;

pub struct HotkeyController {
    _manager: GlobalHotKeyManager,
    pub toggle_record_id: u32,
    pub record_active_win_id: u32,
}

impl HotkeyController {
    pub fn register_defaults() -> Result<Self> {
        let manager = GlobalHotKeyManager::new().context("GlobalHotKeyManager::new failed")?;

        let hk_record = HotKey::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::KeyR);
        let hk_window = HotKey::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::KeyW);

        if let Err(e) = manager.register(hk_record) {
            warn!("Could not register Ctrl+Shift+R hotkey: {e}");
        }
        if let Err(e) = manager.register(hk_window) {
            warn!("Could not register Ctrl+Shift+W hotkey: {e}");
        }

        Ok(Self {
            _manager: manager,
            toggle_record_id: hk_record.id(),
            record_active_win_id: hk_window.id(),
        })
    }
}
