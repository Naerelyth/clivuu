//! Bounded area sampling and normalized separable Gaussian filtering. No GUI
//! or native image-library dependency; temporaries are bounded by the ROI tile.
use super::effects::{Effect, Error, Source, Tile, TileSpec};
// Observe cancellation within wide rows as well as between rows.
fn batches(
    w: u32,
    h: u32,
    cancelled: &impl Fn() -> bool,
    mut draw: impl FnMut(u32, u32, u32, u32) -> Result<(), Error>,
) -> Result<(), Error> {
    for y in 0..h {
        for x in (0..w).step_by(2048) {
            if cancelled() {
                return Err(Error::Cancelled);
            }
            draw(x, y, (w - x).min(2048), 1)?;
        }
    }
    if cancelled() {
        Err(Error::Cancelled)
    } else {
        Ok(())
    }
}
pub(super) fn render(
    source: &Source,
    spec: TileSpec,
    cancelled: impl Fn() -> bool,
) -> Result<Tile, Error> {
    let (sx, sy) = spec.step();
    let [w, h] = source.dimensions;
    let mut pixels = Vec::with_capacity(spec.bytes());
    if (sx - 1.0).abs() < 1e-9 && (sy - 1.0).abs() < 1e-9 {
        // 1:1 copy fast path (e.g. small blur radii where factor == 1.0).
        let src_stride = w as usize * 4;
        for y in 0..spec.height {
            let row_base = (spec.top + y) as usize * src_stride;
            for x in (0..spec.width).step_by(2048) {
                if cancelled() {
                    return Err(Error::Cancelled);
                }
                let count = (spec.width - x).min(2048) as usize;
                let src_start = row_base + (spec.left + x) as usize * 4;
                pixels.extend_from_slice(&source.pixels[src_start..src_start + count * 4]);
            }
        }
    } else if spec.effect == Effect::Pixelate && spec.size >= 2 {
        // Exact integer box-average fast path for pixelation cells with PAD edge clamping.
        let size = spec.size;
        let area = u64::from(size) * u64::from(size);
        let denom = area * 2;
        let src_w = w as usize;
        let src = source.pixels.as_slice();
        for y in 0..spec.height {
            let y0 = (spec.top + y) * size;
            let y_inside = y0 + size <= h;
            for x_batch in (0..spec.width).step_by(2048) {
                if cancelled() {
                    return Err(Error::Cancelled);
                }
                let x_end = (x_batch + 2048).min(spec.width);
                for x in x_batch..x_end {
                    let x0 = (spec.left + x) * size;
                    let mut sum = [0u64; 4];
                    if y_inside && x0 + size <= w {
                        for iy in y0..y0 + size {
                            let row = &src[(iy as usize * src_w + x0 as usize) * 4..];
                            for dx in 0..size as usize {
                                let off = dx * 4;
                                sum[0] += u64::from(row[off]);
                                sum[1] += u64::from(row[off + 1]);
                                sum[2] += u64::from(row[off + 2]);
                                sum[3] += u64::from(row[off + 3]);
                            }
                        }
                    } else {
                        for dy in 0..size {
                            let iy = (y0 + dy).min(h - 1) as usize;
                            let row = &src[iy * src_w * 4..];
                            for dx in 0..size {
                                let ix = (x0 + dx).min(w - 1) as usize * 4;
                                sum[0] += u64::from(row[ix]);
                                sum[1] += u64::from(row[ix + 1]);
                                sum[2] += u64::from(row[ix + 2]);
                                sum[3] += u64::from(row[ix + 3]);
                            }
                        }
                    }
                    pixels.extend(sum.map(|s| ((s * 2 + area) / denom).min(255) as u8));
                }
            }
        }
    } else {
        // General area integration for fractional scale steps. Each output sample
        // integrates its whole source footprint to avoid aliasing dense content.
        for y in 0..spec.height {
            if cancelled() {
                return Err(Error::Cancelled);
            }
            let top = f64::from(spec.top + y) * sy;
            let bottom = f64::from(spec.top + y + 1) * sy;
            for x in 0..spec.width {
                let left = f64::from(spec.left + x) * sx;
                let right = f64::from(spec.left + x + 1) * sx;
                let mut sum = [0.; 4];
                for iy in (top.floor() as u32).min(h - 1)..(bottom.ceil() as u32).min(h) {
                    if iy % 64 == 0 && cancelled() {
                        return Err(Error::Cancelled);
                    }
                    let end = if iy == h - 1 {
                        bottom
                    } else {
                        bottom.min(f64::from(iy + 1))
                    };
                    let wy = end - top.max(f64::from(iy));
                    for ix in (left.floor() as u32).min(w - 1)..(right.ceil() as u32).min(w) {
                        if ix % 2048 == 0 && cancelled() {
                            return Err(Error::Cancelled);
                        }
                        let end = if ix == w - 1 {
                            right
                        } else {
                            right.min(f64::from(ix + 1))
                        };
                        let weight = (end - left.max(f64::from(ix))) * wy;
                        let offset = (iy as usize * w as usize + ix as usize) * 4;
                        for (total, &value) in
                            sum.iter_mut().zip(&source.pixels[offset..offset + 4])
                        {
                            *total += f64::from(value) * weight;
                        }
                    }
                }
                // PAD the image edge rather than sampling transparent black.
                pixels.extend(sum.map(|value| (value / (sx * sy)).round().clamp(0., 255.) as u8));
            }
        }
    }
    if spec.effect == Effect::Blur {
        gaussian(&mut pixels, spec, &cancelled)?;
    }
    if cancelled() {
        return Err(Error::Cancelled);
    }
    Ok(Tile { spec, pixels })
}
/// Normalize the kernel before filtering premultiplied channels. Quantizing
/// every tap via Cairo paint_with_alpha loses opacity and leaks sharp source
/// details through even the strongest blur. A unit-sum fixed-point kernel keeps
/// constant color/alpha exact and rounds only once per output channel/pass.
fn gaussian(
    pixels: &mut Vec<u8>,
    spec: TileSpec,
    cancelled: &impl Fn() -> bool,
) -> Result<(), Error> {
    let factor = (f64::from(spec.size) / 3.).max(1.);
    let radius = (f64::from(spec.size) / factor).ceil() as i32;
    let sigma = (f64::from(spec.size) / factor / 2.2).max(0.5);
    const UNIT: i32 = 1 << 16;
    let weights: Vec<_> = (-radius..=radius)
        .map(|i| (-f64::from(i * i) / (2. * sigma * sigma)).exp())
        .collect();
    let sum: f64 = weights.iter().sum();
    let mut weights: Vec<i32> = weights
        .into_iter()
        .map(|w| (w / sum * f64::from(UNIT)).round() as i32)
        .collect();
    weights[radius as usize] += UNIT - weights.iter().sum::<i32>();
    let (w, h) = (spec.width as usize, spec.height as usize);
    let r = radius as usize;
    let stride = w * 4;
    let mut next = vec![0u8; pixels.len()];

    // Horizontal pass: split clamped edges from the unclamped interior for SIMD friendliness.
    batches(spec.width, spec.height, cancelled, |left, y, count, _| {
        let row_off = y as usize * stride;
        let src_row = &pixels[row_off..row_off + stride];
        let dst_row = &mut next[row_off..row_off + stride];
        let start = left as usize;
        let end = (left + count) as usize;
        let inner_start = start.max(r.min(w));
        let inner_end = end.min(w.saturating_sub(r));
        let clamp_end = w as i32 - 1;

        let filter_clamped = |x: usize, dst: &mut [u8]| {
            let mut ch = [UNIT / 2; 4];
            for (k, &weight) in weights.iter().enumerate() {
                let sx = (x as i32 + k as i32 - radius).clamp(0, clamp_end) as usize * 4;
                ch[0] += i32::from(src_row[sx]) * weight;
                ch[1] += i32::from(src_row[sx + 1]) * weight;
                ch[2] += i32::from(src_row[sx + 2]) * weight;
                ch[3] += i32::from(src_row[sx + 3]) * weight;
            }
            dst[0] = (ch[0] / UNIT).clamp(0, 255) as u8;
            dst[1] = (ch[1] / UNIT).clamp(0, 255) as u8;
            dst[2] = (ch[2] / UNIT).clamp(0, 255) as u8;
            dst[3] = (ch[3] / UNIT).clamp(0, 255) as u8;
        };

        if inner_start < inner_end {
            for x in start..inner_start {
                filter_clamped(x, &mut dst_row[x * 4..x * 4 + 4]);
            }
            for x in inner_start..inner_end {
                let mut ch = [UNIT / 2; 4];
                let base = (x - r) * 4;
                for (k, &weight) in weights.iter().enumerate() {
                    let off = base + k * 4;
                    ch[0] += i32::from(src_row[off]) * weight;
                    ch[1] += i32::from(src_row[off + 1]) * weight;
                    ch[2] += i32::from(src_row[off + 2]) * weight;
                    ch[3] += i32::from(src_row[off + 3]) * weight;
                }
                let out = &mut dst_row[x * 4..x * 4 + 4];
                out[0] = (ch[0] / UNIT).clamp(0, 255) as u8;
                out[1] = (ch[1] / UNIT).clamp(0, 255) as u8;
                out[2] = (ch[2] / UNIT).clamp(0, 255) as u8;
                out[3] = (ch[3] / UNIT).clamp(0, 255) as u8;
            }
            for x in inner_end..end {
                filter_clamped(x, &mut dst_row[x * 4..x * 4 + 4]);
            }
        } else {
            for x in start..end {
                filter_clamped(x, &mut dst_row[x * 4..x * 4 + 4]);
            }
        }
        Ok(())
    })?;
    std::mem::swap(pixels, &mut next);

    // Vertical pass: precompute clamped row base offsets once per output row.
    let mut row_bases = vec![0usize; weights.len()];
    let clamp_h = h as i32 - 1;
    let mut cached_y = u32::MAX;
    batches(spec.width, spec.height, cancelled, |left, y, count, _| {
        if y != cached_y {
            cached_y = y;
            for (k, slot) in row_bases.iter_mut().enumerate() {
                let sy = (y as i32 + k as i32 - radius).clamp(0, clamp_h) as usize;
                *slot = sy * stride;
            }
        }
        let dst_row = &mut next[y as usize * stride..y as usize * stride + stride];
        for x in left as usize..(left + count) as usize {
            let x4 = x * 4;
            let mut ch = [UNIT / 2; 4];
            for (&base, &weight) in row_bases.iter().zip(&weights) {
                let off = base + x4;
                ch[0] += i32::from(pixels[off]) * weight;
                ch[1] += i32::from(pixels[off + 1]) * weight;
                ch[2] += i32::from(pixels[off + 2]) * weight;
                ch[3] += i32::from(pixels[off + 3]) * weight;
            }
            dst_row[x4] = (ch[0] / UNIT).clamp(0, 255) as u8;
            dst_row[x4 + 1] = (ch[1] / UNIT).clamp(0, 255) as u8;
            dst_row[x4 + 2] = (ch[2] / UNIT).clamp(0, 255) as u8;
            dst_row[x4 + 3] = (ch[3] / UNIT).clamp(0, 255) as u8;
        }
        Ok(())
    })?;
    std::mem::swap(pixels, &mut next);
    Ok(())
}
