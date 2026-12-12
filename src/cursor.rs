//! Draws the mouse cursor onto a captured frame on the GPU. Desktop Duplication delivers the desktop
//! image without the pointer, so when "show cursor" is on we composite it ourselves.

use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::POINT;
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::DXGI_OUTDUPL_POINTER_SHAPE_INFO;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::WindowsAndMessaging::{CURSORINFO, GetCursorInfo, GetIconInfo, HICON, ICONINFO};
use windows::core::{PCSTR, s};

const SHADER: &str = r#"
cbuffer C : register(b0) { float4 rect; float2 target; float2 pad; };
Texture2D tex : register(t0);
SamplerState smp : register(s0);
struct VO { float4 pos : SV_Position; float2 uv : TEXCOORD0; };
VO vs(uint id : SV_VertexID) {
    VO o;
    o.uv = float2(id & 1, id >> 1);
    float2 px = rect.xy + o.uv * rect.zw;
    o.pos = float4(px.x / target.x * 2 - 1, 1 - px.y / target.y * 2, 0, 1);
    return o;
}
float4 ps(VO i) : SV_Target { return tex.Sample(smp, i.uv); }
"#;

pub struct CursorRenderer {
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    blend: ID3D11BlendState,
    sampler: ID3D11SamplerState,
    cbuf: ID3D11Buffer,
    raster: ID3D11RasterizerState,
    shape: Option<(ID3D11ShaderResourceView, u32, u32)>,
    pos: POINT,
    visible: bool,
}

unsafe fn compile(entry: PCSTR, target: PCSTR) -> Result<ID3DBlob> {
    unsafe {
        let mut code = None;
        let mut err = None;
        let r = D3DCompile(SHADER.as_ptr() as _, SHADER.len(), s!("cursor"), None, None::<&ID3DInclude>, entry, target, 0, 0, &mut code, Some(&mut err));
        if let Err(e) = r {
            let msg = err.map(|b| String::from_utf8_lossy(std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize())).to_string());
            bail!("cursor shader: {e} {}", msg.unwrap_or_default());
        }
        code.context("shader blob")
    }
}

unsafe fn bytes(b: &ID3DBlob) -> &[u8] {
    unsafe { std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize()) }
}

impl CursorRenderer {
    pub fn new(dev: &ID3D11Device) -> Result<Self> {
        unsafe {
            let vsb = compile(s!("vs"), s!("vs_4_0"))?;
            let psb = compile(s!("ps"), s!("ps_4_0"))?;
            let mut vs = None;
            dev.CreateVertexShader(bytes(&vsb), None, Some(&mut vs))?;
            let mut ps = None;
            dev.CreatePixelShader(bytes(&psb), None, Some(&mut ps))?;

            let mut bd = D3D11_BLEND_DESC::default();
            bd.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
                BlendEnable: true.into(),
                SrcBlend: D3D11_BLEND_SRC_ALPHA,
                DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
                BlendOp: D3D11_BLEND_OP_ADD,
                SrcBlendAlpha: D3D11_BLEND_ONE,
                DestBlendAlpha: D3D11_BLEND_ZERO,
                BlendOpAlpha: D3D11_BLEND_OP_ADD,
                RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
            };
            let mut blend = None;
            dev.CreateBlendState(&bd, Some(&mut blend))?;

            let sd = D3D11_SAMPLER_DESC {
                Filter: D3D11_FILTER_MIN_MAG_MIP_POINT,
                AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                MaxLOD: f32::MAX,
                ..Default::default()
            };
            let mut sampler = None;
            dev.CreateSamplerState(&sd, Some(&mut sampler))?;

            let cd = D3D11_BUFFER_DESC { ByteWidth: 32, Usage: D3D11_USAGE_DEFAULT, BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32, ..Default::default() };
            let mut cbuf = None;
            dev.CreateBuffer(&cd, None, Some(&mut cbuf))?;

            let rd = D3D11_RASTERIZER_DESC { FillMode: D3D11_FILL_SOLID, CullMode: D3D11_CULL_NONE, DepthClipEnable: true.into(), ..Default::default() };
            let mut raster = None;
            dev.CreateRasterizerState(&rd, Some(&mut raster))?;

            Ok(Self {
                vs: vs.context("vs")?,
                ps: ps.context("ps")?,
                blend: blend.context("blend")?,
                sampler: sampler.context("sampler")?,
                cbuf: cbuf.context("cbuf")?,
                raster: raster.context("raster")?,
                shape: None,
                pos: POINT::default(),
                visible: false,
            })
        }
    }

    pub fn set_position(&mut self, pos: POINT, visible: bool) {
        self.pos = pos;
        self.visible = visible;
    }

    /// Converts the duplication pointer shape (monochrome / colour / masked colour) to straight-alpha BGRA.
    pub fn set_shape(&mut self, dev: &ID3D11Device, info: &DXGI_OUTDUPL_POINTER_SHAPE_INFO, data: &[u8]) -> Result<()> {
        let (w, pitch) = (info.Width as usize, info.Pitch as usize);
        let mut h = info.Height as usize;
        let mut px = Vec::<u8>::new();
        match info.Type {
            1 => {
                h /= 2;
                px.resize(w * h * 4, 0);
                for y in 0..h {
                    for x in 0..w {
                        let bit = 0x80u8 >> (x % 8);
                        let and = data.get(y * pitch + x / 8).is_some_and(|b| b & bit != 0);
                        let xor = data.get((y + h) * pitch + x / 8).is_some_and(|b| b & bit != 0);
                        let o = (y * w + x) * 4;
                        // AND=1,XOR=0 leaves the screen alone; the "invert" case is drawn white.
                        let (v, a) = match (and, xor) {
                            (true, false) => (0, 0),
                            (false, false) => (0, 255),
                            _ => (255, 255),
                        };
                        px[o..o + 4].copy_from_slice(&[v, v, v, a]);
                    }
                }
            }
            2 | 4 => {
                px.resize(w * h * 4, 0);
                for y in 0..h {
                    let row = data.get(y * pitch..y * pitch + w * 4).context("pointer shape size")?;
                    px[y * w * 4..(y + 1) * w * 4].copy_from_slice(row);
                }
                if info.Type == 4 {
                    // Alpha is a mask here: 0 = opaque colour, 0xFF = XOR with the screen (drawn transparent).
                    for p in px.chunks_exact_mut(4) {
                        p[3] = if p[3] == 0 { 255 } else { 0 };
                    }
                }
            }
            t => bail!("unknown pointer shape type {t}"),
        }
        self.upload(dev, w, h, &px)
    }

    /// Duplication only reports the pointer shape when it changes, so a recording that starts with a steady
    /// cursor never receives one. Read the current system cursor instead.
    pub fn set_shape_from_system(&mut self, dev: &ID3D11Device) -> Result<()> {
        unsafe {
            let mut ci = CURSORINFO { cbSize: std::mem::size_of::<CURSORINFO>() as u32, ..Default::default() };
            GetCursorInfo(&mut ci)?;
            let mut ii = ICONINFO::default();
            GetIconInfo(HICON(ci.hCursor.0), &mut ii)?;
            let hdc = GetDC(None);
            let dib = |bmp: HBITMAP| -> Option<(usize, usize, Vec<u8>)> {
                let mut bm = BITMAP::default();
                if GetObjectW(HGDIOBJ(bmp.0), std::mem::size_of::<BITMAP>() as i32, Some(&mut bm as *mut _ as _)) == 0 {
                    return None;
                }
                let (w, h) = (bm.bmWidth as usize, bm.bmHeight as usize);
                let mut bi = BITMAPINFO::default();
                bi.bmiHeader = BITMAPINFOHEADER { biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32, biWidth: w as i32, biHeight: -(h as i32), biPlanes: 1, biBitCount: 32, biCompression: 0, ..Default::default() };
                let mut buf = vec![0u8; w * h * 4];
                (GetDIBits(hdc, bmp, 0, h as u32, Some(buf.as_mut_ptr() as _), &mut bi, DIB_RGB_COLORS) != 0).then_some((w, h, buf))
            };
            let res = (|| -> Result<(usize, usize, Vec<u8>)> {
                if ii.hbmColor.is_invalid() {
                    let (w, h2, m) = dib(ii.hbmMask).context("cursor mask")?;
                    let h = h2 / 2;
                    let mut px = vec![0u8; w * h * 4];
                    for y in 0..h {
                        for x in 0..w {
                            let and = m[(y * w + x) * 4] != 0;
                            let xor = m[((y + h) * w + x) * 4] != 0;
                            let (v, a) = match (and, xor) {
                                (true, false) => (0, 0),
                                (false, false) => (0, 255),
                                _ => (255, 255),
                            };
                            px[(y * w + x) * 4..][..4].copy_from_slice(&[v, v, v, a]);
                        }
                    }
                    Ok((w, h, px))
                } else {
                    let (w, h, mut px) = dib(ii.hbmColor).context("cursor colour")?;
                    if px.chunks_exact(4).all(|p| p[3] == 0) {
                        let mask = dib(ii.hbmMask).map(|m| m.2);
                        for (i, p) in px.chunks_exact_mut(4).enumerate() {
                            let opaque = mask.as_ref().is_none_or(|m| m[i * 4] == 0);
                            p[3] = if opaque { 255 } else { 0 };
                        }
                    }
                    Ok((w, h, px))
                }
            })();
            ReleaseDC(None, hdc);
            if !ii.hbmColor.is_invalid() {
                let _ = DeleteObject(HGDIOBJ(ii.hbmColor.0));
            }
            if !ii.hbmMask.is_invalid() {
                let _ = DeleteObject(HGDIOBJ(ii.hbmMask.0));
            }
            let (w, h, px) = res?;
            self.upload(dev, w, h, &px)
        }
    }

    pub fn has_shape(&self) -> bool {
        self.shape.is_some()
    }

    fn upload(&mut self, dev: &ID3D11Device, w: usize, h: usize, px: &[u8]) -> Result<()> {
        if w == 0 || h == 0 {
            self.shape = None;
            return Ok(());
        }
        unsafe {
            let td = D3D11_TEXTURE2D_DESC {
                Width: w as u32,
                Height: h as u32,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_IMMUTABLE,
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                ..Default::default()
            };
            let init = D3D11_SUBRESOURCE_DATA { pSysMem: px.as_ptr() as _, SysMemPitch: (w * 4) as u32, SysMemSlicePitch: 0 };
            let mut tex = None;
            dev.CreateTexture2D(&td, Some(&init), Some(&mut tex))?;
            let mut srv = None;
            dev.CreateShaderResourceView(&tex.context("cursor texture")?, None, Some(&mut srv))?;
            self.shape = Some((srv.context("cursor view")?, w as u32, h as u32));
        }
        Ok(())
    }

    /// Draws the cursor into `rtv`, a target covering the desktop region starting at (`ox`, `oy`).
    pub fn draw(&self, ctx: &ID3D11DeviceContext, rtv: &ID3D11RenderTargetView, tw: u32, th: u32, ox: i32, oy: i32) {
        let Some((srv, cw, ch)) = self.shape.as_ref().filter(|_| self.visible) else { return };
        let (x, y) = (self.pos.x - ox, self.pos.y - oy);
        if x >= tw as i32 || y >= th as i32 || x + *cw as i32 <= 0 || y + *ch as i32 <= 0 {
            return;
        }
        unsafe {
            let cb: [f32; 8] = [x as f32, y as f32, *cw as f32, *ch as f32, tw as f32, th as f32, 0.0, 0.0];
            ctx.UpdateSubresource(&self.cbuf, 0, None, cb.as_ptr() as _, 0, 0);
            let vp = D3D11_VIEWPORT { TopLeftX: 0.0, TopLeftY: 0.0, Width: tw as f32, Height: th as f32, MinDepth: 0.0, MaxDepth: 1.0 };
            ctx.RSSetViewports(Some(&[vp]));
            ctx.RSSetState(&self.raster);
            ctx.IASetInputLayout(None);
            ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
            ctx.VSSetShader(&self.vs, None);
            ctx.VSSetConstantBuffers(0, Some(&[Some(self.cbuf.clone())]));
            ctx.PSSetShader(&self.ps, None);
            ctx.PSSetShaderResources(0, Some(&[Some(srv.clone())]));
            ctx.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            ctx.OMSetBlendState(&self.blend, None, 0xffff_ffff);
            ctx.OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
            ctx.Draw(4, 0);
            ctx.OMSetRenderTargets(None, None);
            ctx.PSSetShaderResources(0, Some(&[None]));
        }
    }
}
