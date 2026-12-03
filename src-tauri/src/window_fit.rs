//! 恢复主窗口的可用尺寸，并收回显示器工作区内。
//!
//! window-state 插件恢复位置时只检查窗口是否和某个显示器的整块区域有交集，
//! 不看任务栏 / Dock 占掉的部分。窗口底部若曾被拖到任务栏下面，每次启动都会
//! 恢复到同一位置，底部按钮（例如更新弹窗的按钮）一直被挡住。
//! 插件也会原样恢复异常小的非零尺寸（#9496），不能只依赖系统的最小尺寸限制。
//!
//! Adapted from farion1231/cc-switch `5628bb11` + `5a5111b0` (MIT).

use tauri::utils::config::WindowConfig;
use tauri::{LogicalSize, Manager, PhysicalPosition, PhysicalSize, Runtime, WebviewWindow};

/// 物理像素下的矩形。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Rect {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
}

/// Wayland 等环境可读取尺寸，但窗口位置由合成器管理。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WindowGeometry {
    position: Option<PhysicalPosition<i32>>,
    size: PhysicalSize<u32>,
}

/// 将默认内容区尺寸转换为物理外框尺寸。
fn outer_size(
    logical: LogicalSize<f64>,
    scale: f64,
    frame: PhysicalSize<u32>,
) -> PhysicalSize<u32> {
    let inner = logical.to_physical::<u32>(scale);
    PhysicalSize::new(
        inner.width.saturating_add(frame.width),
        inner.height.saturating_add(frame.height),
    )
}

/// 判定下限不加外框，恢复目标仍按默认内容区尺寸加外框。
fn size_bounds(
    config: &WindowConfig,
    scale: f64,
    frame: PhysicalSize<u32>,
) -> (PhysicalSize<u32>, PhysicalSize<u32>) {
    // Windows 无边框窗口的系统最小尺寸约束整窗，阴影 inset 不能再加到阈值上。
    // macOS / Linux 的最小内容区外还可能有边框，用这个保守下限也不会误判。
    let minimum = LogicalSize::new(
        config.min_width.unwrap_or(0.0),
        config.min_height.unwrap_or(0.0),
    )
    .to_physical(scale);
    let default = outer_size(LogicalSize::new(config.width, config.height), scale, frame);
    (minimum, default)
}

/// 过小的维度恢复默认值，过大的缩到工作区，再把位置夹到工作区内。
/// 正常尺寸保持不变；小屏幕以工作区为限，避免每次显示都重复修正。
fn fit_into(
    window: WindowGeometry,
    work: Rect,
    minimum: PhysicalSize<u32>,
    default: PhysicalSize<u32>,
) -> Option<WindowGeometry> {
    if work.width == 0 || work.height == 0 {
        return None;
    }
    let fit_dimension = |current: u32, minimum: u32, default: u32, available: u32| {
        if current < minimum.min(available) {
            default.max(minimum).min(available)
        } else {
            current.min(available)
        }
    };
    let width = fit_dimension(window.size.width, minimum.width, default.width, work.width);
    let height = fit_dimension(
        window.size.height,
        minimum.height,
        default.height,
        work.height,
    );
    let max_x = work.x.saturating_add((work.width - width) as i32);
    let max_y = work.y.saturating_add((work.height - height) as i32);
    let fitted = WindowGeometry {
        position: window.position.map(|position| {
            PhysicalPosition::new(
                position.x.clamp(work.x, max_x),
                position.y.clamp(work.y, max_y),
            )
        }),
        size: PhysicalSize::new(width, height),
    };
    (fitted != window).then_some(fitted)
}

/// 当 `current_monitor()` 不可用并回退到主显示器时，忽略窗口残留的旧显示器缩放，
/// 直接使用目标显示器的缩放系数，避免按过期 DPI 误算最小/默认尺寸。
fn effective_scale_factor(
    window_scale: Option<f64>,
    monitor_scale: f64,
    used_fallback_monitor: bool,
) -> f64 {
    if used_fallback_monitor {
        monitor_scale
    } else {
        window_scale.unwrap_or(monitor_scale)
    }
}

/// 窗口状态恢复后、首次显示或从托盘唤回时调用。
pub fn fit_to_work_area<R: Runtime>(window: &WebviewWindow<R>) {
    // 不把最小化的临时尺寸当成损坏；最大化 / 全屏窗口由系统负责。
    if window.is_minimized().unwrap_or(false)
        || window.is_maximized().unwrap_or(false)
        || window.is_fullscreen().unwrap_or(false)
    {
        return;
    }
    let (Ok(size), Ok(inner)) = (window.outer_size(), window.inner_size()) else {
        return;
    };
    let (monitor, used_fallback_monitor) = match window.current_monitor().ok().flatten() {
        Some(monitor) => (monitor, false),
        None => match window.primary_monitor().ok().flatten() {
            Some(monitor) => (monitor, true),
            None => return,
        },
    };
    let work = monitor.work_area();
    let current = WindowGeometry {
        // 位置不可用只跳过位置修正，仍恢复异常尺寸。
        position: window.outer_position().ok(),
        size,
    };
    let work = Rect {
        x: work.position.x,
        y: work.position.y,
        width: work.size.width,
        height: work.size.height,
    };

    let Some(config) = window
        .app_handle()
        .config()
        .app
        .windows
        .iter()
        .find(|config| config.label == window.label())
    else {
        return;
    };
    let scale = effective_scale_factor(
        window.scale_factor().ok(),
        monitor.scale_factor(),
        used_fallback_monitor,
    );
    let frame = PhysicalSize::new(
        size.width.saturating_sub(inner.width),
        size.height.saturating_sub(inner.height),
    );
    let (minimum, default) = size_bounds(config, scale, frame);
    let Some(fitted) = fit_into(current, work, minimum, default) else {
        return;
    };
    // 先移动位置再应用尺寸：Windows 混合 DPI 多屏下 `set_position` 跨屏后会触发
    // `WM_DPICHANGED` 重新缩放窗口，把 `set_size` 放在后面可确保最终尺寸精确。
    let position_changed = fitted.position != current.position;
    if let Some(position) = fitted.position {
        if position_changed {
            if let Err(error) = window.set_position(position) {
                log::warn!("修正主窗口位置失败: {error}");
                return;
            }
        }
    }
    if fitted.size != current.size || (used_fallback_monitor && position_changed) {
        // set_size 接收内容区尺寸；同时支持放大和缩小，避免无符号减法下溢。
        if let Err(error) = window.set_size(PhysicalSize::new(
            fitted.size.width.saturating_sub(frame.width).max(1),
            fitted.size.height.saturating_sub(frame.height).max(1),
        )) {
            log::warn!("修正主窗口尺寸失败: {error}");
            return;
        }
    }
    log::info!("已请求修正主窗口: {current:?} -> {fitted:?} (工作区 {work:?}, 缩放 {scale})");
}

// Cache only E_INVALIDARG for our fixed, well-formed attribute/value pairs:
// older Windows versions do not implement every DWM attribute. Other failures
// (including transient composition/handle errors) must remain visible/retryable.
#[cfg(any(target_os = "windows", test))]
pub(crate) fn apply_supported_dwm_attribute(
    unsupported: &std::sync::Mutex<bool>,
    name: &str,
    apply: impl FnOnce() -> i32,
) {
    let mut unsupported = unsupported.lock().unwrap_or_else(|e| e.into_inner());
    if *unsupported {
        return;
    }
    let result = apply();
    if result == -2147024809 {
        *unsupported = true;
        log::debug!("Windows DWM 属性不受支持，停止重试 {name}: HRESULT={result}");
    } else if result < 0 {
        log::warn!("Windows DWM {name}失败: HRESULT={result}");
    }
}

#[cfg(target_os = "windows")]
pub(crate) fn apply_windows_rounded_corners(window: &tauri::WebviewWindow) {
    use windows_sys::Win32::Graphics::Dwm::{
        DwmSetWindowAttribute, DWMNCRP_DISABLED, DWMWA_BORDER_COLOR, DWMWA_COLOR_NONE,
        DWMWA_NCRENDERING_POLICY, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
    };
    use windows_sys::Win32::Graphics::Gdi::{CreateRoundRectRgn, DeleteObject, SetWindowRgn};

    let Ok(hwnd) = window.hwnd() else {
        log::warn!("无法取得主窗口句柄，未应用 Windows 圆角");
        return;
    };
    let preference = DWMWCP_ROUND;
    static CORNER_UNSUPPORTED: std::sync::Mutex<bool> = std::sync::Mutex::new(false);
    apply_supported_dwm_attribute(&CORNER_UNSUPPORTED, "圆角设置", || unsafe {
        DwmSetWindowAttribute(
            hwnd.0 as _,
            DWMWA_WINDOW_CORNER_PREFERENCE as u32,
            (&preference as *const i32).cast(),
            std::mem::size_of_val(&preference) as u32,
        )
    });

    // A transparent borderless window otherwise keeps DWM's non-client drop
    // shadow even when Tauri's `shadow` option is disabled. The window region
    // below owns the visible rounded outline, so non-client rendering is not
    // needed and would only add a dark halo outside the app surface.
    let nc_rendering_policy = DWMNCRP_DISABLED;
    static NC_UNSUPPORTED: std::sync::Mutex<bool> = std::sync::Mutex::new(false);
    apply_supported_dwm_attribute(&NC_UNSUPPORTED, "关闭非客户区渲染", || unsafe {
        DwmSetWindowAttribute(
            hwnd.0 as _,
            DWMWA_NCRENDERING_POLICY as u32,
            (&nc_rendering_policy as *const i32).cast(),
            std::mem::size_of_val(&nc_rendering_policy) as u32,
        )
    });

    let border_color = DWMWA_COLOR_NONE;
    static BORDER_UNSUPPORTED: std::sync::Mutex<bool> = std::sync::Mutex::new(false);
    apply_supported_dwm_attribute(&BORDER_UNSUPPORTED, "关闭强调边框", || unsafe {
        DwmSetWindowAttribute(
            hwnd.0 as _,
            DWMWA_BORDER_COLOR as u32,
            (&border_color as *const u32).cast(),
            std::mem::size_of_val(&border_color) as u32,
        )
    });

    // Let Tauri keep the native resize/minimize/maximize capabilities.
    // A maximized window must fill its work area without rounded clipping.
    if window.is_maximized().unwrap_or(false) {
        unsafe { SetWindowRgn(hwnd.0 as _, std::ptr::null_mut(), 1) };
        return;
    }

    // Windows 10 and some borderless/transparent window configurations ignore
    // DWMWA_WINDOW_CORNER_PREFERENCE. A real window region keeps the portable
    // build rounded on those systems as well, and is recalculated on resize.
    let Ok(size) = window.outer_size() else {
        log::warn!("无法取得主窗口尺寸，未应用 Windows 兼容圆角");
        return;
    };
    let scale_factor = window.scale_factor().unwrap_or(1.0);
    let diameter = (32.0 * scale_factor).round().max(1.0) as i32;
    // GDI excludes the right/bottom bounds. Keep the region aligned with the
    // actual viewport; adding a pixel shifts the bottom/right corner arcs.
    let region = unsafe {
        CreateRoundRectRgn(
            0,
            0,
            size.width as i32,
            size.height as i32,
            diameter,
            diameter,
        )
    };
    if region.is_null() {
        log::warn!("创建 Windows 兼容圆角区域失败");
        return;
    }

    // SetWindowRgn owns the region after success; only delete it on failure.
    if unsafe { SetWindowRgn(hwnd.0 as _, region, 1) } == 0 {
        unsafe { DeleteObject(region as _) };
        log::warn!("应用 Windows 兼容圆角区域失败");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn rect(x: i32, y: i32, width: u32, height: u32) -> Rect {
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    const fn geometry(x: i32, y: i32, width: u32, height: u32) -> WindowGeometry {
        WindowGeometry {
            position: Some(PhysicalPosition::new(x, y)),
            size: PhysicalSize::new(width, height),
        }
    }

    // 1920×1080 显示器，底部 48px 任务栏
    const WORK: Rect = rect(0, 0, 1920, 1032);
    const MINIMUM: PhysicalSize<u32> = PhysicalSize::new(960, 640);
    const DEFAULT: PhysicalSize<u32> = PhysicalSize::new(1140, 816);

    fn windows_size_bounds(
        scale: f64,
        frame: PhysicalSize<u32>,
    ) -> (PhysicalSize<u32>, PhysicalSize<u32>) {
        let config: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.windows.conf.json")).unwrap();
        let window = serde_json::from_value(config["app"]["windows"][0].clone()).unwrap();
        size_bounds(&window, scale, frame)
    }

    #[test]
    fn system_minimum_window_with_shadow_insets_is_left_alone() {
        let work = rect(0, 0, 3840, 2160);
        for (scale, frame_width, frame_height) in
            [(1.0, 16, 9), (1.25, 20, 11), (1.5, 24, 14), (2.0, 32, 18)]
        {
            let frame = PhysicalSize::new(frame_width, frame_height);
            let (minimum, default) = windows_size_bounds(scale, frame);
            // Windows 的无边框最小整窗不包含 WM_NCCALCSIZE 扣掉的阴影 inset。
            let system_minimum = LogicalSize::new(960.0, 640.0).to_physical::<u32>(scale);
            for size in [
                system_minimum,
                PhysicalSize::new(system_minimum.width, default.height),
                PhysicalSize::new(default.width, system_minimum.height),
                PhysicalSize::new(
                    system_minimum.width + frame.width,
                    system_minimum.height + frame.height,
                ),
            ] {
                for position in [Some(PhysicalPosition::new(100, 100)), None] {
                    assert_eq!(
                        fit_into(WindowGeometry { position, size }, work, minimum, default),
                        None,
                        "normal minimum window changed at scale {scale}, size {size:?}",
                    );
                }
            }
        }
    }

    #[test]
    fn undersized_dimensions_with_shadow_insets_still_recover() {
        let (minimum, default) = windows_size_bounds(1.25, PhysicalSize::new(20, 11));
        assert_eq!(minimum, PhysicalSize::new(1200, 800));
        assert_eq!(default, PhysicalSize::new(1445, 1031));
        for (width, height, expected_width, expected_height) in [
            (180, 30, 1445, 1031),
            (0, 0, 1445, 1031),
            (1199, 900, 1445, 900),
            (1500, 799, 1500, 1031),
        ] {
            for position in [Some(PhysicalPosition::new(100, 1)), None] {
                assert_eq!(
                    fit_into(
                        WindowGeometry {
                            position,
                            size: PhysicalSize::new(width, height),
                        },
                        WORK,
                        minimum,
                        default,
                    ),
                    Some(WindowGeometry {
                        position,
                        size: PhysicalSize::new(expected_width, expected_height),
                    }),
                );
            }
        }
    }

    #[test]
    fn corrupted_saved_strip_recovers_to_default_size() {
        // #9496: a nonzero strip inside the work area must not survive restoration.
        for (width, height) in [(180, 30), (0, 0), (1, 1)] {
            assert_eq!(
                fit_into(geometry(100, 100, width, height), WORK, MINIMUM, DEFAULT),
                Some(geometry(100, 100, 1140, 816))
            );
        }
    }

    #[test]
    fn unavailable_position_does_not_block_size_recovery() {
        for (width, height, expected_width, expected_height) in [
            (180, 30, 1140, 816),
            (0, 0, 1140, 816),
            (1400, 30, 1400, 816),
            (30, 800, 1140, 800),
            (2400, 1400, 1920, 1032),
        ] {
            let current = WindowGeometry {
                position: None,
                size: PhysicalSize::new(width, height),
            };
            assert_eq!(
                fit_into(current, WORK, MINIMUM, DEFAULT),
                Some(WindowGeometry {
                    position: None,
                    size: PhysicalSize::new(expected_width, expected_height),
                }),
            );
        }
    }

    #[test]
    fn normal_size_without_position_is_left_alone() {
        let current = WindowGeometry {
            position: None,
            size: PhysicalSize::new(1400, 800),
        };
        assert_eq!(fit_into(current, WORK, MINIMUM, DEFAULT), None);
    }

    #[test]
    fn small_work_area_without_position_is_stable_after_recovery() {
        let work = rect(-800, 100, 800, 500);
        let current = WindowGeometry {
            position: None,
            size: PhysicalSize::new(180, 30),
        };
        let recovered = fit_into(current, work, MINIMUM, DEFAULT).unwrap();
        assert_eq!(
            recovered,
            WindowGeometry {
                position: None,
                size: PhysicalSize::new(800, 500),
            },
        );
        assert_eq!(fit_into(recovered, work, MINIMUM, DEFAULT), None);
    }

    #[test]
    fn unavailable_work_area_without_position_does_not_collapse_the_window() {
        let current = WindowGeometry {
            position: None,
            size: PhysicalSize::new(180, 30),
        };
        for work in [rect(0, 0, 0, 1032), rect(0, 0, 1920, 0)] {
            assert_eq!(fit_into(current, work, MINIMUM, DEFAULT), None);
        }
    }

    #[test]
    fn window_inside_the_work_area_is_left_alone() {
        assert_eq!(
            fit_into(geometry(100, 100, 1000, 650), WORK, MINIMUM, DEFAULT),
            None
        );
        assert_eq!(
            fit_into(geometry(0, 0, 1920, 1032), WORK, MINIMUM, DEFAULT),
            None
        );
    }

    #[test]
    fn window_under_the_taskbar_moves_up() {
        // #9206：窗口底部压在任务栏下 100px
        assert_eq!(
            fit_into(geometry(300, 482, 1000, 650), WORK, MINIMUM, DEFAULT),
            Some(geometry(300, 382, 1000, 650))
        );
    }

    #[test]
    fn window_past_the_left_and_top_edges_moves_in() {
        assert_eq!(
            fit_into(geometry(-200, -40, 1000, 650), WORK, MINIMUM, DEFAULT),
            Some(geometry(0, 0, 1000, 650))
        );
    }

    #[test]
    fn window_larger_than_the_work_area_shrinks_to_it() {
        // 在更大的显示器上保存了尺寸，之后换成小屏
        assert_eq!(
            fit_into(geometry(50, 50, 2400, 1400), WORK, MINIMUM, DEFAULT),
            Some(geometry(0, 0, 1920, 1032))
        );
    }

    #[test]
    fn secondary_monitor_with_negative_coordinates() {
        // 主屏左侧的副屏，任务栏在左边 60px
        let work = rect(-1860, 0, 1860, 1080);
        assert_eq!(
            fit_into(geometry(-1950, 200, 1000, 650), work, MINIMUM, DEFAULT),
            Some(geometry(-1860, 200, 1000, 650))
        );
        assert_eq!(
            fit_into(geometry(-1500, 200, 1000, 650), work, MINIMUM, DEFAULT),
            None
        );
    }

    #[test]
    fn only_the_corrupted_dimension_is_reset() {
        assert_eq!(
            fit_into(geometry(100, 100, 1400, 30), WORK, MINIMUM, DEFAULT),
            Some(geometry(100, 100, 1400, 816))
        );
        assert_eq!(
            fit_into(geometry(100, 100, 30, 800), WORK, MINIMUM, DEFAULT),
            Some(geometry(100, 100, 1140, 800))
        );
    }

    #[test]
    fn recovered_window_near_screen_edge_moves_back_into_work_area() {
        assert_eq!(
            fit_into(geometry(1700, 950, 180, 30), WORK, MINIMUM, DEFAULT),
            Some(geometry(780, 216, 1140, 816))
        );
    }

    #[test]
    fn logical_bounds_account_for_dpi_and_window_frame() {
        let frame = PhysicalSize::new(16, 39);
        let (minimum, default) = windows_size_bounds(1.5, frame);
        assert_eq!(minimum, PhysicalSize::new(1440, 960));
        assert_eq!(default, PhysicalSize::new(1726, 1263));
        assert_eq!(
            fit_into(geometry(100, 100, 180, 30), WORK, minimum, default),
            Some(geometry(100, 0, 1726, 1032))
        );
        assert_eq!(
            fit_into(geometry(100, 0, 1726, 1032), WORK, minimum, default),
            None
        );
    }

    #[test]
    fn work_area_smaller_than_minimum_is_stable_after_recovery() {
        let work = rect(0, 0, 800, 500);
        let recovered = fit_into(geometry(100, 100, 180, 30), work, MINIMUM, DEFAULT).unwrap();
        assert_eq!(recovered, geometry(0, 0, 800, 500));
        assert_eq!(fit_into(recovered, work, MINIMUM, DEFAULT), None);
    }

    #[test]
    fn unavailable_work_area_does_not_collapse_the_window() {
        for work in [rect(0, 0, 0, 1032), rect(0, 0, 1920, 0)] {
            assert_eq!(
                fit_into(geometry(100, 100, 1140, 816), work, MINIMUM, DEFAULT),
                None
            );
        }
    }

    #[test]
    fn off_screen_monitor_fallback_uses_target_monitor_scale_factor() {
        assert_eq!(effective_scale_factor(Some(2.0), 1.0, true), 1.0);
        assert_eq!(effective_scale_factor(Some(1.5), 1.0, false), 1.5);
        assert_eq!(effective_scale_factor(None, 1.25, false), 1.25);
    }
}
