use std::{mem::size_of, ptr, slice};
use winapi::{
    shared::windef::{HBITMAP, HDC},
    um::wingdi::{
        BitBlt, CreateCompatibleDC, CreateDCW, CreateDIBSection, DeleteDC, DeleteObject, GdiFlush,
        SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, CAPTUREBLT, DIB_RGB_COLORS, HGDI_ERROR,
        RGBQUAD, SRCCOPY,
    },
};

const PIXEL_WIDTH: usize = 4;

pub struct CapturerGDI {
    screen_dc: HDC,
    dc: HDC,
    bmp: HBITMAP,
    pixels: *const u8,
    frame_len: usize,
    width: i32,
    height: i32,
}

impl CapturerGDI {
    pub fn new(name: &[u16], width: i32, height: i32) -> Result<Self, Box<dyn std::error::Error>> {
        if name.is_empty() {
            return Err("Empty display name".into());
        }
        let mut device = name.to_vec();
        device.push(0);
        let screen_dc =
            unsafe { CreateDCW(device.as_ptr(), ptr::null(), ptr::null(), ptr::null()) };
        Self::from_screen_dc(screen_dc, width, height)
    }

    fn from_screen_dc(
        screen_dc: HDC,
        width: i32,
        height: i32,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let mut capture = Self {
            screen_dc,
            dc: ptr::null_mut(),
            bmp: ptr::null_mut(),
            pixels: ptr::null(),
            frame_len: 0,
            width,
            height,
        };
        if capture.screen_dc.is_null() {
            return Err("Failed to create dc from monitor name".into());
        }
        if width <= 0 || height <= 0 {
            return Err("Invalid Windows capture dimensions".into());
        }
        capture.frame_len = (width as usize)
            .checked_mul(height as usize)
            .and_then(|pixels| pixels.checked_mul(PIXEL_WIDTH))
            .filter(|size| *size <= isize::MAX as usize)
            .ok_or("Windows capture dimensions are too large")?;
        unsafe {
            capture.dc = CreateCompatibleDC(screen_dc);
            if capture.dc.is_null() {
                return Err("Can't get a Windows display".into());
            }
            let bitmap = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as _,
                    biWidth: width,
                    // A top-down DIB matches the row order expected by the encoder.
                    biHeight: -height,
                    biPlanes: 1,
                    biBitCount: (8 * PIXEL_WIDTH) as _,
                    biCompression: BI_RGB,
                    biSizeImage: 0,
                    biXPelsPerMeter: 0,
                    biYPelsPerMeter: 0,
                    biClrUsed: 0,
                    biClrImportant: 0,
                },
                bmiColors: [RGBQUAD {
                    rgbBlue: 0,
                    rgbGreen: 0,
                    rgbRed: 0,
                    rgbReserved: 0,
                }],
            };

            let mut pixels = ptr::null_mut();
            capture.bmp = CreateDIBSection(
                capture.dc,
                &bitmap,
                DIB_RGB_COLORS,
                &mut pixels,
                ptr::null_mut(),
                0,
            );
            if capture.bmp.is_null() || pixels.is_null() {
                return Err("Can't create a Windows buffer".into());
            }
            let previous = SelectObject(capture.dc, capture.bmp as _);
            if previous.is_null() || previous == HGDI_ERROR {
                return Err("Can't select Windows buffer".into());
            }
            capture.pixels = pixels.cast();
        }
        Ok(capture)
    }

    pub fn frame(&self, data: &mut Vec<u8>) -> Result<(), Box<dyn std::error::Error>> {
        unsafe {
            let copied = BitBlt(
                self.dc,
                0,
                0,
                self.width,
                self.height,
                self.screen_dc,
                0,
                0,
                SRCCOPY | CAPTUREBLT,
            );
            // With a mapped DIB, drawing must finish before reading the pixel pointer.
            if copied == 0 || GdiFlush() == 0 {
                return Err("Failed to copy screen to Windows buffer".into());
            }
            data.resize(self.frame_len, 0);
            data.copy_from_slice(slice::from_raw_parts(self.pixels, self.frame_len));
            Ok(())
        }
    }
}

impl Drop for CapturerGDI {
    fn drop(&mut self) {
        unsafe {
            if !self.screen_dc.is_null() {
                DeleteDC(self.screen_dc);
            }
            if !self.dc.is_null() {
                DeleteDC(self.dc);
            }
            if !self.bmp.is_null() {
                DeleteObject(self.bmp as _);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use winapi::um::wingdi::{PatBlt, SetPixelV, BLACKNESS};

    #[test]
    fn gdi_captures_top_down_bgra_and_updates_after_a_redraw() {
        let (width, height) = (3, 2);
        let mut bitmap_info: BITMAPINFO = unsafe { std::mem::zeroed() };
        bitmap_info.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as _;
        bitmap_info.bmiHeader.biWidth = width;
        bitmap_info.bmiHeader.biHeight = -height;
        bitmap_info.bmiHeader.biPlanes = 1;
        bitmap_info.bmiHeader.biBitCount = 32;
        let source_dc = unsafe { CreateCompatibleDC(ptr::null_mut()) };
        let capture = CapturerGDI::from_screen_dc(source_dc, width, height).unwrap();
        let mut pixels = ptr::null_mut();
        let source_bitmap = unsafe {
            CreateDIBSection(
                source_dc,
                &bitmap_info,
                DIB_RGB_COLORS,
                &mut pixels,
                ptr::null_mut(),
                0,
            )
        };
        assert!(!source_bitmap.is_null());
        unsafe {
            let previous = SelectObject(source_dc, source_bitmap as _);
            assert!(!previous.is_null() && previous != HGDI_ERROR);
            assert_ne!(PatBlt(source_dc, 0, 0, width, height, BLACKNESS), 0);
            assert_ne!(SetPixelV(source_dc, 0, 0, 0x000000ff), 0);
            assert_ne!(SetPixelV(source_dc, 2, 1, 0x00ff0000), 0);
        }

        let mut frame = Vec::new();
        capture.frame(&mut frame).unwrap();
        assert_eq!(frame.len(), 24);
        assert_eq!(&frame[0..3], &[0, 0, 255]);
        assert_eq!(&frame[20..23], &[255, 0, 0]);
        assert_eq!(&frame[8..11], &[0, 0, 0]);

        assert_ne!(unsafe { SetPixelV(source_dc, 0, 0, 0x0000ff00) }, 0);
        capture.frame(&mut frame).unwrap();
        assert_eq!(&frame[0..3], &[0, 255, 0]);
        assert_eq!(&frame[20..23], &[255, 0, 0]);

        drop(capture);
        assert_ne!(unsafe { DeleteObject(source_bitmap as _) }, 0);
    }
}
