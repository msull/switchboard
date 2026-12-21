//! Times what one evidence picture costs: the serving app's frame-thread
//! work (as `remote_ticket_image` + `envelope` do it), the reading side's
//! parse and decode, and a size-capped preview. Prints sizes, never paths.

use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::time::Instant;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use image::imageops::FilterType;
use image::{DynamicImage, ImageFormat, RgbaImage};

fn ms<T>(f: impl FnOnce() -> T) -> (f64, T) {
    let t = Instant::now();
    let v = std::hint::black_box(f());
    (t.elapsed().as_secs_f64() * 1000.0, v)
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(f64::total_cmp);
    v[v.len() / 2]
}

/// The frame thread's work for one image reply.
fn serve(path: &Path) -> Vec<u8> {
    let _ = std::fs::metadata(path).unwrap().len();
    let bytes = std::fs::read(path).unwrap();
    let value = serde_json::json!({"key": "k", "media": "image/png", "data": STANDARD.encode(bytes)});
    let text = serde_json::json!({"epoch": "e", "revision": 1, "body": &value});
    text.to_string().into_bytes()
}

fn run(label: &str, path: &Path) {
    let size = std::fs::metadata(path).unwrap().len();
    let serve_ms = median((0..15).map(|_| ms(|| serve(path)).0).collect());
    let reply = serve(path);
    let (parse_ms, raw) = ms(|| {
        let v: serde_json::Value = serde_json::from_slice(&reply).unwrap();
        STANDARD.decode(v["body"]["data"].as_str().unwrap()).unwrap()
    });
    let (decode_ms, img) = ms(|| image::load_from_memory(&raw).unwrap().to_rgba8());
    let (w, h) = img.dimensions();
    let mut line = format!(
        "{label:<22} {w}x{h} file={}KiB reply={}KiB serve={serve_ms:.2}ms parse+b64={parse_ms:.2}ms decode={decode_ms:.1}ms rgba={}MiB",
        size / 1024,
        reply.len() / 1024,
        u64::from(w) * u64::from(h) * 4 / (1 << 20),
    );
    let long = 1600;
    if w > long {
        let (prev_ms, png) = ms(|| {
            let full = DynamicImage::ImageRgba8(img.clone());
            let small = full.resize(long, long, FilterType::Triangle);
            let mut out = Cursor::new(Vec::new());
            small.write_to(&mut out, ImageFormat::Png).unwrap();
            out.into_inner()
        });
        line += &format!(" preview1600={}KiB in {:.0}ms(+decode)", png.len() / 1024, prev_ms + decode_ms);
    }
    println!("{line}");
}

fn pngs(dir: &Path, evidence: bool, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = e.path();
        if p.is_dir() {
            pngs(&p, evidence || e.file_name() == "evidence", out);
        } else if evidence && p.extension().is_some_and(|x| x == "png") {
            out.push(p);
        }
    }
}

fn main() {
    let mut args = std::env::args().skip(1);
    let tickets = PathBuf::from(args.next().expect("tickets dir"));
    let tmp = PathBuf::from(args.next().expect("scratch dir"));
    let mut real = Vec::new();
    pngs(&tickets, false, &mut real);
    real.sort_by_key(|p| std::fs::metadata(p).unwrap().len());
    println!("real evidence PNGs: {}", real.len());
    run("real median", &real[real.len() / 2]);
    run("real largest", &real[real.len() - 1]);

    // Larger pictures, made up: the largest real one scaled to Retina
    // sizes (softer edges than a native capture, so it compresses worse),
    // and noise, the worst a file of its size can be.
    let base = image::open(&real[real.len() - 1]).unwrap();
    for (w, h) in [(3024, 1964), (3456, 2234), (5120, 2880)] {
        let p = tmp.join(format!("up{w}.png"));
        base.resize_exact(w, h, FilterType::CatmullRom).save(&p).unwrap();
        run("upscaled", &p);
    }
    for side in [1024u32, 2560] {
        let mut x = 0x2545_f491_u32;
        let noise = RgbaImage::from_fn(side, side, |_, _| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            image::Rgba(x.to_le_bytes())
        });
        let p = tmp.join(format!("noise{side}.png"));
        noise.save(&p).unwrap();
        run("noise", &p);
    }
}
