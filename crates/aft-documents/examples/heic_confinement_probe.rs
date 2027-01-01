#[cfg(not(target_os = "macos"))]
fn main() {}

#[cfg(target_os = "macos")]
fn main() {
    use std::ffi::c_void;
    use std::ptr;

    type Object = *const c_void;

    #[repr(C)]
    struct Rect {
        x: f64,
        y: f64,
        width: f64,
        height: f64,
    }

    #[link(name = "ImageIO", kind = "framework")]
    extern "C" {
        fn CGImageSourceCreateWithData(data: Object, options: Object) -> Object;
        fn CGImageSourceCreateImageAtIndex(source: Object, index: usize, options: Object)
            -> Object;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFDataCreate(allocator: Object, bytes: *const u8, size: isize) -> Object;
        fn CFRelease(object: Object);
    }
    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGColorSpaceCreateDeviceGray() -> Object;
        fn CGBitmapContextCreate(
            data: *mut u8,
            width: usize,
            height: usize,
            bits: usize,
            stride: usize,
            space: Object,
            info: u32,
        ) -> Object;
        fn CGContextDrawImage(context: Object, rect: Rect, image: Object);
        fn CGContextRelease(context: Object);
        fn CGColorSpaceRelease(space: Object);
        fn CGImageRelease(image: Object);
    }

    let bytes = std::fs::read(
        std::env::args_os()
            .nth(1)
            .expect("give a 64×64 half-black HEIC file"),
    )
    .unwrap();
    if std::env::args().nth(2).as_deref() != Some("--unconfined") {
        cortexkit_sandbox::confine_self_to_open_files().expect("enter reader confinement");
    }
    let mut gray = [0x80; 64 * 64];
    unsafe {
        let data = CFDataCreate(ptr::null(), bytes.as_ptr(), bytes.len() as isize);
        assert!(!data.is_null(), "CFDataCreate failed");
        let source = CGImageSourceCreateWithData(data, ptr::null());
        assert!(!source.is_null(), "CGImageSourceCreateWithData failed");
        let image = CGImageSourceCreateImageAtIndex(source, 0, ptr::null());
        assert!(!image.is_null(), "CGImageSourceCreateImageAtIndex failed");
        let color = CGColorSpaceCreateDeviceGray();
        let context = CGBitmapContextCreate(gray.as_mut_ptr(), 64, 64, 8, 64, color, 0);
        assert!(!context.is_null(), "CGBitmapContextCreate failed");
        CGContextDrawImage(
            context,
            Rect {
                x: 0.0,
                y: 0.0,
                width: 64.0,
                height: 64.0,
            },
            image,
        );
        CGContextRelease(context);
        CGColorSpaceRelease(color);
        CGImageRelease(image);
        CFRelease(source);
        CFRelease(data);
    }
    assert!(
        gray[16] < 20 && gray[48] > 230,
        "decoder didn't produce the two gray fields: {}, {}",
        gray[16],
        gray[48]
    );
    println!("HEIC decoded to gray pixels");
}
