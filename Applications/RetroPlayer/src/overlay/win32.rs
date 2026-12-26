use super::surface::{
    DisplayMetrics, OverlayRect, OverlaySurface, WakeupHandle, apply_tray_protrusion,
};
use crate::theme::OverlayThemeColors;
use std::ffi::c_void;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, SIZE, S_OK, WPARAM};
use windows_sys::Win32::Graphics::Dwm::{
    DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetColorizationColor, DwmGetWindowAttribute,
};
use windows_sys::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
    CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC,
    GetMonitorInfoW, HBITMAP, HDC, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromPoint,
    ReleaseDC, SelectObject,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
use windows_sys::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForWindow, SetProcessDpiAwarenessContext,
};
use windows_sys::Win32::UI::Shell::{ABM_GETSTATE, ABS_AUTOHIDE, APPBARDATA, SHAppBarMessage};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CS_HREDRAW, CS_VREDRAW, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    FindWindowW, GWLP_USERDATA, GetClassNameW, GetForegroundWindow, GetWindowLongPtrW,
    GetWindowRect, HWND_TOPMOST, IsWindowVisible, MSG, MWMO_INPUTAVAILABLE,
    MsgWaitForMultipleObjectsEx, PM_REMOVE, PeekMessageW, PostMessageW, PostQuitMessage,
    QS_ALLINPUT, RegisterClassExW, SW_HIDE, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOSIZE, SetWindowLongPtrW, SetWindowPos, ShowWindow, TranslateMessage, ULW_ALPHA,
    UpdateLayeredWindow, WM_APP, WM_DESTROY, WM_DWMCOLORIZATIONCOLORCHANGED, WM_QUIT,
    WM_SETTINGCHANGE, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

const WM_WAKEUP: u32 = WM_APP + 1;

struct Win32Wakeup {
    hwnd: isize,
}

impl WakeupHandle for Win32Wakeup {
    fn wake(&self) {
        unsafe {
            let _ = PostMessageW(self.hwnd as HWND, WM_WAKEUP, 0, 0);
        }
    }
}

pub struct Win32Surface {
    hwnd: HWND,
    visible: bool,
}

impl Win32Surface {
    pub fn new() -> anyhow::Result<Self> {
        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let hinstance = GetModuleHandleW(std::ptr::null());
            let class_name: Vec<u16> = "RetroPlayerLyricsOverlay\0".encode_utf16().collect();
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(wnd_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinstance,
                hIcon: std::ptr::null_mut(),
                hCursor: std::ptr::null_mut(),
                hbrBackground: std::ptr::null_mut(),
                lpszMenuName: std::ptr::null(),
                lpszClassName: class_name.as_ptr(),
                hIconSm: std::ptr::null_mut(),
            };
            RegisterClassExW(&wc);

            let hwnd = CreateWindowExW(
                WS_EX_TOPMOST
                    | WS_EX_LAYERED
                    | WS_EX_TRANSPARENT
                    | WS_EX_NOACTIVATE
                    | WS_EX_TOOLWINDOW,
                class_name.as_ptr(),
                class_name.as_ptr(),
                WS_POPUP,
                0,
                0,
                1,
                1,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                hinstance,
                std::ptr::null(),
            );
            anyhow::ensure!(!hwnd.is_null(), "CreateWindowExW failed for lyrics overlay");
            Ok(Self {
                hwnd,
                visible: false,
            })
        }
    }
}

impl Drop for Win32Surface {
    fn drop(&mut self) {
        if !self.hwnd.is_null() {
            unsafe {
                let _ = DestroyWindow(self.hwnd);
            }
            self.hwnd = std::ptr::null_mut();
        }
    }
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        match msg {
            WM_SETTINGCHANGE | WM_DWMCOLORIZATIONCOLORCHANGED => {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 1);
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

fn abgr_dword_to_rgba(v: u32) -> [u8; 4] {
    [
        (v & 0xFF) as u8,
        ((v >> 8) & 0xFF) as u8,
        ((v >> 16) & 0xFF) as u8,
        255,
    ]
}

fn argb_dword_to_rgba(v: u32) -> [u8; 4] {
    [
        ((v >> 16) & 0xFF) as u8,
        ((v >> 8) & 0xFF) as u8,
        (v & 0xFF) as u8,
        255,
    ]
}

fn read_hkcu_dword(subkey: &str, value_name: &str) -> Option<u32> {
    let subkey_w: Vec<u16> = subkey.encode_utf16().chain(std::iter::once(0)).collect();
    let value_w: Vec<u16> = value_name.encode_utf16().chain(std::iter::once(0)).collect();
    let mut data: u32 = 0;
    let mut size: u32 = std::mem::size_of::<u32>() as u32;
    let err = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            subkey_w.as_ptr(),
            value_w.as_ptr(),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            &mut data as *mut u32 as *mut c_void,
            &mut size,
        )
    };
    if err == 0 && size == std::mem::size_of::<u32>() as u32 {
        Some(data)
    } else {
        None
    }
}

fn query_dwm_colorization_rgba() -> Option<[u8; 4]> {
    unsafe {
        let mut color: u32 = 0;
        let mut opaque: i32 = 0;
        if DwmGetColorizationColor(&mut color, &mut opaque) == S_OK {
            Some(argb_dword_to_rgba(color))
        } else {
            None
        }
    }
}

fn query_windows_os_theme() -> OverlayThemeColors {
    let is_light = read_hkcu_dword(
        r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize",
        "AppsUseLightTheme",
    )
    .is_some_and(|v| v != 0);

    let accent = read_hkcu_dword(r"Software\Microsoft\Windows\DWM", "AccentColor")
        .map(abgr_dword_to_rgba)
        .or_else(query_dwm_colorization_rgba)
        .unwrap_or(if is_light {
            [0, 103, 192, 255]
        } else {
            [90, 165, 255, 255]
        });

    OverlayThemeColors::from_os(is_light, accent)
}

fn rect_to_overlay(r: RECT) -> OverlayRect {
    OverlayRect {
        left: r.left,
        top: r.top,
        right: r.right,
        bottom: r.bottom,
    }
}

fn foreground_covers_monitor(full: OverlayRect) -> bool {
    unsafe {
        let fg = GetForegroundWindow();
        if fg.is_null() || IsWindowVisible(fg) == 0 {
            return false;
        }
        let mut buf = [0u16; 64];
        let len = GetClassNameW(fg, buf.as_mut_ptr(), buf.len() as i32);
        if len > 0 {
            let cls = String::from_utf16_lossy(&buf[..len as usize]);
            if matches!(
                cls.as_str(),
                "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd"
            ) {
                return false;
            }
        }
        let mut r: RECT = std::mem::zeroed();
        if DwmGetWindowAttribute(
            fg,
            DWMWA_EXTENDED_FRAME_BOUNDS as u32,
            &mut r as *mut RECT as *mut c_void,
            std::mem::size_of::<RECT>() as u32,
        ) != S_OK
            && GetWindowRect(fg, &mut r) == 0
        {
            return false;
        }
        r.left <= full.left + 2
            && r.top <= full.top + 2
            && r.right >= full.right - 2
            && r.bottom >= full.bottom - 2
    }
}

impl OverlaySurface for Win32Surface {
    fn display_metrics(&self, avoid_taskbar: bool) -> DisplayMetrics {
        unsafe {
            let hmon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
            let mut mi: MONITORINFO = std::mem::zeroed();
            mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
            GetMonitorInfoW(hmon, &mut mi);
            let full = rect_to_overlay(mi.rcMonitor);
            let dpi = GetDpiForWindow(self.hwnd).max(96) as f32 / 96.0;

            let work = if !avoid_taskbar || foreground_covers_monitor(full) {
                full
            } else {
                let mut abd: APPBARDATA = std::mem::zeroed();
                abd.cbSize = std::mem::size_of::<APPBARDATA>() as u32;
                let state = SHAppBarMessage(ABM_GETSTATE, &mut abd);
                if (state & ABS_AUTOHIDE as usize) != 0 {
                    let tray_cls: Vec<u16> = "Shell_TrayWnd\0".encode_utf16().collect();
                    let tray = FindWindowW(tray_cls.as_ptr(), std::ptr::null());
                    if !tray.is_null() {
                        let mut tr: RECT = std::mem::zeroed();
                        if GetWindowRect(tray, &mut tr) != 0 {
                            apply_tray_protrusion(full, rect_to_overlay(tr))
                        } else {
                            full
                        }
                    } else {
                        full
                    }
                } else {
                    rect_to_overlay(mi.rcWork)
                }
            };

            DisplayMetrics {
                full_rect: full,
                work_rect: work,
                dpi_scale: dpi,
            }
        }
    }

    fn present(
        &mut self,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
        premul_rgba: &[u8],
    ) -> anyhow::Result<()> {
        let w = width as i32;
        let h = height as i32;
        anyhow::ensure!(w > 0 && h > 0, "Invalid overlay surface dimensions");
        unsafe {
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB,
                    biSizeImage: 0,
                    biXPelsPerMeter: 0,
                    biYPelsPerMeter: 0,
                    biClrUsed: 0,
                    biClrImportant: 0,
                },
                bmiColors: [std::mem::zeroed(); 1],
            };
            let screen_dc: HDC = GetDC(std::ptr::null_mut());
            let mem_dc: HDC = CreateCompatibleDC(screen_dc);
            let mut bits: *mut c_void = std::ptr::null_mut();
            let hbm: HBITMAP = CreateDIBSection(
                screen_dc,
                &bmi,
                DIB_RGB_COLORS,
                &mut bits,
                std::ptr::null_mut(),
                0,
            );
            if !hbm.is_null() && !bits.is_null() {
                let old = SelectObject(mem_dc, hbm);
                let dst = std::slice::from_raw_parts_mut(bits as *mut u8, (w * h * 4) as usize);
                for (d, s) in dst.chunks_exact_mut(4).zip(premul_rgba.chunks_exact(4)) {
                    d[0] = s[2];
                    d[1] = s[1];
                    d[2] = s[0];
                    d[3] = s[3];
                }
                let pt_dst = POINT { x, y };
                let size = SIZE { cx: w, cy: h };
                let pt_src = POINT { x: 0, y: 0 };
                let blend = BLENDFUNCTION {
                    BlendOp: AC_SRC_OVER as u8,
                    BlendFlags: 0,
                    SourceConstantAlpha: 255,
                    AlphaFormat: AC_SRC_ALPHA as u8,
                };
                UpdateLayeredWindow(
                    self.hwnd,
                    screen_dc,
                    &pt_dst,
                    &size,
                    mem_dc,
                    &pt_src,
                    0,
                    &blend,
                    ULW_ALPHA,
                );
                SelectObject(mem_dc, old);
                DeleteObject(hbm);
            }
            DeleteDC(mem_dc);
            ReleaseDC(std::ptr::null_mut(), screen_dc);

            if !self.visible {
                ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
                self.visible = true;
            }
            SetWindowPos(
                self.hwnd,
                HWND_TOPMOST,
                x,
                y,
                w,
                h,
                SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
            );
        }
        Ok(())
    }

    fn hide(&mut self) -> anyhow::Result<()> {
        if self.visible {
            unsafe {
                ShowWindow(self.hwnd, SW_HIDE);
            }
            self.visible = false;
        }
        Ok(())
    }

    fn step(&mut self, wait_ms: u32) -> bool {
        unsafe {
            let mut msg: MSG = std::mem::zeroed();
            while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                if msg.message == WM_QUIT {
                    return false;
                }
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            MsgWaitForMultipleObjectsEx(
                0,
                std::ptr::null(),
                wait_ms,
                QS_ALLINPUT,
                MWMO_INPUTAVAILABLE,
            );
            while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                if msg.message == WM_QUIT {
                    return false;
                }
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            true
        }
    }

    fn wakeup_handle(&self) -> Box<dyn WakeupHandle> {
        Box::new(Win32Wakeup {
            hwnd: self.hwnd as isize,
        })
    }

    fn os_theme_colors(&mut self) -> Option<OverlayThemeColors> {
        Some(query_windows_os_theme())
    }

    fn take_theme_changed(&mut self) -> bool {
        unsafe {
            if GetWindowLongPtrW(self.hwnd, GWLP_USERDATA) != 0 {
                SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
                true
            } else {
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_dword_color_byte_order_conversions() {
        // HKCU\Software\Microsoft\Windows\DWM\AccentColor uses 0xAABBGGRR
        assert_eq!(abgr_dword_to_rgba(0xFF0000FF), [255, 0, 0, 255]);
        assert_eq!(abgr_dword_to_rgba(0xFFD77800), [0, 120, 215, 255]);

        // DwmGetColorizationColor uses 0xAARRGGBB
        assert_eq!(argb_dword_to_rgba(0xFFFF0000), [255, 0, 0, 255]);
        assert_eq!(argb_dword_to_rgba(0xFF0078D7), [0, 120, 215, 255]);
    }

    #[test]
    fn test_query_windows_os_theme_reads_valid_palette() {
        let colors = query_windows_os_theme();
        assert_eq!(colors.primary[3], 255);
        assert_eq!(colors.secondary[3], 255);
        assert_eq!(colors.accent[3], 255);
        assert_eq!(colors.card_bg[3], 255);
        assert!(colors.card_border[3] > 0);
    }
}
