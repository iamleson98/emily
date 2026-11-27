//! The app icon (`Emily.icns`), drawn in code at build time.
//!
//! `scripts/bundle.sh` runs the hidden `emily icon-set <DIR>` command, then `iconutil` turns the
//! folder into an `.icns`. Doing it here keeps the bundle script free of image tools and extra
//! dependencies: the picture is the overlay's orb on a dark rounded square, and the PNG writer
//! below stores its scanlines uncompressed (the files are temporary and `iconutil` compresses
//! the result).

use std::path::Path;

use anyhow::{Context, Result};

/// Supersampling per axis, for smooth edges.
const SAMPLES: u32 = 3;

pub(crate) type Rgb = [f32; 3];

pub(crate) fn hex(c: u32) -> Rgb {
    [
        ((c >> 16) & 0xff) as f32 / 255.0,
        ((c >> 8) & 0xff) as f32 / 255.0,
        (c & 0xff) as f32 / 255.0,
    ]
}

pub(crate) fn mix(a: Rgb, b: Rgb, t: f32) -> Rgb {
    let t = t.clamp(0.0, 1.0);
    [
        a[0] + (b[0] - a[0]) * t,
        a[1] + (b[1] - a[1]) * t,
        a[2] + (b[2] - a[2]) * t,
    ]
}

pub(crate) fn smoothstep(e0: f32, e1: f32, x: f32) -> f32 {
    let t = ((x - e0) / (e1 - e0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// One sample of the icon: premultiplied colour and coverage at `(x, y)` in `0..1`.
fn shade(x: f32, y: f32) -> (Rgb, f32) {
    // The body: a superellipse ("squircle") filling 80% of the canvas, as macOS icons do.
    let (u, v) = ((x - 0.5) / 0.4, (y - 0.5) / 0.4);
    let body = u.abs().powf(5.0) + v.abs().powf(5.0);
    if body > 1.0 {
        return ([0.0; 3], 0.0);
    }
    let (a, b, c) = (hex(0x6a5cff), hex(0x29c7ff), hex(0xff5fa8));

    // Background: deep indigo, lighter at the top, with a faint halo behind the orb.
    let mut col = mix(hex(0x2b2470), hex(0x090a1c), (v + 1.0) / 2.0);
    let (cx, cy) = (0.0f32, 0.02f32);
    let (dx, dy) = (u - cx, v - cy);
    let r = 0.50f32;
    let d = dx.hypot(dy) / r;

    // Sound waves leaving the orb.
    for (radius, strength) in [(1.5f32, 0.16f32), (1.95, 0.09)] {
        let ring = 1.0 - smoothstep(0.0, 0.045, (d - radius).abs());
        col = mix(col, b, ring * strength);
    }
    // Glow.
    if d > 1.0 {
        let glow = (-((d - 1.0) / 0.5).powi(2)).exp() * 0.55;
        col = mix(col, mix(a, b, 0.5), glow);
    } else {
        // The orb: a blue-violet base, a pink lobe low right, a cyan lobe low left and a
        // white highlight at the top left, the same recipe as the overlay's CSS.
        let t = ((dx / r + dy / r) * 0.35 + 0.5).clamp(0.0, 1.0);
        col = mix(a, b, t);
        let lobe = |col: Rgb, lx: f32, ly: f32, radius: f32, colour: Rgb, strength: f32| {
            let dist = ((dx / r - lx).powi(2) + (dy / r - ly).powi(2)).sqrt();
            let w = (1.0 - dist / radius).clamp(0.0, 1.0).powf(1.5);
            mix(col, colour, w * strength)
        };
        col = lobe(col, 0.4, 0.5, 0.95, c, 0.9);
        col = lobe(col, -0.45, 0.4, 0.85, b, 0.8);
        col = lobe(col, -0.35, -0.4, 0.6, [1.0, 1.0, 1.0], 0.8);
        // A thin bright rim.
        col = mix(col, [1.0, 1.0, 1.0], smoothstep(0.9, 1.0, d) * 0.28);
    }
    // A touch of top light on the whole body.
    col = mix(
        col,
        [1.0, 1.0, 1.0],
        (1.0 - smoothstep(-1.0, 0.2, v)) * 0.05,
    );
    (col, 1.0)
}

/// Render the icon as `size` x `size` straight-alpha RGBA.
pub fn render(size: u32) -> Vec<u8> {
    let n = SAMPLES;
    let mut out = Vec::with_capacity((size * size * 4) as usize);
    for py in 0..size {
        for px in 0..size {
            let (mut acc, mut cover) = ([0.0f32; 3], 0.0f32);
            for sy in 0..n {
                for sx in 0..n {
                    let x = (px as f32 + (sx as f32 + 0.5) / n as f32) / size as f32;
                    let y = (py as f32 + (sy as f32 + 0.5) / n as f32) / size as f32;
                    let (col, alpha) = shade(x, y);
                    for (a, c) in acc.iter_mut().zip(col) {
                        *a += c * alpha;
                    }
                    cover += alpha;
                }
            }
            let alpha = cover / (n * n) as f32;
            if cover > 0.0 {
                for c in acc {
                    out.push((c / cover * 255.0 + 0.5).clamp(0.0, 255.0) as u8);
                }
            } else {
                out.extend_from_slice(&[0, 0, 0]);
            }
            out.push((alpha * 255.0 + 0.5).clamp(0.0, 255.0) as u8);
        }
    }
    out
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for &byte in data {
        a = (a + u32::from(byte)) % 65_521;
        b = (b + a) % 65_521;
    }
    (b << 16) | a
}

fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let mut body = Vec::with_capacity(4 + data.len());
    body.extend_from_slice(kind);
    body.extend_from_slice(data);
    out.extend_from_slice(&body);
    out.extend_from_slice(&crc32(&body).to_be_bytes());
}

/// Encode straight-alpha RGBA as a PNG with uncompressed ("stored") deflate blocks.
pub fn encode_png(rgba: &[u8], size: u32) -> Vec<u8> {
    let row = (size * 4) as usize;
    let mut raw = Vec::with_capacity((row + 1) * size as usize);
    for line in rgba.chunks_exact(row) {
        raw.push(0); // filter: none
        raw.extend_from_slice(line);
    }
    let mut zlib = vec![0x78, 0x01];
    let mut blocks = raw.chunks(65_535).peekable();
    while let Some(block) = blocks.next() {
        zlib.push(u8::from(blocks.peek().is_none())); // BFINAL, BTYPE = stored
        let len = block.len() as u16;
        zlib.extend_from_slice(&len.to_le_bytes());
        zlib.extend_from_slice(&(!len).to_le_bytes());
        zlib.extend_from_slice(block);
    }
    zlib.extend_from_slice(&adler32(&raw).to_be_bytes());

    let mut png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    let mut header = Vec::with_capacity(13);
    header.extend_from_slice(&size.to_be_bytes());
    header.extend_from_slice(&size.to_be_bytes());
    header.extend_from_slice(&[8, 6, 0, 0, 0]); // 8-bit RGBA, no interlace
    chunk(&mut png, b"IHDR", &header);
    chunk(&mut png, b"IDAT", &zlib);
    chunk(&mut png, b"IEND", &[]);
    png
}

/// The files `iconutil` expects in an `.iconset`, with their pixel sizes.
pub fn iconset_files() -> Vec<(String, u32)> {
    let mut files = Vec::new();
    for points in [16u32, 32, 128, 256, 512] {
        files.push((format!("icon_{points}x{points}.png"), points));
        files.push((format!("icon_{points}x{points}@2x.png"), points * 2));
    }
    files
}

/// Write the whole iconset into `dir` (created if needed).
pub fn write_iconset(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir).with_context(|| format!("could not create {}", dir.display()))?;
    let mut cache: Vec<(u32, Vec<u8>)> = Vec::new();
    for (name, size) in iconset_files() {
        if !cache.iter().any(|(s, _)| *s == size) {
            cache.push((size, encode_png(&render(size), size)));
        }
        let png = cache
            .iter()
            .find(|(s, _)| *s == size)
            .map(|(_, p)| p)
            .context("icon cache")?;
        let path = dir.join(&name);
        std::fs::write(&path, png)
            .with_context(|| format!("could not write {}", path.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pixel(buf: &[u8], size: u32, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * size + x) * 4) as usize;
        [buf[i], buf[i + 1], buf[i + 2], buf[i + 3]]
    }

    #[test]
    fn the_icon_is_a_rounded_square_with_a_glowing_orb() {
        let s = 128;
        let buf = render(s);
        assert_eq!(buf.len(), (s * s * 4) as usize);
        // Corners are transparent, the body is opaque.
        assert_eq!(pixel(&buf, s, 0, 0)[3], 0);
        assert_eq!(pixel(&buf, s, s - 1, s - 1)[3], 0);
        assert_eq!(pixel(&buf, s, 20, s / 2)[3], 255);
        // The orb is much brighter than the background around it.
        let orb = pixel(&buf, s, s / 2 + 8, s / 2 + 8);
        let background = pixel(&buf, s, 16, s / 2);
        let luma = |p: [u8; 4]| u32::from(p[0]) + u32::from(p[1]) + u32::from(p[2]);
        assert!(
            luma(orb) > luma(background) * 2,
            "{orb:?} vs {background:?}"
        );
    }

    #[test]
    fn the_edge_is_anti_aliased() {
        let buf = render(128);
        let partial = buf
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|p| p[3] > 0 && p[3] < 255)
            .count();
        assert!(partial > 100, "{partial}");
    }

    /// Splits a PNG into (type, data) chunks, checking each CRC.
    fn chunks(png: &[u8]) -> Vec<([u8; 4], Vec<u8>)> {
        assert_eq!(&png[..8], &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
        let mut at = 8;
        let mut found = Vec::new();
        while at < png.len() {
            let len = u32::from_be_bytes(png[at..at + 4].try_into().unwrap()) as usize;
            let kind: [u8; 4] = png[at + 4..at + 8].try_into().unwrap();
            let data = png[at + 8..at + 8 + len].to_vec();
            let crc = u32::from_be_bytes(png[at + 8 + len..at + 12 + len].try_into().unwrap());
            assert_eq!(crc, crc32(&png[at + 4..at + 8 + len]), "CRC of {kind:?}");
            found.push((kind, data));
            at += 12 + len;
        }
        found
    }

    #[test]
    fn the_png_is_well_formed_and_carries_the_pixels() {
        let size = 40u32;
        let rgba: Vec<u8> = (0..size * size * 4).map(|i| (i % 251) as u8).collect();
        let png = encode_png(&rgba, size);
        let parts = chunks(&png);
        assert_eq!(
            parts.iter().map(|(k, _)| *k).collect::<Vec<_>>(),
            [*b"IHDR", *b"IDAT", *b"IEND"]
        );
        let header = &parts[0].1;
        assert_eq!(&header[..4], &size.to_be_bytes());
        assert_eq!(&header[4..8], &size.to_be_bytes());
        assert_eq!(&header[8..], &[8, 6, 0, 0, 0]);

        // Undo the stored-block deflate and compare with the scanlines.
        let z = &parts[1].1;
        assert_eq!(&z[..2], &[0x78, 0x01]);
        let mut raw = Vec::new();
        let mut at = 2;
        loop {
            let last = z[at] == 1;
            let len = u16::from_le_bytes([z[at + 1], z[at + 2]]);
            let nlen = u16::from_le_bytes([z[at + 3], z[at + 4]]);
            assert_eq!(nlen, !len);
            raw.extend_from_slice(&z[at + 5..at + 5 + len as usize]);
            at += 5 + len as usize;
            if last {
                break;
            }
        }
        assert_eq!(&z[at..], &adler32(&raw).to_be_bytes());
        let row = (size * 4) as usize;
        assert_eq!(raw.len(), (row + 1) * size as usize);
        for (y, line) in raw.chunks_exact(row + 1).enumerate() {
            assert_eq!(line[0], 0);
            assert_eq!(&line[1..], &rgba[y * row..(y + 1) * row]);
        }
    }

    #[test]
    fn large_images_span_several_deflate_blocks() {
        let size = 200u32; // 160 KB of pixels
        let png = encode_png(&vec![7u8; (size * size * 4) as usize], size);
        let idat = &chunks(&png)[1].1;
        // Three blocks: 65535 + 65535 + the rest, each with a 5-byte header.
        assert!(idat.len() > 160_000 + 15);
    }

    #[test]
    fn checksums_match_known_values() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(adler32(b"Wikipedia"), 0x11E6_0398);
    }

    #[test]
    fn the_iconset_has_every_size_iconutil_wants() {
        let files = iconset_files();
        assert_eq!(files.len(), 10);
        assert!(files.contains(&("icon_16x16.png".to_owned(), 16)));
        assert!(files.contains(&("icon_16x16@2x.png".to_owned(), 32)));
        assert!(files.contains(&("icon_512x512@2x.png".to_owned(), 1024)));
    }
}
