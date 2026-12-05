//! The tray icon's pictures, drawn in code: a wedge of cheese, and a block of
//! butter while a backup runs. No image files to install, and they come out sharp
//! at every size the panel asks for.
//!
//! A tiny rasterizer: shapes in unit coordinates (0..1, y down), painted in order,
//! 4×4 samples per pixel for smooth edges. Output is ARGB32 in network byte order,
//! which is what StatusNotifierItem pixmaps use.

use crate::traymodel::Health;

type Rgba = [f32; 4];

const fn rgb(hex: u32) -> Rgba {
    [
        ((hex >> 16) & 0xff) as f32 / 255.0,
        ((hex >> 8) & 0xff) as f32 / 255.0,
        (hex & 0xff) as f32 / 255.0,
        1.0,
    ]
}

#[derive(Clone)]
enum Geom {
    Poly(Vec<(f32, f32)>),
    Ellipse { cx: f32, cy: f32, rx: f32, ry: f32 },
}

#[derive(Clone)]
struct Shape {
    geom: Geom,
    fill: Rgba,
    /// Outline colour and width (unit coordinates), drawn inside the edge.
    stroke: Option<(Rgba, f32)>,
}

fn poly(points: &[(f32, f32)], fill: Rgba, stroke: Option<(Rgba, f32)>) -> Shape {
    Shape {
        geom: Geom::Poly(points.to_vec()),
        fill,
        stroke,
    }
}

fn ellipse(cx: f32, cy: f32, rx: f32, ry: f32, fill: Rgba, stroke: Option<(Rgba, f32)>) -> Shape {
    Shape {
        geom: Geom::Ellipse { cx, cy, rx, ry },
        fill,
        stroke,
    }
}

fn rect(x0: f32, y0: f32, x1: f32, y1: f32, fill: Rgba) -> Shape {
    poly(&[(x0, y0), (x1, y0), (x1, y1), (x0, y1)], fill, None)
}

/// A straight bar from `a` to `b`, `w` wide.
fn bar(a: (f32, f32), b: (f32, f32), w: f32, fill: Rgba, stroke: Option<(Rgba, f32)>) -> Shape {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let len = (dx * dx + dy * dy).sqrt();
    let (nx, ny) = (-dy / len * w / 2.0, dx / len * w / 2.0);
    poly(
        &[
            (a.0 + nx, a.1 + ny),
            (b.0 + nx, b.1 + ny),
            (b.0 - nx, b.1 - ny),
            (a.0 - nx, a.1 - ny),
        ],
        fill,
        stroke,
    )
}

fn dist_to_segment(p: (f32, f32), a: (f32, f32), b: (f32, f32)) -> f32 {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let len2 = dx * dx + dy * dy;
    let t = if len2 == 0.0 {
        0.0
    } else {
        (((p.0 - a.0) * dx + (p.1 - a.1) * dy) / len2).clamp(0.0, 1.0)
    };
    let (qx, qy) = (a.0 + t * dx - p.0, a.1 + t * dy - p.1);
    (qx * qx + qy * qy).sqrt()
}

impl Shape {
    /// The colour at `p`, if the shape covers it.
    fn sample(&self, p: (f32, f32)) -> Option<Rgba> {
        let edge = match &self.geom {
            Geom::Poly(pts) => {
                let mut inside = false;
                let mut j = pts.len() - 1;
                for i in 0..pts.len() {
                    let (a, b) = (pts[i], pts[j]);
                    if (a.1 > p.1) != (b.1 > p.1)
                        && p.0 < (b.0 - a.0) * (p.1 - a.1) / (b.1 - a.1) + a.0
                    {
                        inside = !inside;
                    }
                    j = i;
                }
                if !inside {
                    return None;
                }
                (0..pts.len())
                    .map(|i| dist_to_segment(p, pts[i], pts[(i + 1) % pts.len()]))
                    .fold(f32::MAX, f32::min)
            }
            Geom::Ellipse { cx, cy, rx, ry } => {
                let (nx, ny) = ((p.0 - cx) / rx, (p.1 - cy) / ry);
                let d = (nx * nx + ny * ny).sqrt();
                if d > 1.0 {
                    return None;
                }
                (1.0 - d) * rx.min(*ry)
            }
        };
        Some(match self.stroke {
            Some((c, w)) if edge < w => c,
            _ => self.fill,
        })
    }
}

/// Paint `shapes` (first = bottom) into a `size`×`size` ARGB32 (big-endian) image.
fn render(shapes: &[Shape], size: u32) -> Vec<u8> {
    const SS: u32 = 4;
    let mut out = Vec::with_capacity((size * size * 4) as usize);
    for py in 0..size {
        for px in 0..size {
            let mut acc = [0f32; 4]; // premultiplied
            for sy in 0..SS {
                for sx in 0..SS {
                    let p = (
                        (px as f32 + (sx as f32 + 0.5) / SS as f32) / size as f32,
                        (py as f32 + (sy as f32 + 0.5) / SS as f32) / size as f32,
                    );
                    if let Some(c) = shapes.iter().rev().find_map(|s| s.sample(p)) {
                        acc[0] += c[0] * c[3];
                        acc[1] += c[1] * c[3];
                        acc[2] += c[2] * c[3];
                        acc[3] += c[3];
                    }
                }
            }
            let n = (SS * SS) as f32;
            let a = acc[3] / n;
            let un = |v: f32| {
                if a > 0.0 {
                    ((v / n / a) * 255.0).round().clamp(0.0, 255.0) as u8
                } else {
                    0
                }
            };
            out.extend_from_slice(&[
                (a * 255.0).round() as u8,
                un(acc[0]),
                un(acc[1]),
                un(acc[2]),
            ]);
        }
    }
    out
}

// --- the pictures ----------------------------------------------------------

const CHEESE_TOP: Rgba = rgb(0xFFE27A);
const CHEESE_FRONT: Rgba = rgb(0xF6BE2C);
const CHEESE_HOLE: Rgba = rgb(0xD9961A);
const CHEESE_LINE: Rgba = rgb(0x9A6408);

fn grey(c: Rgba) -> Rgba {
    let l = 0.3 * c[0] + 0.59 * c[1] + 0.11 * c[2];
    let l = 0.35 + l * 0.45;
    [l, l, l, c[3]]
}

fn cheese(greyed: bool) -> Vec<Shape> {
    let g = |c: Rgba| if greyed { grey(c) } else { c };
    let line = Some((g(CHEESE_LINE), 0.035));
    vec![
        // top face: the slope from the thin tip (left) to the thick back (right)
        poly(
            &[(0.05, 0.62), (0.66, 0.14), (0.95, 0.30)],
            g(CHEESE_TOP),
            line,
        ),
        // front face
        poly(
            &[(0.05, 0.62), (0.95, 0.30), (0.95, 0.84), (0.05, 0.84)],
            g(CHEESE_FRONT),
            line,
        ),
        // holes
        ellipse(0.66, 0.56, 0.095, 0.085, g(CHEESE_HOLE), None),
        ellipse(0.38, 0.70, 0.07, 0.065, g(CHEESE_HOLE), None),
        ellipse(0.84, 0.72, 0.05, 0.05, g(CHEESE_HOLE), None),
        ellipse(0.20, 0.77, 0.035, 0.035, g(CHEESE_HOLE), None),
        ellipse(0.62, 0.27, 0.06, 0.03, g(CHEESE_HOLE), None),
    ]
}

const BUTTER_TOP: Rgba = rgb(0xFFF6C4);
const BUTTER_FRONT: Rgba = rgb(0xFCE58A);
const BUTTER_SIDE: Rgba = rgb(0xEFCB5A);
const BUTTER_LINE: Rgba = rgb(0xA8862A);
const KNIFE_BLADE: Rgba = rgb(0xD5DCE4);
const KNIFE_LINE: Rgba = rgb(0x6F7E91);
const KNIFE_HANDLE: Rgba = rgb(0x9C6232);
const KNIFE_HANDLE_LINE: Rgba = rgb(0x5E3818);
const PLATE: Rgba = rgb(0xDCE4EE);
const PLATE_LINE: Rgba = rgb(0x6F7E91);
const BAR_BACK: Rgba = rgb(0x3B4452);
const BAR_FILL: Rgba = rgb(0x3DAEE9);

/// A block of butter on a plate, with a progress bar when the size is known.
fn butter(progress: Option<f32>) -> Vec<Shape> {
    let line = Some((BUTTER_LINE, 0.03));
    let mut s = vec![
        ellipse(0.5, 0.74, 0.47, 0.13, PLATE, Some((PLATE_LINE, 0.03))),
        // right side face
        poly(
            &[(0.80, 0.42), (0.92, 0.30), (0.92, 0.58), (0.80, 0.70)],
            BUTTER_SIDE,
            line,
        ),
        // top face
        poly(
            &[(0.12, 0.42), (0.80, 0.42), (0.92, 0.30), (0.26, 0.30)],
            BUTTER_TOP,
            line,
        ),
        // front face
        poly(
            &[(0.12, 0.42), (0.80, 0.42), (0.80, 0.70), (0.12, 0.70)],
            BUTTER_FRONT,
            line,
        ),
        // a butter knife stuck in the top
        bar(
            (0.46, 0.38),
            (0.62, 0.15),
            0.085,
            KNIFE_BLADE,
            Some((KNIFE_LINE, 0.022)),
        ),
        bar(
            (0.61, 0.17),
            (0.76, 0.02),
            0.11,
            KNIFE_HANDLE,
            Some((KNIFE_HANDLE_LINE, 0.022)),
        ),
    ];
    if let Some(p) = progress {
        let p = p.clamp(0.0, 1.0);
        s.push(rect(0.06, 0.89, 0.94, 0.99, BAR_BACK));
        if p > 0.0 {
            s.push(rect(0.08, 0.905, 0.08 + 0.84 * p, 0.975, BAR_FILL));
        }
    }
    s
}

/// A round badge with a "!" in the lower right corner.
fn badge(colour: Rgba) -> Vec<Shape> {
    let white = rgb(0xFFFFFF);
    vec![
        ellipse(0.76, 0.76, 0.23, 0.23, colour, Some((white, 0.035))),
        rect(0.735, 0.61, 0.785, 0.80, white),
        ellipse(0.76, 0.865, 0.032, 0.032, white, None),
    ]
}

/// The picture for a state; `progress` (0..1) only shows while running.
pub fn icon(health: Health, progress: Option<f32>, size: u32) -> Vec<u8> {
    let shapes = match health {
        Health::Running => butter(progress),
        Health::Ok => cheese(false),
        Health::Unknown => cheese(true),
        Health::Warning => [cheese(false), badge(rgb(0xF67400))].concat(),
        Health::Error => [cheese(false), badge(rgb(0xDA4453))].concat(),
    };
    render(&shapes, size)
}

/// Sizes handed to the panel; it picks the closest.
pub const SIZES: [u32; 5] = [16, 22, 32, 48, 64];

/// An image as a PNG file (uncompressed), for `rbtrfs-tray --export-icons`.
pub fn png(argb: &[u8], size: u32) -> Vec<u8> {
    fn crc32(data: &[u8]) -> u32 {
        let mut c = 0xffff_ffffu32;
        for &b in data {
            c ^= b as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 {
                    0xedb8_8320 ^ (c >> 1)
                } else {
                    c >> 1
                };
            }
        }
        !c
    }
    fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        let start = out.len();
        out.extend_from_slice(kind);
        out.extend_from_slice(data);
        let crc = crc32(&out[start..]);
        out.extend_from_slice(&crc.to_be_bytes());
    }
    // raw scanlines: filter byte 0, then RGBA
    let mut raw = Vec::with_capacity(argb.len() + size as usize);
    for row in argb.chunks(size as usize * 4) {
        raw.push(0);
        for px in row.chunks(4) {
            raw.extend_from_slice(&[px[1], px[2], px[3], px[0]]);
        }
    }
    // zlib with stored (uncompressed) blocks
    let mut z = vec![0x78, 0x01];
    let mut blocks = raw.chunks(65_535).peekable();
    while let Some(b) = blocks.next() {
        z.push(u8::from(blocks.peek().is_none()));
        z.extend_from_slice(&(b.len() as u16).to_le_bytes());
        z.extend_from_slice(&(!(b.len() as u16)).to_le_bytes());
        z.extend_from_slice(b);
    }
    let (mut a, mut b) = (1u32, 0u32);
    for &x in &raw {
        a = (a + x as u32) % 65_521;
        b = (b + a) % 65_521;
    }
    z.extend_from_slice(&((b << 16) | a).to_be_bytes());

    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&size.to_be_bytes());
    ihdr.extend_from_slice(&size.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]); // 8-bit RGBA
    chunk(&mut out, b"IHDR", &ihdr);
    chunk(&mut out, b"IDAT", &z);
    chunk(&mut out, b"IEND", &[]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn alpha_at(img: &[u8], size: u32, x: u32, y: u32) -> u8 {
        img[((y * size + x) * 4) as usize]
    }

    #[test]
    fn every_state_draws_something_with_transparent_corners() {
        for h in [
            Health::Unknown,
            Health::Ok,
            Health::Running,
            Health::Warning,
            Health::Error,
        ] {
            let img = icon(h, Some(0.5), 32);
            assert_eq!(img.len(), 32 * 32 * 4);
            assert_eq!(alpha_at(&img, 32, 0, 0), 0, "{h:?} top-left is transparent");
            let opaque = img.chunks(4).filter(|p| p[0] == 255).count();
            assert!(opaque > 200, "{h:?} draws a picture ({opaque} px)");
        }
    }

    #[test]
    fn running_looks_different_and_progress_fills_the_bar() {
        assert_ne!(icon(Health::Running, None, 32), icon(Health::Ok, None, 32));
        assert_ne!(
            icon(Health::Running, Some(0.1), 32),
            icon(Health::Running, Some(0.9), 32)
        );
    }

    #[test]
    fn png_has_the_right_header() {
        let p = png(&icon(Health::Ok, None, 16), 16);
        assert_eq!(&p[..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(&p[12..16], b"IHDR");
        assert_eq!(&p[p.len() - 8..p.len() - 4], b"IEND");
    }
}
