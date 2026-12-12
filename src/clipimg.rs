#![allow(dead_code)] // TEMP(image-clipboard): wired up in a later task

//! PNG encode/decode of clipboard images, with limits on what a peer can make us allocate.

use crate::protocol::{MAX_IMAGE_PIXELS, MAX_IMAGE_PNG};
use sha2::{Digest, Sha256};
use std::io::Cursor;

/// An 8-bit RGBA image (`bytes.len() == width * height * 4`).
#[derive(Debug, Clone, PartialEq)]
pub struct Rgba {
    pub width: usize,
    pub height: usize,
    pub bytes: Vec<u8>,
}

/// Compresses `img` to PNG. Fails for an inconsistent or empty image, one over
/// `MAX_IMAGE_PIXELS`, or a result over `MAX_IMAGE_PNG`.
pub fn encode_png(img: &Rgba) -> Result<Vec<u8>, String> {
    let pixels = img.width as u64 * img.height as u64;
    if pixels == 0 || img.bytes.len() as u64 != pixels * 4 {
        return Err(format!("inconsistent image ({}x{}, {} bytes)", img.width, img.height, img.bytes.len()));
    }
    if pixels > MAX_IMAGE_PIXELS {
        return Err(format!("image has too many pixels ({}x{})", img.width, img.height));
    }
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, img.width as u32, img.height as u32);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut w = enc.write_header().map_err(|e| e.to_string())?;
        w.write_image_data(&img.bytes).map_err(|e| e.to_string())?;
    }
    if out.len() > MAX_IMAGE_PNG {
        return Err(format!("PNG is {} bytes, over the {} byte limit", out.len(), MAX_IMAGE_PNG));
    }
    Ok(out)
}

/// Decodes a PNG of any color type to 8-bit RGBA. The size claimed by the header is checked
/// against `MAX_IMAGE_PIXELS` before any pixel buffer is allocated.
pub fn decode_png(png_bytes: &[u8]) -> Result<Rgba, String> {
    if png_bytes.len() > MAX_IMAGE_PNG {
        return Err(format!("PNG is {} bytes, over the {} byte limit", png_bytes.len(), MAX_IMAGE_PNG));
    }
    // The header is read by hand: the decoder only reports it after reading up to the first
    // data chunk, and nothing may be allocated for a size we do not accept.
    if let Some((w, h)) = claimed_size(png_bytes) {
        if w as u64 * h as u64 > MAX_IMAGE_PIXELS {
            return Err(format!("image has too many pixels ({w}x{h})"));
        }
    }
    let mut dec = png::Decoder::new(Cursor::new(png_bytes));
    dec.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    dec.set_limits(png::Limits { bytes: MAX_IMAGE_PIXELS as usize * 4 });
    let mut reader = dec.read_info().map_err(|e| e.to_string())?;
    let (width, height) = (reader.info().width, reader.info().height);
    let mut buf = vec![0u8; reader.output_buffer_size().ok_or("image too large")?];
    let frame = reader.next_frame(&mut buf).map_err(|e| e.to_string())?;
    buf.truncate(frame.buffer_size());
    let bytes = match frame.color_type {
        png::ColorType::Rgba => buf,
        png::ColorType::Rgb => buf.as_chunks::<3>().0.iter().flat_map(|p| [p[0], p[1], p[2], 255]).collect(),
        png::ColorType::Grayscale => buf.iter().flat_map(|&g| [g, g, g, 255]).collect(),
        png::ColorType::GrayscaleAlpha => {
            buf.as_chunks::<2>().0.iter().flat_map(|p| [p[0], p[0], p[0], p[1]]).collect()
        }
        png::ColorType::Indexed => return Err("indexed PNG was not expanded".into()),
    };
    Ok(Rgba { width: width as usize, height: height as usize, bytes })
}

/// Width and height from the IHDR chunk, which must directly follow the PNG signature.
fn claimed_size(png: &[u8]) -> Option<(u32, u32)> {
    const SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    if png.len() < 24 || png[..8] != SIGNATURE || &png[12..16] != b"IHDR" {
        return None;
    }
    let be = |i: usize| u32::from_be_bytes([png[i], png[i + 1], png[i + 2], png[i + 3]]);
    Some((be(16), be(20)))
}

/// Identifies an image's pixels, so an unchanged clipboard is not sent again.
pub fn hash(img: &Rgba) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update((img.width as u64).to_be_bytes());
    h.update((img.height as u64).to_be_bytes());
    h.update(&img.bytes);
    h.finalize().into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{MAX_IMAGE_PIXELS, MAX_IMAGE_PNG};

    fn sample() -> Rgba {
        // 3x2, distinct values, alpha included
        let bytes: Vec<u8> = (0..24u8).map(|i| i.wrapping_mul(11).wrapping_add(3)).collect();
        Rgba { width: 3, height: 2, bytes }
    }

    fn crc32(data: &[u8]) -> u32 {
        let mut c = 0xFFFF_FFFFu32;
        for &b in data {
            c ^= b as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
            }
        }
        !c
    }

    /// A PNG signature plus an IHDR chunk claiming `w` x `h` (8-bit RGBA) and nothing else.
    fn header_only(w: u32, h: u32) -> Vec<u8> {
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(b"IHDR");
        ihdr.extend_from_slice(&w.to_be_bytes());
        ihdr.extend_from_slice(&h.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
        let mut png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(&ihdr);
        png.extend_from_slice(&crc32(&ihdr).to_be_bytes());
        png
    }

    #[test]
    fn png_roundtrip_is_lossless() {
        let img = sample();
        let back = decode_png(&encode_png(&img).unwrap()).unwrap();
        assert_eq!((back.width, back.height), (3, 2));
        assert_eq!(back.bytes, img.bytes);
    }

    #[test]
    fn decode_rejects_bomb_before_allocating() {
        let t = std::time::Instant::now();
        let err = decode_png(&header_only(100_000, 100_000)).unwrap_err();
        assert!(err.contains("pixels"), "{err}");
        assert!(t.elapsed() < std::time::Duration::from_secs(2));
        // exactly at the limit passes the size check (it then fails for lack of data)
        let err = decode_png(&header_only(8_000, (MAX_IMAGE_PIXELS / 8_000) as u32)).unwrap_err();
        assert!(!err.contains("pixels"), "{err}");
    }

    #[test]
    fn decode_rejects_garbage_and_oversized_input() {
        assert!(decode_png(b"not a png").is_err());
        assert!(decode_png(&vec![0u8; MAX_IMAGE_PNG + 1]).is_err());
    }

    #[test]
    fn decode_converts_rgb_to_rgba() {
        let mut out = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut out, 2, 1);
            enc.set_color(png::ColorType::Rgb);
            enc.set_depth(png::BitDepth::Eight);
            let mut w = enc.write_header().unwrap();
            w.write_image_data(&[1, 2, 3, 4, 5, 6]).unwrap();
        }
        let img = decode_png(&out).unwrap();
        assert_eq!(img.bytes, vec![1, 2, 3, 255, 4, 5, 6, 255]);
    }

    #[test]
    fn encode_rejects_inconsistent_or_huge_images() {
        assert!(encode_png(&Rgba { width: 2, height: 2, bytes: vec![0; 3] }).is_err());
        assert!(encode_png(&Rgba { width: 0, height: 0, bytes: vec![] }).is_err());
    }

    #[test]
    fn hash_differs_for_different_pixels() {
        let a = sample();
        let mut b = sample();
        b.bytes[5] ^= 1;
        assert_eq!(hash(&a), hash(&sample()));
        assert_ne!(hash(&a), hash(&b));
        let c = Rgba { width: 2, height: 3, bytes: sample().bytes }; // same bytes, other shape
        assert_ne!(hash(&a), hash(&c));
    }
}
