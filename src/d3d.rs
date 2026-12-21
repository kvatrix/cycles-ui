//! D3D11 presentation: blur the host frame under `backdrop-filter` regions,
//! then composite the UI's premultiplied pixels over the target.

use std::ffi::c_void;

use windows::Win32::Graphics::Direct3D::Fxc::{D3DCOMPILE_OPTIMIZATION_LEVEL3, D3DCompile};
use windows::Win32::Graphics::Direct3D::{
    D3D_PRIMITIVE_TOPOLOGY, D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST, ID3DBlob,
};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::{Error, Interface, PCSTR, Result, s};

use crate::Shown;
use crate::compose::Backdrop;

const SHADER: &str = r#"
cbuffer C : register(b0) {
    float4 area;    // region on the target: x, y, w, h
    float4 scaled;  // blurred region's size, then one step of the blur
    float4 look;    // sigma in scaled pixels, corner radius, opacity, reduction
};
Texture2D image : register(t0);
SamplerState linear_clamp : register(s0);

float4 vs(uint id : SV_VertexID) : SV_Position {
    return float4(id == 1 ? 3 : -1, id == 2 ? -3 : 1, 0, 1);
}

// Menu pixels, one to one, moved by whole pixels; nothing comes from outside the image.
float4 ps_menu(float4 p : SV_Position) : SV_Target { return image.Load(int3(floor(p.xy - area.xy), 0)); }

// The region of the host frame, averaged down.
float4 ps_shrink(float4 p : SV_Position) : SV_Target {
    float2 size; image.GetDimensions(size.x, size.y);
    float n = look.w;
    float2 corner = area.xy + (p.xy - 0.5) * n;
    float3 sum = 0;
    [loop] for (float y = 1; y < n + 1; y += 2)
        [loop] for (float x = 1; x < n + 1; x += 2) {
            float2 at = n < 2 ? corner + 0.5 : corner + float2(x, y);
            at = clamp(at, area.xy + 0.5, area.xy + area.zw - 0.5);
            sum += image.SampleLevel(linear_clamp, at / size, 0).rgb;
        }
    float taps = max(1, ceil(n / 2));
    return float4(sum / (taps * taps), 1);
}

// One direction of the Gaussian, mirrored at the region's edges.
float4 ps_blur(float4 p : SV_Position) : SV_Target {
    float2 size; image.GetDimensions(size.x, size.y);
    int reach = (int)ceil(look.x * 3);
    float3 sum = 0; float total = 0;
    [loop] for (int i = -reach; i <= reach; ++i) {
        float w = exp(-0.5 * i * i / (look.x * look.x));
        float2 at = p.xy + scaled.zw * i;
        at = scaled.xy - abs(scaled.xy - abs(at));
        at = clamp(at, 0.5, scaled.xy - 0.5);
        sum += image.SampleLevel(linear_clamp, at / size, 0).rgb * w;
        total += w;
    }
    return float4(sum / total, 1);
}

// The blurred region inside its rounded corners.
float4 ps_glass(float4 p : SV_Position) : SV_Target {
    float2 size; image.GetDimensions(size.x, size.y);
    float2 at = clamp((p.xy - area.xy) * scaled.xy / area.zw, 0.5, scaled.xy - 0.5);
    float3 rgb = image.SampleLevel(linear_clamp, at / size, 0).rgb;
    float2 middle = area.zw * 0.5;
    float r = min(look.y, min(middle.x, middle.y));
    float2 q = abs(p.xy - area.xy - middle) - middle + r;
    float d = length(max(q, 0)) + min(max(q.x, q.y), 0) - r;
    return float4(rgb, saturate(0.5 - d) * look.z);
}
"#;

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
        target: bool,
    ) -> Result<&'a Image> {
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
            *slot = Some(Image::new(device, size, format, target)?);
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
    scene: Option<Image>,
    passes: [Option<Image>; 2],
}

fn compile(entry: PCSTR, target: PCSTR) -> Result<ID3DBlob> {
    let mut code = None;
    let mut errors = None;
    let compiled = unsafe {
        D3DCompile(
            SHADER.as_ptr() as *const c_void,
            SHADER.len(),
            None,
            None,
            None,
            entry,
            target,
            D3DCOMPILE_OPTIMIZATION_LEVEL3,
            0,
            &mut code,
            Some(&mut errors),
        )
    };
    if let Err(e) = compiled {
        let text = errors
            .map(|b: ID3DBlob| String::from_utf8_lossy(bytes(&b)).into_owned())
            .unwrap_or_default();
        return Err(Error::new(e.code(), text));
    }
    made(code)
}

fn bytes(blob: &ID3DBlob) -> &[u8] {
    unsafe {
        std::slice::from_raw_parts(blob.GetBufferPointer() as *const u8, blob.GetBufferSize())
    }
}

impl Renderer {
    pub fn new(device: &ID3D11Device, context: &ID3D11DeviceContext) -> Result<Self> {
        unsafe {
            let mut vs = None;
            device.CreateVertexShader(
                bytes(&compile(s!("vs"), s!("vs_5_0"))?),
                None,
                Some(&mut vs),
            )?;
            let pixel = |entry| -> Result<ID3D11PixelShader> {
                let mut ps = None;
                device.CreatePixelShader(
                    bytes(&compile(entry, s!("ps_5_0"))?),
                    None,
                    Some(&mut ps),
                )?;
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
                menu: pixel(s!("ps_menu"))?,
                shrink: pixel(s!("ps_shrink"))?,
                blur: pixel(s!("ps_blur"))?,
                glass: pixel(s!("ps_glass"))?,
                constants: made(constants)?,
                sampler: made(sampler)?,
                raster: made(raster)?,
                depth: made(depth)?,
                opaque: blend(false, D3D11_BLEND_ONE)?,
                straight: blend(true, D3D11_BLEND_SRC_ALPHA)?,
                premultiplied: blend(true, D3D11_BLEND_ONE)?,
                pixels: None,
                scene: None,
                passes: [None, None],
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
            self.pixels = Some(Image::new(
                &self.device,
                size,
                DXGI_FORMAT_R8G8B8A8_UNORM,
                false,
            )?);
            shown.dirty = vec![[0, 0, size.0, size.1]];
        }
        let texture = &self.pixels.as_ref().unwrap().texture;
        let pitch = size.0 * 4;
        for [x0, y0, x1, y1] in shown.dirty.drain(..) {
            let area = D3D11_BOX {
                left: x0,
                top: y0,
                front: 0,
                right: x1,
                bottom: y1,
                back: 1,
            };
            let at = y0 as usize * pitch as usize + x0 as usize * 4;
            unsafe {
                self.context.UpdateSubresource(
                    texture,
                    0,
                    Some(&area),
                    shown.pixels[at..].as_ptr() as *const c_void,
                    pitch,
                    0,
                )
            };
        }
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
        for b in backdrops
            .iter()
            .filter(|b| b.alpha > 0.001 && b.sigma > 0.0)
        {
            let b = Backdrop {
                bounds: b.bounds + kurbo::Vec2::new(offset.0 as f64, offset.1 as f64),
                ..b.clone()
            };
            self.glass(target, &screen, &desc, view.Format, full, &b)?;
        }
        let menu = self.pixels.as_ref().unwrap();
        self.pass(
            target,
            full,
            &self.menu,
            &menu.view,
            &self.premultiplied,
            &Constants {
                area: [offset.0 as f32, offset.1 as f32, 0.0, 0.0],
                ..Default::default()
            },
        );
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
        let scene = Image::ensure(&mut self.scene, &self.device, full, format, false)?;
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
            true,
        )?;
        Image::ensure(
            two,
            &self.device,
            small,
            DXGI_FORMAT_R16G16B16A16_FLOAT,
            true,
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
    ports: Vec<D3D11_VIEWPORT>,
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
            // Class instances are not kept. Use a context without class instances.
            c.VSGetShader(&mut vs, None, None);
            c.HSGetShader(&mut hs, None, None);
            c.DSGetShader(&mut ds, None, None);
            c.GSGetShader(&mut gs, None, None);
            c.PSGetShader(&mut ps, None, None);
            let (mut constants, mut samplers, mut views) = ([None], [None], [None]);
            c.PSGetConstantBuffers(0, Some(&mut constants));
            c.PSGetSamplers(0, Some(&mut samplers));
            c.PSGetShaderResources(0, Some(&mut views));
            let mut count = D3D11_VIEWPORT_AND_SCISSORRECT_OBJECT_COUNT_PER_PIPELINE;
            let mut ports = vec![D3D11_VIEWPORT::default(); count as usize];
            c.RSGetViewports(&mut count, Some(ports.as_mut_ptr()));
            ports.truncate(count as usize);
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
            c.RSSetViewports(Some(&self.ports));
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
                pixels,
                dirty: vec![[0, 0, w, h]],
                ..Default::default()
            };
            let out = Image::new(&device, (w, h), DXGI_FORMAT_R8G8B8A8_UNORM, true).unwrap();
            let game: Vec<u8> = (0..w * h)
                .flat_map(|i| [(i % w) as u8, (i / w) as u8, (i * 7 % 251) as u8, 255])
                .collect();
            unsafe {
                context.UpdateSubresource(
                    &out.texture,
                    0,
                    None,
                    game.as_ptr() as *const c_void,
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
    fn resolve_source_tracks_shrinking_window() {
        let (device, _context) = warp();
        let mut source = None;
        for size in [(640, 480), (320, 240), (192, 300)] {
            let image = Image::ensure(
                &mut source,
                &device,
                size,
                DXGI_FORMAT_R8G8B8A8_UNORM,
                false,
            )
            .unwrap();
            assert_eq!(image.size, size);
        }
    }
    /// The glass is the region's Gaussian blur, the menu's pixels are blended
    /// premultiplied, and the context is left as found.
    #[test]
    fn glass_is_a_gaussian_blur() {
        let (w, h) = (320u32, 240u32);
        let (device, context) = warp();
        let screen = Image::new(&device, (w, h), DXGI_FORMAT_R8G8B8A8_UNORM, true).unwrap();
        let game: Vec<u8> = (0..w * h)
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
                game.as_ptr() as *const c_void,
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
                pixels,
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
                .flat_map(|y| game[((y + 30) * w as usize + 40) * 4..][..bw * 4].to_vec())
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
            assert_eq!(px(&got, 10, 10, w as usize), px(&game, 10, 10, w as usize));
            assert_eq!(px(&got, 40, 30, w as usize), px(&game, 40, 30, w as usize));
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
