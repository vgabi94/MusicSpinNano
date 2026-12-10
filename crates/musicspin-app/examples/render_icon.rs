use std::path::Path;

fn main() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let svg_path = root.join("assets/app-icon.svg");
    let png_path = root.join("assets/app-icon.png");
    let out512_path = std::env::args()
        .nth(1)
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| png_path.clone());

    let svg_bytes = std::fs::read(&svg_path).expect("failed to read assets/app-icon.svg");
    let img = slint::Image::load_from_svg_data(&svg_bytes).expect("failed to parse app-icon.svg");
    let rgba = img
        .to_rgba8()
        .expect("failed to rasterize app-icon.svg to RGBA8");
    let (w, h) = (rgba.width(), rgba.height());
    let buf = image::RgbaImage::from_raw(w, h, rgba.as_bytes().to_vec())
        .expect("RGBA buffer dimension mismatch");
    buf.save(&out512_path).expect("failed to save 512px PNG");
    let resized = image::imageops::resize(&buf, 256, 256, image::imageops::FilterType::Lanczos3);
    resized.save(&png_path).expect("failed to save app-icon.png");
    println!("Rasterized {w}x{h} -> {} and 256x256 -> {}", out512_path.display(), png_path.display());
}
