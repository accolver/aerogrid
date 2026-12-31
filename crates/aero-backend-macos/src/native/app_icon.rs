#![allow(unsafe_code)]

//! Main-thread macOS application icon rasterizer for AeroGrid Settings (`aero-settings`).
//!
//! Resolves installed or running macOS bundle icons via `NSWorkspace` / `NSRunningApplication`
//! and rasterizes them into premultiplied 32-bit RGBA8888 pixels. Never call from the Brain
//! actor or background threads.

use std::path::Path;
use std::ptr;

use objc2::rc::autoreleasepool;
use objc2::{AnyThread, MainThreadMarker};
use objc2_app_kit::{
    NSBitmapFormat, NSBitmapImageRep, NSCompositingOperation, NSDeviceRGBColorSpace,
    NSGraphicsContext, NSImage, NSImageInterpolation, NSRunningApplication, NSWorkspace,
};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_foundation::NSString;

const MIN_ICON_SIZE: u32 = 16;
const MAX_ICON_SIZE: u32 = 128;
const MAX_BUNDLE_ID_BYTES: usize = 256;

struct GraphicsStateGuard;

impl GraphicsStateGuard {
    fn save() -> Self {
        NSGraphicsContext::saveGraphicsState_class();
        Self
    }
}

impl Drop for GraphicsStateGuard {
    fn drop(&mut self) {
        NSGraphicsContext::restoreGraphicsState_class();
    }
}

fn validate_bundle_id(bundle_id: &str) -> bool {
    !bundle_id.is_empty()
        && bundle_id.len() <= MAX_BUNDLE_ID_BYTES
        && !bundle_id.bytes().any(|b| b == 0)
        && !bundle_id.chars().any(char::is_control)
}

fn resolve_nsimage(bundle_id: &str) -> Option<objc2::rc::Retained<NSImage>> {
    let ns_id = NSString::from_str(bundle_id);
    let workspace = NSWorkspace::sharedWorkspace();
    if let Some(url) = workspace.URLForApplicationWithBundleIdentifier(&ns_id)
        && url.isFileURL()
        && let Some(path) = url.path()
    {
        let path_str = path.to_string();
        if !path_str.is_empty() && Path::new(&path_str).exists() {
            return Some(workspace.iconForFile(&path));
        }
    }
    let running = NSRunningApplication::runningApplicationsWithBundleIdentifier(&ns_id);
    running.firstObject().and_then(|app| app.icon())
}

fn aspect_fit_rect(src: CGSize, dst_side: f64) -> Option<CGRect> {
    if !src.width.is_finite() || !src.height.is_finite() || src.width <= 0.0 || src.height <= 0.0 {
        return None;
    }
    let scale = (dst_side / src.width).min(dst_side / src.height);
    let w = (src.width * scale).clamp(1.0, dst_side);
    let h = (src.height * scale).clamp(1.0, dst_side);
    let x = (dst_side - w) * 0.5;
    let y = (dst_side - h) * 0.5;
    Some(CGRect::new(CGPoint::new(x, y), CGSize::new(w, h)))
}

/// Resolves an application's official macOS icon by bundle identifier and rasterizes it into a
/// `size × size` premultiplied RGBA8888 pixel buffer (`size` clamped to `16..=128`).
///
/// Must be called on the Cocoa main thread (returns `None` off-main or if the bundle is unknown).
#[must_use]
pub fn resolve_bundle_icon_rgba(bundle_id: &str, size: u32) -> Option<(u32, u32, Vec<u8>)> {
    if !validate_bundle_id(bundle_id) || MainThreadMarker::new().is_none() {
        return None;
    }
    let side = size.clamp(MIN_ICON_SIZE, MAX_ICON_SIZE);
    let side_isize = isize::try_from(side).ok()?;
    let side_usize = usize::try_from(side).ok()?;
    let row_bytes = side_usize.checked_mul(4)?;
    let total_rgba = row_bytes.checked_mul(side_usize)?;

    autoreleasepool(|_| {
        let image = resolve_nsimage(bundle_id)?;
        let dst_rect = aspect_fit_rect(image.size(), f64::from(side))?;

        // SAFETY: Main-thread Cocoa allocation of an AppKit-owned 32-bit premultiplied RGBA8888
        // bitmap (`planes == NULL`, `NSDeviceRGBColorSpace`, `NSBitmapFormat::empty()`).
        let rep = unsafe {
            NSBitmapImageRep::initWithBitmapDataPlanes_pixelsWide_pixelsHigh_bitsPerSample_samplesPerPixel_hasAlpha_isPlanar_colorSpaceName_bitmapFormat_bytesPerRow_bitsPerPixel(
                NSBitmapImageRep::alloc(),
                ptr::null_mut(),
                side_isize,
                side_isize,
                8,
                4,
                true,
                false,
                NSDeviceRGBColorSpace,
                NSBitmapFormat::empty(),
                0,
                32,
            )
        }?;

        if rep.pixelsWide() != side_isize
            || rep.pixelsHigh() != side_isize
            || rep.isPlanar()
            || rep.bitsPerPixel() != 32
            || rep.samplesPerPixel() != 4
            || !rep.bitmapFormat().is_empty()
        {
            return None;
        }
        let bytes_per_row = usize::try_from(rep.bytesPerRow()).ok()?;
        if bytes_per_row < row_bytes {
            return None;
        }
        let stride_total = bytes_per_row.checked_mul(side_usize)?;
        let data_ptr = rep.bitmapData();
        if data_ptr.is_null() {
            return None;
        }

        // Zero-initialize AppKit's uninitialized bitmap backing buffer before compositing so
        // transparent/rounded edges never expose stale heap memory.
        // SAFETY: `rep` owns a writable buffer of at least `bytes_per_row * side_usize` bytes
        // validated above, and no other alias to `data_ptr` exists before creating the context.
        unsafe {
            ptr::write_bytes(data_ptr, 0, stride_total);
        }

        let ctx = NSGraphicsContext::graphicsContextWithBitmapImageRep(&rep)?;
        {
            let _guard = GraphicsStateGuard::save();
            NSGraphicsContext::setCurrentContext(Some(&ctx));
            ctx.setImageInterpolation(NSImageInterpolation::High);
            image.drawInRect_fromRect_operation_fraction(
                dst_rect,
                CGRect::ZERO,
                NSCompositingOperation::SourceOver,
                1.0,
            );
            ctx.flushGraphics();
        }

        let read_ptr = rep.bitmapData();
        if read_ptr.is_null() {
            return None;
        }
        // SAFETY: `rep` is still alive after `ctx` flushed and restored graphics state; its
        // buffer contains `bytes_per_row * side_usize` initialized bytes.
        let src = unsafe { std::slice::from_raw_parts(read_ptr, stride_total) };
        let mut pixels = Vec::with_capacity(total_rgba);
        for row in 0..side_usize {
            let start = row * bytes_per_row;
            pixels.extend_from_slice(&src[start..start + row_bytes]);
        }
        Some((side, side, pixels))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundle_id_validation_rejects_empty_control_nul_and_oversized() {
        assert!(!validate_bundle_id(""));
        assert!(!validate_bundle_id("com.example.\0bad"));
        assert!(!validate_bundle_id("com.example.\nbad"));
        assert!(!validate_bundle_id(&"a".repeat(MAX_BUNDLE_ID_BYTES + 1)));
        assert!(validate_bundle_id("com.apple.Finder"));
    }

    #[test]
    fn aspect_fit_rect_preserves_ratio_and_rejects_invalid_sizes() {
        assert!(aspect_fit_rect(CGSize::new(0.0, 64.0), 64.0).is_none());
        assert!(aspect_fit_rect(CGSize::new(f64::NAN, 64.0), 64.0).is_none());
        let rect = aspect_fit_rect(CGSize::new(128.0, 64.0), 64.0)
            .unwrap_or_else(|| panic!("expected fitted rect"));
        assert!((rect.size.width - 64.0).abs() < 1e-6);
        assert!((rect.size.height - 32.0).abs() < 1e-6);
        assert!((rect.origin.x - 0.0).abs() < 1e-6);
        assert!((rect.origin.y - 16.0).abs() < 1e-6);
    }

    #[test]
    fn resolve_bundle_icon_rgba_rejects_off_main_and_rasterizes_finder_when_on_main() {
        // Off-main thread must return None safely without touching AppKit.
        let off_main = std::thread::spawn(|| resolve_bundle_icon_rgba("com.apple.Finder", 64))
            .join()
            .unwrap_or_else(|_| panic!("worker thread panicked"));
        assert!(off_main.is_none());

        // When invoked on the main thread (e.g. `cargo test -- --test-threads=1`), rasterize
        // Finder's real bundle icon and verify premultiplied RGBA8888 invariants.
        if MainThreadMarker::new().is_some() {
            let (w, h, pixels) = resolve_bundle_icon_rgba("com.apple.Finder", 64)
                .unwrap_or_else(|| panic!("expected Finder icon on main thread"));
            assert_eq!((w, h), (64, 64));
            assert_eq!(pixels.len(), 64 * 64 * 4);
            assert!(
                pixels.iter().any(|&b| b != 0),
                "Finder icon must have non-zero pixel data"
            );
            for chunk in pixels.chunks_exact(4) {
                let a = chunk[3];
                assert!(
                    chunk[0] <= a && chunk[1] <= a && chunk[2] <= a,
                    "expected premultiplied RGBA pixel, got {chunk:?}"
                );
            }
        }
    }
}
