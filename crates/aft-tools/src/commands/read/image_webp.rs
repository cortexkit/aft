//! The libwebp boundary for lossless screenshots. Decoding stays in `image`.

use std::ffi::c_int;
use std::mem::MaybeUninit;
use std::{ptr, slice, time::Instant};

use libwebp_sys::{
    WebPConfig, WebPEncode, WebPMemoryWrite, WebPMemoryWriter, WebPMemoryWriterClear,
    WebPMemoryWriterInit, WebPPicture, WebPPictureFree, WebPPictureImportRGB,
    WebPPictureImportRGBA,
};

pub(super) fn encode(
    pixels: &[u8],
    width: u32,
    height: u32,
    alpha: bool,
    stop_at: Instant,
) -> Option<Vec<u8>> {
    let width = c_int::try_from(width).ok()?;
    let height = c_int::try_from(height).ok()?;
    let stride = width.checked_mul(if alpha { 4 } else { 3 })?;
    let expected_len = (stride as usize).checked_mul(height as usize)?;
    if expected_len == 0 || expected_len != pixels.len() || Instant::now() >= stop_at {
        return None;
    }

    let mut config = WebPConfig::new().ok()?;
    config.lossless = 1;
    // Method 2 gives most of the screenshot savings without the cost of the
    // higher-effort settings on textured images.
    config.method = 2;
    config.quality = 50.0;
    // Pixels with zero alpha still have RGB values that must round-trip.
    config.exact = 1;

    let mut picture = WebPPicture::new().ok()?;
    picture.use_argb = 1;
    picture.width = width;
    picture.height = height;
    let import = if alpha {
        WebPPictureImportRGBA
    } else {
        WebPPictureImportRGB
    };

    // SAFETY: the initialized picture imports a complete, tightly packed
    // buffer and owns the copy. WebPEncode calls the writer and progress hook
    // synchronously; the writer and stop_at stay alive at fixed addresses
    // until it returns. Both C allocations are freed even on encode failure.
    unsafe {
        let mut writer = MaybeUninit::uninit();
        WebPMemoryWriterInit(writer.as_mut_ptr());
        let mut writer: WebPMemoryWriter = writer.assume_init();
        picture.writer = Some(WebPMemoryWrite);
        picture.custom_ptr = ptr::from_mut(&mut writer).cast();
        picture.progress_hook = Some(before_deadline);
        picture.user_data = ptr::from_ref(&stop_at).cast_mut().cast();

        let out = (import(&mut picture, pixels.as_ptr(), stride) != 0
            && Instant::now() < stop_at
            && WebPEncode(&config, &mut picture) != 0
            && writer.size > 0
            && !writer.mem.is_null())
        .then(|| slice::from_raw_parts(writer.mem, writer.size).to_vec());
        WebPMemoryWriterClear(&mut writer);
        WebPPictureFree(&mut picture);
        out
    }
}

unsafe extern "C" fn before_deadline(_percent: c_int, picture: *const WebPPicture) -> c_int {
    // SAFETY: encode sets user_data to a live, shared Instant before the call.
    let stop_at = unsafe { &*(*picture).user_data.cast::<Instant>() };
    c_int::from(Instant::now() < *stop_at)
}
