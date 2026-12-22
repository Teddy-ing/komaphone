//! Headless `wgpu` shader & atlas parity tests for Shared Canvas Run 1 (`TRL-07` + `TRL-09-A`).
//!
//! Every GPU test acquires `let _lock = photocraft_testkit::gpu_lock();` on line 1 and
//! verifies `photocraft_gpu::DeviceHealth::watch(&rs.device)` stays healthy.

use eframe::wgpu;
use photocraft_color::BlendMode as ColorBlendMode;
use photocraft_engine::scene::shared::LayerBlendMode;
use photocraft_engine::scene::spatial::TILE_PHYSICAL;

use super::atlas::{AtlasConfig, AtlasTileUpload, PageLayout, SlotAddress, grow_tile_atlas_texture, initialize_tile_atlas_texture, write_tile_to_atlas};
use super::compositor_shader::{
    CompositorPipelines, CompositorTargets, LayerBlendPassParams, LayerOverlayInput, LayerStackSpec, MipDyadicDispatch, MipQuadrantInput, MipScratch,
    OverlayPassParams, TilePassParams, choose_accum_format,
};
use super::geometry::STAGING_TILE_BYTES;

fn to_color_blend_mode(mode: LayerBlendMode) -> ColorBlendMode {
    match mode {
        LayerBlendMode::Normal => ColorBlendMode::Normal,
        LayerBlendMode::Darken => ColorBlendMode::Darken,
        LayerBlendMode::Multiply => ColorBlendMode::Multiply,
        LayerBlendMode::ColorBurn => ColorBlendMode::ColorBurn,
        LayerBlendMode::Lighten => ColorBlendMode::Lighten,
        LayerBlendMode::Screen => ColorBlendMode::Screen,
        LayerBlendMode::ColorDodge => ColorBlendMode::ColorDodge,
        LayerBlendMode::Overlay => ColorBlendMode::Overlay,
        LayerBlendMode::SoftLight => ColorBlendMode::SoftLight,
        LayerBlendMode::HardLight => ColorBlendMode::HardLight,
        LayerBlendMode::Difference => ColorBlendMode::Difference,
        LayerBlendMode::Exclusion => ColorBlendMode::Exclusion,
        LayerBlendMode::Hue => ColorBlendMode::Hue,
        LayerBlendMode::Saturation => ColorBlendMode::Saturation,
        LayerBlendMode::Color => ColorBlendMode::Color,
        LayerBlendMode::Luminosity => ColorBlendMode::Luminosity,
    }
}

/// Exact CPU reference matching `crates/engine/src/world_tiles/compose/render.rs::blend_layer_pixel_over`
/// and `src_over_layer_opacity`.
fn cpu_blend_layer_pixel_over(mut dst: [f32; 4], src: [f32; 4], mode: LayerBlendMode, opacity: f32) -> [u8; 4] {
    let op = opacity.clamp(0.0, 1.0);
    if op <= 0.0 || src[3] <= 1e-6 {
        return pack_rgba8(dst);
    }
    if mode.is_normal() {
        let eff_a = (src[3] * op).clamp(0.0, 1.0);
        let dst_a = dst[3].clamp(0.0, 1.0);
        let inv = 1.0 - eff_a;
        let out_a = (eff_a + dst_a * inv).clamp(0.0, 1.0);
        let out = [
            (src[0] * op + dst[0] * inv).clamp(0.0, out_a),
            (src[1] * op + dst[1] * inv).clamp(0.0, out_a),
            (src[2] * op + dst[2] * inv).clamp(0.0, out_a),
            out_a,
        ];
        return pack_rgba8(out);
    }
    photocraft_engine::world_tiles::compose::blend_layer_pixel_over(&mut dst, src, to_color_blend_mode(mode), op);
    pack_rgba8(dst)
}

fn pack_rgba8(c: [f32; 4]) -> [u8; 4] {
    let a = c[3].clamp(0.0, 1.0);
    [
        (c[0].clamp(0.0, a) * 255.0).round() as u8,
        (c[1].clamp(0.0, a) * 255.0).round() as u8,
        (c[2].clamp(0.0, a) * 255.0).round() as u8,
        (a * 255.0).round() as u8,
    ]
}

fn premul_u8(r: u8, g: u8, b: u8, a: u8) -> [u8; 4] {
    let af = f32::from(a) / 255.0;
    [(f32::from(r) * af).round() as u8, (f32::from(g) * af).round() as u8, (f32::from(b) * af).round() as u8, a]
}

fn u8_to_f32(px: [u8; 4]) -> [f32; 4] {
    [f32::from(px[0]) / 255.0, f32::from(px[1]) / 255.0, f32::from(px[2]) / 255.0, f32::from(px[3]) / 255.0]
}

fn readback_rgba8_region(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    health: &photocraft_gpu::DeviceHealth,
    texture: &wgpu::Texture,
    origin: wgpu::Origin3d,
    width: u32,
    height: u32,
) -> Vec<[u8; 4]> {
    let row = (width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
    let buf = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("run1 test readback"),
        size: u64::from(row) * u64::from(height),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = device.create_command_encoder(&Default::default());
    encoder.copy_texture_to_buffer(
        wgpu::TexelCopyTextureInfo { texture, mip_level: 0, origin, aspect: wgpu::TextureAspect::All },
        wgpu::TexelCopyBufferInfo { buffer: &buf, layout: wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(row), rows_per_image: Some(height) } },
        wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
    );
    queue.submit([encoder.finish()]);
    buf.slice(..).map_async(wgpu::MapMode::Read, |r| r.unwrap());
    assert!(health.wait(device, None), "{:?}", health.fault());
    let mapped = buf.slice(..).get_mapped_range().unwrap();
    let mut out = Vec::with_capacity((width * height) as usize);
    for y in 0..height {
        for x in 0..width {
            let off = (y * row + x * 4) as usize;
            out.push([mapped[off], mapped[off + 1], mapped[off + 2], mapped[off + 3]]);
        }
    }
    out
}

fn upload_rgba8_texture(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    width: u32,
    height: u32,
    pixels: &[[u8; 4]],
    label: &str,
) -> (wgpu::Texture, wgpu::TextureView) {
    let tex = device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let bytes: Vec<u8> = pixels.iter().flat_map(|p| *p).collect();
    queue.write_texture(
        wgpu::TexelCopyTextureInfo { texture: &tex, mip_level: 0, origin: wgpu::Origin3d::ZERO, aspect: wgpu::TextureAspect::All },
        &bytes,
        wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(width * 4), rows_per_image: Some(height) },
        wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
    );
    let view = tex.create_view(&Default::default());
    (tex, view)
}

#[test]
fn layer_stack_spec_stays_compact_for_hic10() {
    assert!(std::mem::size_of::<LayerStackSpec>() <= 256);
    let mut stack = LayerStackSpec::default();
    stack.layers[2].visible = false;
    stack.layers[5].opacity = 0.0;
    assert_eq!(stack.hidden_mask(), (1 << 2) | (1 << 5));
    assert_eq!(stack.visible_layers_bottom_to_top().count(), 6);
}

#[test]
fn all_16_blend_modes_match_cpu_oracle_within_1_lsb_and_empty_white_paper_exact() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let health = photocraft_gpu::DeviceHealth::watch(&rs.device);

    // Exhaustive backdrop x source test matrix covering edge cases:
    // - empty white paper [255,255,255,255] & empty transparent [0,0,0,0]
    // - ColorBurn cb=0.996 (254/255) & 1.0 (255/255)
    // - ColorDodge cb=0.0 & 0.004 (1/255)
    // - SoftLight cb around 0.25 (63/255, 64/255, 65/255)
    // - Hue/Sat/Color/Lum pure greys, saturated primaries, gamut extremes, semi-transparents
    let backdrops: [[u8; 4]; 16] = [
        [255, 255, 255, 255],
        [0, 0, 0, 0],
        [0, 0, 0, 255],
        [1, 1, 1, 255],
        [254, 254, 254, 255],
        [63, 64, 65, 255],
        [128, 128, 128, 255],
        [255, 0, 0, 255],
        [0, 255, 0, 255],
        [0, 0, 255, 255],
        [230, 180, 40, 255],
        [30, 190, 220, 255],
        premul_u8(200, 60, 150, 128),
        premul_u8(255, 255, 255, 64),
        premul_u8(40, 90, 240, 192),
        premul_u8(12, 250, 180, 200),
    ];
    let sources: [[u8; 4]; 16] = [
        [0, 0, 0, 0],
        [255, 255, 255, 255],
        [0, 0, 0, 255],
        [1, 1, 1, 255],
        [254, 254, 254, 255],
        [127, 128, 129, 255],
        [255, 0, 0, 255],
        [0, 255, 0, 255],
        [0, 0, 255, 255],
        [250, 200, 10, 255],
        [20, 40, 240, 255],
        premul_u8(255, 100, 30, 128),
        premul_u8(10, 220, 250, 64),
        premul_u8(255, 255, 255, 192),
        premul_u8(0, 0, 0, 128),
        premul_u8(180, 180, 180, 200),
    ];

    let width = backdrops.len() as u32;
    let height = sources.len() as u32;
    let mut dst_pixels = Vec::with_capacity((width * height) as usize);
    let mut src_pixels = Vec::with_capacity((width * height) as usize);
    for &s in &sources {
        for &d in &backdrops {
            dst_pixels.push(d);
            src_pixels.push(s);
        }
    }
    let (_dst_tex, dst_view) = upload_rgba8_texture(&rs.device, &rs.queue, width, height, &dst_pixels, "blend test dst");
    let (_src_tex, src_view) = upload_rgba8_texture(&rs.device, &rs.queue, width, height, &src_pixels, "blend test src");

    // Test both conservative (Rgba8Unorm) and desktop (Rgba16Float when supported) paths.
    for conservative in [true, false] {
        let mut targets = CompositorTargets::new(&rs, [width, height], conservative).unwrap();
        targets.ensure_blend_surfaces(&rs);
        let expected_fmt = choose_accum_format(&rs.adapter, conservative, [width, height]);
        assert_eq!(targets.accum_format, expected_fmt);
        let pipes = CompositorPipelines::new(&rs.device, targets.accum_format);

        for mode in LayerBlendMode::ALL {
            for opacity in [0.0f32, 0.37, 0.73, 1.0] {
                let mut encoder = rs.device.create_command_encoder(&Default::default());
                pipes
                    .encode_layer_blend_pass(
                        &rs.device,
                        &mut encoder,
                        LayerBlendPassParams { accum_src_view: &dst_view, layer_scratch_view: &src_view, accum_dst_view: &targets.accum_a.view, mode, opacity },
                    )
                    .unwrap();
                if let Some(out) = targets.output.as_ref() {
                    pipes.encode_output_pass(&rs.device, &mut encoder, &targets.accum_a.view, &out.view);
                }
                rs.queue.submit([encoder.finish()]);

                let present_tex = targets.present_texture(false).unwrap();
                let gpu_pixels = readback_rgba8_region(&rs.device, &rs.queue, &health, present_tex, wgpu::Origin3d::ZERO, width, height);

                // Row 0, Col 0 is white paper [255,255,255,255] with empty layer [0,0,0,0]: must be exact!
                assert_eq!(
                    gpu_pixels[0],
                    [255, 255, 255, 255],
                    "empty layer over white paper must stay exact [255,255,255,255] for mode={mode:?}, opacity={opacity}, conservative={conservative}"
                );

                let mut max_err = 0u8;
                for idx in 0..gpu_pixels.len() {
                    let expected = cpu_blend_layer_pixel_over(u8_to_f32(dst_pixels[idx]), u8_to_f32(src_pixels[idx]), mode, opacity);
                    let got = gpu_pixels[idx];
                    for ch in 0..4 {
                        let diff = got[ch].abs_diff(expected[ch]);
                        max_err = max_err.max(diff);
                        assert!(
                            diff <= 1,
                            "mode={mode:?} opacity={opacity} conservative={conservative} idx={idx} dst={:?} src={:?}: got={got:?} expected={expected:?} (diff={diff})",
                            dst_pixels[idx],
                            src_pixels[idx]
                        );
                    }
                }
                assert!(max_err <= 1);
            }
        }
        targets.free_all(&rs);
    }
    assert!(health.is_ok(), "{:?}", health.fault());
}

#[test]
fn overlay_atop_pipeline_matches_preserve_alpha_within_1_lsb() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let health = photocraft_gpu::DeviceHealth::watch(&rs.device);

    let base_palette: [[u8; 4]; 8] = [
        [0, 0, 0, 0],
        premul_u8(240, 40, 40, 64),
        premul_u8(40, 220, 80, 128),
        premul_u8(30, 90, 240, 200),
        [255, 255, 255, 255],
        [0, 0, 0, 255],
        premul_u8(200, 150, 50, 1),
        premul_u8(120, 180, 240, 254),
    ];
    let overlay_palette: [[u8; 4]; 4] = [[0, 0, 0, 0], premul_u8(255, 210, 20, 128), premul_u8(10, 200, 255, 255), premul_u8(200, 30, 180, 200)];
    let width = base_palette.len() as u32;
    let height = overlay_palette.len() as u32;

    let mut base_pixels = Vec::with_capacity((width * height) as usize);
    let mut overlay_pixels = Vec::with_capacity((width * height) as usize);
    for &ov in &overlay_palette {
        for &bp in &base_palette {
            base_pixels.push(bp);
            overlay_pixels.push(ov);
        }
    }
    let overlay_bytes: Vec<u8> = overlay_pixels.iter().flat_map(|p| *p).collect();

    let mut targets = CompositorTargets::new(&rs, [width, height], true).unwrap();
    let pipes = CompositorPipelines::new(&rs.device, targets.accum_format);

    let base_bytes: Vec<u8> = base_pixels.iter().flat_map(|p| *p).collect();
    let base_input = LayerOverlayInput {
        layer: 0,
        screen_rect: [0.0, 0.0, width as f32, height as f32],
        pixel_w: width,
        pixel_h: height,
        premul_rgba: &base_bytes,
        preserve_alpha: false,
    };
    let overlay_input = LayerOverlayInput {
        layer: 0,
        screen_rect: [0.0, 0.0, width as f32, height as f32],
        pixel_w: width,
        pixel_h: height,
        premul_rgba: &overlay_bytes,
        preserve_alpha: true,
    };

    let mut encoder = rs.device.create_command_encoder(&Default::default());
    {
        let _clear = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("overlay atop test clear"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &targets.accum_a.view,
                resolve_target: None,
                depth_slice: None,
                ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT), store: wgpu::StoreOp::Store },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
    }
    pipes
        .encode_overlay_pass(
            &rs.device,
            &rs.queue,
            &mut encoder,
            OverlayPassParams {
                target_view: &targets.accum_a.view,
                overlay: &base_input,
                surface_size: [width, height],
                opacity: 1.0,
                preserve_alpha: false,
                target_is_scratch: true,
            },
        )
        .unwrap();
    pipes
        .encode_overlay_pass(
            &rs.device,
            &rs.queue,
            &mut encoder,
            OverlayPassParams {
                target_view: &targets.accum_a.view,
                overlay: &overlay_input,
                surface_size: [width, height],
                opacity: 1.0,
                preserve_alpha: true,
                target_is_scratch: true,
            },
        )
        .unwrap();
    rs.queue.submit([encoder.finish()]);

    let got = readback_rgba8_region(&rs.device, &rs.queue, &health, &targets.accum_a._texture, wgpu::Origin3d::ZERO, width, height);
    for idx in 0..got.len() {
        let d = u8_to_f32(base_pixels[idx]);
        let s = u8_to_f32(overlay_pixels[idx]);
        // Exact Porter-Duff SRC_ATOP: out.rgb = s.rgb * d.a + d.rgb * (1 - s.a), out.a = d.a.
        let expected = pack_rgba8([s[0] * d[3] + d[0] * (1.0 - s[3]), s[1] * d[3] + d[1] * (1.0 - s[3]), s[2] * d[3] + d[2] * (1.0 - s[3]), d[3]]);
        if base_pixels[idx][3] == 0 {
            assert_eq!(got[idx], [0, 0, 0, 0], "transparent base pixel must stay exact zero under preserve_alpha");
        }
        for ch in 0..4 {
            let diff = got[idx][ch].abs_diff(expected[ch]);
            assert!(diff <= 1, "atop idx={idx} base={:?} ov={:?}: got={:?} expected={expected:?}", base_pixels[idx], overlay_pixels[idx], got[idx]);
        }
    }

    targets.free_all(&rs);
    assert!(health.is_ok(), "{:?}", health.fault());
}

fn synthetic_world_px(wx: i32, wy: i32) -> [u8; 4] {
    if (wx + wy) % 17 == 0 {
        return [0, 0, 0, 0];
    }
    let r = ((wx.wrapping_mul(13) ^ wy.wrapping_mul(7)) & 0xFF) as u8;
    let g = ((wx.wrapping_mul(5).wrapping_add(wy.wrapping_mul(19))) & 0xFF) as u8;
    let b = ((wx.wrapping_mul(23).wrapping_sub(wy.wrapping_mul(11))) & 0xFF) as u8;
    let a = if (wx & 3) == 0 && (wy & 3) == 0 { 128 } else { 255 };
    premul_u8(r, g, b, a)
}

fn build_world_tile(origin_wx: i32, origin_wy: i32) -> Vec<u8> {
    let side = TILE_PHYSICAL as usize;
    let mut out = Vec::with_capacity(side * side * 4);
    for py in 0..side {
        for px in 0..side {
            let wx = origin_wx + (px as i32 - 2);
            let wy = origin_wy + (py as i32 - 2);
            out.extend_from_slice(&synthetic_world_px(wx, wy));
        }
    }
    out
}

fn cpu_box_filter_mip(children: &[Option<&[u8]>; 4], seed: Option<&[u8]>, keep_seed_mask: u8) -> Vec<[u8; 4]> {
    let side = TILE_PHYSICAL as usize;
    let mut out = vec![[0u8; 4]; side * side];
    for py in 0..side {
        for px in 0..side {
            let pcx = (px as i32).clamp(1, 258);
            let pcy = (py as i32).clamp(1, 258);
            let qx = usize::from(pcx >= 130);
            let qy = usize::from(pcy >= 130);
            let ci = qy * 2 + qx;
            if (keep_seed_mask & (1 << ci)) != 0 {
                if let Some(s) = seed {
                    let off = (py * side + px) * 4;
                    out[py * side + px] = [s[off], s[off + 1], s[off + 2], s[off + 3]];
                }
                continue;
            }
            let Some(child) = children[ci] else {
                out[py * side + px] = [0, 0, 0, 0];
                continue;
            };
            let cx = if qx == 0 { (pcx - 1) * 2 } else { (pcx - 130) * 2 + 2 } as usize;
            let cy = if qy == 0 { (pcy - 1) * 2 } else { (pcy - 130) * 2 + 2 } as usize;
            let mut sum = [0.0f32; 4];
            for dy in 0..2 {
                for dx in 0..2 {
                    let off = ((cy + dy) * side + (cx + dx)) * 4;
                    for ch in 0..4 {
                        sum[ch] += f32::from(child[off + ch]) / 255.0;
                    }
                }
            }
            let avg = [sum[0] * 0.25, sum[1] * 0.25, sum[2] * 0.25, sum[3] * 0.25];
            out[py * side + px] = pack_rgba8(avg);
        }
    }
    out
}

#[test]
fn mip_dyadic_pipeline_matches_cpu_box_filter_interior_apron_seams_and_seed() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let health = photocraft_gpu::DeviceHealth::watch(&rs.device);

    let layout = PageLayout::for_max_texture_dimension_2d(rs.device.limits().max_texture_dimension_2d);
    let (atlas_tex, atlas_view) = initialize_tile_atlas_texture(&rs.device, &rs.queue, layout, 2, "mip test atlas");
    let pipes = CompositorPipelines::new(&rs.device, wgpu::TextureFormat::Rgba8Unorm);
    let tile_load_bind = pipes.create_tile_array_load_bind_group(&rs.device, &atlas_view);
    let mip_scratch = MipScratch::new(&rs.device, &rs.queue, false);

    // Upload 8 child tiles covering TWO adjacent parent tiles P_left=(0,0) and P_right=(1,0)
    // so we verify both 2x2 box-filter accuracy AND zero-seam continuity across parent edges!
    let left_children_bytes = [build_world_tile(0, 0), build_world_tile(256, 0), build_world_tile(0, 256), build_world_tile(256, 256)];
    let right_children_bytes = [build_world_tile(512, 0), build_world_tile(768, 0), build_world_tile(512, 256), build_world_tile(768, 256)];
    let staging = rs.device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("mip test staging"),
        size: (STAGING_TILE_BYTES * 8) as u64,
        usage: wgpu::BufferUsages::COPY_SRC | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let mut pad_scratch = vec![0u8; STAGING_TILE_BYTES];
    let mut encoder = rs.device.create_command_encoder(&Default::default());
    for i in 0..4u32 {
        write_tile_to_atlas(
            &mut encoder,
            &rs.queue,
            AtlasTileUpload {
                staging_ring: &staging,
                staging_offset: (i as usize * STAGING_TILE_BYTES) as u64,
                pad_scratch: &mut pad_scratch,
                tile_rgba8: &left_children_bytes[i as usize],
                atlas_texture: &atlas_tex,
                addr: layout.slot_address(i),
            },
        )
        .unwrap();
        write_tile_to_atlas(
            &mut encoder,
            &rs.queue,
            AtlasTileUpload {
                staging_ring: &staging,
                staging_offset: ((i + 4) as usize * STAGING_TILE_BYTES) as u64,
                pad_scratch: &mut pad_scratch,
                tile_rgba8: &right_children_bytes[i as usize],
                atlas_texture: &atlas_tex,
                addr: layout.slot_address(i + 4),
            },
        )
        .unwrap();
    }

    let p_left_slot: SlotAddress = layout.slot_address(8);
    let p_right_slot: SlotAddress = layout.slot_address(9);
    let grandparent_slot: SlotAddress = layout.slot_address(10);
    let jobs = [
        MipDyadicDispatch {
            lod: 10,
            quadrants: [
                MipQuadrantInput::Child(layout.slot_address(0)),
                MipQuadrantInput::Child(layout.slot_address(1)),
                MipQuadrantInput::Child(layout.slot_address(2)),
                MipQuadrantInput::Child(layout.slot_address(3)),
            ],
            seed: None,
            dst: p_left_slot,
        },
        MipDyadicDispatch {
            lod: 10,
            quadrants: [
                MipQuadrantInput::Child(layout.slot_address(4)),
                MipQuadrantInput::Child(layout.slot_address(5)),
                MipQuadrantInput::Child(layout.slot_address(6)),
                MipQuadrantInput::Child(layout.slot_address(7)),
            ],
            seed: None,
            dst: p_right_slot,
        },
        // Ascending LOD 11 chained mip reading LOD 10 outputs in the same encoder!
        MipDyadicDispatch {
            lod: 11,
            quadrants: [MipQuadrantInput::Child(p_left_slot), MipQuadrantInput::Child(p_right_slot), MipQuadrantInput::Empty, MipQuadrantInput::Empty],
            seed: None,
            dst: grandparent_slot,
        },
    ];
    pipes.encode_mip_dyadic_batch(&rs.device, &mut encoder, &tile_load_bind, &mip_scratch, &atlas_tex, &jobs).unwrap();
    rs.queue.submit([encoder.finish()]);

    let side = TILE_PHYSICAL as usize;
    let p_left_gpu = readback_rgba8_region(
        &rs.device,
        &rs.queue,
        &health,
        &atlas_tex,
        wgpu::Origin3d { x: p_left_slot.origin_x, y: p_left_slot.origin_y, z: p_left_slot.slice },
        TILE_PHYSICAL,
        TILE_PHYSICAL,
    );
    let p_right_gpu = readback_rgba8_region(
        &rs.device,
        &rs.queue,
        &health,
        &atlas_tex,
        wgpu::Origin3d { x: p_right_slot.origin_x, y: p_right_slot.origin_y, z: p_right_slot.slice },
        TILE_PHYSICAL,
        TILE_PHYSICAL,
    );
    let p_left_cpu = cpu_box_filter_mip(
        &[Some(&left_children_bytes[0]), Some(&left_children_bytes[1]), Some(&left_children_bytes[2]), Some(&left_children_bytes[3])],
        None,
        0,
    );
    for idx in 0..p_left_gpu.len() {
        for ch in 0..4 {
            let diff = p_left_gpu[idx][ch].abs_diff(p_left_cpu[idx][ch]);
            assert!(diff <= 1, "P_left mip mismatch at idx={idx}: gpu={:?} cpu={:?}", p_left_gpu[idx], p_left_cpu[idx]);
        }
    }

    // Zero-seam continuity check across P_left right edge/apron (x=257,258) and P_right left apron/edge (x=1,2).
    for y in 1..259 {
        assert_eq!(p_left_gpu[y * side + 257], p_right_gpu[y * side + 1], "seam mismatch at y={y} (257 vs 1)");
        assert_eq!(p_left_gpu[y * side + 258], p_right_gpu[y * side + 2], "seam mismatch at y={y} (258 vs 2)");
    }

    // Chained LOD 11 grandparent check: bottom half (y >= 130) must be exact transparent [0,0,0,0],
    // top half must match CPU box filter over P_left & P_right within <= 1 LSB.
    let gp_gpu = readback_rgba8_region(
        &rs.device,
        &rs.queue,
        &health,
        &atlas_tex,
        wgpu::Origin3d { x: grandparent_slot.origin_x, y: grandparent_slot.origin_y, z: grandparent_slot.slice },
        TILE_PHYSICAL,
        TILE_PHYSICAL,
    );
    let p_left_flat: Vec<u8> = p_left_gpu.iter().flat_map(|p| *p).collect();
    let p_right_flat: Vec<u8> = p_right_gpu.iter().flat_map(|p| *p).collect();
    let gp_cpu = cpu_box_filter_mip(&[Some(&p_left_flat), Some(&p_right_flat), None, None], None, 0);
    for y in 0..side {
        for x in 0..side {
            let idx = y * side + x;
            if y >= 130 {
                assert_eq!(gp_gpu[idx], [0, 0, 0, 0], "empty bottom quadrant must be exact transparent at ({x},{y})");
            }
            for ch in 0..4 {
                assert!(gp_gpu[idx][ch].abs_diff(gp_cpu[idx][ch]) <= 1, "grandparent mismatch at ({x},{y})");
            }
        }
    }

    // Partial / Surgical seed update: keep c00 & c11 from p_left_slot, replace c10 with slot 4, clear c01.
    let surgical_slot = layout.slot_address(11);
    let surgical_job = [MipDyadicDispatch {
        lod: 10,
        quadrants: [MipQuadrantInput::KeepSeed, MipQuadrantInput::Child(layout.slot_address(4)), MipQuadrantInput::Empty, MipQuadrantInput::KeepSeed],
        seed: Some(p_left_slot),
        dst: surgical_slot,
    }];
    let mut enc2 = rs.device.create_command_encoder(&Default::default());
    pipes.encode_mip_dyadic_batch(&rs.device, &mut enc2, &tile_load_bind, &mip_scratch, &atlas_tex, &surgical_job).unwrap();
    rs.queue.submit([enc2.finish()]);

    let surgical_gpu = readback_rgba8_region(
        &rs.device,
        &rs.queue,
        &health,
        &atlas_tex,
        wgpu::Origin3d { x: surgical_slot.origin_x, y: surgical_slot.origin_y, z: surgical_slot.slice },
        TILE_PHYSICAL,
        TILE_PHYSICAL,
    );
    let surgical_cpu = cpu_box_filter_mip(&[None, Some(&right_children_bytes[0]), None, None], Some(&p_left_flat), 0b1001);
    for y in 0..side {
        for x in 0..side {
            let idx = y * side + x;
            if (x < 130 && y < 130) || (x >= 130 && y >= 130) {
                assert_eq!(surgical_gpu[idx], p_left_gpu[idx], "KeepSeed quadrant must be bit-exact at ({x},{y})");
            } else if x < 130 && y >= 130 {
                assert_eq!(surgical_gpu[idx], [0, 0, 0, 0], "Empty quadrant must be exact transparent at ({x},{y})");
            } else {
                for ch in 0..4 {
                    assert!(surgical_gpu[idx][ch].abs_diff(surgical_cpu[idx][ch]) <= 1, "surgical c10 mismatch at ({x},{y})");
                }
            }
        }
    }
    assert!(health.is_ok(), "{:?}", health.fault());
}

#[test]
fn gpu_atlas_lazy_page_growth_preserves_existing_slices_and_clears_new_slices_transparent() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let health = photocraft_gpu::DeviceHealth::watch(&rs.device);

    let cfg = AtlasConfig::conservative(rs.device.limits().max_texture_dimension_2d, rs.device.limits().max_texture_array_layers);
    let layout = cfg.layout;
    let (old_tex, _old_view) = initialize_tile_atlas_texture(&rs.device, &rs.queue, layout, 2, "grow test old");

    let slot_s0 = layout.slot_address(0);
    let slot_s1 = layout.slot_address(layout.tiles_per_page);
    let side = TILE_PHYSICAL as usize;
    let tile_a: Vec<u8> = [220u8, 40, 80, 255].into_iter().cycle().take(side * side * 4).collect();
    let tile_b: Vec<u8> = [30u8, 190, 240, 255].into_iter().cycle().take(side * side * 4).collect();
    let staging = rs.device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("grow test staging"),
        size: (STAGING_TILE_BYTES * 2) as u64,
        usage: wgpu::BufferUsages::COPY_SRC | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let mut pad_scratch = vec![0u8; STAGING_TILE_BYTES];
    let mut enc = rs.device.create_command_encoder(&Default::default());
    write_tile_to_atlas(
        &mut enc,
        &rs.queue,
        AtlasTileUpload {
            staging_ring: &staging,
            staging_offset: 0,
            pad_scratch: &mut pad_scratch,
            tile_rgba8: &tile_a,
            atlas_texture: &old_tex,
            addr: slot_s0,
        },
    )
    .unwrap();
    write_tile_to_atlas(
        &mut enc,
        &rs.queue,
        AtlasTileUpload {
            staging_ring: &staging,
            staging_offset: STAGING_TILE_BYTES as u64,
            pad_scratch: &mut pad_scratch,
            tile_rgba8: &tile_b,
            atlas_texture: &old_tex,
            addr: slot_s1,
        },
    )
    .unwrap();
    rs.queue.submit([enc.finish()]);

    let (new_tex, _new_view) = grow_tile_atlas_texture(&rs.device, &rs.queue, &old_tex, layout, 2, 4).unwrap();

    let rb_s0 = readback_rgba8_region(
        &rs.device,
        &rs.queue,
        &health,
        &new_tex,
        wgpu::Origin3d { x: slot_s0.origin_x, y: slot_s0.origin_y, z: slot_s0.slice },
        TILE_PHYSICAL,
        TILE_PHYSICAL,
    );
    let rb_s1 = readback_rgba8_region(
        &rs.device,
        &rs.queue,
        &health,
        &new_tex,
        wgpu::Origin3d { x: slot_s1.origin_x, y: slot_s1.origin_y, z: slot_s1.slice },
        TILE_PHYSICAL,
        TILE_PHYSICAL,
    );
    assert!(rb_s0.iter().all(|&p| p == [220, 40, 80, 255]), "slice 0 tile must survive lazy growth");
    assert!(rb_s1.iter().all(|&p| p == [30, 190, 240, 255]), "slice 1 tile must survive lazy growth");

    for new_slice in 2..4u32 {
        let rb = readback_rgba8_region(&rs.device, &rs.queue, &health, &new_tex, wgpu::Origin3d { x: 0, y: 0, z: new_slice }, TILE_PHYSICAL, TILE_PHYSICAL);
        assert!(rb.iter().all(|&p| p == [0, 0, 0, 0]), "new slice {new_slice} must be cleared to transparent");
    }
    assert!(health.is_ok(), "{:?}", health.fault());
}

#[test]
fn tile_normal_replace_and_viewport_resize_preserve_mip_scratch_and_match_cpu() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let health = photocraft_gpu::DeviceHealth::watch(&rs.device);

    let layout = PageLayout::for_max_texture_dimension_2d(rs.device.limits().max_texture_dimension_2d);
    let (atlas_tex, atlas_view) = initialize_tile_atlas_texture(&rs.device, &rs.queue, layout, 1, "tile pipe test atlas");
    let side = TILE_PHYSICAL as usize;
    let layer0_px = premul_u8(200, 120, 40, 200);
    let layer1_px = premul_u8(40, 180, 220, 160);
    let tile0: Vec<u8> = layer0_px.into_iter().cycle().take(side * side * 4).collect();
    let tile1: Vec<u8> = layer1_px.into_iter().cycle().take(side * side * 4).collect();
    let staging = rs.device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("tile pipe test staging"),
        size: (STAGING_TILE_BYTES * 2) as u64,
        usage: wgpu::BufferUsages::COPY_SRC | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let mut pad = vec![0u8; STAGING_TILE_BYTES];
    let mut up_enc = rs.device.create_command_encoder(&Default::default());
    write_tile_to_atlas(
        &mut up_enc,
        &rs.queue,
        AtlasTileUpload {
            staging_ring: &staging,
            staging_offset: 0,
            pad_scratch: &mut pad,
            tile_rgba8: &tile0,
            atlas_texture: &atlas_tex,
            addr: layout.slot_address(0),
        },
    )
    .unwrap();
    write_tile_to_atlas(
        &mut up_enc,
        &rs.queue,
        AtlasTileUpload {
            staging_ring: &staging,
            staging_offset: STAGING_TILE_BYTES as u64,
            pad_scratch: &mut pad,
            tile_rgba8: &tile1,
            atlas_texture: &atlas_tex,
            addr: layout.slot_address(1),
        },
    )
    .unwrap();
    rs.queue.submit([up_enc.finish()]);

    let make_quad = |slot: u32| -> (Vec<u8>, Vec<u8>) {
        let uv = layout.full_logical_atlas_uv(slot);
        let slice = layout.slot_address(slot).slice;
        let mut verts = Vec::with_capacity(4 * 20);
        for (px, py, u, v) in [(-1.0f32, 1.0f32, uv[0], uv[1]), (1.0, 1.0, uv[2], uv[1]), (-1.0, -1.0, uv[0], uv[3]), (1.0, -1.0, uv[2], uv[3])] {
            verts.extend_from_slice(&px.to_le_bytes());
            verts.extend_from_slice(&py.to_le_bytes());
            verts.extend_from_slice(&u.to_le_bytes());
            verts.extend_from_slice(&v.to_le_bytes());
            verts.extend_from_slice(&slice.to_le_bytes());
        }
        let mut idx = Vec::with_capacity(6 * 4);
        for i in [0u32, 1, 2, 2, 1, 3] {
            idx.extend_from_slice(&i.to_le_bytes());
        }
        (verts, idx)
    };
    let (v0, i0) = make_quad(0);
    let (v1, i1) = make_quad(1);

    let mut targets = CompositorTargets::new(&rs, [32, 32], false).unwrap();
    let _ = targets.ensure_mip_scratch(&rs.device, &rs.queue, false);
    assert!(targets.mip_scratch.is_some());
    assert!(targets.ensure_viewport(&rs, [16, 16], true).unwrap());
    assert!(targets.mip_scratch.is_some());
    assert_eq!(targets.accum_format, wgpu::TextureFormat::Rgba8Unorm);
    let _ = targets.ensure_viewport(&rs, [16, 16], false).unwrap();
    targets.ensure_blend_surfaces(&rs);

    let mut pipes = CompositorPipelines::new(&rs.device, wgpu::TextureFormat::Rgba8Unorm);
    pipes.ensure_accum_format(&rs.device, targets.accum_format);
    let tile_bind = pipes.create_tile_array_bind_group(&rs.device, &atlas_view);

    let mut enc = rs.device.create_command_encoder(&Default::default());
    pipes
        .encode_tile_pass(
            &rs.device,
            &mut enc,
            TilePassParams {
                tile_bind: &tile_bind,
                target_view: &targets.accum_a.view,
                clear_color: Some(wgpu::Color::WHITE),
                vertices: &v0,
                indices: &i0,
                index_count: 6,
                opacity: 0.8,
                replace: false,
            },
        )
        .unwrap();
    let scratch_view = &targets.layer_scratch.as_ref().unwrap().view;
    let accum_b_view = &targets.accum_b.as_ref().unwrap().view;
    pipes
        .encode_tile_pass(
            &rs.device,
            &mut enc,
            TilePassParams {
                tile_bind: &tile_bind,
                target_view: scratch_view,
                clear_color: Some(wgpu::Color::TRANSPARENT),
                vertices: &v1,
                indices: &i1,
                index_count: 6,
                opacity: 1.0,
                replace: true,
            },
        )
        .unwrap();
    pipes
        .encode_layer_blend_pass(
            &rs.device,
            &mut enc,
            LayerBlendPassParams {
                accum_src_view: &targets.accum_a.view,
                layer_scratch_view: scratch_view,
                accum_dst_view: accum_b_view,
                mode: LayerBlendMode::Multiply,
                opacity: 0.6,
            },
        )
        .unwrap();
    if let Some(out) = targets.output.as_ref() {
        pipes.encode_output_pass(&rs.device, &mut enc, accum_b_view, &out.view);
    }
    rs.queue.submit([enc.finish()]);

    let present_tex = targets.present_texture(true).unwrap();
    assert!(targets.present_texture_id(true).is_some());
    let gpu = readback_rgba8_region(&rs.device, &rs.queue, &health, present_tex, wgpu::Origin3d::ZERO, 16, 16);

    let after_l0 = cpu_blend_layer_pixel_over([1.0, 1.0, 1.0, 1.0], u8_to_f32(layer0_px), LayerBlendMode::Normal, 0.8);
    let expected = cpu_blend_layer_pixel_over(u8_to_f32(after_l0), u8_to_f32(layer1_px), LayerBlendMode::Multiply, 0.6);
    for (idx, px) in gpu.iter().enumerate() {
        for ch in 0..4 {
            assert!(px[ch].abs_diff(expected[ch]) <= 1, "tile stack mismatch at {idx}: got={px:?} expected={expected:?}");
        }
    }

    targets.free_all(&rs);
    assert!(health.is_ok(), "{:?}", health.fault());
}

#[test]
fn color_dodge_and_color_burn_fp16_and_rgba8_match_cpu_within_1_lsb_no_edge_flip() {
    let _lock = photocraft_testkit::gpu_lock();
    let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
    let health = photocraft_gpu::DeviceHealth::watch(&rs.device);

    // 1. Exhaustive high-slope ColorDodge & ColorBurn sweep across semi-transparent `(r, a)` pairs
    //    and `254/255` near-white / `1/255` near-black backdrops routed through `layer_scratch`
    //    (proving `Rgba8Unorm` `layer_scratch` + `round_f16_rne` prevent NVIDIA `f16` RTZ distortion).
    let mut dst_px = Vec::new();
    let mut src_px = Vec::new();
    for a in [16u8, 30, 64, 100, 128, 144, 150, 180, 191, 200, 230, 255] {
        for r_off in [0u8, 1, 2, 3, 4, 6, 8, 12] {
            let r = a.saturating_sub(r_off);
            for cb in [0u8, 1, 2, 4, 8, 16, 64, 128, 253, 254, 255] {
                dst_px.push([cb, cb, cb, 255]);
                src_px.push([r, r, r, a]);
            }
        }
        // Also test cs = 0 over near-white and exact white backdrops (ColorBurn edge-flip regression).
        for cb in [0u8, 1, 253, 254, 255] {
            dst_px.push([cb, cb, cb, 255]);
            src_px.push([0, 0, ((153u16 * u16::from(a)) / 255) as u8, a]);
        }
    }
    let w = 64u32;
    let h = (dst_px.len() as u32).div_ceil(w);
    dst_px.resize((w * h) as usize, [255, 255, 255, 255]);
    src_px.resize((w * h) as usize, [0, 0, 0, 0]);
    let dst_bytes: Vec<u8> = dst_px.iter().flat_map(|p| *p).collect();
    let src_bytes: Vec<u8> = src_px.iter().flat_map(|p| *p).collect();
    let dst_ov =
        LayerOverlayInput { layer: 0, screen_rect: [0.0, 0.0, w as f32, h as f32], pixel_w: w, pixel_h: h, premul_rgba: &dst_bytes, preserve_alpha: false };
    let src_ov =
        LayerOverlayInput { layer: 1, screen_rect: [0.0, 0.0, w as f32, h as f32], pixel_w: w, pixel_h: h, premul_rgba: &src_bytes, preserve_alpha: false };

    for conservative in [false, true] {
        let mut targets = CompositorTargets::new(&rs, [w, h], conservative).unwrap();
        targets.ensure_blend_surfaces(&rs);
        let pipes = CompositorPipelines::new(&rs.device, targets.accum_format);
        let scratch_view = &targets.layer_scratch.as_ref().unwrap().view;
        let accum_b_view = &targets.accum_b.as_ref().unwrap().view;

        for mode in [LayerBlendMode::ColorDodge, LayerBlendMode::ColorBurn] {
            for opacity in [0.75f32, 0.80, 1.0] {
                let mut enc = rs.device.create_command_encoder(&Default::default());
                {
                    let _c1 = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                        label: None,
                        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                            view: &targets.accum_a.view,
                            resolve_target: None,
                            depth_slice: None,
                            ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::WHITE), store: wgpu::StoreOp::Store },
                        })],
                        depth_stencil_attachment: None,
                        timestamp_writes: None,
                        occlusion_query_set: None,
                        multiview_mask: None,
                    });
                }
                pipes
                    .encode_overlay_pass(
                        &rs.device,
                        &rs.queue,
                        &mut enc,
                        OverlayPassParams {
                            target_view: &targets.accum_a.view,
                            overlay: &dst_ov,
                            surface_size: [w, h],
                            opacity: 1.0,
                            preserve_alpha: false,
                            target_is_scratch: false,
                        },
                    )
                    .unwrap();
                {
                    let _c2 = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                        label: None,
                        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                            view: scratch_view,
                            resolve_target: None,
                            depth_slice: None,
                            ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT), store: wgpu::StoreOp::Store },
                        })],
                        depth_stencil_attachment: None,
                        timestamp_writes: None,
                        occlusion_query_set: None,
                        multiview_mask: None,
                    });
                }
                pipes
                    .encode_overlay_pass(
                        &rs.device,
                        &rs.queue,
                        &mut enc,
                        OverlayPassParams {
                            target_view: scratch_view,
                            overlay: &src_ov,
                            surface_size: [w, h],
                            opacity: 1.0,
                            preserve_alpha: false,
                            target_is_scratch: true,
                        },
                    )
                    .unwrap();
                pipes
                    .encode_layer_blend_pass(
                        &rs.device,
                        &mut enc,
                        LayerBlendPassParams {
                            accum_src_view: &targets.accum_a.view,
                            layer_scratch_view: scratch_view,
                            accum_dst_view: accum_b_view,
                            mode,
                            opacity,
                        },
                    )
                    .unwrap();
                if let Some(out) = targets.output.as_ref() {
                    pipes.encode_output_pass(&rs.device, &mut enc, accum_b_view, &out.view);
                }
                rs.queue.submit([enc.finish()]);

                let got = readback_rgba8_region(&rs.device, &rs.queue, &health, targets.present_texture(true).unwrap(), wgpu::Origin3d::ZERO, w, h);
                for i in 0..got.len() {
                    let exp = cpu_blend_layer_pixel_over(u8_to_f32(dst_px[i]), u8_to_f32(src_px[i]), mode, opacity);
                    for ch in 0..4 {
                        let d = got[i][ch].abs_diff(exp[ch]);
                        assert!(
                            d <= 1,
                            "mode={mode:?} op={opacity} conservative={conservative} dst={:?} src={:?}: got={:?} exp={exp:?} (diff={d})",
                            dst_px[i],
                            src_px[i],
                            got[i]
                        );
                    }
                }
            }
        }
        targets.free_all(&rs);
    }

    // 2. Multi-layer Screen/Overlay over white paper -> ColorBurn(0.80, cs=0):
    //    neither CPU `blend_layer_pixel_over` nor GPU `LAYER_BLEND_WGSL` may flip pure white (255) to 71!
    let l_screen_px = [160u8, 160, 160, 204];
    let l_overlay_px = [109u8, 109, 109, 217];
    let l_burn_px = [0u8, 0, 153, 230];
    let mut d_cpu = [1.0f32; 4];
    photocraft_engine::world_tiles::compose::blend_layer_pixel_over(&mut d_cpu, u8_to_f32(l_screen_px), ColorBlendMode::Screen, 0.70);
    photocraft_engine::world_tiles::compose::blend_layer_pixel_over(&mut d_cpu, u8_to_f32(l_overlay_px), ColorBlendMode::Overlay, 0.90);
    photocraft_engine::world_tiles::compose::blend_layer_pixel_over(&mut d_cpu, u8_to_f32(l_burn_px), ColorBlendMode::ColorBurn, 0.80);
    assert_eq!(pack_rgba8(d_cpu), [255, 255, 255, 255], "Screen+Overlay over white followed by ColorBurn(cs=0) must remain pure white");

    for conservative in [false, true] {
        let mut targets = CompositorTargets::new(&rs, [4, 4], conservative).unwrap();
        targets.ensure_blend_surfaces(&rs);
        let pipes = CompositorPipelines::new(&rs.device, targets.accum_format);
        let (_t1, v1) = upload_rgba8_texture(&rs.device, &rs.queue, 4, 4, &vec![l_screen_px; 16], "screen");
        let (_t2, v2) = upload_rgba8_texture(&rs.device, &rs.queue, 4, 4, &vec![l_overlay_px; 16], "overlay");
        let (_t3, v3) = upload_rgba8_texture(&rs.device, &rs.queue, 4, 4, &vec![l_burn_px; 16], "burn");
        let accum_b_view = &targets.accum_b.as_ref().unwrap().view;
        let mut enc = rs.device.create_command_encoder(&Default::default());
        {
            let _c = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: None,
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &targets.accum_a.view,
                    resolve_target: None,
                    depth_slice: None,
                    ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::WHITE), store: wgpu::StoreOp::Store },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
        }
        pipes
            .encode_layer_blend_pass(
                &rs.device,
                &mut enc,
                LayerBlendPassParams {
                    accum_src_view: &targets.accum_a.view,
                    layer_scratch_view: &v1,
                    accum_dst_view: accum_b_view,
                    mode: LayerBlendMode::Screen,
                    opacity: 0.70,
                },
            )
            .unwrap();
        pipes
            .encode_layer_blend_pass(
                &rs.device,
                &mut enc,
                LayerBlendPassParams {
                    accum_src_view: accum_b_view,
                    layer_scratch_view: &v2,
                    accum_dst_view: &targets.accum_a.view,
                    mode: LayerBlendMode::Overlay,
                    opacity: 0.90,
                },
            )
            .unwrap();
        pipes
            .encode_layer_blend_pass(
                &rs.device,
                &mut enc,
                LayerBlendPassParams {
                    accum_src_view: &targets.accum_a.view,
                    layer_scratch_view: &v3,
                    accum_dst_view: accum_b_view,
                    mode: LayerBlendMode::ColorBurn,
                    opacity: 0.80,
                },
            )
            .unwrap();
        if let Some(out) = targets.output.as_ref() {
            pipes.encode_output_pass(&rs.device, &mut enc, accum_b_view, &out.view);
        }
        rs.queue.submit([enc.finish()]);
        let got = readback_rgba8_region(&rs.device, &rs.queue, &health, targets.present_texture(true).unwrap(), wgpu::Origin3d::ZERO, 4, 4);
        assert_eq!(got[0], [255, 255, 255, 255], "GPU conservative={conservative}: Screen+Overlay->ColorBurn(cs=0) flipped white");
        targets.free_all(&rs);
    }
    assert!(health.is_ok(), "{:?}", health.fault());
}
