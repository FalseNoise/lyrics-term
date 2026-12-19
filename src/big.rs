//! Big text. A terminal can't draw text larger, but Unicode 16 "octant"
//! characters split each cell into a 2x4 grid of pixels, and terminals like
//! foot draw them crisply. So the sung line is rendered with a real font into
//! a bitmap and printed as octants, which also lets it scale and bounce in
//! quarter-row steps. The font (Inter Bold, OFL) is built in.

use std::collections::HashMap;
use std::rc::Rc;

use ab_glyph::{Font, FontRef, PxScale};

use crate::text::cell_width;

pub const HEADROOM: f64 = 0.14; // spare space above capitals, for accents and bounces
const SUPERSAMPLE: f64 = 8.0; // layout is worked out at this scale, like the Python version
const TRACKING: f64 = 0.6; // extra pixels between letters, so they don't run together
const SOLID: f32 = 0.5; // coverage that always makes a pixel
const THIN: f32 = 0.25; // fainter pixels kept when they're the middle of a thin stroke

static FONT_DATA: &[u8] = include_bytes!("../assets/Inter-Bold.ttf");

/// A boolean pixel mask, row-major.
#[derive(Clone, Debug)]
pub struct Mask {
    pub h: usize,
    pub w: usize,
    pub px: Vec<bool>,
}

impl Mask {
    pub fn new(h: usize, w: usize) -> Mask {
        Mask { h, w, px: vec![false; h * w] }
    }
    #[inline]
    pub fn get(&self, y: usize, x: usize) -> bool {
        self.px[y * self.w + x]
    }
    #[inline]
    pub fn set(&mut self, y: usize, x: usize, v: bool) {
        self.px[y * self.w + x] = v;
    }
}

pub struct Bitmap {
    pub mask: Mask,
    /// x of each character's left edge (and the end), in final pixels
    pub edges: Vec<f64>,
}

pub struct BigText {
    font: FontRef<'static>,
    face: rustybuzz::Face<'static>,
    cap_top: f32, // top of "H" above the baseline, font units
    em: f32,      // capitals-to-descenders height, font units
    has: HashMap<char, bool>,
    cache: HashMap<(String, i64, u64), Rc<Bitmap>>,
}

fn ink_bounds(font: &FontRef, s: &str) -> Option<(f32, f32)> {
    // (yMax, yMin) of the glyph outlines, font units (y up)
    let mut top = f32::MIN;
    let mut bot = f32::MAX;
    for c in s.chars() {
        let r = font.outline(font.glyph_id(c))?.bounds;
        // ab_glyph's outline bounds are in font units, y up, but `min.y`
        // holds the top edge and `max.y` the bottom; take them either way
        top = top.max(r.min.y.max(r.max.y));
        bot = bot.min(r.min.y.min(r.max.y));
    }
    Some((top, bot))
}

impl BigText {
    pub fn load() -> Option<BigText> {
        let font = FontRef::try_from_slice(FONT_DATA).ok()?;
        let (cap_top, _) = ink_bounds(&font, "H")?;
        let (_, desc) = ink_bounds(&font, "gjpqy")?;
        let em = cap_top - desc;
        if em <= 0.0 {
            return None;
        }
        let face = rustybuzz::Face::from_slice(FONT_DATA, 0)?;
        Some(BigText { font, face, cap_top, em, has: HashMap::new(), cache: HashMap::new() })
    }

    /// Each character's advance in font units, kerned (GPOS) like the
    /// Python version's Pillow + raqm layout. Ligatures and contextual
    /// alternates are off, since every letter is drawn on its own.
    fn advances(&self, text: &[char]) -> Vec<f32> {
        let mut out = vec![0f32; text.len()];
        if text.is_empty() {
            return out;
        }
        let s: String = text.iter().collect();
        // byte offset -> char index, to map shaping clusters back
        let mut at = HashMap::with_capacity(text.len());
        for (i, (b, _)) in s.char_indices().enumerate() {
            at.insert(b as u32, i);
        }
        let mut buf = rustybuzz::UnicodeBuffer::new();
        buf.push_str(&s);
        buf.set_direction(rustybuzz::Direction::LeftToRight);
        let off = |t: &[u8; 4]| rustybuzz::Feature::new(rustybuzz::ttf_parser::Tag::from_bytes(t), 0, ..);
        let feats = [off(b"liga"), off(b"clig"), off(b"calt"), off(b"dlig"), off(b"rlig")];
        let shaped = rustybuzz::shape(&self.face, &feats, buf);
        for (info, pos) in shaped.glyph_infos().iter().zip(shaped.glyph_positions()) {
            if let Some(&i) = at.get(&info.cluster) {
                out[i] += pos.x_advance as f32;
            }
        }
        out
    }

    fn advance(&self, text: &[char]) -> f32 {
        self.advances(text).iter().sum()
    }

    pub fn supports(&mut self, text: &[char]) -> bool {
        for &ch in text {
            let ok = match self.has.get(&ch) {
                Some(&v) => v,
                None => {
                    let v = ch == ' ' || (cell_width(ch) == 1 && self.font.glyph_id(ch).0 != 0);
                    if self.has.len() > 20000 {
                        self.has.clear();
                    }
                    self.has.insert(ch, v);
                    v
                }
            };
            if !ok {
                return false;
            }
        }
        text.iter().any(|c| !c.is_whitespace())
    }

    pub fn cells_wide(&self, text: &[char], px_h: f64, aspect: f64) -> f64 {
        (self.advance(text) as f64 * px_h / self.em as f64 * aspect + TRACKING * text.len() as f64 + 8.0 * aspect) / 2.0
    }

    /// Like text::wrap, but measured in big-text cells.
    pub fn wrap(&self, text: &[char], max_cells: f64, px_h: f64, aspect: f64) -> Vec<(usize, usize)> {
        let n = text.len();
        let rfind = |from: usize, to: usize| -> Option<usize> { (from..to).rev().find(|&i| text[i] == ' ') };
        let mut rows = Vec::new();
        let mut start = 0;
        while start < n {
            let mut end = n;
            if self.cells_wide(&text[start..end], px_h, aspect) > max_cells {
                let mut cut = rfind(start, end);
                while let Some(c) = cut {
                    if c > start && self.cells_wide(&text[start..c], px_h, aspect) > max_cells {
                        cut = rfind(start, c);
                    } else {
                        break;
                    }
                }
                end = match cut {
                    Some(c) if c > start => c,
                    _ => n,
                };
            }
            rows.push((start, end));
            start = if end < n { end + 1 } else { n };
        }
        if rows.is_empty() {
            rows.push((0, 0));
        }
        rows
    }

    /// Coverage to on/off pixels. A plain cutoff drops thin strokes that land
    /// between two pixels and lets bold ones swell, so solid pixels are kept
    /// plus fainter ones that are the centre line of a stroke.
    fn to_mask(cover: &[f32], h: usize, w: usize) -> Mask {
        let at = |y: isize, x: isize| -> f32 {
            if y < 0 || x < 0 || y >= h as isize || x >= w as isize {
                0.0
            } else {
                cover[y as usize * w + x as usize]
            }
        };
        let mut m = Mask::new(h, w);
        for y in 0..h as isize {
            for x in 0..w as isize {
                let c = at(y, x);
                let (l, r, u, d) = (at(y, x - 1), at(y, x + 1), at(y - 1, x), at(y + 1, x));
                let ridge_x = c >= l && c >= r && (c > l || c > r);
                let ridge_y = c >= u && c >= d && (c > u || c > d);
                let solid = c >= SOLID;
                // a faint pixel touching a solid one is the soft edge of a
                // thick stroke, not a thin stroke; keeping those left nubs
                let near_solid = l >= SOLID || r >= SOLID || u >= SOLID || d >= SOLID;
                m.set(y as usize, x as usize, solid || (c >= THIN && (ridge_x || ridge_y) && !near_solid));
            }
        }
        m
    }

    /// (pixel mask, char edges) for text whose capitals-to-descenders height
    /// is px_h pixels; pixels are `aspect` times taller than wide.
    pub fn bitmap(&mut self, text: &[char], px_h: i64, aspect: f64) -> Rc<Bitmap> {
        let s: String = text.iter().collect();
        let key = (s, px_h, aspect.to_bits());
        if let Some(hit) = self.cache.get(&key) {
            return hit.clone();
        }
        let ss = SUPERSAMPLE;
        let ssi = ss as usize;
        let ph = px_h as f64;
        // drawn SUPERSAMPLE times larger with the capitals' top on a pixel
        // edge, then averaged down with Pillow's BOX filter, as the Python
        // version does it
        let unit_ss = ph * ss / self.em as f64; // font units -> supersampled px
        let pad = (ph * HEADROOM).round_ties_even();
        let step = TRACKING * ss / aspect;
        let adv = self.advances(text);
        let mut starts = Vec::with_capacity(text.len() + 1);
        let mut pen = 0.0f64;
        for (k, a) in adv.iter().enumerate() {
            starts.push(4.0 * ss + pen + step * k as f64);
            pen += *a as f64 * unit_ss;
        }
        starts.push(4.0 * ss + pen + step * text.len() as f64);
        let w_ss = (starts[text.len()].floor() + 4.0 * ss) as usize;
        let h = (ph + pad + 1.0) as usize;
        let h_ss = h * ssi;
        let w = ((w_ss as f64 / ss * aspect).round_ties_even() as usize).max(2);
        let hu = self.font.height_unscaled() as f64;
        let scale = PxScale::from((unit_ss * hu) as f32);
        let baseline = pad * ss + self.cap_top as f64 * unit_ss;
        let mut big = vec![0u8; h_ss * w_ss];
        for (k, &c) in text.iter().enumerate() {
            if c == ' ' {
                continue;
            }
            let g = ab_glyph::Glyph {
                id: self.font.glyph_id(c),
                scale,
                position: ab_glyph::point(starts[k] as f32, baseline as f32),
            };
            if let Some(og) = self.font.outline_glyph(g) {
                let b = og.px_bounds();
                og.draw(|x, y, a| {
                    let (px, py) = (b.min.x as i64 + x as i64, b.min.y as i64 + y as i64);
                    if px >= 0 && py >= 0 && (px as usize) < w_ss && (py as usize) < h_ss {
                        let v = &mut big[py as usize * w_ss + px as usize];
                        let a = (a.clamp(0.0, 1.0) * 255.0).round() as u32;
                        // ink over what's there, like pasting with a mask
                        *v = ((*v as u32 * (255 - a) + 255 * a + 127) / 255).min(255) as u8;
                    }
                });
            }
        }
        let small = box_resize(&big, w_ss, h_ss, w, h);
        let cover: Vec<f32> = small.iter().map(|&v| v as f32 / 255.0).collect();
        let mask = Self::to_mask(&cover, h, w);
        let edges = starts.iter().map(|x| x / ss * aspect).collect();
        if self.cache.len() > 48 {
            self.cache.clear();
        }
        let bm = Rc::new(Bitmap { mask, edges });
        self.cache.insert(key, bm.clone());
        bm
    }
}

/// Packs a pixel mask into a grid of octant pattern numbers (rows, cols, data).
pub fn patterns(mask: &Mask) -> (usize, usize, Vec<u8>) {
    let rows = mask.h.div_ceil(4);
    let cols = mask.w.div_ceil(2);
    let mut out = vec![0u8; rows * cols];
    for y in 0..mask.h {
        for x in 0..mask.w {
            if mask.get(y, x) {
                out[(y / 4) * cols + x / 2] |= 1 << ((y % 4) * 2 + (x % 2));
            }
        }
    }
    (rows, cols, out)
}

/// Pillow's BOX resize of an 8-bit image: each output pixel is the plain
/// average of the input pixels whose centres fall in its box; the horizontal
/// pass runs first and is rounded to 8 bits before the vertical one.
fn box_resize(src: &[u8], w: usize, h: usize, nw: usize, nh: usize) -> Vec<u8> {
    fn coeffs(in_size: usize, out_size: usize) -> Vec<(usize, Vec<f64>)> {
        let scale = in_size as f64 / out_size as f64;
        let fscale = scale.max(1.0);
        let support = 0.5 * fscale;
        (0..out_size)
            .map(|xx| {
                let center = (xx as f64 + 0.5) * scale;
                let xmin = ((center - support + 0.5) as i64).max(0) as usize;
                let xmax = ((center + support + 0.5) as i64).clamp(0, in_size as i64) as usize;
                let mut k: Vec<f64> = (xmin..xmax)
                    .map(|x| {
                        let t = (x as f64 - center + 0.5) / fscale;
                        if t > -0.5 && t <= 0.5 { 1.0 } else { 0.0 }
                    })
                    .collect();
                let ww: f64 = k.iter().sum();
                if ww > 0.0 {
                    k.iter_mut().for_each(|v| *v /= ww);
                }
                (xmin, k)
            })
            .collect()
    }
    let clip8 = |v: f64| v.round().clamp(0.0, 255.0) as u8;
    let hc = coeffs(w, nw);
    let mut tmp = vec![0u8; h * nw];
    for y in 0..h {
        let row = &src[y * w..(y + 1) * w];
        for (x, (x0, k)) in hc.iter().enumerate() {
            tmp[y * nw + x] = clip8(k.iter().enumerate().map(|(j, c)| row[x0 + j] as f64 * c).sum());
        }
    }
    let vc = coeffs(h, nh);
    let mut out = vec![0u8; nh * nw];
    for (y, (y0, k)) in vc.iter().enumerate() {
        for x in 0..nw {
            out[y * nw + x] = clip8(k.iter().enumerate().map(|(j, c)| tmp[(y0 + j) * nw + x] as f64 * c).sum());
        }
    }
    out
}
