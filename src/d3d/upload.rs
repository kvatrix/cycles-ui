//! A queued draw can stall direct texture updates on WARP. Hardware drivers
//! handle the original rectangles more efficiently than many small copies.
use crate::live::Shown;
use windows::Win32::Foundation::E_INVALIDARG;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{DXGI_ADAPTER_FLAG_SOFTWARE, IDXGIAdapter1, IDXGIDevice};
use windows::core::{Interface, Result};

/// Query at renderer initialization, including on device replacement. On
/// failure each caller keeps its original D3D11 upload method.
pub fn software_adapter(device: &ID3D11Device) -> Result<bool> {
    let dxgi: IDXGIDevice = device.cast()?;
    let adapter: IDXGIAdapter1 = unsafe { dxgi.GetAdapter()? }.cast()?;
    let desc = unsafe { adapter.GetDesc1()? };
    Ok(desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0)
}

/// Create a square, dynamic RGBA8 upload texture.
pub fn rgba_upload_texture(device: &ID3D11Device, side: u32) -> Option<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: side,
        Height: side,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DYNAMIC,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
        ..Default::default()
    };
    let mut image = None;
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut image)).ok()? };
    image
}

const SIDE: u32 = 256; // 256 KiB, independent of resolution
// Without a blur pass a large transfer can cost more than the draw itself.
// Cover a 600x600 preview and a few controls. With glass the previous frame
// has four extra passes: allow a whole window fade, including at high DPI.
const PLAIN_TILES: u32 = 12;
const GLASS_TILES: u32 = 128;

pub(super) fn check_rgba(shown: &Shown) -> Result<()> {
    let limit = D3D11_REQ_TEXTURE2D_U_OR_V_DIMENSION;
    if shown.width > limit
        || shown.height > limit
        || shown.pixels.len() < (shown.width * shown.height * 4) as usize
    {
        return Err(E_INVALIDARG.into());
    }
    for &[x, y, right, bottom] in &shown.dirty {
        if x > right || y > bottom || right > shown.width || bottom > shown.height {
            return Err(E_INVALIDARG.into());
        }
    }
    Ok(())
}

pub(super) struct Upload {
    tile: Option<ID3D11Texture2D>,
    budget: u32,
    software: bool,
    driver_offset: bool,
}

impl Upload {
    pub(super) fn new(device: &ID3D11Device, context: &ID3D11DeviceContext) -> Self {
        // Emulated command lists apply the destination box offset to the
        // source pointer too. Only the direct fallback needs this adjustment.
        let mut threading = D3D11_FEATURE_DATA_THREADING::default();
        let driver_offset = unsafe {
            context.GetType() == D3D11_DEVICE_CONTEXT_DEFERRED
                && device
                    .CheckFeatureSupport(
                        D3D11_FEATURE_THREADING,
                        (&raw mut threading).cast(),
                        size_of_val(&threading) as u32,
                    )
                    .is_ok()
                && !threading.DriverCommandLists.as_bool()
        };
        Self {
            tile: None,
            budget: 0,
            software: software_adapter(device).unwrap_or(false),
            driver_offset,
        }
    }

    pub(super) fn sampled(&mut self, blurred: bool) {
        if self.software {
            self.budget = if blurred { GLASS_TILES } else { PLAIN_TILES };
        }
    }

    pub(super) fn replaced(&mut self) {
        self.budget = 0;
    }

    #[cfg(test)]
    pub(super) fn texture(&self) -> Option<&ID3D11Texture2D> {
        self.tile.as_ref()
    }

    pub(super) fn send(
        &mut self,
        device: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        target: &ID3D11Texture2D,
        shown: &mut Shown,
    ) -> Result<()> {
        // Validate the entire batch before mapping or consuming any damage.
        check_rgba(shown)?;
        let budget = std::mem::take(&mut self.budget);
        if budget > 0 && Self::fits_budget(shown, budget) {
            if self.tile.is_none() {
                self.tile = rgba_upload_texture(device, SIDE);
            }
            if let Some(tile) = &self.tile
                && Self::copy_tiles(ctx, target, tile, shown).is_ok()
            {
                shown.dirty.clear();
                return Ok(());
            }
        }
        // A failed Map can follow successful copies. Replaying all regions
        // from the same immutable front gives exactly the same final pixels.
        let pitch = shown.width * 4;
        for [left, top, right, bottom] in shown.dirty.drain(..) {
            if left == right || top == bottom {
                continue;
            }
            let area = D3D11_BOX {
                left,
                top,
                front: 0,
                right,
                bottom,
                back: 1,
            };
            let at = if self.driver_offset {
                0
            } else {
                top * pitch + left * 4
            };
            let src = shown.pixels[at as usize..].as_ptr();
            unsafe { ctx.UpdateSubresource(target, 0, Some(&area), src.cast(), pitch, 0) };
        }
        Ok(())
    }

    fn fits_budget(shown: &Shown, budget: u32) -> bool {
        let mut tiles = 0;
        for &[x, y, right, bottom] in &shown.dirty {
            tiles += (right - x).div_ceil(SIDE) * (bottom - y).div_ceil(SIDE);
            if tiles > budget {
                return false;
            }
        }
        tiles != 0
    }

    fn copy_tiles(
        ctx: &ID3D11DeviceContext,
        target: &ID3D11Texture2D,
        tile: &ID3D11Texture2D,
        shown: &Shown,
    ) -> Result<()> {
        let pitch = shown.width as usize * 4;
        for &[left, top, right, bottom] in &shown.dirty {
            for y in (top..bottom).step_by(SIDE as usize) {
                for x in (left..right).step_by(SIDE as usize) {
                    let w = SIDE.min(right - x);
                    let h = SIDE.min(bottom - y);
                    let area = D3D11_BOX {
                        right: w,
                        bottom: h,
                        back: 1,
                        ..Default::default()
                    };
                    let mut map = D3D11_MAPPED_SUBRESOURCE::default();
                    // send() checked the packed RGBA length. This subrectangle
                    // fits both that slice and the mapped tile, including edge tiles.
                    unsafe {
                        ctx.Map(tile, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut map))?;
                        let src = shown
                            .pixels
                            .as_ptr()
                            .add(y as usize * pitch + x as usize * 4);
                        for row in 0..h as usize {
                            std::ptr::copy_nonoverlapping(
                                src.add(row * pitch),
                                map.pData.cast::<u8>().add(row * map.RowPitch as usize),
                                w as usize * 4,
                            );
                        }
                        ctx.Unmap(tile, 0);
                        ctx.CopySubresourceRegion(target, 0, x, y, 0, tile, 0, Some(&area));
                    }
                }
            }
        }
        Ok(())
    }
}
