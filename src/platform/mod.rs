pub mod floating_bar;
pub mod native_floating_bar;
pub mod single_instance;
pub mod tray;
pub mod window_state;

#[cfg(target_os = "windows")]
pub(crate) mod gdi {
    use std::ffi::c_void;
    use std::mem;
    use std::ptr;
    use windows_sys::Win32::Graphics::Gdi::{
        CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, ReleaseDC,
        SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ,
    };

    /// 32 位自顶向下 DIBSection 离屏表面 RAII 守卫，自动恢复旧位图并释放 GDI 句柄防泄漏
    pub(crate) struct TopDownDibSection {
        screen_dc: HDC,
        mem_dc: HDC,
        hbmp: HBITMAP,
        old_bmp: HGDIOBJ,
        bits: *mut u8,
        byte_len: usize,
    }

    impl TopDownDibSection {
        pub(crate) unsafe fn new(width: i32, height: i32) -> Option<Self> {
            if width <= 0 || height <= 0 {
                return None;
            }
            let byte_len = (width as usize).checked_mul(height as usize)?.checked_mul(4)?;
            let screen_dc = GetDC(ptr::null_mut());
            if screen_dc.is_null() {
                return None;
            }
            let mem_dc = CreateCompatibleDC(screen_dc);
            if mem_dc.is_null() {
                ReleaseDC(ptr::null_mut(), screen_dc);
                return None;
            }

            let mut bmi: BITMAPINFO = mem::zeroed();
            bmi.bmiHeader = BITMAPINFOHEADER {
                biSize: mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height, // 负值表示自顶向下扫描行序
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                biSizeImage: 0,
                biXPelsPerMeter: 0,
                biYPelsPerMeter: 0,
                biClrUsed: 0,
                biClrImportant: 0,
            };

            let mut bits_ptr: *mut c_void = ptr::null_mut();
            let hbmp = CreateDIBSection(
                mem_dc,
                &bmi,
                DIB_RGB_COLORS,
                &mut bits_ptr,
                ptr::null_mut(),
                0,
            );
            if hbmp.is_null() || bits_ptr.is_null() {
                if !hbmp.is_null() {
                    DeleteObject(hbmp);
                }
                DeleteDC(mem_dc);
                ReleaseDC(ptr::null_mut(), screen_dc);
                return None;
            }

            let old_bmp = SelectObject(mem_dc, hbmp);
            Some(Self {
                screen_dc,
                mem_dc,
                hbmp,
                old_bmp,
                bits: bits_ptr as *mut u8,
                byte_len,
            })
        }

        pub(crate) fn screen_dc(&self) -> HDC {
            self.screen_dc
        }

        pub(crate) fn mem_dc(&self) -> HDC {
            self.mem_dc
        }

        pub(crate) fn pixels(&self) -> &[u8] {
            unsafe { std::slice::from_raw_parts(self.bits, self.byte_len) }
        }

        pub(crate) fn pixels_mut(&mut self) -> &mut [u8] {
            unsafe { std::slice::from_raw_parts_mut(self.bits, self.byte_len) }
        }
    }

    impl Drop for TopDownDibSection {
        fn drop(&mut self) {
            unsafe {
                SelectObject(self.mem_dc, self.old_bmp);
                DeleteObject(self.hbmp);
                DeleteDC(self.mem_dc);
                ReleaseDC(ptr::null_mut(), self.screen_dc);
            }
        }
    }
}
