//! Compose selected floating pins at their displayed positions.
use crate::{Result, i18n::t, image_ops};
use image::{RgbaImage, imageops};

/// Compose selected pins at their displayed positions, preserving z-order,
/// alpha and opacity. Scale is the greatest source density in the selection.
pub fn pins(
    layers: &[(RgbaImage, crate::annotation::Bounds, f64)],
) -> Result<(RgbaImage, crate::annotation::Bounds)> {
    use crate::annotation::Bounds;
    if layers.is_empty() || layers.len() > crate::pins::ACTIVE_LIMIT {
        return Err(t("Invalid monitor layout").into());
    }
    let (mut x, mut y, mut right, mut bottom, mut scale) = (
        f64::INFINITY,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NEG_INFINITY,
        0f64,
    );
    for (image, r, opacity) in layers {
        if ![r.x, r.y, r.width, r.height, *opacity]
            .iter()
            .all(|n| n.is_finite())
            || r.width <= 0.
            || r.height <= 0.
            || image.width() == 0
            || image.height() == 0
        {
            return Err(t("Invalid monitor layout").into());
        }
        x = x.min(r.x);
        y = y.min(r.y);
        right = right.max(r.x + r.width);
        bottom = bottom.max(r.y + r.height);
        scale = scale
            .max(image.width() as f64 / r.width)
            .max(image.height() as f64 / r.height);
    }
    let bounds = Bounds {
        x,
        y,
        width: right - x,
        height: bottom - y,
    };
    let width = (bounds.width * scale).ceil();
    let height = (bounds.height * scale).ceil();
    if !width.is_finite()
        || !height.is_finite()
        || width < 1.
        || height < 1.
        || width * height > image_ops::MAX_PIXELS as f64
    {
        return Err(t("The image exceeds 48 megapixels or has invalid dimensions").into());
    }
    let mut output = RgbaImage::new(width as u32, height as u32);
    for (image, r, opacity) in layers {
        let x = ((r.x - bounds.x) * scale).round() as i64;
        let y = ((r.y - bounds.y) * scale).round() as i64;
        let width = (r.width * scale).round().max(1.) as u32;
        let height = (r.height * scale).round().max(1.) as u32;
        if image.dimensions() == (width, height) && *opacity >= 1. {
            imageops::overlay(&mut output, image, x, y);
        } else {
            let mut tile = if image.dimensions() == (width, height) {
                image.clone()
            } else {
                imageops::resize(image, width, height, imageops::FilterType::Triangle)
            };
            if *opacity < 1. {
                let factor = opacity.clamp(0., 1.);
                for p in tile.pixels_mut() {
                    p[3] = (p[3] as f64 * factor).round() as u8;
                }
            }
            imageops::overlay(&mut output, &tile, x, y);
        }
    }
    Ok((output, bounds))
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgba;

    #[test]
    fn selected_pins_keep_positions_alpha_opacity_and_density() {
        use crate::annotation::Bounds;
        let r = Bounds {
            x: -5.,
            y: 10.,
            width: 2.,
            height: 2.,
        };
        let a = RgbaImage::from_pixel(4, 4, Rgba([255, 0, 0, 255]));
        let b = RgbaImage::from_pixel(2, 2, Rgba([0, 0, 255, 255]));
        let (out, bounds) = pins(&[(a, r, 1.), (b, Bounds { x: -3., ..r }, 0.5)]).unwrap();
        assert_eq!(out.dimensions(), (8, 4));
        assert_eq!(bounds.width, 4.);
        assert_eq!(out.get_pixel(0, 0).0, [255, 0, 0, 255]);
        assert_eq!(out.get_pixel(7, 0).0, [0, 0, 255, 128]);
        let huge = Bounds { width: 1e9, ..r };
        assert!(
            pins(&[
                (RgbaImage::new(1, 1), huge, 1.),
                (RgbaImage::new(2, 2), r, 1.)
            ])
            .is_err()
        );
    }
}
