//! libyuv scaling (statically linked inside libwebrtc; the SDK's yuv_helper lacks a
//! scaler that works on borrowed planes).

/// I420 planes: (y, u, v) with strides.
pub(crate) struct Planes<'a> {
    pub y: &'a [u8],
    pub u: &'a [u8],
    pub v: &'a [u8],
    pub stride_y: u32,
    pub stride_u: u32,
    pub stride_v: u32,
}

unsafe extern "C" {
    #[allow(clippy::too_many_arguments)]
    fn I420Scale(
        src_y: *const u8,
        src_stride_y: i32,
        src_u: *const u8,
        src_stride_u: i32,
        src_v: *const u8,
        src_stride_v: i32,
        src_width: i32,
        src_height: i32,
        dst_y: *mut u8,
        dst_stride_y: i32,
        dst_u: *mut u8,
        dst_stride_u: i32,
        dst_v: *mut u8,
        dst_stride_v: i32,
        dst_width: i32,
        dst_height: i32,
        filtering: i32,
    ) -> i32;
    #[allow(clippy::too_many_arguments)]
    fn ARGBScale(
        src_argb: *const u8,
        src_stride_argb: i32,
        src_width: i32,
        src_height: i32,
        dst_argb: *mut u8,
        dst_stride_argb: i32,
        dst_width: i32,
        dst_height: i32,
        filtering: i32,
    ) -> i32;
}

const FILTER_BILINEAR: i32 = 2;
const FILTER_BOX: i32 = 3;

/// Scales `src` (sw x sh) into tightly packed planes `dst` (dw x dh, even dims).
pub(crate) fn scale_i420(
    src: &Planes,
    sw: u32,
    sh: u32,
    dst: (&mut [u8], &mut [u8], &mut [u8]),
    dst_strides: (u32, u32, u32),
    dw: u32,
    dh: u32,
) {
    let (dy, du, dv) = dst;
    let (cw, ch) = (sw.div_ceil(2) as usize, sh.div_ceil(2) as usize);
    assert!(src.y.len() >= src.stride_y as usize * (sh as usize - 1) + sw as usize);
    assert!(src.u.len() >= src.stride_u as usize * (ch - 1) + cw);
    assert!(src.v.len() >= src.stride_v as usize * (ch - 1) + cw);
    assert!(dy.len() >= (dst_strides.0 * dh) as usize);
    assert!(du.len() >= (dst_strides.1 * dh.div_ceil(2)) as usize);
    assert!(dv.len() >= (dst_strides.2 * dh.div_ceil(2)) as usize);
    // SAFETY: plane sizes checked above; libyuv only reads/writes inside them.
    let r = unsafe {
        I420Scale(
            src.y.as_ptr(),
            src.stride_y as i32,
            src.u.as_ptr(),
            src.stride_u as i32,
            src.v.as_ptr(),
            src.stride_v as i32,
            sw as i32,
            sh as i32,
            dy.as_mut_ptr(),
            dst_strides.0 as i32,
            du.as_mut_ptr(),
            dst_strides.1 as i32,
            dv.as_mut_ptr(),
            dst_strides.2 as i32,
            dw as i32,
            dh as i32,
            FILTER_BOX,
        )
    };
    debug_assert_eq!(r, 0);
}

/// Scales 32-bit ARGB/BGRx `src` (sw x sh, `stride` bytes per row) into tightly packed `dst` (dw x dh).
pub(crate) fn scale_argb(src: &[u8], stride: u32, sw: u32, sh: u32, dst: &mut [u8], dw: u32, dh: u32) {
    assert!(src.len() >= stride as usize * (sh as usize - 1) + sw as usize * 4);
    assert!(dst.len() >= (dw * dh * 4) as usize);
    // Box costs 1.4-2x bilinear down to 2x reduction; beyond that both cost the same and box
    // looks better (docs/reviews/perf-media.md #3).
    let filter = if dw * 2 >= sw && dh * 2 >= sh { FILTER_BILINEAR } else { FILTER_BOX };
    // SAFETY: buffer sizes checked above; libyuv only reads/writes inside them.
    let r = unsafe {
        ARGBScale(
            src.as_ptr(),
            stride as i32,
            sw as i32,
            sh as i32,
            dst.as_mut_ptr(),
            (dw * 4) as i32,
            dw as i32,
            dh as i32,
            filter,
        )
    };
    debug_assert_eq!(r, 0);
}

/// Largest even size that fits `src` into `max` keeping aspect ratio, never upscaling.
/// A zero `max` dimension means "no limit".
pub(crate) fn fit(src: (u32, u32), max: (u32, u32)) -> (u32, u32) {
    let (sw, sh) = src;
    let (mw, mh) = (if max.0 == 0 { sw } else { max.0 }, if max.1 == 0 { sh } else { max.1 });
    if sw <= mw && sh <= mh {
        return (sw, sh);
    }
    let scale = (mw as f64 / sw as f64).min(mh as f64 / sh as f64);
    let even = |v: f64| ((v as u32) & !1).max(2);
    (even(sw as f64 * scale), even(sh as f64 * scale))
}

#[cfg(test)]
mod tests {
    use super::fit;

    #[test]
    fn fit_keeps_aspect() {
        assert_eq!(fit((1920, 1080), (1280, 720)), (1280, 720));
        assert_eq!(fit((1920, 1080), (960, 960)), (960, 540));
        assert_eq!(fit((800, 600), (1280, 720)), (800, 600));
        assert_eq!(fit((2560, 1080), (1280, 720)), (1280, 540));
        assert_eq!(fit((1921, 1081), (0, 0)), (1921, 1081));
    }
}
