//! Writes the app icon and the "Locate" tray icon as PNGs:
//! `cargo run --example icon_preview -- DIR`.

fn main() {
    let dir = std::env::args().nth(1).unwrap_or_else(|| ".".into());
    for size in [16u32, 22, 32, 48, 256] {
        for (name, rgba) in [
            ("farlink", farlink::tray::icon::rgba(size)),
            ("locate", farlink::locate::icon_rgba(size)),
        ] {
            let img = image::RgbaImage::from_raw(size, size, rgba).unwrap();
            let path = format!("{dir}/{name}-{size}.png");
            img.save(&path).unwrap();
            println!("{path}");
        }
    }
}
