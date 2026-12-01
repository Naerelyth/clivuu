//! Reversible display conversion shared by pins, preview, export and storage.
use gtk::{graphene, prelude::*};
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Filter {
    pub grayscale: bool,
    pub invert: bool,
}
impl Filter {
    pub fn push(self, s: &gtk::Snapshot) -> bool {
        if !self.grayscale && !self.invert {
            return false;
        }
        let sign = if self.invert { -1. } else { 1. };
        let (r, g, b) = (0.2126, 0.7152, 0.0722);
        let mut m = if self.grayscale {
            [r, r, r, 0., g, g, g, 0., b, b, b, 0., 0., 0., 0., 1.]
        } else {
            [
                1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1.,
            ]
        };
        for v in &mut m[..12] {
            *v *= sign;
        }
        let offset = if self.invert { 1. } else { 0. };
        s.push_color_matrix(
            &graphene::Matrix::from_float(m),
            &graphene::Vec4::new(offset, offset, offset, 0.),
        );
        true
    }
    /// CPU equivalent of `push()` for direct export/composition without spawning an `EditorView`.
    pub fn apply_rgba(
        self,
        image: &clivuu_core::image::RgbaImage,
    ) -> clivuu_core::image::RgbaImage {
        let mut out = image.clone();
        if !self.grayscale && !self.invert {
            return out;
        }
        for px in out.as_mut().as_chunks_mut::<4>().0 {
            let (mut r, mut g, mut b) = (f32::from(px[0]), f32::from(px[1]), f32::from(px[2]));
            if self.grayscale {
                let y = (0.2126 * r + 0.7152 * g + 0.0722 * b).clamp(0., 255.);
                r = y;
                g = y;
                b = y;
            }
            if self.invert {
                r = 255. - r;
                g = 255. - g;
                b = 255. - b;
            }
            px[0] = r.round().clamp(0., 255.) as u8;
            px[1] = g.round().clamp(0., 255.) as u8;
            px[2] = b.round().clamp(0., 255.) as u8;
        }
        out
    }
}
