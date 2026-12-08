//! Per-frame cost of an items-card-like scroll area: headless egui,
//! layout plus tessellation, no GPU.

use std::time::Instant;

use egui::{Pos2, RawInput, Rect, vec2};
use egui_commonmark::{CommonMarkCache, CommonMarkViewer};

/// Markdown of `n` characters: headings, prose, a list and a code block.
fn detail(seed: usize, n: usize) -> String {
    let mut s = String::new();
    let mut i = 0;
    while s.len() < n {
        i += 1;
        s.push_str(&format!(
            "## Part {seed}.{i}\n\nThe pipeline stopped on step {i} of item {seed}; the log names a \
             missing input and the agent **checked** it twice before asking.\n\n- first `value_{i}`\n\
             - second, with a [link](https://example.com/{seed}/{i})\n\n```sh\ncargo test --locked \
             -p crate_{i}\n```\n\n"
        ));
    }
    s.truncate(n);
    s
}

fn frame(ctx: &egui::Context, cache: &mut CommonMarkCache, rows: &[String], open: usize) -> f64 {
    let input = RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(420.0, 800.0))),
        ..RawInput::default()
    };
    let start = Instant::now();
    let out = ctx.run_ui(input, |ui| {
        egui::ScrollArea::vertical().show(ui, |ui| {
            for (i, text) in rows.iter().enumerate() {
                ui.push_id(i, |ui| {
                    ui.label(format!("D{i} a title"));
                    ui.label("a short body of one line");
                    if i < open {
                        CommonMarkViewer::new().show(ui, cache, text);
                    }
                });
            }
        });
    });
    let shapes = ctx.tessellate(out.shapes, out.pixels_per_point);
    std::hint::black_box(shapes);
    start.elapsed().as_secs_f64() * 1000.0
}

fn main() {
    let rows: Vec<String> = (0..500).map(|i| detail(i, 16_000)).collect();
    for (shown, open) in [(60, 0), (60, 1), (60, 4), (60, 60)] {
        let ctx = egui::Context::default();
        let mut cache = CommonMarkCache::default();
        let cold = frame(&ctx, &mut cache, &rows[..shown], open);
        let mut warm: Vec<f64> = (0..200)
            .map(|_| frame(&ctx, &mut cache, &rows[..shown], open))
            .collect();
        warm.sort_by(f64::total_cmp);
        println!(
            "rows={shown} open={open}: first {cold:.2} ms, then median {:.3} ms, p95 {:.3} ms",
            warm[100], warm[190]
        );
    }
    for n in [50, 500] {
        let mut t: Vec<f64> = (0..200)
            .map(|_| {
                let start = Instant::now();
                std::hint::black_box(rows[..n].to_vec());
                start.elapsed().as_secs_f64() * 1000.0
            })
            .collect();
        t.sort_by(f64::total_cmp);
        println!("clone of {n} details: median {:.3} ms", t[100]);
    }
}
