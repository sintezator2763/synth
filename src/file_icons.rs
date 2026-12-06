use std::{collections::HashMap, path::Path};

use eframe::egui::{self, ColorImage, TextureHandle, TextureOptions};

struct Icon {
    name: &'static str,
    png: &'static [u8],
}

macro_rules! icon {
    ($name:literal) => {
        Icon {
            name: $name,
            png: include_bytes!(concat!("../assets/seti/", $name, ".png")),
        }
    };
}

fn select(path: Option<&Path>) -> Icon {
    let name = path
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        .map(str::to_ascii_lowercase);
    match name.as_deref() {
        Some(".gitignore" | ".gitconfig" | ".gitkeep" | ".gitattributes" | ".gitmodules") => {
            return icon!("git");
        }
        Some("readme" | "readme.md" | "readme.txt") => return icon!("info"),
        Some("package.json") => return icon!("json"),
        Some("yarn.lock" | "yarn.clean") => return icon!("yarn"),
        _ => {}
    }

    let extension = path
        .and_then(Path::extension)
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase);
    match extension.as_deref() {
        Some("js" | "cjs" | "mjs") => icon!("javascript"),
        Some("css") => icon!("css"),
        Some("svg") => icon!("svg"),
        Some("json" | "jsonc") => icon!("json"),
        Some("md" | "markdown") => icon!("markdown"),
        Some("ts" | "cts" | "mts") => icon!("typescript"),
        Some("jsx" | "tsx") => icon!("react"),
        Some("c" | "h") => icon!("c"),
        Some("cc" | "cpp" | "cxx" | "hpp") => icon!("cpp"),
        Some("rs") => icon!("rust"),
        Some("py" | "pyw") => icon!("python"),
        Some("toml" | "ini" | "cfg" | "conf") => icon!("config"),
        Some("yaml" | "yml") => icon!("yml"),
        Some("html" | "htm") => icon!("html"),
        _ => icon!("default"),
    }
}

fn texture(ctx: &egui::Context, icon: Icon) -> TextureHandle {
    let key = egui::Id::new(("seti file icon", icon.name));
    if let Some(texture) = ctx.data(|data| data.get_temp::<TextureHandle>(key)) {
        return texture;
    }
    let texture = load(ctx, icon);
    ctx.data_mut(|data| data.insert_temp(key, texture.clone()));
    texture
}

fn load(ctx: &egui::Context, icon: Icon) -> TextureHandle {
    let rgba = image::load_from_memory_with_format(icon.png, image::ImageFormat::Png)
        .expect("bundled Seti icon is a valid PNG")
        .into_rgba8();
    let mut bounds = (rgba.width(), rgba.height(), 0, 0);
    for (x, y, pixel) in rgba.enumerate_pixels() {
        if pixel[3] != 0 {
            bounds.0 = bounds.0.min(x);
            bounds.1 = bounds.1.min(y);
            bounds.2 = bounds.2.max(x + 1);
            bounds.3 = bounds.3.max(y + 1);
        }
    }
    let (left, top, right, bottom) = bounds;
    let cropped = if left < right && top < bottom {
        let (width, height) = (right - left, bottom - top);
        let side = width.max(height) + 4;
        let mut square = image::RgbaImage::new(side, side);
        let x_offset = (side - width) / 2;
        let y_offset = (side - height) / 2;
        for y in 0..height {
            for x in 0..width {
                square.put_pixel(
                    x + x_offset,
                    y + y_offset,
                    *rgba.get_pixel(x + left, y + top),
                );
            }
        }
        square
    } else {
        rgba
    };
    let image = ColorImage::from_rgba_unmultiplied(
        [cropped.width() as usize, cropped.height() as usize],
        cropped.as_raw(),
    );
    ctx.load_texture(icon.name, image, TextureOptions::NEAREST)
}

#[derive(Default)]
pub struct Cache(HashMap<&'static str, TextureHandle>);

impl Cache {
    pub fn texture(&mut self, ctx: &egui::Context, path: &Path) -> &TextureHandle {
        let icon = select(Some(path));
        self.0
            .entry(icon.name)
            .or_insert_with(|| texture(ctx, icon))
    }
}

fn pixel_aligned_rect(rect: egui::Rect, scale: f32) -> egui::Rect {
    let edge = |coord: f32| (coord * scale).round() / scale;
    let size = edge(rect.width());
    let origin = rect.center() - egui::Vec2::splat(size / 2.0);
    egui::Rect::from_min_size(
        egui::pos2(edge(origin.x), edge(origin.y)),
        egui::Vec2::splat(size),
    )
}

pub fn paint(painter: &egui::Painter, rect: egui::Rect, texture: &TextureHandle) {
    painter.image(
        texture.id(),
        pixel_aligned_rect(rect, painter.ctx().pixels_per_point()),
        egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)),
        egui::Color32::WHITE,
    );
}

pub fn show(ui: &mut egui::Ui, path: Option<&Path>, size: f32) {
    let texture = texture(ui.ctx(), select(path));
    let (rect, _) = ui.allocate_exact_size(egui::Vec2::splat(size), egui::Sense::hover());
    paint(ui.painter(), rect, &texture);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icons_use_nearest_sampling_and_physical_pixel_boundaries() {
        let ctx = egui::Context::default();
        let texture = texture(&ctx, icon!("rust"));
        let delta = ctx.tex_manager().write().take_delta();
        let (_, image) = delta
            .set
            .iter()
            .find(|(id, _)| *id == texture.id())
            .unwrap();
        assert_eq!(image.options, TextureOptions::NEAREST);
        let scale = 1.25;
        let rect = pixel_aligned_rect(
            egui::Rect::from_min_size(egui::pos2(11.25, 30.7), egui::Vec2::splat(22.0)),
            scale,
        );
        assert!((rect.width() - rect.height()).abs() < 0.001);
        for edge in [rect.left(), rect.right(), rect.top(), rect.bottom()] {
            let px = edge * scale;
            assert!((px - px.round()).abs() < 0.001);
        }
    }

    #[test]
    fn seti_selects_named_files_before_extensions_and_has_a_fallback() {
        for (path, name) in [
            ("src/main.JS", "javascript"),
            ("theme.css", "css"),
            ("logo.svg", "svg"),
            ("repo/.gitignore", "git"),
            ("docs/README.md", "info"),
            ("docs/readme.txt", "info"),
            ("docs/guide.md", "markdown"),
            ("package.json", "json"),
            ("settings.json", "json"),
            ("yarn.lock", "yarn"),
            ("file.lock", "default"),
            ("file.unknown", "default"),
        ] {
            let icon = select(Some(Path::new(path)));
            assert_eq!(icon.name, name, "{path}");
            let rgba = image::load_from_memory(icon.png).unwrap().into_rgba8();
            assert_eq!(rgba.dimensions(), (48, 48));
            assert!(rgba.pixels().any(|pixel| pixel[3] != 0));
        }
        assert_eq!(select(None).name, "default");
    }
}
