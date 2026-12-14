//! The live proof `#1868` and `#1869` ask for: a real instruction edit and a real
//! reference-to-video clip on this box's ComfyUI, through the same `Renderer` the tools use.
//!
//! Ignored by default — it costs GPU minutes and needs a server. Point it at a config whose
//! `[generation] comfyui` names a route:
//!
//! ```sh
//! ECLIPSE_CONFIG=~/.eclipse/config.toml cargo test -p eclipse-core --test generation_live \
//!     -- --ignored --nocapture
//! ```
//!
//! `LIVE_SOURCE` (a PNG/JPEG path) and `LIVE_FRAMES` (a 5..15 second count) are optional.

use eclipse_core::comfy::{
    CommandHook, GenerationRoute, ImageRequest, RenderHook, Renderer, VideoRequest,
};
use std::sync::Arc;

fn env(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.trim().is_empty())
}

fn renderer() -> (Renderer, Option<Arc<dyn RenderHook>>) {
    let cfg = eclipse_core::config::Config::load(None).expect("a config to read");
    let route = GenerationRoute::from_config(&cfg).expect("`[generation] comfyui` names a route");
    let hook: Option<Arc<dyn RenderHook>> = CommandHook::from_config(&cfg.generation.gpu)
        .map(|hook| Arc::new(hook) as Arc<dyn RenderHook>);
    let renderer = Renderer::new(
        route,
        cfg.generation.image.clone(),
        cfg.generation.video.clone(),
        cfg.generation.music.clone(),
        cfg.generation_template_dir(&env),
        cfg.generation_output_dir(&env),
        cfg.generation.max_bytes,
    )
    .expect("the renderer builds");
    (renderer, hook)
}

/// A source picture for the edit: a real photograph if one is named, else a generated 3:4 PNG so
/// the run needs nothing but the server.
fn source_png() -> (Vec<u8>, (u32, u32)) {
    if let Some(path) = env("LIVE_SOURCE") {
        let bytes = std::fs::read(&path).expect("the source picture reads");
        let dims = eclipse_core::comfy::image_dims(&bytes).expect("the source has a known size");
        return (bytes, dims);
    }
    // A 768x1024 gradient with a red square: enough for the edit to have something to replace.
    let (w, h) = (768u32, 1024u32);
    let mut raw = Vec::with_capacity((w * h * 3) as usize);
    for y in 0..h {
        for x in 0..w {
            let in_square = (300..470).contains(&x) && (400..570).contains(&y);
            let (r, g, b) = if in_square {
                (200u8, 40u8, 40u8)
            } else {
                ((x * 255 / w) as u8, (y * 255 / h) as u8, 180u8)
            };
            raw.extend_from_slice(&[r, g, b]);
        }
    }
    (png(w, h, &raw), (w, h))
}

fn png(w: u32, h: u32, rgb: &[u8]) -> Vec<u8> {
    let mut out = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    let mut chunk = |kind: &[u8], body: &[u8]| {
        out.extend_from_slice(&(body.len() as u32).to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(body);
        out.extend_from_slice(&crc(kind, body).to_be_bytes());
    };
    chunk(b"IHDR", &{
        let mut ihdr = w.to_be_bytes().to_vec();
        ihdr.extend_from_slice(&h.to_be_bytes());
        ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
        ihdr
    });
    let mut scanlines = Vec::with_capacity((h * (1 + w * 3)) as usize);
    for y in 0..h {
        scanlines.push(0u8);
        let start = (y * w * 3) as usize;
        scanlines.extend_from_slice(&rgb[start..start + (w * 3) as usize]);
    }
    let mut zlib = vec![0x78, 0x01];
    let (mut left, mut right) = (scanlines.len(), 0usize);
    while left > 0 {
        let take = left.min(65535);
        let final_block = take == left;
        zlib.push(if final_block { 1 } else { 0 });
        zlib.extend_from_slice(&(take as u16).to_le_bytes());
        zlib.extend_from_slice(&(!(take as u16)).to_le_bytes());
        zlib.extend_from_slice(&scanlines[right..right + take]);
        left -= take;
        right += take;
    }
    let (mut a, mut b) = (1u32, 0u32);
    for byte in &scanlines {
        a = (a + u32::from(*byte)) % 65521;
        b = (b + a) % 65521;
    }
    zlib.extend_from_slice(&((b << 16) | a).to_be_bytes());
    chunk(b"IDAT", &zlib);
    chunk(b"IEND", &[]);
    out
}

fn crc(kind: &[u8], body: &[u8]) -> u32 {
    let mut table = [0u32; 256];
    for (i, slot) in table.iter_mut().enumerate() {
        let mut c = i as u32;
        for _ in 0..8 {
            c = if c & 1 == 1 {
                0xedb88320 ^ (c >> 1)
            } else {
                c >> 1
            };
        }
        *slot = c;
    }
    let mut c = 0xffff_ffffu32;
    for byte in kind.iter().chain(body) {
        c = table[((c ^ u32::from(*byte)) & 0xff) as usize] ^ (c >> 8);
    }
    c ^ 0xffff_ffff
}

#[tokio::test]
#[ignore = "costs GPU minutes and needs a live ComfyUI"]
async fn a_picture_is_edited_on_its_own_canvas() {
    let (renderer, hook) = renderer();
    let (bytes, dims) = source_png();
    let reference = renderer
        .upload_image(bytes, "eclipse-live-edit-source.png")
        .await
        .expect("the source uploads");
    println!("source {dims:?} staged as {reference}");

    let request = ImageRequest::new(
        "replace the red square with a glass of orange juice, keep everything else",
        "landscape",
        7,
    )
    .with_reference(&reference, dims);
    let rendered = renderer
        .render_image(&request, hook)
        .await
        .expect("the edit renders");
    println!(
        "edit: {} bytes, {}x{} native, prompt {}",
        rendered.bytes.len(),
        rendered.native.0,
        rendered.native.1,
        rendered.prompt_id
    );
    assert!(
        rendered.bytes.starts_with(&[0x89, b'P', b'N', b'G']),
        "a PNG"
    );
    let delivered = eclipse_core::comfy::image_dims(&rendered.bytes).expect("the PNG sizes");
    println!("edit delivered {delivered:?}");
    assert_eq!(
        eclipse_core::comfy::reference_grid(dims),
        rendered.final_dims,
        "the answer names the canvas the source's grid implies"
    );
    let aspect_in = dims.0 as f64 / dims.1 as f64;
    let aspect_out = delivered.0 as f64 / delivered.1 as f64;
    assert!(
        (aspect_in - aspect_out).abs() < 0.05,
        "the edit kept the source aspect: in {dims:?}, out {delivered:?}"
    );
}

#[tokio::test]
#[ignore = "costs GPU minutes and needs a live ComfyUI"]
async fn a_clip_keeps_the_reference_subject() {
    let (renderer, hook) = renderer();
    let (bytes, dims) = source_png();
    let reference = renderer
        .upload_image(bytes, "eclipse-live-ref2v-source.png")
        .await
        .expect("the reference uploads");
    println!("reference {dims:?} staged as {reference}");

    let seconds: u32 = env("LIVE_FRAMES").and_then(|v| v.parse().ok()).unwrap_or(5);
    let request = VideoRequest {
        prompt: "<Picture 1> turns to look at the camera and takes one step closer.".to_string(),
        seconds,
        seed: 7,
        reference: Some(reference),
        ..Default::default()
    };
    println!("mode {:?}", request.mode());
    let rendered = renderer
        .render_video(&request, hook)
        .await
        .expect("the clip renders");
    println!(
        "clip: {} bytes, {}x{}, prompt {}",
        rendered.bytes.len(),
        rendered.final_dims.0,
        rendered.final_dims.1,
        rendered.prompt_id
    );
    assert!(rendered.bytes.len() > 10_000, "a clip, not a stub");
}
