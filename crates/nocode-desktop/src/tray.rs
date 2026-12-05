//! 托盘与未读角标。
//!
//! 角标按平台分开（原版 unreadBadge）：macOS / Linux 走应用级计数，Windows 的计数
//! 接口是空操作，改用任务栏 overlay 和托盘图标上的红点。
//!
//! 托盘只在 Windows 创建：macOS 由 Dock 承担。Linux 原版要先探测桌面环境有没有
//! 托盘（GNOME 没有，隐藏窗口后就找不回来），这里没有探测，而且 libappindicator
//! 缺失时创建托盘会直接 panic，所以 Linux 不建托盘，也就不提供关窗驻留。

use tauri::image::Image;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Manager, Runtime};

use crate::close_behavior::show_main_window;
use crate::menu::{ids, menu_locale};

const TRAY_ID: &str = "main";
/// 原版 BADGE_CIRCLE_COLOR。
const DOT_COLOR: [u8; 3] = [229, 57, 53];
/// 托盘圆点按 16px 图标定位：右上角，与原版 composeTrayBadgeRepresentation 一致。
const LOGICAL_SIZE: f32 = 16.0;
const DOT_CENTER_X: f32 = 13.75;
const DOT_CENTER_Y: f32 = 2.25;
const DOT_RADIUS: f32 = 1.875;
/// 任务栏 overlay 的画布（100% DPI 下显示为 16×16）。
#[cfg(any(windows, test))]
const OVERLAY_SIZE: u32 = 32;

/// 这台机器上有没有托盘：决定关窗能否驻留，设置页也据此显示选项。
pub fn supported() -> bool {
    cfg!(windows)
}

pub fn create(app: &AppHandle) {
    if !supported() {
        return;
    }
    let Some(icon) = app.default_window_icon().cloned() else {
        return;
    };
    let Ok(menu) = build_menu(app) else {
        return;
    };
    let built = TrayIconBuilder::with_id(TRAY_ID)
        .icon(icon)
        .tooltip("NoCode")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_tray_icon_event(|tray, event| {
            let open = matches!(
                event,
                TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                } | TrayIconEvent::DoubleClick {
                    button: MouseButton::Left,
                    ..
                }
            );
            if open {
                show_main_window(tray.app_handle());
            }
        })
        .build(app);
    if let Err(error) = built {
        tracing::warn!("[desktop-tray] failed to create tray icon: {error}");
    }
}

/// 菜单项的 id 与应用菜单共用，事件都走 `menu::on_menu_event`。
fn build_menu<R: Runtime>(app: &AppHandle<R>) -> tauri::Result<Menu<R>> {
    let locale = menu_locale(app);
    let open = MenuItem::with_id(
        app,
        ids::SHOW,
        locale.pick("打开 NoCode", "Open NoCode"),
        true,
        None::<&str>,
    )?;
    let new_task = MenuItem::with_id(
        app,
        ids::NEW_TASK,
        locale.pick("新建任务", "New task"),
        true,
        None::<&str>,
    )?;
    let workspace = MenuItem::with_id(
        app,
        ids::OPEN_WORKSPACE,
        locale.pick("打开工作区", "Open workspace"),
        true,
        None::<&str>,
    )?;
    let about = MenuItem::with_id(
        app,
        ids::ABOUT,
        locale.pick("关于 NoCode", "About NoCode"),
        true,
        None::<&str>,
    )?;
    let quit = MenuItem::with_id(
        app,
        ids::QUIT,
        locale.pick("退出", "Quit"),
        true,
        None::<&str>,
    )?;
    Menu::with_items(
        app,
        &[
            &open,
            &PredefinedMenuItem::separator(app)?,
            &new_task,
            &workspace,
            &PredefinedMenuItem::separator(app)?,
            &about,
            &PredefinedMenuItem::separator(app)?,
            &quit,
        ],
    )
}

/// 语言变了重建托盘菜单。
pub fn refresh_menu(app: &AppHandle) {
    let Some(tray) = app.tray_by_id(TRAY_ID) else {
        return;
    };
    if let Ok(menu) = build_menu(app) {
        let _ = tray.set_menu(Some(menu));
    }
}

/// 页面上报未读数。
#[tauri::command]
pub fn desktop_set_unread(app: AppHandle, count: i64) {
    let count = count.max(0);
    if cfg!(windows) {
        apply_windows_badge(&app, count > 0);
        return;
    }
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.set_badge_count((count > 0).then_some(count));
    }
}

fn apply_windows_badge(app: &AppHandle, unread: bool) {
    if let Some(tray) = app.tray_by_id(TRAY_ID) {
        if let Some(base) = app.default_window_icon() {
            let icon = if unread {
                let mut rgba = base.rgba().to_vec();
                paint_dot(&mut rgba, base.width(), base.height());
                Image::new_owned(rgba, base.width(), base.height())
            } else {
                base.clone().to_owned()
            };
            let _ = tray.set_icon(Some(icon));
        }
    }
    #[cfg(windows)]
    if let Some(window) = app.get_webview_window("main") {
        let overlay = unread.then(|| {
            let mut rgba = vec![0; (OVERLAY_SIZE * OVERLAY_SIZE * 4) as usize];
            paint_overlay_dot(&mut rgba, OVERLAY_SIZE);
            Image::new_owned(rgba, OVERLAY_SIZE, OVERLAY_SIZE)
        });
        let _ = window.set_overlay_icon(overlay);
    }
}

/// 在图标右上角叠红点。
fn paint_dot(rgba: &mut [u8], width: u32, height: u32) {
    let scale = width as f32 / LOGICAL_SIZE;
    blend_circle(
        rgba,
        width,
        height,
        DOT_CENTER_X * scale,
        DOT_CENTER_Y * scale,
        DOT_RADIUS * scale,
    );
}

/// 任务栏 overlay：整张画布一个红点，四周留边，避免压住应用图标。
#[cfg(any(windows, test))]
fn paint_overlay_dot(rgba: &mut [u8], size: u32) {
    let center = size as f32 / 2.0;
    blend_circle(rgba, size, size, center, center, size as f32 * 0.375);
}

/// 4×4 超采样算覆盖率，按覆盖率把红色混到底图上，边缘不发毛。
fn blend_circle(rgba: &mut [u8], width: u32, height: u32, cx: f32, cy: f32, radius: f32) {
    const SAMPLES: u32 = 4;
    let min_x = (cx - radius).floor().max(0.0) as u32;
    let min_y = (cy - radius).floor().max(0.0) as u32;
    let max_x = ((cx + radius).ceil() as u32).min(width);
    let max_y = ((cy + radius).ceil() as u32).min(height);
    for y in min_y..max_y {
        for x in min_x..max_x {
            let mut inside = 0;
            for sy in 0..SAMPLES {
                for sx in 0..SAMPLES {
                    let px = x as f32 + (sx as f32 + 0.5) / SAMPLES as f32;
                    let py = y as f32 + (sy as f32 + 0.5) / SAMPLES as f32;
                    if (px - cx).powi(2) + (py - cy).powi(2) <= radius * radius {
                        inside += 1;
                    }
                }
            }
            if inside == 0 {
                continue;
            }
            let coverage = inside as f32 / (SAMPLES * SAMPLES) as f32;
            let offset = ((y * width + x) * 4) as usize;
            let Some(pixel) = rgba.get_mut(offset..offset + 4) else {
                continue;
            };
            for (channel, dot) in pixel.iter_mut().zip(DOT_COLOR) {
                *channel =
                    (*channel as f32 * (1.0 - coverage) + dot as f32 * coverage).round() as u8;
            }
            pixel[3] = (pixel[3] as f32 + (255.0 - pixel[3] as f32) * coverage).round() as u8;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pixel(rgba: &[u8], size: u32, x: u32, y: u32) -> [u8; 4] {
        let at = ((y * size + x) * 4) as usize;
        [rgba[at], rgba[at + 1], rgba[at + 2], rgba[at + 3]]
    }

    #[test]
    fn dot_sits_in_the_top_right_and_keeps_the_rest_of_the_icon() {
        let size = 32;
        let mut rgba = vec![10; (size * size * 4) as usize];
        paint_dot(&mut rgba, size, size);
        // 圆心在 (27.5, 4.5)
        assert_eq!(pixel(&rgba, size, 27, 4), [229, 57, 53, 255]);
        assert_eq!(pixel(&rgba, size, 2, 2), [10, 10, 10, 10]);
        assert_eq!(pixel(&rgba, size, 27, 30), [10, 10, 10, 10]);
    }

    #[test]
    fn dot_edge_is_blended_not_hard() {
        let size = 64;
        let mut rgba = vec![0; (size * size * 4) as usize];
        paint_dot(&mut rgba, size, size);
        let has_partial = rgba.chunks(4).any(|p| p[3] > 0 && p[3] < 255);
        assert!(has_partial, "边缘应有半透明像素");
    }

    #[test]
    fn dot_never_writes_outside_the_buffer() {
        // 极小的图标：圆心落在画布之外也不能越界
        let mut rgba = vec![0; 4];
        paint_dot(&mut rgba, 1, 1);
        let mut empty: Vec<u8> = vec![0; 8];
        blend_circle(&mut empty, 2, 1, 50.0, 50.0, 4.0);
        assert_eq!(empty, vec![0; 8]);
    }

    #[test]
    fn overlay_dot_is_centered_with_margin() {
        let mut rgba = vec![0; (OVERLAY_SIZE * OVERLAY_SIZE * 4) as usize];
        paint_overlay_dot(&mut rgba, OVERLAY_SIZE);
        assert_eq!(pixel(&rgba, OVERLAY_SIZE, 16, 16), [229, 57, 53, 255]);
        assert_eq!(pixel(&rgba, OVERLAY_SIZE, 0, 0), [0, 0, 0, 0]);
    }
}
