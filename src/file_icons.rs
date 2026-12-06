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
    let image = ColorImage::from_rgba_unmultiplied(
        [rgba.width() as usize, rgba.height() as usize],
        rgba.as_raw(),
    );
    ctx.load_texture(icon.name, image, TextureOptions::LINEAR)
}

#[derive(Default)]
pub struct Cache(HashMap<&'static str, TextureHandle>);

impl Cache {
    pub fn show(&mut self, ui: &mut egui::Ui, path: &Path, size: f32) {
        let icon = select(Some(path));
        let texture = self
            .0
            .entry(icon.name)
            .or_insert_with(|| load(ui.ctx(), icon));
        ui.image((texture.id(), egui::Vec2::splat(size)));
    }
}

pub fn show(ui: &mut egui::Ui, path: Option<&Path>, size: f32) {
    let texture = texture(ui.ctx(), select(path));
    ui.image((texture.id(), egui::Vec2::splat(size)));
}

#[cfg(test)]
mod tests {
    use super::*;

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
