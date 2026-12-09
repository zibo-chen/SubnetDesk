use std::{
    ptr::{self, NonNull},
    slice,
};

use super::ffi::*;

pub struct Frame {
    surface: IOSurfaceRef,
    plane: NonNull<u8>,
    len: usize,
    stride: usize,
}

impl Frame {
    /// Retains the surface and acquires a read lock for the lifetime of the frame.
    ///
    /// # Safety
    /// A non-null `surface` must be a valid IOSurface for the duration of this call.
    pub unsafe fn new(surface: IOSurfaceRef) -> Option<Frame> {
        if surface.is_null() {
            return None;
        }
        CFRetain(surface);
        IOSurfaceIncrementUseCount(surface);
        if IOSurfaceLock(surface, SURFACE_LOCK_READ_ONLY, ptr::null_mut()) == 0 {
            if let Some(frame) = Self::from_locked_surface(surface) {
                return Some(frame);
            }
            IOSurfaceUnlock(surface, SURFACE_LOCK_READ_ONLY, ptr::null_mut());
        }
        IOSurfaceDecrementUseCount(surface);
        CFRelease(surface);
        None
    }

    unsafe fn from_locked_surface(surface: IOSurfaceRef) -> Option<Self> {
        let base = NonNull::new(IOSurfaceGetBaseAddress(surface).cast::<u8>())?;
        let plane = NonNull::new(IOSurfaceGetBaseAddressOfPlane(surface, 0).cast::<u8>())?;
        let stride = IOSurfaceGetBytesPerRowOfPlane(surface, 0);
        let len = stride.checked_mul(IOSurfaceGetHeightOfPlane(surface, 0))?;
        let offset = (plane.as_ptr() as usize).checked_sub(base.as_ptr() as usize)?;
        if len == 0
            || len > isize::MAX as usize
            || offset.checked_add(len)? > IOSurfaceGetAllocSize(surface)
        {
            return None;
        }
        Some(Self {
            surface,
            plane,
            len,
            stride,
        })
    }

    pub fn inner(&self) -> &[u8] {
        // The surface remains retained, in use, and locked until this frame is dropped.
        unsafe { slice::from_raw_parts(self.plane.as_ptr(), self.len) }
    }

    pub fn stride(&self) -> usize {
        self.stride
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[link(name = "IOSurface", kind = "framework")]
    extern "C" {
        static kIOSurfaceWidth: CFStringRef;
        static kIOSurfaceHeight: CFStringRef;
        static kIOSurfaceBytesPerElement: CFStringRef;
        static kIOSurfaceBytesPerRow: CFStringRef;
        fn IOSurfaceCreate(properties: CFDictionaryRef) -> IOSurfaceRef;
    }

    #[test]
    fn frame_borrows_the_pixels_and_padding_from_the_retained_surface() {
        unsafe {
            let keys = [
                kIOSurfaceWidth,
                kIOSurfaceHeight,
                kIOSurfaceBytesPerElement,
                kIOSurfaceBytesPerRow,
            ];
            let values = [137_i64, 5, 4, 640].map(|value| {
                CFNumberCreate(
                    ptr::null_mut(),
                    CFNumberType::SInt64,
                    (&value as *const i64).cast(),
                )
            });
            let properties = CFDictionaryCreate(
                ptr::null_mut(),
                keys.as_ptr(),
                values.as_ptr(),
                keys.len() as i64,
                &kCFTypeDictionaryKeyCallBacks,
                &kCFTypeDictionaryValueCallBacks,
            );
            let surface = IOSurfaceCreate(properties);
            CFRelease(properties);
            for value in values {
                CFRelease(value);
            }
            assert!(!surface.is_null());
            assert_eq!(IOSurfaceLock(surface, 0, ptr::null_mut()), 0);
            let pixels = IOSurfaceGetBaseAddressOfPlane(surface, 0).cast::<u8>();
            *pixels = 0x40;
            *pixels.add(137 * 4) = 0xee;
            *pixels.add(640) = 0x41;
            assert_eq!(IOSurfaceUnlock(surface, 0, ptr::null_mut()), 0);

            let frame = Frame::new(surface).unwrap();
            CFRelease(surface);
            let data = frame.inner();
            assert_eq!(frame.stride(), 640);
            assert_eq!(data.len(), 640 * 5);
            assert_eq!(data.as_ptr(), pixels.cast_const());
            assert_eq!((data[0], data[137 * 4], data[640]), (0x40, 0xee, 0x41));
        }
    }
}

impl Drop for Frame {
    fn drop(&mut self) {
        unsafe {
            IOSurfaceUnlock(self.surface, SURFACE_LOCK_READ_ONLY, ptr::null_mut());

            IOSurfaceDecrementUseCount(self.surface);
            CFRelease(self.surface);
        }
    }
}
