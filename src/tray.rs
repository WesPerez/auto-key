use crate::icon::IconStatus;
use anyhow::{Context, Result};
use tray_icon::menu::{CheckMenuItem, ContextMenu, Menu, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

pub(crate) fn sync_overlay_check(menu: (isize, u32), shown: bool) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::*;
    let flags = MF_BYCOMMAND | if shown { MF_CHECKED } else { MF_UNCHECKED };
    unsafe { CheckMenuItem(HMENU(menu.0 as *mut _), menu.1, flags.0) != u32::MAX }
}

pub struct TrayController {
    tray: TrayIcon,
    autostart_item: CheckMenuItem,
    autostart_menu: (isize, u32),
    overlay_item: CheckMenuItem,
    overlay_menu: (isize, u32),
}

impl TrayController {
    pub fn new() -> Result<Self> {
        let menu = Menu::new();
        let show_item = MenuItem::with_id("show", "显示", true, None);
        let autostart_item = CheckMenuItem::with_id(
            "autostart",
            "开机自启",
            true,
            crate::autostart::is_enabled(),
            None,
        );
        let separator = PredefinedMenuItem::separator();
        let exit_item = MenuItem::with_id("exit", "退出", true, None);
        let overlay_item = CheckMenuItem::with_id(
            "overlay",
            "显示悬浮窗",
            true,
            crate::overlay::visible(),
            None,
        );
        menu.append_items(&[
            &show_item,
            &autostart_item,
            &separator,
            &overlay_item,
            &exit_item,
        ])?;
        let menu_handle = menu.hpopupmenu();
        let autostart_command = unsafe {
            windows::Win32::UI::WindowsAndMessaging::GetMenuItemID(
                windows::Win32::UI::WindowsAndMessaging::HMENU(menu_handle as *mut _),
                1,
            )
        };
        let exit_command = unsafe {
            windows::Win32::UI::WindowsAndMessaging::GetMenuItemID(
                windows::Win32::UI::WindowsAndMessaging::HMENU(menu.hpopupmenu() as *mut _),
                4,
            )
        };
        let overlay_command = unsafe {
            windows::Win32::UI::WindowsAndMessaging::GetMenuItemID(
                windows::Win32::UI::WindowsAndMessaging::HMENU(menu_handle as *mut _),
                3,
            )
        };

        let tray = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .with_tooltip(&crate::obfstr!("调度器 - 自动已停止"))
            .with_icon(create_icon(
                IconStatus {
                    running: false,
                    repeat_enabled: crate::resident::master_enabled(),
                },
                crate::config::DEFAULT_CONFIG_NAME,
            )?)
            .build()
            .context("无法创建系统托盘图标")?;
        crate::logging::log_event(
            "tray_ready",
            &format!(
                "hwnd={} exit_command={exit_command} menu={menu_handle} autostart_command={autostart_command}",
                tray.window_handle() as isize
            ),
        );

        Ok(Self {
            tray,
            autostart_item,
            autostart_menu: (menu_handle, autostart_command),
            overlay_item,
            overlay_menu: (menu_handle, overlay_command),
        })
    }

    pub fn poll(&self) {
        self.autostart_item
            .set_checked(crate::autostart::is_enabled());
        self.overlay_item.set_checked(crate::overlay::visible());
    }

    pub fn window_handle(&self) -> isize {
        self.tray.window_handle() as isize
    }

    pub fn autostart_menu(&self) -> (isize, u32) {
        self.autostart_menu
    }
    pub fn overlay_menu(&self) -> (isize, u32) {
        self.overlay_menu
    }
}

fn create_icon(status: IconStatus, config_name: &str) -> Result<Icon> {
    let rgba = crate::icon::render_icon_rgba(status, config_name);

    Icon::from_rgba(
        rgba,
        crate::icon::ICON_SIZE as u32,
        crate::icon::ICON_SIZE as u32,
    )
    .context("无法创建托盘图标")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn hidden_native_menu_tracks_overlay_show_and_hide() {
        use windows::Win32::UI::WindowsAndMessaging::*;
        // Build a native menu without a tray icon, window or input injection.
        let menu = Menu::new();
        let item = CheckMenuItem::with_id("overlay", "显示悬浮窗", true, false, None);
        menu.append(&item).unwrap();
        let handle = menu.hpopupmenu();
        let command = unsafe { GetMenuItemID(HMENU(handle as *mut _), 0) };
        for shown in [true, false, true, false] {
            assert!(sync_overlay_check((handle, command), shown));
            let state = unsafe { GetMenuState(HMENU(handle as *mut _), command, MF_BYCOMMAND) };
            assert_ne!(state, u32::MAX);
            assert_eq!(state & MF_CHECKED.0 != 0, shown);
        }
    }
}
