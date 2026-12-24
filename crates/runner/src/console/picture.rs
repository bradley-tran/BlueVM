//! Draws the guest's picture from one texture that stays on the graphics card.
//! iced uploads large images in the background and draws nothing until that is
//! done, so a picture that changes all the time would flicker.
use super::fit;
use crate::Frame;
use bluevm_vmm::Rect;
use iced::{
    Rectangle, mouse,
    widget::shader::{self, Viewport},
};
use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

const SHADER: &str = "
struct Corner {
    @builtin(position) position: vec4f,
    @location(0) place: vec2f,
}
@group(0) @binding(0) var picture: texture_2d<f32>;
@group(0) @binding(1) var picture_sampler: sampler;

@vertex fn corner(@builtin(vertex_index) index: u32) -> Corner {
    let place = vec2f(f32(index & 1u), f32(index >> 1u));
    return Corner(vec4f(place.x * 2. - 1., 1. - place.y * 2., 0., 1.), place);
}
@fragment fn pixel(corner: Corner) -> @location(0) vec4f {
    return textureSample(picture, picture_sampler, corner.place);
}
";

#[derive(Clone, Debug)]
pub struct Picture {
    pub frame: Frame,
    /// Where to note the frame that the texture holds.
    pub drawn: Arc<AtomicU64>,
}

impl<Message> shader::Program<Message> for Picture {
    type State = ();
    type Primitive = Self;

    fn draw(&self, _state: &(), _cursor: mouse::Cursor, _bounds: Rectangle) -> Self {
        self.clone()
    }
}

impl shader::Primitive for Picture {
    type Pipeline = Painter;

    fn prepare(
        &self,
        painter: &mut Painter,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        bounds: &Rectangle,
        viewport: &Viewport,
    ) {
        painter.place(&self.frame, *bounds, viewport.scale_factor());
        // The queue does this before any drawing that is submitted after it.
        let new = painter.upload(&self.frame, device, queue);
        self.drawn.store(self.frame.serial, Ordering::Release);
        painter.meter.count(self.frame.serial, new);
    }

    fn draw(&self, painter: &Painter, pass: &mut wgpu::RenderPass<'_>) -> bool {
        painter.draw(pass);
        true
    }
}

struct Canvas {
    texture: wgpu::Texture,
    sharp: wgpu::BindGroup,
    smooth: wgpu::BindGroup,
    /// The frame that the texture holds.
    serial: u64,
}

pub struct Painter {
    pipeline: wgpu::RenderPipeline,
    format: wgpu::TextureFormat,
    canvas: Option<Canvas>,
    /// In pixels of the window.
    area: Rectangle,
    /// One pixel of the guest is one pixel of the window.
    exact: bool,
    meter: Meter,
}

impl shader::Pipeline for Painter {
    fn new(device: &wgpu::Device, _queue: &wgpu::Queue, target: wgpu::TextureFormat) -> Self {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("guest picture"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("guest picture"),
            layout: None,
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: None,
                compilation_options: Default::default(),
                buffers: &[],
            },
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleStrip,
                ..Default::default()
            },
            depth_stencil: None,
            multisample: Default::default(),
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: None,
                compilation_options: Default::default(),
                targets: &[Some(target.into())],
            }),
            multiview: None,
            cache: None,
        });
        Self {
            pipeline,
            // The card then converts the colors back to what the guest wrote.
            format: if target.is_srgb() {
                wgpu::TextureFormat::Rgba8UnormSrgb
            } else {
                wgpu::TextureFormat::Rgba8Unorm
            },
            canvas: None,
            area: Rectangle::default(),
            exact: false,
            meter: Meter::default(),
        }
    }
}

impl Painter {
    fn place(&mut self, frame: &Frame, bounds: Rectangle, scale_factor: f32) {
        let shown = fit((frame.width, frame.height), bounds.size(), scale_factor);
        let pixels = |logical: f32| (logical * scale_factor).round();
        self.area = Rectangle {
            x: pixels(bounds.x + shown.x),
            y: pixels(bounds.y + shown.y),
            width: pixels(shown.width),
            height: pixels(shown.height),
        };
        self.exact =
            (self.area.width, self.area.height) == (frame.width as f32, frame.height as f32);
    }

    /// Returns whether the frame is new.
    fn upload(&mut self, frame: &Frame, device: &wgpu::Device, queue: &wgpu::Queue) -> bool {
        let size = wgpu::Extent3d {
            width: frame.width,
            height: frame.height,
            depth_or_array_layers: 1,
        };
        let same_size = |c: &Canvas| c.texture.size() == size;
        let part = match self.canvas.as_ref().filter(|c| same_size(c)) {
            Some(c) if c.serial == frame.serial => return false,
            Some(c) if (frame.since..frame.serial).contains(&c.serial) => frame.changed,
            Some(_) => Rect::full(frame.width, frame.height),
            None => {
                self.canvas = Some(self.canvas(device, size));
                Rect::full(frame.width, frame.height)
            }
        };
        let canvas = self.canvas.as_mut().unwrap();
        canvas.serial = frame.serial;
        let row = frame.width * 4;
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &canvas.texture,
                mip_level: 0,
                origin: wgpu::Origin3d {
                    x: part.x,
                    y: part.y,
                    z: 0,
                },
                aspect: wgpu::TextureAspect::All,
            },
            &frame.pixels,
            wgpu::TexelCopyBufferLayout {
                offset: u64::from(part.y * row + part.x * 4),
                bytes_per_row: Some(row),
                rows_per_image: None,
            },
            wgpu::Extent3d {
                width: part.width,
                height: part.height,
                depth_or_array_layers: 1,
            },
        );
        true
    }

    fn canvas(&self, device: &wgpu::Device, size: wgpu::Extent3d) -> Canvas {
        tracing::debug!(size.width, size.height, "new texture for the guest picture");
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("guest picture"),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: self.format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let view = texture.create_view(&Default::default());
        let bind = |filter| {
            let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
                mag_filter: filter,
                min_filter: filter,
                ..Default::default()
            });
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("guest picture"),
                layout: &self.pipeline.get_bind_group_layout(0),
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(&view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::Sampler(&sampler),
                    },
                ],
            })
        };
        Canvas {
            sharp: bind(wgpu::FilterMode::Nearest),
            smooth: bind(wgpu::FilterMode::Linear),
            texture,
            serial: 0,
        }
    }

    fn draw(&self, pass: &mut wgpu::RenderPass<'_>) {
        let area = self.area;
        if let Some(canvas) = &self.canvas
            && area.width >= 1.
            && area.height >= 1.
        {
            // iced sets its own viewport again after this.
            pass.set_viewport(area.x, area.y, area.width, area.height, 0., 1.);
            pass.set_pipeline(&self.pipeline);
            let picture = if self.exact {
                &canvas.sharp
            } else {
                &canvas.smooth
            };
            pass.set_bind_group(0, picture, &[]);
            pass.draw(0..4, 0..1);
        }
    }
}

/// Counts what the console draws, for `RUST_LOG=bluevm=info,bluevm_runner=debug`.
struct Meter {
    start: Instant,
    serial: u64,
    draws: usize,
    last: Instant,
    intervals: Vec<Duration>,
}

impl Default for Meter {
    fn default() -> Self {
        Self {
            start: Instant::now(),
            serial: 0,
            draws: 0,
            last: Instant::now(),
            intervals: Vec::new(),
        }
    }
}

impl Meter {
    const PERIOD: Duration = Duration::from_secs(5);

    fn count(&mut self, serial: u64, new: bool) {
        if !tracing::enabled!(tracing::Level::DEBUG) {
            return;
        }
        let now = Instant::now();
        self.draws += 1;
        if new {
            self.intervals.push(now - self.last);
            self.last = now;
        }
        if now - self.start < Self::PERIOD || self.intervals.is_empty() {
            return;
        }
        self.intervals.sort_unstable();
        let shown = self.intervals.len();
        let at = |percent: usize| self.intervals[(shown - 1) * percent / 100];
        // One line sums up the time since the line before.
        tracing::debug!(
            elapsed = ?now - self.start,
            guest_frames = serial - self.serial,
            shown,
            unseen = (serial - self.serial).saturating_sub(shown as u64),
            repeated = self.draws - shown,
            median = ?at(50),
            p99 = ?at(99),
            longest = ?at(100),
            "console frames"
        );
        *self = Self {
            serial,
            last: self.last,
            ..Self::default()
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iced::{Size, widget::shader::Pipeline as _, widget::shader::Primitive as _};

    const TARGET: wgpu::TextureFormat = wgpu::TextureFormat::Bgra8UnormSrgb;

    struct Card {
        device: wgpu::Device,
        queue: wgpu::Queue,
        painter: Painter,
    }

    /// The software renderer of Windows, so that results do not depend on a card.
    fn card() -> Option<Card> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let (device, queue) = runtime.block_on(async {
            let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
                backends: wgpu::Backends::DX12,
                ..Default::default()
            });
            let options = wgpu::RequestAdapterOptions {
                force_fallback_adapter: true,
                ..Default::default()
            };
            let adapter = match instance.request_adapter(&options).await {
                Ok(adapter) => adapter,
                Err(error) => {
                    eprintln!("skipped, there is no software renderer: {error}");
                    return None;
                }
            };
            Some(adapter.request_device(&Default::default()).await.unwrap())
        })?;
        let painter = Painter::new(&device, &queue, TARGET);
        Some(Card {
            device,
            queue,
            painter,
        })
    }

    impl Card {
        /// Draw a window once, as iced does, and return its pixels as RGBA.
        fn draw(
            &mut self,
            frame: &Frame,
            window: (u32, u32),
            bounds: Rectangle,
            scale: f32,
        ) -> Vec<[u8; 4]> {
            let extent = wgpu::Extent3d {
                width: window.0,
                height: window.1,
                depth_or_array_layers: 1,
            };
            let target = self.device.create_texture(&wgpu::TextureDescriptor {
                label: None,
                size: extent,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: TARGET,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            });
            let view = target.create_view(&Default::default());
            let picture = Picture {
                frame: frame.clone(),
                drawn: Default::default(),
            };
            let viewport = Viewport::with_physical_size(Size::new(window.0, window.1), scale);
            picture.prepare(
                &mut self.painter,
                &self.device,
                &self.queue,
                &bounds,
                &viewport,
            );
            assert_eq!(picture.drawn.load(Ordering::Acquire), frame.serial);
            let mut encoder = self.device.create_command_encoder(&Default::default());
            {
                let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    ..Default::default()
                });
                assert!(picture.draw(&self.painter, &mut pass));
            }
            let row = (window.0 * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
            let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
                label: None,
                size: u64::from(row * window.1),
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            });
            encoder.copy_texture_to_buffer(
                target.as_image_copy(),
                wgpu::TexelCopyBufferInfo {
                    buffer: &buffer,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(row),
                        rows_per_image: None,
                    },
                },
                extent,
            );
            self.queue.submit([encoder.finish()]);
            buffer
                .slice(..)
                .map_async(wgpu::MapMode::Read, |r| r.unwrap());
            self.device
                .poll(wgpu::PollType::wait_indefinitely())
                .unwrap();
            let data = buffer.slice(..).get_mapped_range();
            data.chunks(row as usize)
                .flat_map(|line| line[..window.0 as usize * 4].as_chunks::<4>().0)
                .map(|&[b, g, r, a]| [r, g, b, a])
                .collect()
        }

        /// Draw where the frame just fits.
        fn draw_exact(&mut self, frame: &Frame) -> Vec<[u8; 4]> {
            let size = (frame.width, frame.height);
            let bounds = Rectangle::with_size(Size::new(size.0 as f32, size.1 as f32));
            self.draw(frame, size, bounds, 1.)
        }
    }

    fn frame(serial: u64, width: u32, height: u32, pixel: impl Fn(u32) -> [u8; 4]) -> Frame {
        let pixels = (0..width * height).flat_map(pixel).collect();
        Frame::sample(serial, width, height, pixels)
    }

    fn pixels(frame: &Frame) -> Vec<[u8; 4]> {
        frame.pixels.as_chunks::<4>().0.to_vec()
    }

    #[test]
    fn every_frame_shows_the_first_time_it_is_drawn() {
        let Some(mut card) = card() else { return };
        // As large as the pictures that iced uploads in the background.
        for serial in 1..=4 {
            let value = serial as u8 * 60;
            let new = frame(serial, 1280, 720, |_| [value, 255 - value, 7, 255]);
            assert!(card.draw_exact(&new) == pixels(&new), "frame {serial}");
        }
        // All colors stay as they are, also in another size.
        let colors = frame(5, 256, 3, |i| {
            let (value, channel) = ((i % 256) as u8, i as usize / 256);
            let mut color = [0, 0, 0, 255];
            color[channel] = value;
            color
        });
        assert_eq!(card.draw_exact(&colors), pixels(&colors));
        let back = frame(6, 1280, 720, |i| [i as u8, (i >> 8) as u8, 0, 255]);
        assert!(card.draw_exact(&back) == pixels(&back));
    }

    #[test]
    fn only_the_changed_part_is_uploaded_when_that_is_enough() {
        let Some(mut card) = card() else { return };
        let changed = Rect {
            x: 5,
            y: 3,
            width: 7,
            height: 2,
        };
        let inside = |i: u32| (5..12).contains(&(i % 40)) && (3..5).contains(&(i / 40));
        let (old, new) = ([10, 20, 30, 255], [200, 100, 50, 255]);
        let next = |serial, since| Frame {
            since,
            changed,
            ..frame(serial, 40, 30, |_| new)
        };
        card.draw_exact(&frame(1, 40, 30, |_| old));
        // Shows what was uploaded, because the frame is new everywhere.
        let shown = card.draw_exact(&next(2, 1));
        for (i, pixel) in shown.into_iter().enumerate() {
            let expected = if inside(i as u32) { new } else { old };
            assert_eq!(pixel, expected, "pixel {i}");
        }
        // The part does not cover everything since frame 2.
        let shown = card.draw_exact(&next(4, 3));
        assert!(shown.iter().all(|&pixel| pixel == new));
        // The same frame again needs nothing at all.
        let again = frame(4, 40, 30, |_| old);
        assert!(card.draw_exact(&again).iter().all(|&pixel| pixel == new));
        assert_eq!(card.painter.canvas.as_ref().unwrap().serial, 4);
    }

    #[test]
    fn the_picture_lies_on_whole_pixels_below_the_toolbar() {
        let Some(mut card) = card() else { return };
        // A checkerboard turns gray if it is moved or stretched at all.
        let board = |i: u32| {
            let value = if (i % 100 + i / 100).is_multiple_of(2) {
                255
            } else {
                0
            };
            [value, value, value, 255]
        };
        let new = frame(1, 100, 60, board);
        // 125%, a 40 pixel toolbar, and a few pixels left over on each side.
        let bounds = Rectangle::new(iced::Point::new(0., 32.), Size::new(83.2, 49.6));
        let shown = card.draw(&new, (104, 102), bounds, 1.25);
        let at = |x: u32, y: u32| shown[(y * 104 + x) as usize];
        for y in 0..102 {
            for x in 0..104 {
                let expected = if (2..102).contains(&x) && (41..101).contains(&y) {
                    board((y - 41) * 100 + x - 2)
                } else {
                    [0, 0, 0, 255]
                };
                assert_eq!(at(x, y), expected, "{x}, {y}");
            }
        }
        // A small window shows all of it, with the colors mixed.
        let bounds = Rectangle::with_size(Size::new(50., 30.));
        let shown = card.draw(&new, (50, 30), bounds, 1.);
        assert!(shown.iter().all(|p| (100..220).contains(&p[0])));
    }
}
