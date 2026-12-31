use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::ptr::NonNull;

use anyhow::{Context, Result, anyhow, bail};
use objc2::AnyThread;
use objc2::rc::autoreleasepool;
use objc2::runtime::AnyObject;
use objc2_app_kit::{NSBitmapImageFileType, NSBitmapImageRep, NSBitmapImageRepPropertyKey};
use objc2_core_foundation::{CGPoint, CGRect, CFRetained, CGSize};
use objc2_core_graphics::{
    CGBitmapContextCreate, CGBitmapContextCreateImage, CGColorSpace, CGContext, CGImage,
    CGImageAlphaInfo, kCGColorSpaceSRGB,
};
use objc2_core_video::CVPixelBuffer;
use objc2_foundation::NSDictionary;
use objc2_video_toolbox::VTCreateCGImageFromCVPixelBuffer;

use crate::decoder::DecodedFrame;
use crate::paths::{create_unique_media_file, movies_dir};

pub struct CapturedScreenshot {
    pub path: PathBuf,
    pub png_bytes: Vec<u8>,
}

/// Encodes a decoded `CVPixelBuffer` (such as 420f NV12) into lossless sRGB PNG bytes.
/// Safe to call from a background thread; autoreleased AppKit objects are drained internally.
pub fn encode_pixel_buffer_to_png(buffer: &CVPixelBuffer) -> Result<Vec<u8>> {
    let mut cg_image_ptr: *mut CGImage = std::ptr::null_mut();
    let status = unsafe {
        VTCreateCGImageFromCVPixelBuffer(
            buffer,
            None,
            NonNull::new(&mut cg_image_ptr).expect("stack pointer is non-null"),
        )
    };
    if status != 0 || cg_image_ptr.is_null() {
        bail!("无法从视频帧生成图像: {status}");
    }
    let raw_image = unsafe {
        CFRetained::from_raw(
            NonNull::new(cg_image_ptr).ok_or_else(|| anyhow!("VideoToolbox 返回空图像"))?,
        )
    };

    let width = CGImage::width(Some(&raw_image));
    let height = CGImage::height(Some(&raw_image));
    if width == 0 || height == 0 {
        bail!("视频帧尺寸无效: {width}x{height}");
    }

    // Rasterize the lazy YCbCr-backed VT image into a standard 8-bit sRGB bitmap context so
    // ImageIO / PNG encoding works reliably across all color attachments and pixel formats.
    let color_space = CGColorSpace::with_name(Some(unsafe { kCGColorSpaceSRGB }))
        .or_else(CGColorSpace::new_device_rgb)
        .ok_or_else(|| anyhow!("无法创建 sRGB 色彩空间"))?;
    let bytes_per_row = width
        .checked_mul(4)
        .ok_or_else(|| anyhow!("视频帧尺寸溢出: {width}x{height}"))?;
    let ctx = unsafe {
        CGBitmapContextCreate(
            std::ptr::null_mut(),
            width,
            height,
            8,
            bytes_per_row,
            Some(&color_space),
            CGImageAlphaInfo::NoneSkipLast.0,
        )
    }
    .ok_or_else(|| anyhow!("无法创建位图上下文"))?;
    let rect = CGRect::new(
        CGPoint::new(0.0, 0.0),
        CGSize::new(width as f64, height as f64),
    );
    CGContext::draw_image(Some(&ctx), rect, Some(&raw_image));
    let srgb_image =
        CGBitmapContextCreateImage(Some(&ctx)).ok_or_else(|| anyhow!("无法生成 sRGB 图像"))?;

    autoreleasepool(|_| {
        let rep = NSBitmapImageRep::initWithCGImage(NSBitmapImageRep::alloc(), &srgb_image);
        let props = NSDictionary::<NSBitmapImageRepPropertyKey, AnyObject>::new();
        let data = unsafe {
            rep.representationUsingType_properties(NSBitmapImageFileType::PNG, &props)
        }
        .ok_or_else(|| anyhow!("PNG 编码失败"))?;
        Ok(data.to_vec())
    })
}

/// Captures `frame` as lossless PNG and writes it to `dir` using the shared media naming scheme.
pub fn capture_frame_to_dir(
    frame: &DecodedFrame,
    device_name: &str,
    dir: &Path,
) -> Result<CapturedScreenshot> {
    let png_bytes = encode_pixel_buffer_to_png(&frame.buffer.0)?;
    let (path, mut file) = create_unique_media_file(dir, device_name, "png")?;
    if let Err(err) = file.write_all(&png_bytes).and_then(|()| file.flush()) {
        drop(file);
        let _ = fs::remove_file(&path);
        return Err(err).with_context(|| format!("写入截图失败 {}", path.display()));
    }
    Ok(CapturedScreenshot { path, png_bytes })
}

/// Captures `frame` as lossless PNG into the same directory as recorded MP4 videos (`~/Movies/devicit`).
pub fn capture_frame(frame: &DecodedFrame, device_name: &str) -> Result<CapturedScreenshot> {
    capture_frame_to_dir(frame, device_name, &movies_dir())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decoder::PixelBuffer;
    use objc2_core_video::{
        CVPixelBufferCreate, CVPixelBufferGetBaseAddressOfPlane,
        CVPixelBufferGetBytesPerRowOfPlane, CVPixelBufferGetHeightOfPlane,
        CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress,
        kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
    };

    fn make_test_frame(width: u32, height: u32) -> DecodedFrame {
        let mut ptr: *mut CVPixelBuffer = std::ptr::null_mut();
        let status = unsafe {
            CVPixelBufferCreate(
                None,
                width as usize,
                height as usize,
                kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
                None,
                NonNull::new(&mut ptr).unwrap(),
            )
        };
        assert_eq!(status, 0, "CVPixelBufferCreate failed: {status}");
        let buffer = unsafe { CFRetained::from_raw(NonNull::new(ptr).unwrap()) };
        unsafe {
            assert_eq!(
                CVPixelBufferLockBaseAddress(&buffer, CVPixelBufferLockFlags(0)),
                0
            );
            let y_ptr = CVPixelBufferGetBaseAddressOfPlane(&buffer, 0) as *mut u8;
            let y_stride = CVPixelBufferGetBytesPerRowOfPlane(&buffer, 0);
            let y_h = CVPixelBufferGetHeightOfPlane(&buffer, 0);
            std::ptr::write_bytes(y_ptr, 0x80, y_stride * y_h);

            let uv_ptr = CVPixelBufferGetBaseAddressOfPlane(&buffer, 1) as *mut u8;
            let uv_stride = CVPixelBufferGetBytesPerRowOfPlane(&buffer, 1);
            let uv_h = CVPixelBufferGetHeightOfPlane(&buffer, 1);
            std::ptr::write_bytes(uv_ptr, 0x80, uv_stride * uv_h);

            CVPixelBufferUnlockBaseAddress(&buffer, CVPixelBufferLockFlags(0));
        }
        DecodedFrame {
            buffer: PixelBuffer(buffer),
            width,
            height,
        }
    }

    #[test]
    fn encodes_nv12_pixel_buffer_to_valid_png_preserving_dimensions() {
        let frame = make_test_frame(64, 48);
        let png = encode_pixel_buffer_to_png(&frame.buffer.0).expect("PNG encode should succeed");
        assert!(png.len() > 33, "PNG too small: {}", png.len());
        assert_eq!(&png[0..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(&png[12..16], b"IHDR");
        let w = u32::from_be_bytes(png[16..20].try_into().unwrap());
        let h = u32::from_be_bytes(png[20..24].try_into().unwrap());
        assert_eq!((w, h), (64, 48));
    }

    #[test]
    fn saves_unique_png_files_into_target_dir() {
        let frame = make_test_frame(32, 32);
        let dir = std::env::temp_dir().join(format!("devicit-shot-test-{}", uuid::Uuid::new_v4()));
        let first = capture_frame_to_dir(&frame, "Pixel 9 / Pro", &dir).unwrap();
        let second = capture_frame_to_dir(&frame, "Pixel 9 / Pro", &dir).unwrap();

        assert_ne!(first.path, second.path);
        assert_eq!(first.path.parent(), Some(dir.as_path()));
        assert_eq!(second.path.parent(), Some(dir.as_path()));
        assert_eq!(first.path.extension().and_then(|e| e.to_str()), Some("png"));
        assert_eq!(
            second.path.extension().and_then(|e| e.to_str()),
            Some("png")
        );
        let name = first.path.file_name().unwrap().to_string_lossy();
        assert!(name.starts_with("Pixel_9___Pro-"), "unexpected name: {name}");
        assert_eq!(fs::read(&first.path).unwrap(), first.png_bytes);
        assert_eq!(fs::read(&second.path).unwrap(), second.png_bytes);

        let _ = fs::remove_dir_all(&dir);
    }
}
