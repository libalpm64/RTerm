//! Headless egui passes inspect UI geometry and behavior, and can rasterize
//! pixel-accurate PNG previews for visual verification without a GPU window.
use std::{collections::HashMap, path::Path};

use eframe::egui;

pub(crate) trait TestContextExt {
    fn run_test_pass(
        &self,
        input: egui::RawInput,
        render: impl FnMut(&egui::Context),
    ) -> egui::FullOutput;
}

impl TestContextExt for egui::Context {
    fn run_test_pass(
        &self,
        input: egui::RawInput,
        render: impl FnMut(&egui::Context),
    ) -> egui::FullOutput {
        let mut output = self.run_pass(input, render);
        // There is deliberately no renderer in these fixtures. Retain all
        // geometry, widget output and viewport commands for assertions.
        output.textures_delta.clear();
        output
    }
}

pub(crate) struct PreviewRenderer {
    textures: HashMap<egui::TextureId, egui::ColorImage>,
}

impl PreviewRenderer {
    pub(crate) fn new() -> Self {
        Self {
            textures: HashMap::new(),
        }
    }

    pub(crate) fn render_to_png(
        &mut self,
        ctx: &egui::Context,
        size: egui::Vec2,
        pixels_per_point: f32,
        path: &Path,
        mut ui_fn: impl FnMut(&egui::Context),
    ) -> egui::FullOutput {
        let mut output = egui::FullOutput::default();
        // Run several passes so modals/scrollareas settle layout and upload fonts.
        for pass in 0..4 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
                viewports: [(
                    egui::ViewportId::ROOT,
                    egui::ViewportInfo {
                        native_pixels_per_point: Some(pixels_per_point),
                        ..Default::default()
                    },
                )]
                .into_iter()
                .collect(),
                time: Some(pass as f64 * 0.1),
                ..Default::default()
            };
            output = ctx.run_pass(input, &mut ui_fn);
            self.apply_textures(&output.textures_delta);
            output.textures_delta.clear();
        }

        let width = (size.x * pixels_per_point).round() as u32;
        let height = (size.y * pixels_per_point).round() as u32;
        let mut img = image::RgbaImage::from_pixel(width, height, image::Rgba([14, 15, 18, 255]));
        let primitives = ctx.tessellate(output.shapes.clone(), pixels_per_point);

        for clipped in primitives {
            let egui::epaint::Primitive::Mesh(mesh) = clipped.primitive else {
                continue;
            };
            let clip_min_x = (clipped.clip_rect.min.x * pixels_per_point)
                .floor()
                .max(0.0) as i32;
            let clip_min_y = (clipped.clip_rect.min.y * pixels_per_point)
                .floor()
                .max(0.0) as i32;
            let clip_max_x = (clipped.clip_rect.max.x * pixels_per_point)
                .ceil()
                .min(width as f32) as i32;
            let clip_max_y = (clipped.clip_rect.max.y * pixels_per_point)
                .ceil()
                .min(height as f32) as i32;
            if clip_min_x >= clip_max_x || clip_min_y >= clip_max_y {
                continue;
            }
            let texture = self.textures.get(&mesh.texture_id);
            for tri in mesh.indices.as_chunks::<3>().0 {
                let v0 = mesh.vertices[tri[0] as usize];
                let v1 = mesh.vertices[tri[1] as usize];
                let v2 = mesh.vertices[tri[2] as usize];
                rasterize_triangle(
                    &mut img,
                    v0,
                    v1,
                    v2,
                    pixels_per_point,
                    [clip_min_x, clip_min_y, clip_max_x, clip_max_y],
                    texture,
                );
            }
        }

        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        img.save(path).expect("save egui preview png");
        output
    }

    fn apply_textures(&mut self, delta: &egui::TexturesDelta) {
        for (id, image_deltas) in &delta.set {
            for image_delta in image_deltas {
                let egui::ImageData::Color(src) = &image_delta.image;
                if let Some([ox, oy]) = image_delta.pos {
                    if let Some(dst) = self.textures.get_mut(id) {
                        let [sw, sh] = src.size;
                        let [dw, dh] = dst.size;
                        for y in 0..sh {
                            if oy + y >= dh {
                                break;
                            }
                            for x in 0..sw {
                                if ox + x >= dw {
                                    break;
                                }
                                dst.pixels[(oy + y) * dw + (ox + x)] = src.pixels[y * sw + x];
                            }
                        }
                    }
                } else {
                    self.textures.insert(*id, src.as_ref().clone());
                }
            }
        }
        for id in &delta.free {
            self.textures.remove(id);
        }
    }
}

fn edge(ax: f32, ay: f32, bx: f32, by: f32, px: f32, py: f32) -> f32 {
    (px - ax) * (by - ay) - (py - ay) * (bx - ax)
}

fn rasterize_triangle(
    img: &mut image::RgbaImage,
    v0: egui::epaint::Vertex,
    v1: egui::epaint::Vertex,
    v2: egui::epaint::Vertex,
    ppp: f32,
    clip: [i32; 4],
    texture: Option<&egui::ColorImage>,
) {
    let x0 = v0.pos.x * ppp;
    let y0 = v0.pos.y * ppp;
    let x1 = v1.pos.x * ppp;
    let y1 = v1.pos.y * ppp;
    let x2 = v2.pos.x * ppp;
    let y2 = v2.pos.y * ppp;

    let area = edge(x0, y0, x1, y1, x2, y2);
    if area.abs() < 1e-4 {
        return;
    }

    let min_x = x0.min(x1).min(x2).floor() as i32;
    let max_x = x0.max(x1).max(x2).ceil() as i32;
    let min_y = y0.min(y1).min(y2).floor() as i32;
    let max_y = y0.max(y1).max(y2).ceil() as i32;

    let sx0 = min_x.max(clip[0]);
    let sy0 = min_y.max(clip[1]);
    let sx1 = max_x.min(clip[2]);
    let sy1 = max_y.min(clip[3]);
    if sx0 >= sx1 || sy0 >= sy1 {
        return;
    }

    let c0 = v0.color.to_array();
    let c1 = v1.color.to_array();
    let c2 = v2.color.to_array();

    for py in sy0..sy1 {
        let fy = py as f32 + 0.5;
        for px in sx0..sx1 {
            let fx = px as f32 + 0.5;
            let w0 = edge(x1, y1, x2, y2, fx, fy) / area;
            let w1 = edge(x2, y2, x0, y0, fx, fy) / area;
            let w2 = edge(x0, y0, x1, y1, fx, fy) / area;
            if w0 < -1e-4 || w1 < -1e-4 || w2 < -1e-4 {
                continue;
            }
            let vr = (w0 * c0[0] as f32 + w1 * c1[0] as f32 + w2 * c2[0] as f32).clamp(0.0, 255.0);
            let vg = (w0 * c0[1] as f32 + w1 * c1[1] as f32 + w2 * c2[1] as f32).clamp(0.0, 255.0);
            let vb = (w0 * c0[2] as f32 + w1 * c1[2] as f32 + w2 * c2[2] as f32).clamp(0.0, 255.0);
            let va = (w0 * c0[3] as f32 + w1 * c1[3] as f32 + w2 * c2[3] as f32).clamp(0.0, 255.0);

            let (tr, tg, tb, ta) = if let Some(tex) = texture {
                let u = (w0 * v0.uv.x + w1 * v1.uv.x + w2 * v2.uv.x).clamp(0.0, 1.0);
                let v = (w0 * v0.uv.y + w1 * v1.uv.y + w2 * v2.uv.y).clamp(0.0, 1.0);
                sample_bilinear(tex, u, v)
            } else {
                (1.0, 1.0, 1.0, 1.0)
            };

            // egui colors and textures are premultiplied sRGBA.
            let sr = vr * tr;
            let sg = vg * tg;
            let sb = vb * tb;
            let sa = (va / 255.0) * ta;

            let dst = img.get_pixel_mut(px as u32, py as u32);
            let inv_a = 1.0 - sa;
            dst[0] = (sr + dst[0] as f32 * inv_a).clamp(0.0, 255.0) as u8;
            dst[1] = (sg + dst[1] as f32 * inv_a).clamp(0.0, 255.0) as u8;
            dst[2] = (sb + dst[2] as f32 * inv_a).clamp(0.0, 255.0) as u8;
            dst[3] = 255;
        }
    }
}

fn sample_bilinear(tex: &egui::ColorImage, u: f32, v: f32) -> (f32, f32, f32, f32) {
    let [w, h] = tex.size;
    if w == 0 || h == 0 {
        return (1.0, 1.0, 1.0, 1.0);
    }
    let fx = (u * w as f32 - 0.5).clamp(0.0, (w - 1) as f32);
    let fy = (v * h as f32 - 0.5).clamp(0.0, (h - 1) as f32);
    let x0 = fx.floor() as usize;
    let y0 = fy.floor() as usize;
    let x1 = (x0 + 1).min(w - 1);
    let y1 = (y0 + 1).min(h - 1);
    let tx = fx - x0 as f32;
    let ty = fy - y0 as f32;

    let p00 = tex.pixels[y0 * w + x0].to_array();
    let p10 = tex.pixels[y0 * w + x1].to_array();
    let p01 = tex.pixels[y1 * w + x0].to_array();
    let p11 = tex.pixels[y1 * w + x1].to_array();

    let lerp = |i: usize| -> f32 {
        let top = p00[i] as f32 * (1.0 - tx) + p10[i] as f32 * tx;
        let bot = p01[i] as f32 * (1.0 - tx) + p11[i] as f32 * tx;
        (top * (1.0 - ty) + bot * ty) / 255.0
    };
    (lerp(0), lerp(1), lerp(2), lerp(3))
}
