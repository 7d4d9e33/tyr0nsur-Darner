//! HDR presentation (`DARNER_HDR=1`): the display's luminance for the
//! title's `XDisplayTryEnableHdrMode`, and the swap chain's colour space
//! from the colour space of the scene plane the title presents.
//!
//! With HDR on, the title passes its interface as an SDR plane (colour space
//! 0) and the scene as an HDR10 plane (colour space 12); the queue shows the
//! scene under the interface, and the composer blends them in PQ.

use std::sync::atomic::Ordering;

use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::Interface;

use super::host;

/// Whether HDR presentation is opted in (`DARNER_HDR=1`).
pub(crate) fn hdr_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DARNER_HDR").is_some_and(|v| v == "1"))
}

/// The swap chain shows an HDR colour space (PQ or scRGB).
static HDR_ACTIVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub(crate) fn hdr_active() -> bool {
    HDR_ACTIVE.load(Ordering::Relaxed)
}

/// The colour space of the title's last PresentX plane (`u32::MAX`: none
/// given). Frame generation's own presents show the same.
static PLANE_COLOR_SPACE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(u32::MAX);

pub(crate) fn set_plane_color_space(color_space: Option<u32>) {
    PLANE_COLOR_SPACE.store(color_space.unwrap_or(u32::MAX), Ordering::Relaxed);
}

/// Host display HDR luminance `[min, max, max_full_frame]` in nits when
/// `DARNER_HDR=1` and the display is in HDR (`IDXGIOutput6::GetDesc1`), with
/// fallbacks and an optional `DARNER_HDR_MAX_NITS` override.
pub fn hdr_display_info() -> Option<[f32; 3]> {
    static INFO: std::sync::OnceLock<Option<[f32; 3]>> = std::sync::OnceLock::new();
    *INFO.get_or_init(|| {
        if !hdr_enabled() {
            return None;
        }
        let query_output = || -> Option<DXGI_OUTPUT_DESC1> {
            // SAFETY: DXGI calls on interfaces we own.
            unsafe {
                let output: IDXGIOutput = match host().and_then(|h| h.adapter.as_ref()) {
                    Some(adapter) => adapter.EnumOutputs(0).ok()?,
                    None => {
                        let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
                        factory.EnumAdapters1(0).ok()?.EnumOutputs(0).ok()?
                    }
                };
                output.cast::<IDXGIOutput6>().ok()?.GetDesc1().ok()
            }
        };
        let Some(d) = query_output() else {
            tracing::warn!("HDR: the display could not be asked about HDR; the game renders SDR");
            return None;
        };
        tracing::info!(
            color_space = d.ColorSpace.0,
            min_nits = d.MinLuminance,
            max_nits = d.MaxLuminance,
            max_full_nits = d.MaxFullFrameLuminance,
            "HDR display output queried via DXGI"
        );
        if d.ColorSpace != DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020 {
            tracing::warn!(
                color_space = d.ColorSpace.0,
                "HDR: the display is not in HDR (turn on HDR in Windows for it); the game renders SDR"
            );
            return None;
        }
        let override_max = std::env::var("DARNER_HDR_MAX_NITS")
            .ok()
            .and_then(|v| v.trim().parse::<f32>().ok())
            .map(|n| n.clamp(200.0, 10_000.0));
        let min = if d.MinLuminance > 0.0 && d.MinLuminance.is_finite() { d.MinLuminance } else { 0.001 };
        let mut max = if d.MaxLuminance > 100.0 && d.MaxLuminance.is_finite() { d.MaxLuminance } else { 1000.0 };
        let mut max_full = if d.MaxFullFrameLuminance > 100.0 && d.MaxFullFrameLuminance.is_finite() {
            d.MaxFullFrameLuminance
        } else {
            max
        };
        if let Some(n) = override_max {
            max = n;
            max_full = max_full.min(n);
        }
        Some([min, max, max_full])
    })
}

/// The colour space for a swap chain of `format` showing a plane in
/// `plane_color_space`: HDR10 (PQ, BT.2020) or scRGB only with `DARNER_HDR=1`
/// on a display in HDR.
fn target_color_space(format: DXGI_FORMAT, plane_color_space: Option<u32>) -> DXGI_COLOR_SPACE_TYPE {
    if hdr_display_info().is_none() {
        return DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709;
    }
    static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(u64::MAX);
    let key = ((format.0 as u64) << 32) | u64::from(plane_color_space.unwrap_or(u32::MAX));
    if LAST.swap(key, Ordering::Relaxed) != key {
        tracing::info!(format = format.0, plane_color_space = ?plane_color_space, "HDR present color space observation");
    }
    if plane_color_space == Some(DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020.0 as u32)
        || (format == DXGI_FORMAT_R10G10B10A2_UNORM && plane_color_space != Some(0))
    {
        DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020
    } else if plane_color_space == Some(DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709.0 as u32)
        || (format == DXGI_FORMAT_R16G16B16A16_FLOAT && plane_color_space != Some(0))
    {
        DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709
    } else {
        DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709
    }
}

/// Drops the HDR state of a swap chain whose format changed.
pub(super) fn reset(color_space: &mut DXGI_COLOR_SPACE_TYPE) {
    *color_space = DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709;
    HDR_ACTIVE.store(false, Ordering::Relaxed);
}

/// Sets the colour space of `swap_chain` (of `format`, now in `color_space`)
/// for the scene plane last presented, when it differs.
pub(super) fn show_color_space(swap_chain: &IDXGISwapChain3, color_space: &mut DXGI_COLOR_SPACE_TYPE, format: DXGI_FORMAT, frame: u64) {
    let plane_color_space = Some(PLANE_COLOR_SPACE.load(Ordering::Relaxed)).filter(|&c| c != u32::MAX);
    let want = target_color_space(format, plane_color_space);
    if *color_space == want {
        return;
    }
    // SAFETY: our live swap chain.
    let support = unsafe { swap_chain.CheckColorSpaceSupport(want) }.unwrap_or(0);
    // SAFETY: as above.
    match unsafe { swap_chain.SetColorSpace1(want) } {
        Ok(()) => {
            HDR_ACTIVE.store(
                want == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020 || want == DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709,
                Ordering::Relaxed,
            );
            tracing::info!(color_space = want.0, format = format.0, support, frame, "swap chain color space set");
        }
        Err(e) => tracing::warn!(
            error = %e,
            color_space = want.0,
            format = format.0,
            support,
            frame,
            "swap chain color space not set"
        ),
    }
    *color_space = want;
}
