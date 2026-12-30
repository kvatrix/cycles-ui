//! One screen-space triangle list, independent of menu textures and uploads.
use super::*;
use windows::Win32::Foundation::E_INVALIDARG;
use windows::core::s;

/// Position in pixels from the top left. Color bytes are R, G, B, A in
/// little-endian order, with straight (unpremultiplied) alpha.
#[repr(C)]
#[derive(Default, Copy, Clone, Debug)]
pub struct WorldVertex {
    pub x: f32,
    pub y: f32,
    pub color: u32,
}

const STRIDE: u32 = size_of::<WorldVertex>() as u32;
const VS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/world_vs.cso"));
const PS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/world_ps.cso"));

pub(super) struct Pipeline {
    layout: ID3D11InputLayout,
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    vertices: ID3D11Buffer,
    capacity: u32,
    // A private state also isolates implicit unbinds (e.g. the target as an SRV).
    isolated: Option<(ID3D11DeviceContext1, ID3DDeviceContextState)>,
}

fn isolated_state(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
) -> Result<(ID3D11DeviceContext1, ID3DDeviceContextState)> {
    let device: ID3D11Device1 = device.cast()?;
    let context = context.cast::<ID3D11DeviceContext1>()?;
    let mut state = None;
    unsafe {
        let flags = device.GetCreationFlags() & D3D11_CREATE_DEVICE_SINGLETHREADED.0;
        device.CreateDeviceContextState(
            flags,
            &[device.GetFeatureLevel()],
            D3D11_SDK_VERSION,
            &ID3D11Device::IID,
            None,
            Some(&mut state),
        )?;
    }
    Ok((context, made(state)?))
}

fn vertex_buffer(device: &ID3D11Device, count: u32) -> Result<(ID3D11Buffer, u32)> {
    let capacity = count
        .max(256)
        .checked_next_power_of_two()
        .ok_or(E_INVALIDARG)?;
    let desc = D3D11_BUFFER_DESC {
        ByteWidth: capacity.checked_mul(STRIDE).ok_or(E_INVALIDARG)?,
        Usage: D3D11_USAGE_DYNAMIC,
        BindFlags: D3D11_BIND_VERTEX_BUFFER.0 as u32,
        CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
        ..Default::default()
    };
    let mut buffer = None;
    unsafe { device.CreateBuffer(&desc, None, Some(&mut buffer))? };
    Ok((made(buffer)?, capacity))
}

impl Pipeline {
    fn new(device: &ID3D11Device, context: &ID3D11DeviceContext, count: u32) -> Result<Self> {
        let elements = [
            D3D11_INPUT_ELEMENT_DESC {
                SemanticName: s!("POSITION"),
                Format: DXGI_FORMAT_R32G32_FLOAT,
                InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
                ..Default::default()
            },
            D3D11_INPUT_ELEMENT_DESC {
                SemanticName: s!("COLOR"),
                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                AlignedByteOffset: std::mem::offset_of!(WorldVertex, color) as u32,
                InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
                ..Default::default()
            },
        ];
        let (mut layout, mut vs, mut ps) = (None, None, None);
        unsafe {
            device.CreateInputLayout(&elements, VS, Some(&mut layout))?;
            device.CreateVertexShader(VS, None, Some(&mut vs))?;
            device.CreatePixelShader(PS, None, Some(&mut ps))?;
        }
        let (vertices, capacity) = vertex_buffer(device, count)?;
        Ok(Self {
            layout: made(layout)?,
            vs: made(vs)?,
            ps: made(ps)?,
            vertices,
            capacity,
            isolated: isolated_state(device, context).ok(),
        })
    }
}

impl Renderer {
    /// Blend one non-indexed triangle list onto the immediate context's target.
    pub fn draw_world(
        &mut self,
        target: &ID3D11RenderTargetView,
        width: u32,
        height: u32,
        vertices: &[WorldVertex],
    ) -> Result<()> {
        if vertices.is_empty() || width == 0 || height == 0 {
            return Ok(());
        }
        let count = u32::try_from(vertices.len()).map_err(|_| E_INVALIDARG)?;
        if count % 3 != 0 {
            return Err(E_INVALIDARG.into());
        }
        let c = &self.context;
        if self.world.is_none() {
            self.world = Some(Pipeline::new(&self.device, c, count)?);
        }
        let world = self.world.as_mut().unwrap();
        if count > world.capacity {
            (world.vertices, world.capacity) = vertex_buffer(&self.device, count)?;
        }
        let viewport = D3D11_VIEWPORT {
            Width: width as f32,
            Height: height as f32,
            MaxDepth: 1.,
            ..Default::default()
        };
        let projection = Constants {
            area: [2. / width as f32, -2. / height as f32, 0., 0.],
            ..Default::default()
        };
        unsafe {
            // Finish all fallible work before changing any context bindings.
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            c.Map(
                &world.vertices,
                0,
                D3D11_MAP_WRITE_DISCARD,
                0,
                Some(&mut mapped),
            )?;
            std::ptr::copy_nonoverlapping(vertices.as_ptr(), mapped.pData.cast(), vertices.len());
            c.Unmap(&world.vertices, 0);
            c.UpdateSubresource(
                &self.constants,
                0,
                None,
                std::ptr::from_ref(&projection).cast(),
                0,
                0,
            );

            let mut previous = None;
            let mut vb = None;
            let (mut stride, mut offset) = (0, 0);
            let mut cb = [None];
            let saved = if let Some((ctx, state)) = &world.isolated {
                ctx.SwapDeviceContextState(state, Some(&mut previous));
                None
            } else {
                // D3D11.0: extend the menu snapshot with the two vertex slots.
                c.IAGetVertexBuffers(0, 1, Some(&mut vb), Some(&mut stride), Some(&mut offset));
                c.VSGetConstantBuffers(0, Some(&mut cb));
                Some(Saved::take(c))
            };
            c.IASetInputLayout(&world.layout);
            c.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            c.IASetVertexBuffers(
                0,
                1,
                Some(&Some(world.vertices.clone())),
                Some(&STRIDE),
                Some(&0),
            );
            c.VSSetConstantBuffers(0, Some(&[Some(self.constants.clone())]));
            c.VSSetShader(&world.vs, None);
            c.HSSetShader(None, None);
            c.DSSetShader(None, None);
            c.GSSetShader(None, None);
            c.PSSetShader(&world.ps, None);
            c.RSSetState(&self.raster);
            c.RSSetViewports(Some(&[viewport]));
            c.OMSetDepthStencilState(&self.depth, 0);
            c.OMSetBlendState(&self.straight, None, u32::MAX);
            c.OMSetRenderTargets(Some(&[Some(target.clone())]), None);
            c.Draw(count, 0);
            if let Some(saved) = saved {
                c.IASetVertexBuffers(0, 1, Some(&vb), Some(&stride), Some(&offset));
                c.VSSetConstantBuffers(0, Some(&cb));
                saved.restore(c);
            } else if let Some((ctx, _)) = &world.isolated {
                // Do not keep a swap-chain buffer alive across ResizeBuffers.
                c.OMSetRenderTargets(None, None);
                ctx.SwapDeviceContextState(previous.as_ref(), None);
            }
        }
        Ok(())
    }
}
