//! `clearview image <in> <out> [--split]`: run the exact live pipeline on a still image.
//! Handy for tuning the filter on screenshots without the overlay.

use crate::analysis::{self, Params, Tuning};
use crate::gpu::{self, Enhancer};
use anyhow::Context;

pub fn run(input: &str, output: &str, split: bool, strength: f32) -> anyhow::Result<()> {
    let img = image::open(input).with_context(|| format!("open {input}"))?.to_rgba8();
    let (w, h) = img.dimensions();
    // Pipeline works in BGRA like ScreenCaptureKit frames.
    let mut bgra = img.into_raw();
    for px in bgra.chunks_exact_mut(4) {
        px.swap(0, 2);
    }

    let mut params: Params = analysis::analyze(&bgra, w, h, w * 4, Tuning::default());
    params.strength = strength;
    params.mode = if split { 2.0 } else { 0.0 };
    println!("analysis: {params:#?}");

    let (device, queue) = gpu::headless_device()?;
    let format = wgpu::TextureFormat::Bgra8Unorm;
    let mut enh = Enhancer::new(&device, format);
    let ones = [1f32; crate::flicker::BANDS];
    let pre = crate::gpu::Prepass { denoise: 1.0, gains: &ones, cut: true, rect: params.rect };
    enh.upload(&device, &queue, &bgra, w, h, w * 4, &pre);

    let target = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("out"),
        size: wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let padded = (w * 4).div_ceil(256) * 256;
    let readback = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("readback"),
        size: (padded * h) as u64,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });

    let mut enc = device.create_command_encoder(&Default::default());
    enh.draw(&queue, &mut enc, &target.create_view(&Default::default()), &params);
    enc.copy_texture_to_buffer(
        target.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &readback,
            layout: wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(padded), rows_per_image: Some(h) },
        },
        wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
    );
    queue.submit([enc.finish()]);

    let slice = readback.slice(..);
    slice.map_async(wgpu::MapMode::Read, |r| r.expect("map readback"));
    device.poll(wgpu::PollType::wait_indefinitely())?;
    let data = slice.get_mapped_range()?;
    let mut rgba = Vec::with_capacity((w * h * 4) as usize);
    for row in data.chunks_exact(padded as usize) {
        for px in row[..(w * 4) as usize].chunks_exact(4) {
            rgba.extend_from_slice(&[px[2], px[1], px[0], 255]);
        }
    }
    image::RgbaImage::from_raw(w, h, rgba).context("build image")?.save(output)?;
    println!("wrote {output}");
    Ok(())
}
