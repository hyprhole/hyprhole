//! Window thumbnails: capture via [`Wl`], downscale, JPEG-encode, cache briefly.

use crate::wl::{Frame, PixFmt, Wl};
use anyhow::Result;
use bytes::Bytes;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

/// Area-average downscale to `max_w` wide (never upscales), returning packed RGB.
pub fn downscale_rgb(f: &Frame, max_w: u32) -> (u32, u32, Vec<u8>) {
    let (sw, sh) = (f.width.max(1), f.height.max(1));
    let tw = max_w.min(sw).max(1);
    let th = ((sh as u64 * tw as u64) / sw as u64).max(1) as u32;
    let (ri, bi) = match f.format {
        PixFmt::Bgrx => (2, 0),
        PixFmt::Rgbx => (0, 2),
    };
    let mut out = vec![0u8; (tw * th * 3) as usize];
    for ty in 0..th {
        let y0 = ty * sh / th;
        let y1 = ((ty + 1) * sh / th).max(y0 + 1).min(sh);
        for tx in 0..tw {
            let x0 = tx * sw / tw;
            let x1 = ((tx + 1) * sw / tw).max(x0 + 1).min(sw);
            let (mut r, mut g, mut b, mut n) = (0u32, 0u32, 0u32, 0u32);
            // Sample at most a 4x4 grid inside the source box: plenty for thumbnails.
            let ys = ((y1 - y0) / 4).max(1);
            let xs = ((x1 - x0) / 4).max(1);
            let mut y = y0;
            while y < y1 {
                let row = (y * f.stride) as usize;
                let mut x = x0;
                while x < x1 {
                    let p = row + (x * 4) as usize;
                    r += f.data[p + ri] as u32;
                    g += f.data[p + 1] as u32;
                    b += f.data[p + bi] as u32;
                    n += 1;
                    x += xs;
                }
                y += ys;
            }
            let o = ((ty * tw + tx) * 3) as usize;
            out[o] = (r / n) as u8;
            out[o + 1] = (g / n) as u8;
            out[o + 2] = (b / n) as u8;
        }
    }
    (tw, th, out)
}

pub fn encode_jpeg(f: &Frame, max_w: u32, quality: u8) -> Result<Vec<u8>> {
    let (w, h, rgb) = downscale_rgb(f, max_w);
    let mut out = Vec::with_capacity(rgb.len() / 8);
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality).encode(
        &rgb,
        w,
        h,
        image::ExtendedColorType::Rgb8,
    )?;
    Ok(out)
}

#[derive(Clone)]
pub struct Thumbs {
    wl: Wl,
    width: u32,
    cache: Arc<Mutex<HashMap<String, (Instant, Bytes)>>>,
}

const TTL: Duration = Duration::from_millis(900);

impl Thumbs {
    pub fn new(wl: Wl, width: u32) -> Self {
        Self { wl, width, cache: Default::default() }
    }

    pub async fn get(&self, addr: &str, width: Option<u32>) -> Result<Bytes> {
        let width = width.unwrap_or(self.width).clamp(64, 1080);
        let key = format!("{addr}@{width}");
        if let Some((t, b)) = self.cache.lock().await.get(&key)
            && t.elapsed() < TTL
        {
            return Ok(b.clone());
        }
        let frame = self.wl.thumbnail(addr).await?;
        let jpeg = tokio::task::spawn_blocking(move || encode_jpeg(&frame, width, 72)).await??;
        let b = Bytes::from(jpeg);
        let mut c = self.cache.lock().await;
        c.retain(|_, (t, _)| t.elapsed() < Duration::from_secs(30));
        c.insert(key, (Instant::now(), b.clone()));
        Ok(b)
    }
}
