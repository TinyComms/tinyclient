//! A screen through DXGI Desktop Duplication: the compositor hands over each new frame as a GPU
//! texture, copied once to a CPU texture and read back. About two milliseconds for a 1080p
//! screen, against twenty for GDI's `BitBlt` and `GetDIBits`, which is what makes 60 frames a
//! second possible. A frame comes only when the screen changed; otherwise the last one is
//! read again from the CPU texture. Anything that refuses (a protected window, a full-screen exclusive game, a
//! driver that lost the output) is an `Err`, and the share falls back to GDI for that frame.
//! Windows only; a window share stays on `PrintWindow`.

use super::{par_rows, room, Rgba};
use std::sync::OnceLock;
pub(super) const NOT_DRAWN: &str = "The screen has not drawn yet.";
use windows::core::Interface;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_FLAG, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_SDK_VERSION,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8A8_UNORM_SRGB, DXGI_FORMAT_R10G10B10A2_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM_SRGB,
    DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory1, IDXGIOutput1, IDXGIOutputDuplication, IDXGIResource, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
};

/// One screen being duplicated.
pub struct Duplicator {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    duplication: IDXGIOutputDuplication,
    /// The last image of the screen, where the CPU can read it.
    staging: Option<ID3D11Texture2D>,
    /// Whether an image has been copied there yet.
    drawn: bool,
}

impl Duplicator {
    /// Duplicates the screen whose DXGI output is `device` (`\\.\DISPLAY2`).
    pub fn open(device: &str) -> Result<Duplicator, String> {
        let wanted: Vec<u16> = device.encode_utf16().collect();
        // SAFETY: plain COM calls on objects the calls themselves hand back; every out pointer
        // is a local of the right type.
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1().map_err(|err| err.to_string())?;
            let mut adapter_at = 0;
            while let Ok(adapter) = factory.EnumAdapters1(adapter_at) {
                adapter_at += 1;
                let mut output_at = 0;
                while let Ok(output) = adapter.EnumOutputs(output_at) {
                    output_at += 1;
                    let Ok(desc) = output.GetDesc() else { continue };
                    let len = desc.DeviceName.iter().position(|&c| c == 0).unwrap_or(desc.DeviceName.len());
                    if desc.DeviceName[..len] != wanted[..] {
                        continue;
                    }
                    let output: IDXGIOutput1 = output.cast().map_err(|err| err.to_string())?;
                    return Duplicator::on(&adapter, &output);
                }
            }
        }
        Err(format!("{device} is not a screen DXGI knows."))
    }

    unsafe fn on(adapter: &IDXGIAdapter1, output: &IDXGIOutput1) -> Result<Duplicator, String> {
        let (mut device, mut context) = (None, None);
        // SAFETY: as in `open`.
        unsafe {
            D3D11CreateDevice(adapter, D3D_DRIVER_TYPE_UNKNOWN, HMODULE::default(), D3D11_CREATE_DEVICE_FLAG(0), None, D3D11_SDK_VERSION, Some(&mut device), None, Some(&mut context))
                .map_err(|err| err.to_string())?;
            let device = device.ok_or("No Direct3D device.")?;
            let context = context.ok_or("No Direct3D context.")?;
            let duplication = output.DuplicateOutput(&device).map_err(|err| err.to_string())?;
            Ok(Duplicator { device, context, duplication, staging: None, drawn: false })
        }
    }

    /// The screen now: a new frame when it changed, else the last one. `Err` when the output
    /// was lost (a mode change, a sign-out, a protected window): open it again.
    pub fn frame(&mut self) -> Result<Rgba, String> {
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource: Option<IDXGIResource> = None;
        // SAFETY: as in `open`; the frame is released before this returns, on every path.
        unsafe {
            // The first image can arrive after DuplicateOutput returns. A zero timeout here
            // repeatedly tore down new duplications before they ever produced an image.
            let timeout = if self.drawn { 0 } else { 100 };
            match self.duplication.AcquireNextFrame(timeout, &mut info, &mut resource) {
                Ok(()) => {
                    // A successful acquire may contain only a pointer update. Its texture is not
                    // a new desktop image (on first acquire it can be entirely black).
                    let kept = if info.LastPresentTime == 0 {
                        Ok(())
                    } else {
                        resource.ok_or("No frame.").and_then(|resource| resource.cast::<ID3D11Texture2D>().map_err(|_| "Not a texture.")).and_then(|texture| self.keep(&texture))
                    };
                    let _ = self.duplication.ReleaseFrame();
                    kept.map_err(str::to_owned)?;
                }
                Err(err) if err.code() == DXGI_ERROR_WAIT_TIMEOUT => {}
                Err(err) if err.code() == DXGI_ERROR_ACCESS_LOST => return Err("The screen's output was lost.".to_owned()),
                Err(err) => return Err(err.to_string()),
            }
            if !self.drawn {
                return Err(NOT_DRAWN.to_owned());
            }
            self.read().map_err(str::to_owned)
        }
    }

    /// Copies `texture` to where the CPU can read it.
    unsafe fn keep(&mut self, texture: &ID3D11Texture2D) -> Result<(), &'static str> {
        // SAFETY: as in `open`.
        unsafe {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            texture.GetDesc(&mut desc);
            let supported = matches!(
                desc.Format,
                DXGI_FORMAT_B8G8R8A8_UNORM
                    | DXGI_FORMAT_B8G8R8A8_UNORM_SRGB
                    | DXGI_FORMAT_R8G8B8A8_UNORM
                    | DXGI_FORMAT_R8G8B8A8_UNORM_SRGB
                    | DXGI_FORMAT_R10G10B10A2_UNORM
                    | DXGI_FORMAT_R16G16B16A16_FLOAT
            );
            if !supported {
                return Err("The screen format is not supported by Desktop Duplication.");
            }
            if self.staging.as_ref().is_none_or(|staging| {
                let mut have = D3D11_TEXTURE2D_DESC::default();
                staging.GetDesc(&mut have);
                have.Width != desc.Width || have.Height != desc.Height || have.Format != desc.Format
            }) {
                let staging = D3D11_TEXTURE2D_DESC {
                    Width: desc.Width,
                    Height: desc.Height,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: desc.Format,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    MiscFlags: 0,
                };
                let mut made = None;
                self.device.CreateTexture2D(&staging, None, Some(&mut made)).map_err(|_| "No staging texture.")?;
                self.staging = made;
            }
            self.context.CopyResource(self.staging.as_ref().ok_or("No staging texture.")?, texture);
            self.drawn = true;
            Ok(())
        }
    }

    /// The kept image as BGRA/RGBA rows, converting HDR (16-bit float scRGB) and 10-bit surfaces
    /// so Desktop Duplication stays active on HDR displays.
    unsafe fn read(&self) -> Result<Rgba, &'static str> {
        // SAFETY: as in `open`; the mapped memory is read only between Map and Unmap, and only
        // inside the rows and pitch Direct3D reports.
        unsafe {
            let staging = self.staging.as_ref().ok_or("No staging texture.")?;
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            staging.GetDesc(&mut desc);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)).map_err(|_| "The frame could not be read.")?;
            let (width, height, pitch) = (desc.Width as usize, desc.Height as usize, mapped.RowPitch as usize);
            let mut pixels = room(width * height * 4);
            // The last row may end before its pitch does.
            let rows = |bytes: usize| std::slice::from_raw_parts(mapped.pData as *const u8, pitch * (height - 1) + width * bytes);
            let bgra = match desc.Format {
                DXGI_FORMAT_B8G8R8A8_UNORM | DXGI_FORMAT_B8G8R8A8_UNORM_SRGB | DXGI_FORMAT_R8G8B8A8_UNORM | DXGI_FORMAT_R8G8B8A8_UNORM_SRGB => {
                    let from = rows(4);
                    par_rows(&mut pixels, width * 4, |row, line| line.copy_from_slice(&from[row * pitch..][..width * 4]));
                    matches!(desc.Format, DXGI_FORMAT_B8G8R8A8_UNORM | DXGI_FORMAT_B8G8R8A8_UNORM_SRGB)
                }
                DXGI_FORMAT_R10G10B10A2_UNORM => {
                    let from = rows(4);
                    par_rows(&mut pixels, width * 4, |row, line| ten_bit_row(&from[row * pitch..], line));
                    true
                }
                DXGI_FORMAT_R16G16B16A16_FLOAT => {
                    let from = rows(8);
                    par_rows(&mut pixels, width * 4, |row, line| half_float_row(&from[row * pitch..], line));
                    true
                }
                _ => {
                    self.context.Unmap(staging, 0);
                    return Err("The screen format is not supported by Desktop Duplication.");
                }
            };
            self.context.Unmap(staging, 0);
            Ok(Rgba { width: desc.Width, height: desc.Height, pixels, bgra })
        }
    }
}

fn ten_bit_row(from: &[u8], to: &mut [u8]) {
    for (from, to) in from.chunks_exact(4).zip(to.chunks_exact_mut(4)) {
        let packed = u32::from_le_bytes([from[0], from[1], from[2], from[3]]);
        let byte = |shift: u32| (((packed >> shift & 0x3ff) * 255 + 511) / 1023) as u8;
        to.copy_from_slice(&[byte(20), byte(10), byte(0), 255]);
    }
}

fn half_float_row(from: &[u8], to: &mut [u8]) {
    // Every half there is: the curve costs a power each, eleven million of them a 1440p frame.
    static SRGB: OnceLock<Vec<u8>> = OnceLock::new();
    let srgb = SRGB.get_or_init(|| (0..=u16::MAX).map(|bits| linear_to_srgb_u8(f16_to_f32(bits))).collect());
    for (from, to) in from.chunks_exact(8).zip(to.chunks_exact_mut(4)) {
        let byte = |at: usize| srgb[usize::from(u16::from_le_bytes([from[at], from[at + 1]]))];
        to.copy_from_slice(&[byte(4), byte(2), byte(0), 255]);
    }
}

/// IEEE 754 binary16 (half-float) to f32 for Windows HDR scRGB surfaces.
fn f16_to_f32(bits: u16) -> f32 {
    let sign = u32::from(bits >> 15) << 31;
    let exp = u32::from((bits >> 10) & 0x1f);
    let mant = u32::from(bits & 0x3ff);
    let out = if exp == 0 {
        if mant == 0 {
            sign
        } else {
            // Subnormal half -> normal f32.
            let mut m = mant;
            let mut e: i32 = -14;
            while (m & 0x400) == 0 {
                m <<= 1;
                e -= 1;
            }
            m &= 0x3ff;
            sign | (((e + 127) as u32) << 23) | (m << 13)
        }
    } else if exp == 31 {
        sign | (0xff << 23) | (mant << 13)
    } else {
        sign | ((exp + 112) << 23) | (mant << 13)
    };
    f32::from_bits(out)
}

/// Linear scRGB component (`1.0` = SDR white) to 8-bit sRGB.
fn linear_to_srgb_u8(v: f32) -> u8 {
    if !v.is_finite() || v <= 0.0 {
        return 0;
    }
    let c = v.min(1.0);
    let s = if c <= 0.003_130_8 { c * 12.92 } else { 1.055 * c.powf(1.0 / 2.4) - 0.055 };
    (s * 255.0 + 0.5).clamp(0.0, 255.0) as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hdr_rows_become_bgra() {
        let mut to = [0; 8];
        // Red at 1.0 (white for SDR) over it and at none, green at 0.5, blue brighter than white.
        let halves = [0x3c00u16, 0x3800, 0x4400, 0x3c00, 0, 0xbc00, 0x7c00, 0];
        half_float_row(&halves.map(u16::to_le_bytes).concat(), &mut to);
        assert_eq!(to, [255, 188, 255, 255, 0, 0, 0, 255]);
        ten_bit_row(&[1023u32 | 512 << 10, 1023 << 20].map(u32::to_le_bytes).concat(), &mut to);
        assert_eq!(to, [0, 128, 255, 255, 255, 0, 0, 255]);
    }
}
