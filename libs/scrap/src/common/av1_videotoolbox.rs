use super::yuv_to_rgb_matrices;
use crate::{ImageFormat, ImageRgb, NV12ToARGBMatrix, NV21ToARGBMatrix, YuvConstants};
use hbb_common::{bail, ResultType};
use std::{
    convert::TryFrom,
    ffi::c_void,
    os::raw::c_int,
    ptr::NonNull,
};

type Nv12ToRgb = unsafe extern "C" fn(
    *const u8,
    c_int,
    *const u8,
    c_int,
    *mut u8,
    c_int,
    *const YuvConstants,
    c_int,
    c_int,
) -> c_int;

#[repr(C)]
struct DecodedFrame {
    y: *const u8,
    uv: *const u8,
    y_stride: c_int,
    uv_stride: c_int,
    width: c_int,
    height: c_int,
    full_range: c_int,
    colorspace: c_int,
}

impl DecodedFrame {
    fn copy_to_rgb(&self, rgb: &mut ImageRgb) -> ResultType<()> {
        let (matrix, mirrored) = yuv_to_rgb_matrices(self.colorspace, self.full_range != 0);
        // libyuv's NV21 matrix converter swaps the chroma and RGB channels
        // when paired with the mirrored matrix, producing ABGR from NV12.
        let (convert, matrix): (Nv12ToRgb, _) = match rgb.fmt() {
            ImageFormat::ARGB => (NV12ToARGBMatrix, matrix),
            ImageFormat::ABGR => (NV21ToARGBMatrix, mirrored),
            _ => bail!("Unsupported AV1 output format: {:?}", rgb.fmt()),
        };
        let width = self.width as usize;
        let height = self.height as usize;
        let alignment = rgb.align().max(1);
        let stride = c_int::try_from((width * 4).div_ceil(alignment) * alignment)?;
        let bytes = height * stride as usize;
        if bytes > rgb.raw.len() {
            rgb.raw.try_reserve_exact(bytes - rgb.raw.len())?;
        }
        rgb.raw.resize(bytes, 0);
        let converted = unsafe {
            convert(
                self.y,
                self.y_stride,
                self.uv,
                self.uv_stride,
                rgb.raw.as_mut_ptr(),
                stride,
                matrix,
                self.width,
                self.height,
            )
        };
        if converted != 0 {
            bail!("Could not convert the VideoToolbox AV1 frame ({converted})");
        }
        rgb.w = width;
        rgb.h = height;
        Ok(())
    }
}

extern "C" {
    fn scrap_av1_videotoolbox_open() -> *mut c_void;
    fn scrap_av1_videotoolbox_free(decoder: *mut c_void);
    fn scrap_av1_videotoolbox_decode(
        decoder: *mut c_void,
        data: *const u8,
        length: c_int,
        output: *mut DecodedFrame,
    ) -> c_int;
}

pub(super) struct Av1VideoToolbox {
    decoder: NonNull<c_void>,
    packets_without_image: u8,
}

// The decoder owns the FFmpeg context, and all operations require exclusive access.
unsafe impl Send for Av1VideoToolbox {}

impl Av1VideoToolbox {
    pub(super) fn open() -> Option<Self> {
        Some(Self {
            decoder: NonNull::new(unsafe { scrap_av1_videotoolbox_open() })?,
            packets_without_image: 0,
        })
    }

    pub(super) fn decode(&mut self, data: &[u8], rgb: &mut ImageRgb) -> ResultType<bool> {
        let mut output = std::mem::MaybeUninit::uninit();
        let result = unsafe {
            scrap_av1_videotoolbox_decode(
                self.decoder.as_ptr(),
                data.as_ptr(),
                c_int::try_from(data.len())?,
                output.as_mut_ptr(),
            )
        };
        if result < 0 {
            bail!("VideoToolbox could not decode the AV1 packet ({result})");
        }
        if result == 0 {
            self.packets_without_image += 1;
            if self.packets_without_image >= 4 {
                bail!("VideoToolbox produced no AV1 output after four packets");
            }
            return Ok(false);
        }
        self.packets_without_image = 0;
        // The decoder owns the two planes until the next packet or until it is dropped.
        unsafe { output.assume_init() }.copy_to_rgb(rgb)?;
        Ok(true)
    }
}

impl Drop for Av1VideoToolbox {
    fn drop(&mut self) {
        unsafe { scrap_av1_videotoolbox_free(self.decoder.as_ptr()) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::{BT2020_NCL_MATRIX, BT709_MATRIX, UNSPECIFIED_MATRIX};

    #[test]
    fn av1_nv12_preserves_the_buffer_range_and_channel_order() {
        let dark = [19; 4];
        let neutral = [128, 128];
        let mut frame = DecodedFrame {
            y: dark.as_ptr(),
            uv: neutral.as_ptr(),
            y_stride: 2,
            uv_stride: 2,
            width: 2,
            height: 2,
            full_range: 0,
            colorspace: UNSPECIFIED_MATRIX,
        };
        let mut argb = ImageRgb::new(ImageFormat::ARGB, 64);
        frame.copy_to_rgb(&mut argb).unwrap();
        assert!(argb.raw[0] < 5);
        frame.full_range = 1;
        frame.copy_to_rgb(&mut argb).unwrap();
        assert!((17..=21).contains(&argb.raw[0]));

        let red_y = [76; 4];
        let red_uv = [84, 255];
        frame.y = red_y.as_ptr();
        frame.uv = red_uv.as_ptr();
        let mut abgr = ImageRgb::new(ImageFormat::ABGR, 64);
        frame.copy_to_rgb(&mut argb).unwrap();
        frame.copy_to_rgb(&mut abgr).unwrap();
        assert!(argb.raw[2] > 240 && argb.raw[0] < 5);
        assert_eq!(
            &argb.raw[..4],
            &[abgr.raw[2], abgr.raw[1], abgr.raw[0], abgr.raw[3]]
        );
    }

    #[test]
    fn av1_nv12_uses_the_decoded_color_matrix() {
        let y = [80; 4];
        let uv = [150, 220];
        for (colorspace, [red, green, blue]) in [
            (UNSPECIFIED_MATRIX, [209, 7, 119]), // BT.601 fallback.
            (BT709_MATRIX, [225, 33, 121]),
            (BT2020_NCL_MATRIX, [216, 24, 121]),
        ] {
            let frame = DecodedFrame {
                y: y.as_ptr(),
                uv: uv.as_ptr(),
                y_stride: 2,
                uv_stride: 2,
                width: 2,
                height: 2,
                full_range: 1,
                colorspace,
            };
            for (format, expected) in [
                (ImageFormat::ARGB, [blue, green, red, 255]),
                (ImageFormat::ABGR, [red, green, blue, 255]),
            ] {
                let mut rgb = ImageRgb::new(format, 64);
                frame.copy_to_rgb(&mut rgb).unwrap();
                assert!(
                    rgb.raw[..4]
                        .iter()
                        .zip(expected)
                        .all(|(actual, expected)| actual.abs_diff(expected) <= 2),
                    "colorspace {colorspace}: expected {expected:?}, got {:?}",
                    &rgb.raw[..4]
                );
            }
        }
    }
}
