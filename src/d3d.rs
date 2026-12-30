//! Composite a premultiplied surface over a D3D11 render target, including
//! rounded backdrop filters. Restore context bindings after each draw.

use std::ffi::c_void;

use windows::Win32::Graphics::Direct3D::{
    D3D_PRIMITIVE_TOPOLOGY, D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::{Error, Interface, Result};

use crate::compose::Backdrop;
use crate::live::Shown;

mod upload;
mod world;
pub use upload::{rgba_upload_texture, software_adapter};
pub use world::WorldVertex;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Constants {
    area: [f32; 4],
    scaled: [f32; 4],
    look: [f32; 4],
}

/// A texture the menu draws from, and into when it has a target.
struct Image {
    texture: ID3D11Texture2D,
    view: ID3D11ShaderResourceView,
    target: Option<ID3D11RenderTargetView>,
    size: (u32, u32),
    format: DXGI_FORMAT,
}

fn made<T>(v: Option<T>) -> Result<T> {
    v.ok_or_else(Error::empty)
}

impl Image {
    fn new(
        device: &ID3D11Device,
        size: (u32, u32),
        format: DXGI_FORMAT,
        target: bool,
    ) -> Result<Self> {
        let bind = D3D11_BIND_SHADER_RESOURCE.0
            | if target {
                D3D11_BIND_RENDER_TARGET.0
            } else {
                0
            };
        let desc = D3D11_TEXTURE2D_DESC {
            Width: size.0,
            Height: size.1,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: bind as u32,
            ..Default::default()
        };
        unsafe {
            let mut texture = None;
            device.CreateTexture2D(&desc, None, Some(&mut texture))?;
            let texture = made(texture)?;
            let mut view = None;
            device.CreateShaderResourceView(&texture, None, Some(&mut view))?;
            let mut rtv = None;
            if target {
                device.CreateRenderTargetView(&texture, None, Some(&mut rtv))?;
            }
            Ok(Image {
                texture,
                view: made(view)?,
                target: rtv,
                size,
                format,
            })
        }
    }

    /// Reuse oversized filter targets. The source copy must also be suitable
    /// for a full MSAA resolve, which requires matching resource dimensions.
    fn ensure<'a>(
        slot: &'a mut Option<Image>,
        device: &ID3D11Device,
        size: (u32, u32),
        format: DXGI_FORMAT,
        filter: Option<&ID3D11DeviceContext>,
    ) -> Result<&'a Image> {
        let target = filter.is_some();
        let fits = slot.as_ref().is_some_and(|i| {
            i.format == format
                && (i.size == size || (target && i.size.0 >= size.0 && i.size.1 >= size.1))
        });
        if !fits {
            // Room to grow: an opening window changes its size every frame.
            let size = if target {
                (size.0.next_multiple_of(128), size.1.next_multiple_of(128))
            } else {
                size
            };
            let image = Image::new(device, size, format, target)?;
            // A linear sample on the last texel can include a zero-weight
            // neighbour. Undefined float padding may contain NaNs even on WARP.
            if let (Some(ctx), Some(view)) = (filter, &image.target) {
                unsafe { ctx.ClearRenderTargetView(view, &[0.; 4]) };
            }
            *slot = Some(image);
        }
        Ok(slot.as_ref().unwrap())
    }
}

pub struct Renderer {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    vs: ID3D11VertexShader,
    menu: ID3D11PixelShader,
    shrink: ID3D11PixelShader,
    blur: ID3D11PixelShader,
    glass: ID3D11PixelShader,
    constants: ID3D11Buffer,
    sampler: ID3D11SamplerState,
    raster: ID3D11RasterizerState,
    depth: ID3D11DepthStencilState,
    opaque: ID3D11BlendState,
    straight: ID3D11BlendState,
    premultiplied: ID3D11BlendState,
    pixels: Option<Image>,
    upload: upload::Upload,
    ink: [u32; 4],
    scene: Option<Image>,
    passes: [Option<Image>; 2],
    world: Option<world::Pipeline>,
}

impl Renderer {
    /// A replacement device needs its own textures even at the same resolution.
    pub fn for_context<'a>(
        slot: &'a mut Option<Self>,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
    ) -> Result<&'a mut Self> {
        if slot.as_ref().is_none_or(|r| {
            r.device.as_raw() != device.as_raw() || r.context.as_raw() != context.as_raw()
        }) {
            *slot = Some(Self::new(device, context)?);
        }
        Ok(slot.as_mut().unwrap())
    }

    pub fn new(device: &ID3D11Device, context: &ID3D11DeviceContext) -> Result<Self> {
        unsafe {
            let mut vs = None;
            device.CreateVertexShader(
                include_bytes!(concat!(env!("OUT_DIR"), "/vs.cso")),
                None,
                Some(&mut vs),
            )?;
            let pixel = |code: &[u8]| -> Result<ID3D11PixelShader> {
                let mut ps = None;
                device.CreatePixelShader(code, None, Some(&mut ps))?;
                made(ps)
            };
            let desc = D3D11_BUFFER_DESC {
                ByteWidth: size_of::<Constants>() as u32,
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                ..Default::default()
            };
            let mut constants = None;
            device.CreateBuffer(&desc, None, Some(&mut constants))?;
            let clamp = D3D11_TEXTURE_ADDRESS_CLAMP;
            let desc = D3D11_SAMPLER_DESC {
                Filter: D3D11_FILTER_MIN_MAG_LINEAR_MIP_POINT,
                AddressU: clamp,
                AddressV: clamp,
                AddressW: clamp,
                MaxLOD: f32::MAX,
                ComparisonFunc: D3D11_COMPARISON_NEVER,
                ..Default::default()
            };
            let mut sampler = None;
            device.CreateSamplerState(&desc, Some(&mut sampler))?;
            let desc = D3D11_RASTERIZER_DESC {
                FillMode: D3D11_FILL_SOLID,
                CullMode: D3D11_CULL_NONE,
                DepthClipEnable: true.into(),
                ..Default::default()
            };
            let mut raster = None;
            device.CreateRasterizerState(&desc, Some(&mut raster))?;
            let mut depth = None;
            device
                .CreateDepthStencilState(&D3D11_DEPTH_STENCIL_DESC::default(), Some(&mut depth))?;
            let blend = |on: bool, source: D3D11_BLEND| -> Result<ID3D11BlendState> {
                let mut desc = D3D11_BLEND_DESC::default();
                desc.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
                    BlendEnable: on.into(),
                    SrcBlend: source,
                    DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
                    BlendOp: D3D11_BLEND_OP_ADD,
                    SrcBlendAlpha: D3D11_BLEND_ONE,
                    DestBlendAlpha: D3D11_BLEND_INV_SRC_ALPHA,
                    BlendOpAlpha: D3D11_BLEND_OP_ADD,
                    RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
                };
                let mut state = None;
                device.CreateBlendState(&desc, Some(&mut state))?;
                made(state)
            };
            Ok(Renderer {
                device: device.clone(),
                context: context.clone(),
                vs: made(vs)?,
                menu: pixel(include_bytes!(concat!(env!("OUT_DIR"), "/ps_menu.cso")))?,
                shrink: pixel(include_bytes!(concat!(env!("OUT_DIR"), "/ps_shrink.cso")))?,
                blur: pixel(include_bytes!(concat!(env!("OUT_DIR"), "/ps_blur.cso")))?,
                glass: pixel(include_bytes!(concat!(env!("OUT_DIR"), "/ps_glass.cso")))?,
                constants: made(constants)?,
                sampler: made(sampler)?,
                raster: made(raster)?,
                depth: made(depth)?,
                opaque: blend(false, D3D11_BLEND_ONE)?,
                straight: blend(true, D3D11_BLEND_SRC_ALPHA)?,
                premultiplied: blend(true, D3D11_BLEND_ONE)?,
                pixels: None,
                upload: upload::Upload::new(device, context),
                ink: [0; 4],
                scene: None,
                passes: [None, None],
                world: None,
            })
        }
    }

    /// Take the changed pixels of `shown` into the texture.
    pub fn upload(&mut self, shown: &mut Shown) -> Result<()> {
        let size = (shown.width, shown.height);
        if size.0 == 0 || size.1 == 0 {
            return Ok(());
        }
        if self.pixels.as_ref().is_none_or(|i| i.size != size) {
            upload::check_rgba(shown)?;
            let image = Image::new(&self.device, size, DXGI_FORMAT_R8G8B8A8_UNORM, false)?;
            // No earlier draw can be using a newly created texture.
            unsafe {
                self.context.UpdateSubresource(
                    &image.texture,
                    0,
                    None,
                    shown.pixels.as_ptr().cast(),
                    size.0 * 4,
                    0,
                )
            };
            self.pixels = Some(image);
            self.upload.replaced();
            shown.dirty.clear();
        } else if !shown.dirty.is_empty() {
            self.upload.send(
                &self.device,
                &self.context,
                &self.pixels.as_ref().unwrap().texture,
                shown,
            )?;
        }
        self.ink = shown.ink.unwrap_or([0, 0, size.0, size.1]);
        Ok(())
    }

    /// Draw the menu over `target` (the view being drawn to), moved by `offset`
    /// pixels: a window being dragged.
    pub fn draw(
        &mut self,
        target: &ID3D11RenderTargetView,
        backdrops: &[Backdrop],
        offset: (i32, i32),
    ) -> Result<()> {
        if self.pixels.is_none() {
            return Ok(());
        }
        let saved = Saved::take(&self.context);
        let result = self.draw_inner(target, backdrops, offset);
        saved.restore(&self.context);
        result
    }

    fn draw_inner(
        &mut self,
        target: &ID3D11RenderTargetView,
        backdrops: &[Backdrop],
        offset: (i32, i32),
    ) -> Result<()> {
        let mut view = D3D11_RENDER_TARGET_VIEW_DESC::default();
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        let screen: ID3D11Texture2D = unsafe {
            target.GetDesc(&mut view);
            let screen: ID3D11Texture2D = target.GetResource()?.cast()?;
            screen.GetDesc(&mut desc);
            screen
        };
        unsafe {
            let c = &self.context;
            c.IASetInputLayout(None);
            c.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            c.VSSetShader(&self.vs, None);
            c.HSSetShader(None, None);
            c.DSSetShader(None, None);
            c.GSSetShader(None, None);
            c.PSSetConstantBuffers(0, Some(&[Some(self.constants.clone())]));
            c.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            c.RSSetState(&self.raster);
            c.OMSetDepthStencilState(&self.depth, 0);
        }
        let full = (desc.Width, desc.Height);
        let mut blurred = false;
        for b in backdrops
            .iter()
            .filter(|b| b.alpha > 0.001 && b.sigma > 0.0)
        {
            let b = Backdrop {
                bounds: b.bounds + kurbo::Vec2::new(offset.0 as f64, offset.1 as f64),
                ..b.clone()
            };
            self.glass(target, &screen, &desc, view.Format, full, &b)?;
            blurred = true;
        }
        // SV_Position stays in target coordinates. Clip the viewport, keeping
        // the original offset for the one-to-one load during a window drag.
        let [l, t, r, b] = self.ink;
        let x = l.saturating_add_signed(offset.0);
        let y = t.saturating_add_signed(offset.1);
        let right = r.saturating_add_signed(offset.0).min(full.0);
        let bottom = b.saturating_add_signed(offset.1).min(full.1);
        if x < right && y < bottom {
            let menu = self.pixels.as_ref().unwrap();
            let c = Constants {
                area: [offset.0 as f32, offset.1 as f32, 0.0, 0.0],
                ..Default::default()
            };
            self.pass_at(
                target,
                (x, y, right - x, bottom - y),
                &self.menu,
                &menu.view,
                &self.premultiplied,
                &c,
            );
            self.upload.sampled(blurred);
        }
        Ok(())
    }

    /// Blur what is on the target under `b` and draw it back in place.
    fn glass(
        &mut self,
        target: &ID3D11RenderTargetView,
        screen: &ID3D11Texture2D,
        desc: &D3D11_TEXTURE2D_DESC,
        format: DXGI_FORMAT,
        full: (u32, u32),
        b: &Backdrop,
    ) -> Result<()> {
        let x0 = (b.bounds.x0.max(0.0) as u32).min(full.0);
        let y0 = (b.bounds.y0.max(0.0) as u32).min(full.1);
        let x1 = (b.bounds.x1.max(0.0) as u32).min(full.0);
        let y1 = (b.bounds.y1.max(0.0) as u32).min(full.1);
        if x1 <= x0 || y1 <= y0 {
            return Ok(());
        }
        let (w, h) = (x1 - x0, y1 - y0);
        // A wide Gaussian loses nothing at a lower resolution.
        let n: u32 = if b.sigma >= 8.0 {
            4
        } else if b.sigma >= 3.0 {
            2
        } else {
            1
        };
        let small = (w.div_ceil(n), h.div_ceil(n));
        let scene = Image::ensure(&mut self.scene, &self.device, full, format, None)?;
        unsafe {
            // The target cannot be read while bound.
            self.context.OMSetRenderTargets(None, None);
            if desc.SampleDesc.Count > 1 {
                self.context
                    .ResolveSubresource(&scene.texture, 0, screen, 0, format);
            } else {
                let area = D3D11_BOX {
                    left: x0,
                    top: y0,
                    front: 0,
                    right: x1,
                    bottom: y1,
                    back: 1,
                };
                self.context.CopySubresourceRegion(
                    &scene.texture,
                    0,
                    x0,
                    y0,
                    0,
                    screen,
                    0,
                    Some(&area),
                );
            }
        }
        let [one, two] = &mut self.passes;
        Image::ensure(
            one,
            &self.device,
            small,
            DXGI_FORMAT_R16G16B16A16_FLOAT,
            Some(&self.context),
        )?;
        Image::ensure(
            two,
            &self.device,
            small,
            DXGI_FORMAT_R16G16B16A16_FLOAT,
            Some(&self.context),
        )?;
        let (scene, one, two) = (
            self.scene.as_ref().unwrap(),
            self.passes[0].as_ref().unwrap(),
            self.passes[1].as_ref().unwrap(),
        );
        let (one_rtv, two_rtv) = (one.target.as_ref().unwrap(), two.target.as_ref().unwrap());
        let mut c = Constants {
            area: [x0 as f32, y0 as f32, w as f32, h as f32],
            scaled: [small.0 as f32, small.1 as f32, 0.0, 0.0],
            look: [b.sigma / n as f32, b.radius as f32, b.alpha, n as f32],
        };
        self.pass(one_rtv, small, &self.shrink, &scene.view, &self.opaque, &c);
        c.scaled[2] = 1.0;
        self.pass(two_rtv, small, &self.blur, &one.view, &self.opaque, &c);
        (c.scaled[2], c.scaled[3]) = (0.0, 1.0);
        self.pass(one_rtv, small, &self.blur, &two.view, &self.opaque, &c);
        self.pass_at(
            target,
            (x0, y0, w, h),
            &self.glass,
            &one.view,
            &self.straight,
            &c,
        );
        Ok(())
    }

    fn pass(
        &self,
        target: &ID3D11RenderTargetView,
        size: (u32, u32),
        ps: &ID3D11PixelShader,
        image: &ID3D11ShaderResourceView,
        blend: &ID3D11BlendState,
        c: &Constants,
    ) {
        self.pass_at(target, (0, 0, size.0, size.1), ps, image, blend, c);
    }

    fn pass_at(
        &self,
        target: &ID3D11RenderTargetView,
        at: (u32, u32, u32, u32),
        ps: &ID3D11PixelShader,
        image: &ID3D11ShaderResourceView,
        blend: &ID3D11BlendState,
        c: &Constants,
    ) {
        let port = D3D11_VIEWPORT {
            TopLeftX: at.0 as f32,
            TopLeftY: at.1 as f32,
            Width: at.2 as f32,
            Height: at.3 as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };
        unsafe {
            let x = &self.context;
            // The last pass's source may be this one's target.
            x.PSSetShaderResources(0, Some(&[None]));
            x.OMSetRenderTargets(Some(&[Some(target.clone())]), None);
            x.OMSetBlendState(blend, None, u32::MAX);
            x.RSSetViewports(Some(&[port]));
            x.UpdateSubresource(
                &self.constants,
                0,
                None,
                c as *const Constants as *const c_void,
                0,
                0,
            );
            x.PSSetShader(ps, None);
            x.PSSetShaderResources(0, Some(&[Some(image.clone())]));
            x.Draw(3, 0);
        }
    }
}

/// The context state the menu touches.
struct Saved {
    layout: Option<ID3D11InputLayout>,
    topology: D3D_PRIMITIVE_TOPOLOGY,
    vs: Option<ID3D11VertexShader>,
    hs: Option<ID3D11HullShader>,
    ds: Option<ID3D11DomainShader>,
    gs: Option<ID3D11GeometryShader>,
    ps: Option<ID3D11PixelShader>,
    constants: [Option<ID3D11Buffer>; 1],
    samplers: [Option<ID3D11SamplerState>; 1],
    views: [Option<ID3D11ShaderResourceView>; 1],
    raster: Option<ID3D11RasterizerState>,
    ports: [D3D11_VIEWPORT; D3D11_VIEWPORT_AND_SCISSORRECT_OBJECT_COUNT_PER_PIPELINE as usize],
    port_count: usize,
    targets: [Option<ID3D11RenderTargetView>; D3D11_SIMULTANEOUS_RENDER_TARGET_COUNT as usize],
    stencil: Option<ID3D11DepthStencilView>,
    depth: Option<ID3D11DepthStencilState>,
    reference: u32,
    blend: Option<ID3D11BlendState>,
    factor: [f32; 4],
    mask: u32,
}

impl Saved {
    fn take(c: &ID3D11DeviceContext) -> Self {
        unsafe {
            let (mut vs, mut hs, mut ds, mut gs, mut ps) = (None, None, None, None, None);
            // The host must not use dynamic shader class instances.
            c.VSGetShader(&mut vs, None, None);
            c.HSGetShader(&mut hs, None, None);
            c.DSGetShader(&mut ds, None, None);
            c.GSGetShader(&mut gs, None, None);
            c.PSGetShader(&mut ps, None, None);
            let (mut constants, mut samplers, mut views) = ([None], [None], [None]);
            c.PSGetConstantBuffers(0, Some(&mut constants));
            c.PSGetSamplers(0, Some(&mut samplers));
            c.PSGetShaderResources(0, Some(&mut views));
            let mut ports = [D3D11_VIEWPORT::default();
                D3D11_VIEWPORT_AND_SCISSORRECT_OBJECT_COUNT_PER_PIPELINE as usize];
            let mut count = ports.len() as u32;
            c.RSGetViewports(&mut count, Some(ports.as_mut_ptr()));
            let mut targets = std::array::from_fn(|_| None);
            let mut stencil = None;
            c.OMGetRenderTargets(Some(&mut targets), Some(&mut stencil));
            let (mut depth, mut reference) = (None, 0);
            c.OMGetDepthStencilState(Some(&mut depth), Some(&mut reference));
            let (mut blend, mut factor, mut mask) = (None, [0.0; 4], 0);
            c.OMGetBlendState(Some(&mut blend), Some(&mut factor), Some(&mut mask));
            Saved {
                layout: c.IAGetInputLayout().ok(),
                topology: c.IAGetPrimitiveTopology(),
                vs,
                hs,
                ds,
                gs,
                ps,
                constants,
                samplers,
                views,
                raster: c.RSGetState().ok(),
                ports,
                port_count: count as usize,
                targets,
                stencil,
                depth,
                reference,
                blend,
                factor,
                mask,
            }
        }
    }

    fn restore(self, c: &ID3D11DeviceContext) {
        unsafe {
            c.PSSetShaderResources(0, Some(&[None]));
            c.OMSetRenderTargets(Some(&self.targets), self.stencil.as_ref());
            c.OMSetBlendState(self.blend.as_ref(), Some(&self.factor), self.mask);
            c.OMSetDepthStencilState(self.depth.as_ref(), self.reference);
            c.RSSetState(self.raster.as_ref());
            c.RSSetViewports(Some(&self.ports[..self.port_count]));
            c.PSSetShaderResources(0, Some(&self.views));
            c.PSSetSamplers(0, Some(&self.samplers));
            c.PSSetConstantBuffers(0, Some(&self.constants));
            c.PSSetShader(self.ps.as_ref(), None);
            c.GSSetShader(self.gs.as_ref(), None);
            c.DSSetShader(self.ds.as_ref(), None);
            c.HSSetShader(self.hs.as_ref(), None);
            c.VSSetShader(self.vs.as_ref(), None);
            c.IASetPrimitiveTopology(self.topology);
            c.IASetInputLayout(self.layout.as_ref());
        }
    }
}

/// The host's raw COM pointers as interfaces, without taking references.
/// None when one is null.
///
/// # Safety
/// The pointers must be null or a live ID3D11Device, its immediate
/// ID3D11DeviceContext and an ID3D11RenderTargetView.
pub unsafe fn borrow<T>(
    device: *mut c_void,
    context: *mut c_void,
    target: *mut c_void,
    f: impl FnOnce(&ID3D11Device, &ID3D11DeviceContext, &ID3D11RenderTargetView) -> T,
) -> Option<T> {
    unsafe {
        Some(f(
            ID3D11Device::from_raw_borrowed(&device)?,
            ID3D11DeviceContext::from_raw_borrowed(&context)?,
            ID3D11RenderTargetView::from_raw_borrowed(&target)?,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::HMODULE;
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_WARP;

    fn warp() -> (ID3D11Device, ID3D11DeviceContext) {
        let (mut device, mut context) = (None, None);
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_WARP,
                HMODULE::default(),
                Default::default(),
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .unwrap();
        }
        (device.unwrap(), context.unwrap())
    }

    #[test]
    #[ignore = "Local renderer startup benchmark; run alone with --ignored --nocapture"]
    fn renderer_startup() {
        let (device, context) = warp();
        let mut times = [0; 41];
        for elapsed in &mut times {
            let start = std::time::Instant::now();
            let renderer = Renderer::new(&device, &context).unwrap();
            *elapsed = start.elapsed().as_nanos();
            drop(renderer);
        }
        let first = times[0];
        times.sort_unstable();
        println!(
            "WARP renderer us: first={:.1} median={:.1} max={:.1}",
            first as f64 / 1e3,
            times[20] as f64 / 1e3,
            times[40] as f64 / 1e3
        );
    }

    fn read(device: &ID3D11Device, context: &ID3D11DeviceContext, image: &Image) -> Vec<u8> {
        let (w, h) = image.size;
        unsafe {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            image.texture.GetDesc(&mut desc);
            desc.Usage = D3D11_USAGE_STAGING;
            desc.BindFlags = 0;
            desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            let mut copy = None;
            device
                .CreateTexture2D(&desc, None, Some(&mut copy))
                .unwrap();
            let copy = copy.unwrap();
            context.CopyResource(&copy, &image.texture);
            let mut map = D3D11_MAPPED_SUBRESOURCE::default();
            context
                .Map(&copy, 0, D3D11_MAP_READ, 0, Some(&mut map))
                .unwrap();
            let mut out = Vec::new();
            for y in 0..h as usize {
                out.extend_from_slice(std::slice::from_raw_parts(
                    (map.pData as *const u8).add(y * map.RowPitch as usize),
                    w as usize * 4,
                ));
            }
            context.Unmap(&copy, 0);
            out
        }
    }

    #[test]
    fn world_triangles_interpolate_rgba_and_restore_the_context() {
        use windows::Win32::Graphics::Direct3D::D3D11_PRIMITIVE_TOPOLOGY_LINELIST;
        let (device, context) = warp();
        let mut renderer = Renderer::new(&device, &context).unwrap();
        let size = (64, 40);
        let image = Image::new(&device, size, DXGI_FORMAT_R8G8B8A8_UNORM, true).unwrap();
        let other = Image::new(&device, size, DXGI_FORMAT_R8G8B8A8_UNORM, true).unwrap();
        let target = image.target.as_ref().unwrap();
        let v = |x, y, rgba| WorldVertex {
            x,
            y,
            color: u32::from_le_bytes(rgba),
        };
        // Opposite windings. The second triangle varies only alpha over blue.
        let triangles = [
            v(0.5, 0.5, [255, 0, 0, 255]),
            v(32.5, 0.5, [0, 255, 0, 255]),
            v(0.5, 32.5, [0, 0, 255, 255]),
            v(32.5, 0.5, [255, 0, 0, 0]),
            v(32.5, 32.5, [255, 0, 0, 255]),
            v(64.5, 0.5, [255, 0, 0, 255]),
        ];
        let vertex_slots = || unsafe {
            let (mut vb, mut stride, mut offset, mut cb) = (None, 0, 0, [None]);
            context.IAGetVertexBuffers(0, 1, Some(&mut vb), Some(&mut stride), Some(&mut offset));
            context.VSGetConstantBuffers(0, Some(&mut cb));
            (vb, stride, offset, cb)
        };
        unsafe {
            let mut vb = None;
            let mut cb = None;
            let mut desc = D3D11_BUFFER_DESC {
                ByteWidth: 256,
                BindFlags: D3D11_BIND_VERTEX_BUFFER.0 as u32,
                ..Default::default()
            };
            device.CreateBuffer(&desc, None, Some(&mut vb)).unwrap();
            desc.BindFlags = D3D11_BIND_CONSTANT_BUFFER.0 as u32;
            device.CreateBuffer(&desc, None, Some(&mut cb)).unwrap();
            context.ClearRenderTargetView(target, &[0., 0., 1., 0.25]);
            context.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_LINELIST);
            context.IASetVertexBuffers(0, 1, Some(&vb), Some(&20), Some(&4));
            context.VSSetConstantBuffers(0, Some(&[cb]));
            context.VSSetShader(&renderer.vs, None);
            context.PSSetShader(&renderer.menu, None);
            context.PSSetShaderResources(0, Some(&[Some(image.view.clone())]));
            context.OMSetRenderTargets(Some(&[other.target.clone()]), None);
            context.OMSetBlendState(&renderer.opaque, Some(&[0.5; 4]), 0x55);
            context.OMSetDepthStencilState(None, 42);
            context.RSSetViewports(Some(&[D3D11_VIEWPORT {
                Width: 12.,
                Height: 9.,
                MaxDepth: 1.,
                ..Default::default()
            }]));
        }
        let before = Saved::take(&context);
        let slots = vertex_slots();
        assert_eq!(size_of::<WorldVertex>(), 12);
        renderer.draw_world(target, size.0, size.1, &[]).unwrap();
        assert!(
            renderer
                .draw_world(target, size.0, size.1, &triangles[..2])
                .is_err()
        );
        renderer
            .draw_world(target, size.0, size.1, &triangles)
            .unwrap();
        // Grow the buffer, then reuse it without disturbing any covered pixels.
        for count in [300, 3] {
            renderer
                .draw_world(target, size.0, size.1, &vec![WorldVertex::default(); count])
                .unwrap();
        }
        let after = Saved::take(&context);
        assert_eq!(vertex_slots(), slots);
        assert_eq!(after.layout, before.layout);
        assert_eq!(after.topology, before.topology);
        assert_eq!(after.vs, before.vs);
        assert_eq!(after.ps, before.ps);
        assert_eq!(after.views, before.views);
        assert_eq!(after.targets, before.targets);
        assert_eq!(after.raster, before.raster);
        assert_eq!(
            &after.ports[..after.port_count],
            &before.ports[..before.port_count]
        );
        assert_eq!(
            (after.depth, after.reference),
            (before.depth, before.reference)
        );
        assert_eq!(
            (after.blend, after.factor, after.mask),
            (before.blend, before.factor, before.mask)
        );
        let pixels = read(&device, &context, &image);
        let check = |x: usize, y: usize, expected: [u8; 4]| {
            let at = (y * size.0 as usize + x) * 4;
            let actual = &pixels[at..at + 4];
            assert!(
                actual
                    .iter()
                    .zip(expected)
                    .all(|(&a, b)| a.abs_diff(b) <= 1),
                "{x},{y}: {actual:?} vs {expected:?}"
            );
        };
        check(8, 8, [128, 64, 64, 255]);
        check(16, 8, [64, 128, 64, 255]);
        check(40, 8, [128, 0, 128, 159]);
        check(30, 35, [0, 0, 255, 64]);
    }

    fn exact(src: &[u8], w: usize, h: usize, sigma: f32) -> Vec<u8> {
        let reach = (sigma * 4.0).ceil() as i64;
        let weight = |i: i64| (-0.5 * (i as f64 / sigma as f64).powi(2)).exp();
        let total: f64 = (-reach..=reach).map(weight).sum();
        let mirror = |v: i64, n: usize| {
            let n = n as i64;
            let v = if v < 0 { -v - 1 } else { v };
            (if v >= n { 2 * n - 1 - v } else { v }) as usize
        };
        let pass = |src: &[f64], across: bool| -> Vec<f64> {
            (0..w * h * 4)
                .map(|at| {
                    let (x, y, c) = (at / 4 % w, at / 4 / w, at % 4);
                    (-reach..=reach)
                        .map(|i| {
                            let (sx, sy) = if across {
                                (mirror(x as i64 + i, w), y)
                            } else {
                                (x, mirror(y as i64 + i, h))
                            };
                            src[(sy * w + sx) * 4 + c] * weight(i)
                        })
                        .sum::<f64>()
                        / total
                })
                .collect()
        };
        let src: Vec<f64> = src.iter().map(|v| *v as f64).collect();
        pass(&pass(&src, true), false)
            .into_iter()
            .map(|v| v.round() as u8)
            .collect()
    }

    /// A moved picture is the picture drawn at its new place.
    #[test]
    fn a_moved_menu_is_the_menu_elsewhere() {
        let (w, h) = (200u32, 160u32);
        let (device, context) = warp();
        let mut renderer = Renderer::new(&device, &context).unwrap();
        let mut render = |at: (usize, usize), offset: (i32, i32)| {
            let mut pixels = vec![0u8; (w * h * 4) as usize];
            for y in 0..60usize {
                for x in 0..80usize {
                    pixels[((y + at.1) * w as usize + x + at.0) * 4..][..4]
                        .copy_from_slice(&[x as u8, y as u8, 40, 128]);
                }
            }
            let mut shown = Shown {
                width: w,
                height: h,
                pixels: pixels.into(),
                dirty: vec![[0, 0, w, h]],
                ..Default::default()
            };
            let out = Image::new(&device, (w, h), DXGI_FORMAT_R8G8B8A8_UNORM, true).unwrap();
            let background: Vec<u8> = (0..w * h)
                .flat_map(|i| [(i % w) as u8, (i / w) as u8, (i * 7 % 251) as u8, 255])
                .collect();
            unsafe {
                context.UpdateSubresource(
                    &out.texture,
                    0,
                    None,
                    background.as_ptr() as *const c_void,
                    w * 4,
                    0,
                )
            };
            renderer.upload(&mut shown).unwrap();
            let bounds = kurbo::Rect::new(
                at.0 as f64,
                at.1 as f64,
                at.0 as f64 + 80.0,
                at.1 as f64 + 60.0,
            );
            renderer
                .draw(
                    out.target.as_ref().unwrap(),
                    &[Backdrop {
                        bounds,
                        radius: 9.0,
                        sigma: 4.0,
                        alpha: 1.0,
                    }],
                    offset,
                )
                .unwrap();
            read(&device, &context, &out)
        };
        let there = render((110, 90), (0, 0));
        assert!(render((0, 0), (110, 90)) == there);
        assert!(render((120, 100), (-10, -10)) == there);
    }

    #[test]
    fn bounded_menu_matches_the_full_pass_including_drag_and_glass() {
        let (device, context) = warp();
        let mut renderer = Renderer::new(&device, &context).unwrap();
        for (w, h) in [(183u32, 127u32), (240, 156), (128, 99)] {
            let ink = [13, 9, w - 24, h - 17];
            let mut pixels = vec![0; (w * h * 4) as usize];
            for y in ink[1]..ink[3] {
                for x in ink[0]..ink[2] {
                    pixels[((y * w + x) * 4) as usize..][..4].copy_from_slice(&[
                        (x % 97) as u8,
                        (y % 91) as u8,
                        84,
                        (100 + (x * y) % 156) as u8,
                    ]);
                }
            }
            let mut shown = Shown {
                width: w,
                height: h,
                pixels: pixels.into(),
                ..Default::default()
            };
            let backdrop = Backdrop {
                bounds: kurbo::Rect::new(4., 7., 88., 89.),
                radius: 7.,
                sigma: 4.,
                alpha: 0.81,
            };
            for format in [
                DXGI_FORMAT_R8G8B8A8_UNORM,
                DXGI_FORMAT_R8G8B8A8_UNORM_SRGB,
                DXGI_FORMAT_R10G10B10A2_UNORM,
            ] {
                let out = Image::new(&device, (w, h), format, true).unwrap();
                let background: Vec<u8> = (0..w * h * 4).map(|i| (i * 13 % 251) as u8).collect();
                let mut render = |ink, offset| {
                    shown.ink = ink;
                    renderer.upload(&mut shown).unwrap();
                    unsafe {
                        context.UpdateSubresource(
                            &out.texture,
                            0,
                            None,
                            background.as_ptr().cast(),
                            w * 4,
                            0,
                        )
                    };
                    renderer
                        .draw(
                            out.target.as_ref().unwrap(),
                            std::slice::from_ref(&backdrop),
                            offset,
                        )
                        .unwrap();
                    read(&device, &context, &out)
                };
                for offset in [
                    (0, 0),
                    (15, 11),
                    (-22, -13),
                    (49, 34),
                    (-85, 100),
                    (500, -120),
                ] {
                    assert!(
                        render(None, offset) == render(Some(ink), offset),
                        "{format:?} {w} {offset:?}"
                    );
                }
            }
        }
    }

    #[test]
    #[ignore = "WARP compositing benchmark with completion fence; run alone in release"]
    fn menu_pass_cost() {
        let (device, context) = warp();
        let mut renderer = Renderer::new(&device, &context).unwrap();
        // A one-pixel read waits for this draw, without timing a full readback.
        let desc = D3D11_TEXTURE2D_DESC {
            Width: 1,
            Height: 1,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            ..Default::default()
        };
        let mut copy = None;
        unsafe {
            device
                .CreateTexture2D(&desc, None, Some(&mut copy))
                .unwrap()
        };
        let copy = copy.unwrap();
        for (w, h) in [(1920u32, 1080u32), (2560, 1440)] {
            let (x, y) = (w / 2, h / 2);
            let ink = [x - 630, y - 455, x + 630, y + 455];
            let mut pixels = vec![0; (w * h * 4) as usize];
            for line in ink[1]..ink[3] {
                pixels[((line * w + ink[0]) * 4) as usize..((line * w + ink[2]) * 4) as usize]
                    .fill(154);
            }
            let mut shown = Shown {
                width: w,
                height: h,
                pixels: pixels.into(),
                ..Default::default()
            };
            let out = Image::new(&device, (w, h), desc.Format, true).unwrap();
            let area = D3D11_BOX {
                left: x,
                top: y,
                front: 0,
                right: x + 1,
                bottom: y + 1,
                back: 1,
            };
            let mut samples = [Vec::new(), Vec::new()];
            for i in 0..544 {
                for mode in [i % 2, 1 - i % 2] {
                    shown.ink = (mode != 0).then_some(ink);
                    renderer.upload(&mut shown).unwrap();
                    let start = std::time::Instant::now();
                    renderer
                        .draw(out.target.as_ref().unwrap(), &[], (0, 0))
                        .unwrap();
                    unsafe {
                        context.CopySubresourceRegion(
                            &copy,
                            0,
                            0,
                            0,
                            0,
                            &out.texture,
                            0,
                            Some(&area),
                        );
                        let mut map = D3D11_MAPPED_SUBRESOURCE::default();
                        context
                            .Map(&copy, 0, D3D11_MAP_READ, 0, Some(&mut map))
                            .unwrap();
                        context.Unmap(&copy, 0);
                    }
                    let elapsed = start.elapsed().as_nanos();
                    if i >= 32 {
                        samples[mode].push(elapsed);
                    }
                }
            }
            for (name, mut times) in ["full", "bounded"].into_iter().zip(samples) {
                times.sort_unstable();
                let us = |q: usize| times[(times.len() * q).div_ceil(1000) - 1] as f64 / 1000.;
                println!(
                    "WARP menu {w}x{h} {name} n={} us median={:.2} p99={:.2} p99.9={:.2}",
                    times.len(),
                    us(500),
                    us(990),
                    us(999)
                );
            }
        }
    }

    #[test]
    fn resolve_source_tracks_shrinking_window() {
        let (device, _context) = warp();
        let mut source = None;
        for size in [(640, 480), (320, 240), (192, 300)] {
            let image = Image::ensure(&mut source, &device, size, DXGI_FORMAT_R8G8B8A8_UNORM, None)
                .unwrap();
            assert_eq!(image.size, size);
        }
    }

    #[test]
    fn restores_empty_and_multiple_viewports() {
        let (_, context) = warp();
        let limit = D3D11_VIEWPORT_AND_SCISSORRECT_OBJECT_COUNT_PER_PIPELINE as usize;
        let ports: Vec<_> = (0..limit)
            .map(|i| D3D11_VIEWPORT {
                TopLeftX: i as f32 * 2.0,
                TopLeftY: i as f32,
                Width: 80.0 + i as f32,
                Height: 120.0,
                MinDepth: 0.125,
                MaxDepth: 0.875,
            })
            .collect();
        for n in [0, 1, 3, limit] {
            unsafe {
                context.RSSetViewports(Some(&ports[..n]));
                let saved = Saved::take(&context);
                context.RSSetViewports(Some(&ports[2..4]));
                saved.restore(&context);
                let mut actual = vec![D3D11_VIEWPORT::default(); limit];
                let mut count = limit as u32;
                context.RSGetViewports(&mut count, Some(actual.as_mut_ptr()));
                assert_eq!(count as usize, n);
                assert_eq!(&actual[..n], &ports[..n]);
            }
        }
    }

    #[test]
    fn adjacent_uploads_keep_the_last_pixels_and_leave_gaps_untouched() {
        let (device, context) = warp();
        let mut renderer = Renderer::new(&device, &context).unwrap();
        let (width, height) = (385, 259);
        let mut shown = Shown {
            width,
            height,
            pixels: vec![37; (width * height * 4) as usize].into(),
            ..Default::default()
        };
        renderer.upload(&mut shown).unwrap();
        let mut expected = shown.pixels.to_vec();
        for i in 0..5u8 {
            std::sync::Arc::make_mut(&mut shown.pixels).fill(225 - i);
            for [x0, y0, x1, y1] in [
                [1, 0, 130, 128],
                [130, 0, 320, 128],
                [1, 128, 320, 256],
                [1, 13, 12, 41],
                [350, 240, width, height],
            ] {
                crate::live::add_damage(&mut shown.dirty, [x0, y0, x1, y1]);
                for y in y0..y1 {
                    let row = ((y * width + x0) * 4) as usize..((y * width + x1) * 4) as usize;
                    expected[row.clone()].copy_from_slice(&shown.pixels[row]);
                }
            }
            assert_eq!(shown.dirty.len(), 2);
            renderer.upload(&mut shown).unwrap();
            assert!(shown.dirty.is_empty());
            assert!(read(&device, &context, renderer.pixels.as_ref().unwrap()) == expected);
        }
    }

    #[test]
    fn queued_uploads_keep_every_edge_pixel_and_recreate_on_another_device() {
        let (device, context) = warp();
        check_queued_uploads(device, context, true);
    }

    #[test]
    #[ignore = "Requires a D3D11 hardware adapter"]
    fn hardware_uploads_keep_every_edge_pixel_without_a_transfer_texture() {
        use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
        let (mut device, mut context) = (None, None);
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                Default::default(),
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .unwrap();
        }
        check_queued_uploads(device.unwrap(), context.unwrap(), false);
    }

    fn check_queued_uploads(device: ID3D11Device, context: ID3D11DeviceContext, software: bool) {
        assert_eq!(software_adapter(&device).unwrap(), software);
        let mut slot = None;
        let renderer = Renderer::for_context(&mut slot, &device, &context).unwrap();
        let (w, h) = (611, 435);
        let out = Image::new(&device, (w, h), DXGI_FORMAT_R8G8B8A8_UNORM, true).unwrap();
        let mut expected = vec![47; (w * h * 4) as usize];
        let mut shown = Shown {
            width: w,
            height: h,
            pixels: expected.clone().into(),
            ..Default::default()
        };
        shown.dirty.push([w, 0, w + 1, 1]);
        assert!(renderer.upload(&mut shown).is_err());
        assert!(renderer.pixels.is_none() && shown.dirty.len() == 1);
        shown.dirty.clear();
        renderer.upload(&mut shown).unwrap();
        assert!(renderer.upload.texture().is_none());
        let mut tile = None;
        for i in 0..32_u32 {
            let renderer = Renderer::for_context(&mut slot, &device, &context).unwrap();
            renderer
                .draw(out.target.as_ref().unwrap(), &[], (0, 0))
                .unwrap();
            let x = i * 19 % (w - 266);
            let y = i * 13 % (h - 295);
            let pixels = std::sync::Arc::get_mut(&mut shown.pixels).unwrap();
            // Deliberately change pixels OUTSIDE the uploads too, so copying
            // the enclosing rectangle in place of separate edits would fail.
            pixels.fill((i + 90) as u8);
            for area @ [left, top, right, bottom] in [
                [x, y, x + 261, y + 293],
                [x + 244, y + 11, x + 262, y + 256],
                [w - 1, 0, w, h],
                [1, h - 1, 2, h],
                [w, h, w, h],
            ] {
                for row in top..bottom {
                    let range = ((row * w + left) * 4) as usize..((row * w + right) * 4) as usize;
                    for (n, v) in pixels[range.clone()].iter_mut().enumerate() {
                        *v = (i * 13 + row * 17 + n as u32 * 3) as u8;
                    }
                    expected[range.clone()].copy_from_slice(&pixels[range]);
                }
                shown.dirty.push(area);
            }
            renderer.upload(&mut shown).unwrap();
            assert!(shown.dirty.is_empty());
            assert_eq!(renderer.upload.texture().is_some(), software);
            if let Some(current) = renderer.upload.texture() {
                assert_eq!(tile.get_or_insert_with(|| current.clone()), current);
            }
            if i % 8 == 7 {
                assert!(read(&device, &context, renderer.pixels.as_ref().unwrap()) == expected);
            }
        }
        let (other, second) = warp();
        let renderer = Renderer::for_context(&mut slot, &other, &second).unwrap();
        assert!(renderer.pixels.is_none() && renderer.upload.texture().is_none());
        // A new device must receive the full image even without pending edits.
        renderer.upload(&mut shown).unwrap();
        assert!(read(&other, &second, renderer.pixels.as_ref().unwrap()) == *shown.pixels);
        renderer.upload.sampled(true);
        shown.width = h;
        shown.height = w;
        shown.dirty.push([0, 0, w, h]);
        assert!(renderer.upload(&mut shown).is_err());
        assert_eq!(renderer.pixels.as_ref().unwrap().size, (w, h));
        assert_eq!(shown.dirty, [[0, 0, w, h]]);
        shown.dirty.clear();
        renderer.upload(&mut shown).unwrap();
        assert_eq!(renderer.pixels.as_ref().unwrap().size, (h, w));
        shown.dirty.push([1, 0, h, 1]);
        renderer.upload(&mut shown).unwrap();
        assert!(renderer.upload.texture().is_none());
        renderer.upload.sampled(true);
        shown.dirty.push([0, 1, h, 2]);
        renderer.upload(&mut shown).unwrap();
        assert!(renderer.upload.texture().is_some());
        assert!(read(&other, &second, renderer.pixels.as_ref().unwrap()) == *shown.pixels);
    }

    #[test]
    fn upload_budget_follows_the_previous_draw_and_invalid_damage_is_retryable() {
        let (device, context) = warp();
        let mut r = Renderer::new(&device, &context).unwrap();
        let (w, h) = (1027, 810);
        let out = Image::new(&device, (w, h), DXGI_FORMAT_R8G8B8A8_UNORM, true).unwrap();
        let target = out.target.as_ref().unwrap();
        let mut s = Shown {
            width: w,
            height: h,
            pixels: vec![37; (w * h * 4) as usize].into(),
            ..Default::default()
        };
        r.upload(&mut s).unwrap();
        r.draw(target, &[], (0, 0)).unwrap();
        std::sync::Arc::make_mut(&mut s.pixels).fill(58);
        s.dirty.push([0, 0, w, h]);
        r.upload(&mut s).unwrap();
        assert!(r.upload.texture().is_none());
        assert!(read(&device, &context, r.pixels.as_ref().unwrap()) == *s.pixels);
        let b = Backdrop {
            bounds: kurbo::Rect::new(1., 2., 201., 106.),
            radius: 8.,
            sigma: 8.,
            alpha: 1.,
        };
        r.draw(target, &[b], (0, 0)).unwrap();
        let pixels = std::sync::Arc::make_mut(&mut s.pixels);
        pixels.fill(157);
        pixels.pop();
        s.dirty.push([0, 0, w, h]);
        assert!(r.upload(&mut s).is_err());
        std::sync::Arc::make_mut(&mut s.pixels).push(157);
        for bad in [[0, 0, w + 1, 1], [1, 1, 0, h], [0, 0, 1, u32::MAX]] {
            s.dirty.push(bad);
            assert!(r.upload(&mut s).is_err());
            assert_eq!(s.dirty, [[0, 0, w, h], bad]);
            s.dirty.pop();
        }
        assert!(
            read(&device, &context, r.pixels.as_ref().unwrap())
                .iter()
                .all(|&b| b == 58)
        );
        r.upload(&mut s).unwrap();
        assert!(r.upload.texture().is_some() && s.dirty.is_empty());
        assert!(read(&device, &context, r.pixels.as_ref().unwrap()) == *s.pixels);
    }

    #[test]
    fn deferred_uploads_use_the_right_origin_for_direct_and_discard_copies() {
        let (device, immediate) = warp();
        let mut deferred = None;
        unsafe {
            device
                .CreateDeferredContext(0, Some(&mut deferred))
                .unwrap()
        };
        let ctx = deferred.unwrap();
        let mut r = Renderer::new(&device, &ctx).unwrap();
        let (w, h) = (519, 291);
        let mut s = Shown {
            width: w,
            height: h,
            pixels: vec![0; (w * h * 4) as usize].into(),
            ..Default::default()
        };
        for i in 0..5_u32 {
            if i % 2 == 0 && i != 0 {
                r.upload.sampled(false);
            }
            let pixels = std::sync::Arc::make_mut(&mut s.pixels);
            for y in 21..h {
                for x in 41..w {
                    let at = ((y * w + x) * 4) as usize;
                    pixels[at..at + 4].copy_from_slice(&[x as u8, y as u8, i as u8, 151]);
                }
            }
            s.dirty.push([41, 21, w, h]);
            r.upload(&mut s).unwrap();
            assert_eq!(r.upload.texture().is_some(), i >= 2);
            unsafe {
                let mut commands = None;
                ctx.FinishCommandList(false, Some(&mut commands)).unwrap();
                immediate.ExecuteCommandList(&commands.unwrap(), true);
            }
            assert!(read(&device, &immediate, r.pixels.as_ref().unwrap()) == *s.pixels);
        }
    }

    #[test]
    fn glass_at_a_clipped_edge_does_not_sample_uninitialized_padding() {
        let (device, context) = warp();
        let mut r = Renderer::new(&device, &context).unwrap();
        let (w, h) = (389, 258);
        let out = Image::new(&device, (w, h), DXGI_FORMAT_R8G8B8A8_UNORM, true).unwrap();
        let target = out.target.as_ref().unwrap();
        let mut s = Shown {
            width: w,
            height: h,
            pixels: vec![0; (w * h * 4) as usize].into(),
            ..Default::default()
        };
        r.upload(&mut s).unwrap();
        let color = [159u8, 48, 214, 255];
        for (x, y, sigma) in [
            (0, 0, 8.),
            (388, 0, 48.),
            (0, 257, 1.),
            (0, 0, 14.),
            (388, 257, 2.),
        ] {
            unsafe { context.ClearRenderTargetView(target, &color.map(|c| f32::from(c) / 255.)) };
            let bounds = kurbo::Rect::new(x as f64, y as f64, w as f64, h as f64);
            r.draw(
                target,
                &[Backdrop {
                    bounds,
                    radius: 0.,
                    sigma,
                    alpha: 1.,
                }],
                (0, 0),
            )
            .unwrap();
            let result = read(&device, &context, &out);
            assert!(
                result.chunks_exact(4).all(|p| p == color),
                "x={x} y={y} sigma={sigma}"
            );
        }
    }

    #[test]
    #[ignore = "D3D11 upload CPU benchmark; run alone in release with --ignored --nocapture"]
    fn upload_bands_cost() {
        let (device, context) = warp();
        let mut renderer = Renderer::new(&device, &context).unwrap();
        let (width, height) = (1920, 1080);
        let pixels: Vec<_> = (0..width * height * 4).map(|i| (i % 251) as u8).collect();
        let mut shown = Shown {
            width,
            height,
            pixels: pixels.into(),
            ..Default::default()
        };
        renderer.upload(&mut shown).unwrap();
        // Same 9 x 2 tile bands as compose::dirty_areas, over the menu only.
        for pending in [1, 3] {
            let mut bands = Vec::new();
            let mut joined = Vec::new();
            for _ in 0..pending {
                for y in (128..896).step_by(128) {
                    for x in (256_u32..1600).step_by(576) {
                        let r = [x, y, (x + 576).min(1600), y + 128];
                        bands.push(r);
                        crate::live::add_damage(&mut joined, r);
                    }
                }
            }
            let mut samples = [Vec::new(), Vec::new()];
            for i in 0..2112 {
                for mode in [i % 2, 1 - i % 2] {
                    shown.dirty.extend_from_slice([&bands, &joined][mode]);
                    let start = std::time::Instant::now();
                    renderer.upload(&mut shown).unwrap();
                    let elapsed = start.elapsed().as_nanos();
                    if i >= 64 {
                        samples[mode].push(elapsed);
                    }
                }
            }
            for (areas, mut times) in [bands.len(), joined.len()].into_iter().zip(samples) {
                times.sort_unstable();
                let us = |q: usize| times[(times.len() * q).div_ceil(1000) - 1] as f64 / 1000.;
                println!(
                    "WARP pending={pending} areas={areas} n={} us median={:.2} p99={:.2} p99.9={:.2}",
                    times.len(),
                    us(500),
                    us(990),
                    us(999)
                );
            }
        }
        assert!(read(&device, &context, renderer.pixels.as_ref().unwrap()) == *shown.pixels);
    }

    /// The glass is the region's Gaussian blur, the menu's pixels are blended
    /// premultiplied, and the context is left as found.
    #[test]
    fn glass_is_a_gaussian_blur() {
        let (w, h) = (320u32, 240u32);
        let (device, context) = warp();
        let screen = Image::new(&device, (w, h), DXGI_FORMAT_R8G8B8A8_UNORM, true).unwrap();
        let background: Vec<u8> = (0..w * h)
            .flat_map(|i| {
                let (x, y) = (i % w, i / w);
                let v = if (x / 20 + y / 20) % 2 == 0 { 220 } else { 30 };
                [v, (x * 255 / w) as u8, (y * 255 / h) as u8, 255]
            })
            .collect();
        unsafe {
            context.UpdateSubresource(
                &screen.texture,
                0,
                None,
                background.as_ptr() as *const c_void,
                w * 4,
                0,
            )
        };
        for sigma in [2.0f32, 5.0, 18.0] {
            let mut renderer = Renderer::new(&device, &context).unwrap();
            // A half transparent red stripe, premultiplied, over glass.
            let mut pixels = vec![0u8; (w * h * 4) as usize];
            for y in 100..120usize {
                for x in 60..260usize {
                    pixels[(y * w as usize + x) * 4..][..4].copy_from_slice(&[128, 0, 0, 128]);
                }
            }
            let mut shown = Shown {
                width: w,
                height: h,
                pixels: pixels.into(),
                ..Default::default()
            };
            let out = Image::new(&device, (w, h), DXGI_FORMAT_R8G8B8A8_UNORM, true).unwrap();
            unsafe { context.CopyResource(&out.texture, &screen.texture) };
            let target = out.target.clone().unwrap();
            let port = D3D11_VIEWPORT {
                Width: 7.0,
                Height: 9.0,
                MaxDepth: 1.0,
                ..Default::default()
            };
            unsafe {
                context.OMSetRenderTargets(Some(&[Some(target.clone())]), None);
                context.RSSetViewports(Some(&[port]));
            }
            renderer.upload(&mut shown).unwrap();
            assert!(shown.dirty.is_empty());
            let bounds = kurbo::Rect::new(40.0, 30.0, 280.0, 210.0);
            renderer
                .draw(
                    &target,
                    &[Backdrop {
                        bounds,
                        radius: 12.0,
                        sigma,
                        alpha: 1.0,
                    }],
                    (0, 0),
                )
                .unwrap();
            let got = read(&device, &context, &out);

            // The same region under the exact Gaussian, mirrored at its edges.
            let (bw, bh) = (240usize, 180usize);
            let region: Vec<u8> = (0..bh)
                .flat_map(|y| background[((y + 30) * w as usize + 40) * 4..][..bw * 4].to_vec())
                .collect();
            let want = exact(&region, bw, bh, sigma);
            let px = |b: &[u8], x: usize, y: usize, w: usize| -> [i32; 3] {
                std::array::from_fn(|i| b[(y * w + x) * 4 + i] as i32)
            };
            let mut worst = 0;
            for y in 14..60 {
                for x in 14..bw - 14 {
                    let (a, b) = (px(&got, x + 40, y + 30, w as usize), px(&want, x, y, bw));
                    worst = (0..3)
                        .map(|i| (a[i] - b[i]).abs())
                        .max()
                        .unwrap()
                        .max(worst);
                }
            }
            eprintln!("sigma {sigma}: off by {worst}");
            assert!(worst <= 3, "sigma {sigma}: off by {worst}");
            // Outside the region and its corner: untouched.
            assert_eq!(
                px(&got, 10, 10, w as usize),
                px(&background, 10, 10, w as usize)
            );
            assert_eq!(
                px(&got, 40, 30, w as usize),
                px(&background, 40, 30, w as usize)
            );
            // Premultiplied over: 128 + glass / 2.
            let (a, g) = (px(&got, 160, 110, w as usize), px(&want, 120, 80, bw));
            assert!(
                (a[0] - (128 + g[0] * 127 / 255)).abs() <= 6
                    && (a[1] - g[1] * 127 / 255).abs() <= 6,
                "{a:?} over {g:?}"
            );
            unsafe {
                let mut count = 1;
                let mut back = D3D11_VIEWPORT::default();
                context.RSGetViewports(&mut count, Some(&mut back));
                assert_eq!((back.Width, back.Height), (7.0, 9.0));
                let mut targets = [None];
                context.OMGetRenderTargets(Some(&mut targets), None);
                assert_eq!(targets[0].as_ref(), Some(&target));
            }
        }
    }
}
