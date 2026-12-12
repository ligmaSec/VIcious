//! Draw a cached panel from its existing mapped upload buffer. The opaque
//! copy path keeps working if shader compilation or PSO creation fails.
use super::{BACKGROUND, CONSOLE_BG, GRAPH_BG, Picture, SAM_BG, Texel, WARN_BG};
use std::sync::Mutex;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;

// The upload already uses the output encoding, including UI white for PQ.
// Blend in display code space, leaving foreground and swap-chain alpha intact.
const SOURCE: &str = r#"
ByteAddressBuffer pixels : register(t0);
cbuffer Params : register(b0) {
    uint2 origin; uint pitch; uint kind;
    uint2 bg; uint2 plot;
    uint2 consoleFill; uint2 samFill; uint2 warningFill;
    uint fade; uint radius; uint2 extent;
};
float4 corner(uint i : SV_VertexID) : SV_Position {
    return float4(float(i & 1) * 4 - 1, 1 - float(i >> 1) * 4, 0, 1);
}
float4 texel(float4 pos : SV_Position) : SV_Target {
    // Clamped: pixels are shaded in 2x2 quads, so this also runs for pixels
    // just outside the scissor. With an odd origin, the offset of one above
    // the panel (or left of its first row) wraps to almost 4 GB past the
    // buffer, a root view without bounds checks.
    uint2 p = uint2(clamp(int2(pos.xy) - int2(origin), 0, int2(extent) - 1));
    uint at = p.y * pitch + p.x * (kind == 3 ? 8 : 4);
    uint2 packed = uint2(pixels.Load(at), 0);
    float3 colour;
    if (kind == 3) {
        packed.y = pixels.Load(at + 4);
        colour = f16tof32(uint3(packed.x & 65535, packed.x >> 16, packed.y & 65535));
    } else if (kind == 2) {
        colour = float3((packed.xxx >> uint3(0,10,20)) & 1023) / 1023.0;
    } else {
        colour = float3((packed.xxx >> uint3(0,8,16)) & 255) / 255.0;
        if (kind == 1) colour = colour.bgr;
    }
    // The asymmetric bar has coloured badge fills as well as a plain
    // backdrop. Leave the accent rail, type and borders fully opaque.
    bool fill = all(packed == bg) || all(packed == plot);
    if (radius == 0) {
        fill = fill || all(packed == consoleFill) || all(packed == samFill) || all(packed == warningFill);
    }
    float alpha = fill ? 1 - 0.01 * fade : 1;
    // The compact bar stays flush against the edge. Only the corner card
    // has a radius, in physical pixels at the selected HUD scale.
    if (radius > 0) {
        float2 edge = min(float2(p) + 0.5, float2(extent - p) - 0.5);
        alpha *= saturate(radius + 0.5 - length(max(float(radius) - edge, 0.0)));
    }
    return float4(colour * alpha, alpha);
}
"#;

pub(super) type Backgrounds = [[u32; 2]; 5];

pub(super) fn backgrounds(texel: Texel) -> Backgrounds {
    let picture = Picture {
        width: 5,
        height: 1,
        pixels: vec![BACKGROUND, GRAPH_BG, CONSOLE_BG, SAM_BG, WARN_BG],
    };
    let mut codes = [0u32; 10];
    // SAFETY: five pixels, at most eight bytes each.
    unsafe { super::encode(&picture, texel, codes.as_mut_ptr().cast(), 40) };
    std::array::from_fn(|i| {
        if texel.bytes() == 4 { [codes[i], 0] } else { [codes[2 * i], codes[2 * i + 1]] }
    })
}

struct Pass {
    root: ID3D12RootSignature,
    pipeline: ID3D12PipelineState,
}

// SAFETY: The device objects are immutable, free-threaded D3D12 objects.
unsafe impl Send for Pass {}

impl Pass {
    fn new(device: &ID3D12Device, format: DXGI_FORMAT) -> windows::core::Result<Self> {
        let params = [
            D3D12_ROOT_PARAMETER {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_SRV,
                Anonymous: D3D12_ROOT_PARAMETER_0 {
                    Descriptor: D3D12_ROOT_DESCRIPTOR::default(),
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
            },
            D3D12_ROOT_PARAMETER {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
                Anonymous: D3D12_ROOT_PARAMETER_0 {
                    Constants: D3D12_ROOT_CONSTANTS {
                        Num32BitValues: 18,
                        ..Default::default()
                    },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
            },
        ];
        let desc = D3D12_ROOT_SIGNATURE_DESC {
            NumParameters: 2,
            pParameters: params.as_ptr(),
            ..Default::default()
        };
        // SAFETY: parameters and serialized root signature outlive their respective calls.
        let root: ID3D12RootSignature = unsafe {
            let mut blob: Option<windows::Win32::Graphics::Direct3D::ID3DBlob> = None;
            D3D12SerializeRootSignature(&desc, D3D_ROOT_SIGNATURE_VERSION_1, &mut blob, None)?;
            let blob = blob.ok_or_else(windows::core::Error::empty)?;
            device.CreateRootSignature(
                0,
                std::slice::from_raw_parts(
                    blob.GetBufferPointer().cast::<u8>(),
                    blob.GetBufferSize(),
                ),
            )?
        };
        let pipeline = crate::planes::make_pipeline(device, format, true, &root, SOURCE)?;
        Ok(Self { root, pipeline })
    }
}

/// Both presenters call with COPY_DEST. The upload is GENERIC_READ. Its
/// normal per-list hold covers both this draw and the opaque fallback.
#[allow(clippy::too_many_arguments)]
pub(super) fn record(
    host: &crate::host::Host,
    list: &ID3D12GraphicsCommandList,
    back: &ID3D12Resource,
    upload: &ID3D12Resource,
    f: &D3D12_SUBRESOURCE_FOOTPRINT,
    x: u32,
    y: u32,
    texel: Texel,
    colors: Backgrounds,
    fade: u8,
    radius: u32,
) -> bool {
    static PASSES: Mutex<Vec<(i32, Option<Pass>)>> = Mutex::new(Vec::new());
    let mut passes = PASSES.lock().unwrap_or_else(|e| e.into_inner());
    let index = passes
        .iter()
        .position(|p| p.0 == f.Format.0)
        .unwrap_or_else(|| {
            let pass = Pass::new(&host.device, f.Format)
                .map_err(|e| tracing::warn!(error=%e,"HUD: using opaque copies"))
                .ok();
            passes.push((f.Format.0, pass));
            passes.len() - 1
        });
    let Some(pass) = &passes[index].1 else {
        return false;
    };
    let kind = match texel {
        Texel::Rgba8 => 0,
        Texel::Bgra8 => 1,
        Texel::Rgb10a2 | Texel::Pq10 => 2,
        Texel::Rgba16f => 3,
    };
    let args = [
        x,
        y,
        f.RowPitch,
        kind,
        colors[0][0], colors[0][1],
        colors[1][0], colors[1][1],
        colors[2][0], colors[2][1],
        colors[3][0], colors[3][1],
        colors[4][0], colors[4][1],
        u32::from(fade),
        radius,
        f.Width,
        f.Height,
    ];
    let target = host.rtv(0, Some(back), None);
    let copy = D3D12_RESOURCE_STATE_COPY_DEST;
    let rt = D3D12_RESOURCE_STATE_RENDER_TARGET;
    // SAFETY: private open presentation list, footprint clipped by the caller.
    // No shader-visible descriptors or shared scratch textures to recycle.
    unsafe {
        crate::barriers::resource_barrier(list, &[crate::host::transition(back, copy, rt)]);
        list.SetGraphicsRootSignature(&pass.root);
        list.SetPipelineState(&pass.pipeline);
        list.SetGraphicsRootShaderResourceView(0, upload.GetGPUVirtualAddress());
        list.SetGraphicsRoot32BitConstants(1, args.len() as u32, args.as_ptr().cast(), 0);
        list.OMSetRenderTargets(1, Some(&target), false, None);
        list.RSSetViewports(&[D3D12_VIEWPORT {
            TopLeftX: x as f32,
            TopLeftY: y as f32,
            Width: f.Width as f32,
            Height: f.Height as f32,
            MinDepth: 0.,
            MaxDepth: 1.,
        }]);
        list.RSSetScissorRects(&[RECT {
            left: x as i32,
            top: y as i32,
            right: (x + f.Width) as i32,
            bottom: (y + f.Height) as i32,
        }]);
        list.IASetPrimitiveTopology(windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY(
            4,
        ));
        list.DrawInstanced(3, 1, 0, 0);
        crate::barriers::resource_barrier(list, &[crate::host::transition(back, rt, copy)]);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn background_codes_follow_the_output_format() {
        for t in [Texel::Rgba8, Texel::Bgra8, Texel::Rgb10a2, Texel::Pq10, Texel::Rgba16f] {
            let c = backgrounds(t);
            for (i, code) in c.iter().enumerate() {
                assert!(!c[..i].contains(code));
                assert_eq!(code[1] == 0, t.bytes() == 4);
            }
        }
    }

    #[test]
    #[ignore = "requires D3D12 and the native D3D compiler"]
    fn hud_pipelines_on_adapter() {
        use windows::Win32::Graphics::Dxgi::Common::*;
        let host = crate::host::host().expect("D3D12 adapter");
        for format in [
            DXGI_FORMAT_R8G8B8A8_UNORM,
            DXGI_FORMAT_B8G8R8A8_UNORM,
            DXGI_FORMAT_R10G10B10A2_UNORM,
            DXGI_FORMAT_R16G16B16A16_FLOAT,
        ] {
            Pass::new(&host.device, format).unwrap();
        }
    }

    #[test]
    #[ignore = "requires D3D12 and the native D3D compiler"]
    fn only_background_blends_at_nonzero_origin() {
        use windows::Win32::Graphics::Dxgi::Common::*;
        let host = crate::host::host().expect("D3D12 adapter");
        let device = &host.device;
        let command = host.new_list().unwrap();
        let list = &command.list;
        let texel = Texel::Rgba8;
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: 8,
            Height: 2,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
            ..Default::default()
        };
        let rt = D3D12_RESOURCE_STATE_RENDER_TARGET;
        let copy = D3D12_RESOURCE_STATE_COPY_DEST;
        let mut target: Option<ID3D12Resource> = None;
        let (upload, data) = host
            .upload_buffer(crate::hostmem::Pool::Upload, 256)
            .unwrap();
        let panel = Picture {
            width: 6,
            height: 1,
            pixels: vec![BACKGROUND, GRAPH_BG, CONSOLE_BG, SAM_BG, WARN_BG, [255, 0, 0]],
        };
        let f = D3D12_SUBRESOURCE_FOOTPRINT {
            Width: 6,
            Height: 1,
            Depth: 1,
            Format: desc.Format,
            RowPitch: 256,
        };
        // SAFETY: all resources and the open list live through completion.
        // The six encoded pixels fit in the one aligned upload row.
        unsafe {
            device
                .CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, rt, None, &mut target)
                .unwrap();
            let back = target.unwrap();
            list.ClearRenderTargetView(host.rtv(0, Some(&back), None), &[1.; 4], None);
            crate::barriers::resource_barrier(list, &[crate::host::transition(&back, rt, copy)]);
            crate::overlay::encode(&panel, texel, data, 256);
            assert!(record(
                host,
                list,
                &back,
                &upload,
                &f,
                1,
                1,
                texel,
                backgrounds(texel),
                50,
                0
            ));
            crate::barriers::resource_barrier(
                list,
                &[crate::host::transition(
                    &back,
                    copy,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                )],
            );
            let (read, footprint) = crate::capture::read_back(device, list, &back).unwrap();
            list.Close().unwrap();
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
            host.run_own(list, &fence, 1).unwrap();
            fence
                .SetEventOnCompletion(1, windows::Win32::Foundation::HANDLE::default())
                .unwrap();
            assert_eq!(fence.GetCompletedValue(), 1);
            let mut mapped = std::ptr::null_mut();
            read.Map(0, None, Some(&mut mapped)).unwrap();
            let row = mapped
                .cast::<u8>()
                .add(footprint.Footprint.RowPitch as usize);
            let pixels = std::ptr::read_unaligned(row.cast::<[[u8; 4]; 8]>());
            read.Unmap(0, None);
            assert_eq!(pixels[0], [255; 4]);
            for (pixel, fill) in pixels[1..6].iter().zip(&panel.pixels) {
                for (v, bg) in pixel.iter().zip(fill) {
                    assert!(v.abs_diff(128 + bg / 2) <= 1, "{pixels:?}");
                }
            }
            assert_eq!(pixels[6], [255, 0, 0, 255]);
            assert_eq!(pixels[7], [255; 4]);
        }
    }

    #[test]
    #[ignore = "requires the native D3D compiler"]
    fn hud_shader_compiles() {
        use windows::core::s;
        crate::host::compile(SOURCE, s!("corner"), s!("vs_5_1")).unwrap();
        crate::host::compile(SOURCE, s!("texel"), s!("ps_5_1")).unwrap();
    }
}
