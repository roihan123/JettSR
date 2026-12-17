//! Native Windows system tray icon and menu backed by the custom embedded JettSR icon.

use anyhow::{Context, Result};
use tray_icon::menu::{Menu, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

use crate::icons;

pub struct TrayController {
    tray: TrayIcon,
    pub id_toggle_record: MenuId,
    pub id_record_active_win: MenuId,
    pub id_open_ui: MenuId,
    pub id_open_folder: MenuId,
    pub id_quit: MenuId,
    item_toggle: MenuItem,
    idle_icon: Icon,
    rec_icon: Icon,
}

impl TrayController {
    pub fn new() -> Result<Self> {
        let idle_raw = icons::tray_icon_idle()?;
        let rec_raw = icons::tray_icon_recording()?;
        let idle_icon = Icon::from_rgba(idle_raw.rgba, idle_raw.width, idle_raw.height)
            .context("idle tray Icon::from_rgba failed")?;
        let rec_icon = Icon::from_rgba(rec_raw.rgba, rec_raw.width, rec_raw.height)
            .context("recording tray Icon::from_rgba failed")?;

        let menu = Menu::new();
        let item_toggle = MenuItem::new("Start Recording (Ctrl+Shift+R)", true, None);
        let item_active = MenuItem::new("Record Active Window (Ctrl+Shift+W)", true, None);
        let item_ui = MenuItem::new("Open JettSR", true, None);
        let item_folder = MenuItem::new("Open Recordings Folder", true, None);
        let item_quit = MenuItem::new("Quit JettSR", true, None);

        let id_toggle_record = item_toggle.id().clone();
        let id_record_active_win = item_active.id().clone();
        let id_open_ui = item_ui.id().clone();
        let id_open_folder = item_folder.id().clone();
        let id_quit = item_quit.id().clone();

        menu.append(&item_toggle)?;
        menu.append(&item_active)?;
        menu.append(&PredefinedMenuItem::separator())?;
        menu.append(&item_ui)?;
        menu.append(&item_folder)?;
        menu.append(&PredefinedMenuItem::separator())?;
        menu.append(&item_quit)?;

        let tray = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip("JettSR: Idle")
            .with_icon(idle_icon.clone())
            .build()
            .context("failed to build Windows tray icon")?;

        Ok(Self {
            tray,
            id_toggle_record,
            id_record_active_win,
            id_open_ui,
            id_open_folder,
            id_quit,
            item_toggle,
            idle_icon,
            rec_icon,
        })
    }

    pub fn set_recording(&self, recording: bool) {
        if recording {
            let _ = self.tray.set_icon(Some(self.rec_icon.clone()));
            let _ = self.tray.set_tooltip(Some("JettSR: Recording"));
            self.item_toggle.set_text("Stop Recording (Ctrl+Shift+R)");
        } else {
            let _ = self.tray.set_icon(Some(self.idle_icon.clone()));
            let _ = self.tray.set_tooltip(Some("JettSR: Idle"));
            self.item_toggle.set_text("Start Recording (Ctrl+Shift+R)");
        }
    }
}
