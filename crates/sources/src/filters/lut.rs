//! The Apply LUT filter: a color lookup table from a `.cube` or `.png` file.
//!
//! A 3D table of `n` x `n` x `n` colors is uploaded as one picture `n * n` pixels wide and
//! `6 * n` high: the slice for blue index `b` starts at x = `b * n`, red runs along x within the
//! slice and green along y. Each value `v` is stored as three parts, each in 16 bits: `v`
//! clipped to 0 to 1, how far `v` is above 1, and how far it is below 0, the last two as their
//! place between 0 and their channel's largest such distance. A value from 0 to 1 then keeps
//! all 16 bits however far other values reach. Part `k` takes rows `2 * k * n` on, its high
//! bytes in the first `n` rows and its low bytes in the same place in the next `n`. The shader
//! blends the four nearest colors in each of the two nearest slices in every band, so it never
//! reads across a slice's edge, and joins the parts into one value.

use std::io::Read;
use std::path::Path;
use std::sync::Arc;

use studiocraft_media::message;
use studiocraft_media::message::Message;
use studiocraft_model::{Field, FieldKind, PathMode, Settings, SettingsSchema};
use studiocraft_plugin::{EffectImage, Filter, FilterInstance, FilterTarget, MAX_EFFECT_SIDE, Plugin, PluginError, VIDEO_EFFECT_PARAMS, VideoEffect};

use super::{FileLoader, Params, ReadFile, checked, checked_text, float_field};
use crate::image::{io_reason, load_within, open_file};

/// The largest 3D table, in colors along each side: its picture is `n * n` pixels wide, which
/// must fit in [`MAX_EFFECT_SIDE`].
pub const LUT_MAX_SIZE: u32 = 90;
/// The number of colors along each side of the 3D table a 1D table becomes, at most.
pub const LUT_1D_LATTICE: u32 = 64;
/// The largest 1D table, in entries.
pub const LUT_MAX_1D_SIZE: u32 = 65536;
/// The largest `.cube` file read, in bytes.
pub const LUT_MAX_FILE: u64 = 64 * 1024 * 1024;

const _: () = assert!(LUT_MAX_SIZE * LUT_MAX_SIZE <= MAX_EFFECT_SIDE, "the largest table's picture must fit in a filter image");

/// The file extensions the file dialog offers.
const LUT_EXTENSIONS: [&str; 2] = ["cube", "png"];

/// A 3D color table: `size`³ colors with red changing fastest, then green, then blue, and the
/// input range each channel's index covers.
#[derive(Clone, Debug, PartialEq)]
pub struct Lut {
    pub size: u32,
    pub colors: Vec<[f32; 3]>,
    pub domain_min: [f32; 3],
    pub domain_max: [f32; 3],
}

impl Lut {
    /// The color at red, green and blue indices `r`, `g`, `b`.
    fn at(&self, r: u32, g: u32, b: u32) -> [f32; 3] {
        let n = self.size as usize;
        let i = (b as usize * n + g as usize) * n + r as usize;
        self.colors.get(i).copied().unwrap_or([0.0; 3])
    }

    /// How far each channel's values reach above 1 and below 0, at the most: the widths the
    /// picture stores those two parts of a value in. A channel whose values stay within 0 to 1
    /// has widths of 0.
    pub fn outside_widths(&self) -> ([f32; 3], [f32; 3]) {
        let (mut above, mut below) = ([0.0f32; 3], [0.0f32; 3]);
        for color in &self.colors {
            for c in 0..3 {
                (above[c], below[c]) = (above[c].max(color[c] - 1.0), below[c].max(-color[c]));
            }
        }
        (above, below)
    }

    /// The table as the picture the shader reads (see the module comment), each part of a value
    /// rounded to 16 bits; `None` when the size is outside 2 to [`LUT_MAX_SIZE`] or the table
    /// does not hold `size`³ colors.
    pub fn picture(&self) -> Option<EffectImage> {
        let n = self.size;
        if !(2..=LUT_MAX_SIZE).contains(&n) || self.colors.len() != (n * n * n) as usize {
            return None;
        }
        let (above, below) = self.outside_widths();
        // A part of 0 is stored as 0, which the shader reads back as exactly 0.
        let word = |part: f32, width: f32| if width > 0.0 { ((part / width).clamp(0.0, 1.0) * 65535.0).round() as u16 } else { 0 };
        let parts = |c: usize, v: f32| [word(v.clamp(0.0, 1.0), 1.0), word(v - 1.0, above[c]), word(-v, below[c])];
        let band = (n * n * n * 4) as usize;
        let mut bands: [Vec<u8>; 6] = std::array::from_fn(|_| Vec::with_capacity(band));
        for g in 0..n {
            for b in 0..n {
                for r in 0..n {
                    let [vr, vg, vb] = self.at(r, g, b);
                    let [pr, pg, pb] = [parts(0, vr), parts(1, vg), parts(2, vb)];
                    for k in 0..3 {
                        let [cr, cg, cb] = [pr[k], pg[k], pb[k]];
                        bands[2 * k].extend_from_slice(&[(cr >> 8) as u8, (cg >> 8) as u8, (cb >> 8) as u8, 255]);
                        bands[2 * k + 1].extend_from_slice(&[cr as u8, cg as u8, cb as u8, 255]);
                    }
                }
            }
        }
        EffectImage::new(n * n, 6 * n, bands.concat())
    }
}

fn bad(line: usize, what: Message) -> Message {
    message!("line {line}: {error}", line = line).with("error", what)
}

/// Three finite numbers.
fn triple(words: &[&str], line: usize) -> Result<[f32; 3], Message> {
    let [a, b, c] = words else { return Err(bad(line, message!("expected three numbers"))) };
    let num = |w: &str| w.parse::<f32>().ok().filter(|v| v.is_finite()).ok_or_else(|| bad(line, message!("`{value}` is not a number", value = w)));
    Ok([num(a)?, num(b)?, num(c)?])
}

fn size_of(words: &[&str], line: usize, max: u32) -> Result<u32, Message> {
    let [w] = words else { return Err(bad(line, message!("expected one size"))) };
    let n = w.parse::<u32>().map_err(|_| bad(line, message!("`{value}` is not a whole number", value = w)))?;
    if !(2..=max).contains(&n) {
        return Err(bad(line, message!("a size of {size} is not supported; it must be from 2 to {max}", size = n, max = max)));
    }
    Ok(n)
}

/// Read a `.cube` table: `LUT_3D_SIZE` or `LUT_1D_SIZE`, optional `DOMAIN_MIN` and
/// `DOMAIN_MAX` (or `LUT_3D_INPUT_RANGE` and `LUT_1D_INPUT_RANGE`), then one red, green, blue
/// line per entry. Lines starting with `#` and other keywords, `TITLE` among them, are skipped.
/// A keyword that sets the size or the input range may appear only once. A 1D table becomes a
/// 3D table of up to [`LUT_1D_LATTICE`] colors a side.
pub fn parse_cube(text: &str) -> Result<Lut, Message> {
    const CHANNELS: [&str; 3] = ["red", "green", "blue"];
    let (mut size3, mut size1) = (None, None);
    let (mut lo, mut hi) = ([0.0f32; 3], [1.0f32; 3]);
    // The lines that set the input range's minimum and maximum.
    let (mut lo_line, mut hi_line) = (None::<usize>, None::<usize>);
    let mut rows: Vec<[f32; 3]> = Vec::new();
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    for (i, raw) in text.lines().enumerate() {
        let line = i + 1;
        // No line the table needs has more than four words, so a fifth only marks the line as
        // too long, and a line of any length costs no allocation.
        let mut buf = [""; 5];
        let mut count = 0;
        for (slot, w) in buf.iter_mut().zip(raw.split_whitespace()) {
            *slot = w;
            count += 1;
        }
        let words = buf.get(..count).unwrap_or(&[]);
        let Some((&head, rest)) = words.split_first() else { continue };
        if head.starts_with('#') {
            continue;
        }
        // A spelling that reads as a number which is not finite, such as `nan` or `inf`, is a
        // color line, and `triple` refuses it.
        let numeric = head.starts_with(|c: char| c.is_ascii_digit() || c == '-' || c == '+' || c == '.') || head.parse::<f32>().is_ok();
        if numeric {
            let want = match (size3, size1) {
                (Some(n), None) => u64::from(n).pow(3),
                (None, Some(n)) => u64::from(n),
                _ => return Err(bad(line, message!("a color comes before LUT_3D_SIZE or LUT_1D_SIZE"))),
            };
            if rows.len() as u64 >= want {
                return Err(bad(line, message!("the table has more than its {count} entries", count = want)));
            }
            rows.push(triple(words, line)?);
            continue;
        }
        if !rows.is_empty() {
            return Err(bad(line, message!("`{keyword}` comes after the table's colors", keyword = head)));
        }
        let once = |given: bool| if given { Err(bad(line, message!("`{keyword}` appears more than once", keyword = head))) } else { Ok(()) };
        let range_again = |prev: Option<usize>| match prev {
            Some(p) => Err(bad(line, message!("`{keyword}` gives the input range again after line {line}", keyword = head, line = p))),
            None => Ok(()),
        };
        match head {
            "LUT_3D_SIZE" => {
                once(size3.is_some())?;
                size3 = Some(size_of(rest, line, LUT_MAX_SIZE)?);
            }
            "LUT_1D_SIZE" => {
                once(size1.is_some())?;
                size1 = Some(size_of(rest, line, LUT_MAX_1D_SIZE)?);
            }
            "DOMAIN_MIN" => {
                range_again(lo_line)?;
                (lo, lo_line) = (triple(rest, line)?, Some(line));
            }
            "DOMAIN_MAX" => {
                range_again(hi_line)?;
                (hi, hi_line) = (triple(rest, line)?, Some(line));
            }
            "LUT_3D_INPUT_RANGE" | "LUT_1D_INPUT_RANGE" => {
                range_again(lo_line.or(hi_line))?;
                let [a, b] = rest else { return Err(bad(line, message!("expected two numbers"))) };
                let [a, b, _] = triple(&[*a, *b, "0"], line)?;
                (lo, hi, lo_line, hi_line) = ([a; 3], [b; 3], Some(line), Some(line));
            }
            _ => {}
        }
        if size3.is_some() && size1.is_some() {
            return Err(bad(line, message!("the file holds both a 1D and a 3D table; only one is supported")));
        }
    }
    // A fault in the input range is reported at the later of the lines that set it; the
    // default range of 0 to 1 has none.
    let at_line = |what: Message| match lo_line.max(hi_line) {
        Some(l) => bad(l, what),
        None => what,
    };
    if let Some(c) = (0..3).find(|&c| hi[c] <= lo[c]) {
        let what = message!("the input range's {channel} maximum ({max}) must be above its minimum ({min})", max = hi[c], min = lo[c]);
        return Err(at_line(what.with("channel", Message::plain(CHANNELS[c]))));
    }
    // The shader scales each channel by 1 over the range's width, which must be a number.
    if let Some(c) = (0..3).find(|&c| {
        let width = hi[c] - lo[c];
        !width.is_finite() || !(1.0 / width).is_finite()
    }) {
        let what = message!("the {channel} input range from {min} to {max} is too narrow or too wide", min = lo[c], max = hi[c]);
        return Err(at_line(what.with("channel", Message::plain(CHANNELS[c]))));
    }
    let (want, n) = match (size3, size1) {
        (Some(n), None) => (u64::from(n).pow(3), n),
        (None, Some(n)) => (u64::from(n), n),
        _ => return Err(message!("the file has no LUT_3D_SIZE or LUT_1D_SIZE line")),
    };
    if rows.len() as u64 != want {
        return Err(message!("the table has {found} of its {count} entries", found = rows.len(), count = want));
    }
    Ok(if size3.is_some() { Lut { size: n, colors: rows, domain_min: lo, domain_max: hi } } else { lattice_from_1d(&rows, lo, hi) })
}

/// The 3D table that applies the 1D table `rows` to each channel on its own.
fn lattice_from_1d(rows: &[[f32; 3]], lo: [f32; 3], hi: [f32; 3]) -> Lut {
    let len = rows.len().max(1);
    let size = (len as u32).clamp(2, LUT_1D_LATTICE);
    // The 1D table's value for channel `c` at lattice index `k`, read between its entries in
    // `f64`, where the difference of two finite `f32` values is finite.
    let curve = |c: usize, k: u32| {
        let pos = f64::from(k) / f64::from(size - 1) * (len - 1) as f64;
        let i = (pos.floor() as usize).min(len - 1);
        let j = (i + 1).min(len - 1);
        let f = pos - i as f64;
        let (a, b) = (rows.get(i).map_or(0.0, |r| f64::from(r[c])), rows.get(j).map_or(0.0, |r| f64::from(r[c])));
        (a + (b - a) * f) as f32
    };
    let mut colors = Vec::with_capacity((size * size * size) as usize);
    for b in 0..size {
        for g in 0..size {
            for r in 0..size {
                colors.push([curve(0, r), curve(1, g), curve(2, b)]);
            }
        }
    }
    Lut { size, colors, domain_min: lo, domain_max: hi }
}

/// Read a table from a picture laid out as one row of `n` tiles of `n` x `n` pixels (`n * n`
/// wide and `n` high), or as a square grid of `t` x `t` tiles of `n` x `n` pixels with
/// `n = t * t`. Within a tile red runs left to right and green top to bottom; blue picks the
/// tile, left to right and then top to bottom.
pub fn lut_from_picture(width: u32, height: u32, rgba: &[u8]) -> Result<Lut, Message> {
    let unsupported = || {
        message!(
            "a {width} x {height} picture is not a color table; use a row of n tiles of n x n pixels, or a square grid of tiles, with at most {max} colors a side",
            width = width,
            height = height,
            max = LUT_MAX_SIZE
        )
    };
    let (n, per_row) = if height >= 2 && u64::from(width) == u64::from(height) * u64::from(height) {
        (height, height)
    } else if width == height {
        // The side is t³ for a grid of t x t tiles.
        let t = (2..=16u32).find(|t| t * t * t == width).ok_or_else(unsupported)?;
        (t * t, t)
    } else {
        return Err(unsupported());
    };
    if n > LUT_MAX_SIZE {
        return Err(unsupported());
    }
    let mut colors = Vec::with_capacity((n * n * n) as usize);
    for b in 0..n {
        let (tx, ty) = ((b % per_row) * n, (b / per_row) * n);
        for g in 0..n {
            for r in 0..n {
                let i = ((u64::from(ty + g) * u64::from(width) + u64::from(tx + r)) * 4) as usize;
                let px = rgba.get(i..i + 3).ok_or_else(unsupported)?;
                colors.push([f32::from(px[0]) / 255.0, f32::from(px[1]) / 255.0, f32::from(px[2]) / 255.0]);
            }
        }
    }
    Ok(Lut { size: n, colors, domain_min: [0.0; 3], domain_max: [1.0; 3] })
}

/// Read the table in `path`: a picture for a `.png` file, otherwise a `.cube` table. Either is
/// refused before it is read when the path is not a file (a named pipe among them) or the file
/// is larger than [`LUT_MAX_FILE`], and a picture with more pixels than the largest table's
/// (`LUT_MAX_SIZE`³) is refused before it is decoded.
pub fn load_lut(path: &str) -> Result<Lut, PluginError> {
    let p = Path::new(path);
    let failed = |e: Message| PluginError::Message(message!("{file}: {error}", file = path).with("error", e));
    let is_png = p.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("png"));
    if is_png {
        let (w, h, rgba) = load_within(p, LUT_MAX_FILE, u64::from(LUT_MAX_SIZE).pow(3))?;
        return lut_from_picture(w, h, &rgba).map_err(failed);
    }
    let io = |e: std::io::Error| PluginError::Message(message!("{file}: {error}", file = path).with("error", io_reason(&e)));
    let file = open_file(p).map_err(io)?;
    let too_large = || failed(message!("the file is larger than {size} MB", size = LUT_MAX_FILE / (1024 * 1024)));
    if file.metadata().map_err(io)?.len() > LUT_MAX_FILE {
        return Err(too_large());
    }
    // The file can grow after the size check; the read stops one byte past the cap.
    let mut bytes = Vec::new();
    file.take(LUT_MAX_FILE + 1).read_to_end(&mut bytes).map_err(io)?;
    if bytes.len() as u64 > LUT_MAX_FILE {
        return Err(too_large());
    }
    let text = String::from_utf8(bytes).map_err(|_| failed(message!("the file is not text")))?;
    parse_cube(&text).map_err(failed)
}

const APPLY_LUT: &str = r"
// Part `k` of the table's values at green index `g`, blended between the slices at `x0` and
// `x1` by `t`, from 0 to 1.
fn lut_part(x0: f32, x1: f32, g: f32, t: f32, n: f32, k: f32) -> vec3<f32> {
    // The high bytes are in the band's first n rows and the low bytes in its next n.
    let y = (2.0 * k * n + g + 0.5) / (6.0 * n);
    let yl = y + 1.0 / 6.0;
    let high = mix(image_at(vec2<f32>(x0, y)).rgb, image_at(vec2<f32>(x1, y)).rgb, t);
    let low = mix(image_at(vec2<f32>(x0, yl)).rgb, image_at(vec2<f32>(x1, yl)).rgb, t);
    return (high * 65280.0 + low * 255.0) / 65535.0;
}

fn effect(color: vec4<f32>, uv: vec2<f32>, size: vec2<f32>, p0: vec4<f32>, p1: vec4<f32>) -> vec4<f32> {
    // p0.x: colors along each side of the table, p0.y: the amount from 0 to 1. p1.xyz: the
    // input range's minimum, extra_params()[0].xyz: 1 over its width. extra_params()[1].xyz and
    // extra_params()[2].xyz: each channel's widths for the parts of its values above 1 and
    // below 0.
    let a = color.a;
    if a <= 0.0 {
        return color;
    }
    let n = max(p0.x, 2.0);
    let rgb = clamp(color.rgb / a, vec3<f32>(0.0), vec3<f32>(1.0));
    let c = clamp((rgb - p1.xyz) * extra_params()[0].xyz, vec3<f32>(0.0), vec3<f32>(1.0)) * (n - 1.0);
    let b0 = floor(c.b);
    let b1 = min(b0 + 1.0, n - 1.0);
    let x0 = (b0 * n + c.r + 0.5) / (n * n);
    let x1 = (b1 * n + c.r + 0.5) / (n * n);
    let t = c.b - b0;
    // The table's values are read back and blended before the result is clipped to 0..1.
    let inside = lut_part(x0, x1, c.g, t, n, 0.0);
    let above = lut_part(x0, x1, c.g, t, n, 1.0) * extra_params()[1].xyz;
    let below = lut_part(x0, x1, c.g, t, n, 2.0) * extra_params()[2].xyz;
    let looked = inside + above - below;
    return vec4<f32>(clamp(mix(rgb, looked, p0.y), vec3<f32>(0.0), vec3<f32>(1.0)) * a, a);
}
";

/// Changes a source's colors through a color lookup table read from a `.cube` or `.png` file.
///
/// Amount blends the original colors (0%) with the table's (100%). The table is read on a thread
/// of the filter's own when the filter starts or its file changes; with no file the filter leaves
/// the source as it is. Transparency is kept.
pub struct ApplyLut;

impl Plugin for ApplyLut {
    fn id(&self) -> &'static str {
        "apply_lut"
    }
    fn name(&self) -> &'static str {
        "Apply LUT"
    }
    fn schema(&self) -> SettingsSchema {
        let extensions = LUT_EXTENSIONS.map(String::from).to_vec();
        SettingsSchema::new(vec![
            Field::new("file", "LUT file", FieldKind::Path { mode: PathMode::OpenFile, filter_name: "Color lookup tables".into(), extensions }, ""),
            float_field("amount", "Amount (%)", 0.0, 100.0, 1.0, 100.0),
        ])
    }
}

impl Filter for ApplyLut {
    fn target(&self) -> FilterTarget {
        FilterTarget::Video
    }
    fn create(&self, settings: &Settings) -> Result<Box<dyn FilterInstance>, PluginError> {
        Ok(Box::new(LutInstance::new(settings, Arc::new(load_table))?))
    }
}

/// A table as the shader reads it.
struct Table {
    image: EffectImage,
    size: u32,
    domain_min: [f32; 3],
    domain_max: [f32; 3],
    /// Each channel's widths for the parts of its values above 1 and below 0.
    above: [f32; 3],
    below: [f32; 3],
}

/// Read the table in `path` and lay it out as the shader reads it.
fn load_table(path: &str) -> Result<Table, PluginError> {
    let lut = load_lut(path)?;
    let image = lut.picture().ok_or_else(|| {
        let why = message!("the table is too large");
        PluginError::Message(message!("{file}: {error}", file = path).with("error", why))
    })?;
    let (above, below) = lut.outside_widths();
    Ok(Table { image, size: lut.size, domain_min: lut.domain_min, domain_max: lut.domain_max, above, below })
}

struct LutInstance {
    /// The file `table` was read from.
    file: String,
    table: Option<Table>,
    /// Amount, from 0 to 1.
    amount: f32,
    /// The file being read for the filter, with the number of its request.
    pending: Option<(u64, String)>,
    /// The number of the last request.
    requests: u64,
    loader: FileLoader<Table>,
}

impl LutInstance {
    fn new(settings: &Settings, read: ReadFile<Table>) -> Result<Self, PluginError> {
        let loader = FileLoader::new("lut loader", read);
        let mut f = LutInstance { file: String::new(), table: None, amount: 1.0, pending: None, requests: 0, loader };
        f.update(settings)?;
        Ok(f)
    }
}

impl FilterInstance for LutInstance {
    /// A rejected update leaves the filter as it was. A new file is read on the filter's loader
    /// thread: the filter draws with its current table until [`poll`](FilterInstance::poll)
    /// takes the new one, and `poll` reports a file that cannot be read.
    fn update(&mut self, s: &Settings) -> Result<(), PluginError> {
        let file = checked_text(s, "file")?;
        let amount = checked(s, "amount", 100.0, 0.0, 100.0, false)?;
        if file == self.file || file.trim().is_empty() {
            // A read still running for another file is not used, and one waiting does not start.
            self.pending = None;
            self.loader.cancel();
            if file != self.file {
                (self.file, self.table) = (file.to_string(), None);
            }
        } else if self.pending.as_ref().is_none_or(|(_, pending)| pending != file) {
            // The number is used up even when the read cannot start, so a later file never
            // shares it with a read that finished for this one.
            let id = self.requests.wrapping_add(1);
            self.requests = id;
            self.loader.request(id, file)?;
            self.pending = Some((id, file.to_string()));
        }
        self.amount = (amount / 100.0) as f32;
        Ok(())
    }
    fn poll(&mut self) -> Result<bool, PluginError> {
        while let Some((id, result)) = self.loader.take() {
            // A read for a file the filter no longer wants is dropped.
            let Some((_, file)) = self.pending.take_if(|(wanted, _)| *wanted == id) else { continue };
            let table = result?;
            (self.file, self.table) = (file, Some(table));
            return Ok(true);
        }
        Ok(false)
    }
    /// A file is being read, or its table waits for [`poll`](FilterInstance::poll).
    fn busy(&self) -> bool {
        self.pending.is_some()
    }
    fn video_effect(&self) -> Option<VideoEffect> {
        let t = self.table.as_ref()?;
        let mut p: Params = [0.0; VIDEO_EFFECT_PARAMS];
        (p[0], p[1]) = (t.size as f32, self.amount);
        p[4..7].copy_from_slice(&t.domain_min);
        for c in 0..3 {
            p[8 + c] = 1.0 / (t.domain_max[c] - t.domain_min[c]);
        }
        p[12..15].copy_from_slice(&t.above);
        p[16..19].copy_from_slice(&t.below);
        Some(VideoEffect { image: Some(t.image.clone()), ..VideoEffect::new("apply_lut", APPLY_LUT, p) })
    }
}

/// An Apply LUT filter with `s`, once its table is read; for tests of the filters that draw it.
#[cfg(test)]
pub(super) fn loaded(s: &Settings) -> Result<Box<dyn FilterInstance>, PluginError> {
    let mut f = LutInstance::new(s, Arc::new(load_table))?;
    f.settle()?;
    Ok(Box::new(f))
}

#[cfg(test)]
impl LutInstance {
    /// Wait until the loader thread has finished the read of the file the filter wants, then
    /// [`poll`](FilterInstance::poll).
    fn settle(&mut self) -> Result<bool, PluginError> {
        if let Some((wanted, _)) = self.pending {
            self.loader.wait_for(wanted);
        }
        self.poll()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The identity table of `n` colors a side, as `.cube` text.
    fn identity_cube(n: u32) -> String {
        let mut s = format!("TITLE \"identity\"\n# a comment\nLUT_3D_SIZE {n}\n");
        let v = |i: u32| f64::from(i) / f64::from(n - 1);
        for b in 0..n {
            for g in 0..n {
                for r in 0..n {
                    s.push_str(&format!("{} {} {}\n", v(r), v(g), v(b)));
                }
            }
        }
        s
    }

    #[test]
    fn a_cube_table_is_read_with_red_changing_fastest() {
        let text = "LUT_3D_SIZE 2\nDOMAIN_MIN 0 0 0\nDOMAIN_MAX 1 1 1\n\
            0 0 0\n1 0 0\n0 1 0\n1 1 0\n0 0 1\n1 0 1\n0 1 1\n0.5 0.25 0.125\n";
        let lut = parse_cube(text).unwrap();
        assert_eq!(lut.size, 2);
        assert_eq!(lut.at(1, 0, 0), [1.0, 0.0, 0.0]);
        assert_eq!(lut.at(0, 1, 0), [0.0, 1.0, 0.0]);
        assert_eq!(lut.at(0, 0, 1), [0.0, 0.0, 1.0]);
        assert_eq!(lut.at(1, 1, 1), [0.5, 0.25, 0.125]);
        assert_eq!(parse_cube(&identity_cube(17)).unwrap().colors.len(), 17 * 17 * 17);
        // A file saved with a byte order mark reads the same.
        assert_eq!(parse_cube(&format!("\u{feff}{text}")).unwrap(), lut);
        assert_eq!(parse_cube(&text.replace('\n', "\r\n")).unwrap(), lut);
    }

    #[test]
    fn a_cube_input_range_is_read_in_both_spellings() {
        let body = "0 0 0\n1 0 0\n0 1 0\n1 1 0\n0 0 1\n1 0 1\n0 1 1\n1 1 1\n";
        let lut = parse_cube(&format!("DOMAIN_MIN 0 0.1 0.2\nDOMAIN_MAX 2 3 4\nLUT_3D_SIZE 2\n{body}")).unwrap();
        assert_eq!((lut.domain_min, lut.domain_max), ([0.0, 0.1, 0.2], [2.0, 3.0, 4.0]));
        let lut = parse_cube(&format!("LUT_3D_SIZE 2\nLUT_3D_INPUT_RANGE -0.5 1.5\n{body}")).unwrap();
        assert_eq!((lut.domain_min, lut.domain_max), ([-0.5; 3], [1.5; 3]));
        // A narrow range is kept as it is; one whose width is not a number is refused.
        let lut = parse_cube(&format!("LUT_3D_SIZE 2\nDOMAIN_MAX 0.0000001 1 1\n{body}")).unwrap();
        assert_eq!(lut.domain_max[0], 1e-7);
        for range in ["DOMAIN_MIN -3e38 0 0\nDOMAIN_MAX 3e38 1 1", "DOMAIN_MIN 0 0 0\nDOMAIN_MAX 1e-45 1 1"] {
            let err = parse_cube(&format!("LUT_3D_SIZE 2\n{range}\n{body}")).unwrap_err().to_string();
            assert!(err.contains("too narrow or too wide"), "{range}: {err}");
        }
    }

    #[test]
    fn a_1d_cube_table_becomes_a_3d_table_that_maps_each_channel() {
        // Each channel squared, sampled at 0, 0.5 and 1.
        let lut = parse_cube("LUT_1D_SIZE 3\n0 0 0\n0.25 0.25 0.25\n1 1 1\n").unwrap();
        assert_eq!(lut.size, 3);
        assert_eq!(lut.at(1, 0, 2), [0.25, 0.0, 1.0]);
        assert_eq!(lut.at(2, 1, 0), [1.0, 0.25, 0.0]);
        // A long table is read between its entries at a lattice of at most 64 colors.
        let mut long = format!("LUT_1D_SIZE {}\n", 1000);
        for i in 0..1000 {
            let v = f64::from(i) / 999.0;
            long.push_str(&format!("{v} {v} {v}\n"));
        }
        let lut = parse_cube(&long).unwrap();
        assert_eq!(lut.size, LUT_1D_LATTICE);
        let [r, g, b] = lut.at(21, 42, 63);
        assert!((r - 21.0 / 63.0).abs() < 1e-3 && (g - 42.0 / 63.0).abs() < 1e-3 && (b - 1.0).abs() < 1e-6, "{r} {g} {b}");
    }

    #[test]
    fn a_cube_table_with_a_fault_is_refused_with_its_line() {
        let eight = "0 0 0\n".repeat(8);
        let cases: [(String, &str); 14] = [
            (String::new(), "no LUT_3D_SIZE"),
            ("TITLE \"x\"\n".into(), "no LUT_3D_SIZE"),
            ("0 0 0\n".into(), "line 1: a color comes before"),
            ("LUT_3D_SIZE 1\n".into(), "line 1: a size of 1"),
            (format!("LUT_3D_SIZE {}\n", LUT_MAX_SIZE + 1), "line 1: a size of 91"),
            ("LUT_3D_SIZE 4294967296\n".into(), "not a whole number"),
            ("LUT_3D_SIZE two\n".into(), "not a whole number"),
            ("LUT_3D_SIZE 2\n0 0 0\n".into(), "has 1 of its 8 entries"),
            (format!("LUT_3D_SIZE 2\n{eight}0 0 0\n"), "line 10: the table has more than its 8 entries"),
            ("LUT_3D_SIZE 2\n0 0\n".into(), "line 2: expected three numbers"),
            ("LUT_3D_SIZE 2\n0 nan 0\n".into(), "line 2: `nan` is not a number"),
            ("LUT_3D_SIZE 2\n0 1e999 0\n".into(), "line 2: `1e999` is not a number"),
            (format!("LUT_3D_SIZE 2\nDOMAIN_MAX 1 0 1\n{eight}"), "line 2: the input range's green maximum (0) must be above its minimum (0)"),
            ("LUT_3D_SIZE 2\nLUT_1D_SIZE 2\n".into(), "line 2: the file holds both"),
        ];
        for (text, want) in cases {
            let err = parse_cube(&text).unwrap_err().to_string();
            assert!(err.contains(want), "{text:?}: {err}");
        }
        let err = parse_cube(&format!("LUT_3D_SIZE 2\n0 0 0\nDOMAIN_MIN 0 0 0\n{eight}")).unwrap_err().to_string();
        assert!(err.contains("line 3: `DOMAIN_MIN` comes after"), "{err}");
        // A line of a million numbers is refused as a line with more than three.
        let long = format!("LUT_3D_SIZE 2\n{}\n", "0 ".repeat(1_000_000));
        assert!(parse_cube(&long).unwrap_err().to_string().contains("line 2: expected three numbers"));
        let long = format!("LUT_3D_SIZE 2\nDOMAIN_MIN 0 0 0 0\n{eight}");
        assert!(parse_cube(&long).unwrap_err().to_string().contains("line 2: expected three numbers"));
        // A long title is skipped.
        assert!(parse_cube(&format!("TITLE \"{}\"\nLUT_3D_SIZE 2\n{eight}", "word ".repeat(1000))).is_ok());
    }

    #[test]
    fn the_table_picture_puts_each_blue_slice_beside_the_last() {
        let lut = parse_cube(&identity_cube(3)).unwrap();
        let image = lut.picture().unwrap();
        assert_eq!((image.width(), image.height()), (9, 18));
        let px = |x: usize, y: usize| {
            let i = (y * 9 + x) * 4;
            image.rgba()[i..i + 4].to_vec()
        };
        // x = b * 3 + r, y = g for the high bytes and 3 + g for the low bytes.
        assert_eq!(px(0, 0), [0, 0, 0, 255]);
        assert_eq!(px(2, 0), [255, 0, 0, 255]);
        assert_eq!(px(0, 2), [0, 255, 0, 255]);
        assert_eq!(px(3, 0), [0, 0, 128, 255]);
        assert_eq!(px(8, 2), [255, 255, 255, 255]);
        assert_eq!((px(3, 3), px(8, 5)), (vec![0, 0, 0, 255], vec![255, 255, 255, 255]));
        // A table within 0 to 1 stores nothing above 1 or below 0.
        assert_eq!(lut.outside_widths(), ([0.0; 3], [0.0; 3]));
        assert!(image.rgba()[9 * 6 * 4..].chunks(4).all(|p| p == [0, 0, 0, 255]));
        // 0.1 is stored as 6554 of 65535: a high byte of 25 and a low byte of 154.
        let tenth = Lut { size: 2, colors: vec![[0.1; 3]; 8], domain_min: [0.0; 3], domain_max: [1.0; 3] }.picture().unwrap();
        assert_eq!((&tenth.rgba()[..4], &tenth.rgba()[32..36]), (&[25, 25, 25, 255][..], &[154, 154, 154, 255][..]));
        // Each channel has its own widths: a large blue value leaves a red ramp of 0 to 1 whole.
        let mut colors: Vec<[f32; 3]> = (0..8).map(|i| [(i % 2) as f32, 0.0, 0.0]).collect();
        colors[7][2] = 1e6;
        let blue = Lut { size: 2, colors, domain_min: [0.0; 3], domain_max: [1.0; 3] };
        assert_eq!(blue.outside_widths(), ([0.0, 0.0, 1e6 - 1.0], [0.0; 3]));
        assert_eq!(blue.picture().unwrap().rgba()[4..8], [255, 0, 0, 255]);
        // Colors outside 0..1 are stored in three parts: red -1 is 0, nothing above 1 and all
        // of 1 below 0; green 2 is 1, all of 1 above 1 and nothing below 0.
        let wide = Lut { size: 2, colors: vec![[-1.0, 2.0, 0.5]; 8], domain_min: [0.0; 3], domain_max: [1.0; 3] };
        assert_eq!(wide.outside_widths(), ([0.0, 1.0, 0.0], [1.0, 0.0, 0.0]));
        let rgba = wide.picture().unwrap().rgba().to_vec();
        let high = |k: usize| rgba[k * 2 * 2 * 4 * 4..][..4].to_vec();
        assert_eq!((high(0), high(1), high(2)), (vec![0, 255, 128, 255], vec![0, 255, 0, 255], vec![255, 0, 0, 255]));
        assert_eq!(read_back(&wide, 1, 1, 1), [-1.0, 2.0, 32768.0 / 65535.0]);
        let largest = parse_cube(&identity_cube(LUT_MAX_SIZE)).unwrap().picture().unwrap();
        assert_eq!((largest.width(), largest.height()), (LUT_MAX_SIZE * LUT_MAX_SIZE, 6 * LUT_MAX_SIZE));
    }

    /// The value the shader reads back for entry `(r, g, b)` of `lut`'s picture.
    fn read_back(lut: &Lut, r: u32, g: u32, b: u32) -> [f32; 3] {
        let n = lut.size;
        let image = lut.picture().unwrap();
        let (above, below) = lut.outside_widths();
        let byte = |y: u32, c: usize| f32::from(image.rgba()[((y * n * n + b * n + r) * 4) as usize + c]);
        let part = |k: u32, c: usize| (byte(2 * k * n + g, c) * 256.0 + byte(2 * k * n + n + g, c)) / 65535.0;
        std::array::from_fn(|c| part(0, c) + part(1, c) * above[c] - part(2, c) * below[c])
    }

    #[test]
    fn values_in_0_to_1_keep_16_bits_beside_values_far_outside_it() {
        // Six entries of 0.5 beside one of 65535 and one of -1000000.
        let mut colors = vec![[0.5; 3]; 8];
        colors[7] = [65535.0; 3];
        colors[6] = [-1e6; 3];
        let lut = Lut { size: 2, colors, domain_min: [0.0; 3], domain_max: [1.0; 3] };
        for c in read_back(&lut, 0, 0, 0) {
            assert!((c - 0.5).abs() < 1.0 / 65535.0, "{c}");
        }
        for (c, want) in read_back(&lut, 1, 1, 1).into_iter().zip([65535.0; 3]) {
            assert!((c - want).abs() < 0.01, "{c}");
        }
        for (c, want) in read_back(&lut, 0, 1, 1).into_iter().zip([-1e6; 3]) {
            assert!((c - want).abs() < 1.0, "{c}");
        }
    }

    /// The identity table of `t * t` colors a side, as a square grid of tiles.
    fn grid(t: u32) -> (u32, Vec<u8>) {
        let n = t * t;
        let side = n * t;
        let mut rgba = vec![0u8; (side * side * 4) as usize];
        let v = |i: u32| (f64::from(i) * 255.0 / f64::from(n - 1)).round() as u8;
        for b in 0..n {
            for g in 0..n {
                for r in 0..n {
                    let (x, y) = ((b % t) * n + r, (b / t) * n + g);
                    let i = ((y * side + x) * 4) as usize;
                    rgba[i..i + 4].copy_from_slice(&[v(r), v(g), v(b), 255]);
                }
            }
        }
        (side, rgba)
    }

    #[test]
    fn a_picture_table_is_read_from_a_row_or_a_grid_of_tiles() {
        let (side, rgba) = grid(4);
        assert_eq!(side, 64);
        let lut = lut_from_picture(side, side, &rgba).unwrap();
        assert_eq!(lut.size, 16);
        assert_eq!(lut.at(15, 0, 0), [1.0, 0.0, 0.0]);
        assert_eq!(lut.at(0, 15, 0), [0.0, 1.0, 0.0]);
        assert_eq!(lut.at(0, 0, 15), [0.0, 0.0, 1.0]);
        assert_eq!(lut.at(5, 10, 6), [85.0 / 255.0, 170.0 / 255.0, 102.0 / 255.0]);
        // The row layout is the top sixth of the picture the shader reads, so it reads back
        // unchanged.
        let row = parse_cube(&identity_cube(5)).unwrap().picture().unwrap();
        let top = &row.rgba()[..row.rgba().len() / 6];
        let back = lut_from_picture(row.width(), row.height() / 6, top).unwrap();
        assert_eq!(&back.picture().unwrap().rgba()[..top.len()], top);
        for (w, h) in [(10, 3), (65, 65), (1, 1), (0, 0), (512 * 512, 512)] {
            assert!(lut_from_picture(w, h, &[0; 16]).is_err(), "{w} x {h}");
        }
        assert!(lut_from_picture(64, 64, &[0; 16]).is_err(), "too few bytes");
    }

    #[test]
    fn the_filter_reads_its_settings_and_its_file_once() {
        let dir = std::env::temp_dir().join(format!("studiocraft-lut-settings-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("look.cube");
        std::fs::write(&file, format!("DOMAIN_MIN 0.1 0.2 0.3\nDOMAIN_MAX 0.9 0.8 0.7\n{}", identity_cube(3))).unwrap();
        let file = file.to_string_lossy().into_owned();
        assert!(ApplyLut.create(&Settings::new()).unwrap().video_effect().is_none());
        assert!(ApplyLut.create(&ApplyLut.schema().defaults()).unwrap().video_effect().is_none());
        let s = Settings::new().with("file", file.as_str()).with("amount", 25.0);
        let mut f = loaded(&s).unwrap();
        let e = f.video_effect().unwrap();
        assert_eq!(e.params[..2], [3.0, 0.25]);
        assert_eq!((&e.params[12..15], &e.params[16..19]), (&[0.0; 3][..], &[0.0; 3][..]));
        assert_eq!(e.params[4..7], [0.1, 0.2, 0.3]);
        assert_eq!(e.params[8..11], [1.0 / (0.9f32 - 0.1), 1.0 / (0.8f32 - 0.2), 1.0 / (0.7f32 - 0.3)]);
        let image = e.image.clone().unwrap();
        assert_eq!((image.width(), image.height()), (9, 18));
        // Amount changes without reading the file again, even after it is gone.
        std::fs::remove_file(&file).unwrap();
        f.update(&s.clone().with("amount", 50.0)).unwrap();
        assert!(!f.busy(), "no read starts");
        let e = f.video_effect().unwrap();
        assert_eq!((e.image, e.params[1]), (Some(image), 0.5));
        assert_eq!(e.params[4..7], [0.1, 0.2, 0.3], "the table's parameters stay");
        f.update(&Settings::new().with("file", "")).unwrap();
        assert!(f.video_effect().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_filter_refuses_bad_settings_and_keeps_the_last_good_ones() {
        use serde_json::{Value, json};
        let dir = std::env::temp_dir().join(format!("studiocraft-lut-bad-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let good = dir.join("good.cube");
        std::fs::write(&good, identity_cube(2)).unwrap();
        let bad: [(&str, Value); 3] = [("file", json!(5)), ("amount", json!(101)), ("amount", Value::from(f64::NAN))];
        let good = Settings::new().with("file", &*good.to_string_lossy()).with("amount", 40.0);
        for (key, v) in bad {
            let s = good.clone().with(key, v.clone());
            assert!(ApplyLut.create(&s).is_err(), "{key} = {v}");
            let mut f = loaded(&good).unwrap();
            let before = f.video_effect();
            assert!(before.is_some());
            assert!(f.update(&s).is_err(), "{key} = {v}");
            assert!(!f.busy(), "{key} = {v}: no read starts");
            assert_eq!(f.video_effect(), before, "{key} = {v}: the last good settings stay");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A file that cannot be read as a table, a missing, short, binary, empty, broken, oddly
    /// sized or oversized one or a folder, is reported by the poll after its read. The filter
    /// keeps its table, and the same settings read the file again.
    #[test]
    fn the_filter_reports_a_file_it_cannot_read_after_the_read_and_keeps_its_table() {
        let dir = std::env::temp_dir().join(format!("studiocraft-lut-unreadable-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = |name: &str| dir.join(name).to_string_lossy().into_owned();
        std::fs::write(path("good.cube"), identity_cube(2)).unwrap();
        std::fs::write(path("short.cube"), "LUT_3D_SIZE 2\n0 0 0\n").unwrap();
        std::fs::write(path("binary.cube"), [0xff, 0xfe, 0x00]).unwrap();
        std::fs::write(path("empty.cube"), "").unwrap();
        std::fs::write(path("broken.png"), b"not a picture").unwrap();
        ::image::RgbaImage::new(10, 3).save(path("odd.png")).unwrap();
        std::fs::File::create(path("large.cube")).unwrap().set_len(LUT_MAX_FILE + 1).unwrap();
        let unreadable = [
            (path("missing.cube"), ""),
            (path("short.cube"), "has 1 of its 8 entries"),
            (path("binary.cube"), "the file is not text"),
            (path("empty.cube"), "no LUT_3D_SIZE"),
            (path("broken.png"), ""),
            (path("odd.png"), "is not a color table"),
            (path("large.cube"), "larger than 64 MB"),
            (dir.to_string_lossy().into_owned(), ""),
        ];
        let good = Settings::new().with("file", path("good.cube")).with("amount", 40.0);
        for (bad, why) in unreadable {
            let s = good.clone().with("file", bad.as_str());
            let mut f = LutInstance::new(&s, Arc::new(load_table)).unwrap_or_else(|e| panic!("{bad}: {e}"));
            let err = f.settle().err().unwrap_or_else(|| panic!("{bad}: the read fails")).to_string();
            assert!(err.starts_with(&bad) && err.contains(why), "{bad}: {err}");
            assert!(!f.busy(), "{bad}: a failed read is finished");
            assert!(f.video_effect().is_none(), "{bad}");

            let mut f = LutInstance::new(&good, Arc::new(load_table)).unwrap();
            assert!(matches!(f.settle(), Ok(true)));
            let before = f.video_effect();
            assert!(before.is_some());
            f.update(&s).unwrap();
            assert_eq!(f.video_effect(), before, "{bad}: the table stays while the file is read");
            assert!(f.settle().is_err(), "{bad}");
            assert_eq!(f.video_effect(), before, "{bad}: the table stays after the read failed");
            assert!(matches!(f.poll(), Ok(false)), "{bad}: the failure is reported once");
            f.update(&s).unwrap();
            assert!(f.busy(), "{bad}: the same settings read the file again");
            assert!(f.settle().is_err(), "{bad}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A table reader that panics fails that read only: the poll reports the file, the filter is
    /// no longer busy, and a later file is read, by the same thread when it waits behind the read
    /// that panicked or by a new one once the thread has ended.
    #[test]
    fn the_filter_reports_a_read_that_panics_and_reads_a_later_file() {
        use std::cell::RefCell;
        use std::sync::{Mutex, mpsc};
        thread_local! {
            /// Dropped when the loader thread ends.
            static ON_EXIT: RefCell<Option<mpsc::Sender<()>>> = const { RefCell::new(None) };
        }
        let dir = std::env::temp_dir().join(format!("studiocraft-lut-panic-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = |name: &str| dir.join(name).to_string_lossy().into_owned();
        let (good, other, bad) = (path("good.cube"), path("other.cube"), path("bad.cube"));
        std::fs::write(&good, identity_cube(2)).unwrap();
        std::fs::write(&other, identity_cube(3)).unwrap();
        std::fs::write(&bad, identity_cube(4)).unwrap();
        let (exit_tx, exited) = mpsc::channel::<()>();
        let exit_tx = Mutex::new(Some(exit_tx));
        let (started_tx, started) = mpsc::channel::<()>();
        let started_tx = Mutex::new(started_tx);
        let (go, gate) = mpsc::channel::<()>();
        let gate = Mutex::new(gate);
        let bad_name = bad.clone();
        let read: ReadFile<Table> = Arc::new(move |file: &str| {
            if file != bad_name {
                return load_table(file);
            }
            if let Some(tx) = exit_tx.lock().unwrap().take() {
                ON_EXIT.with(|s| *s.borrow_mut() = Some(tx));
            }
            let _ = started_tx.lock().unwrap().send(());
            let _ = gate.lock().unwrap().recv();
            panic!("the table reader of {file} panics");
        });
        let with = |file: &str| Settings::new().with("file", file);

        let mut f = LutInstance::new(&with(&bad), read).unwrap();
        started.recv().unwrap();
        go.send(()).unwrap();
        // The receiver hears the loader thread end once the thread-local sender is dropped.
        assert!(exited.recv().is_err());
        let e = f.poll().err().map(|e| e.to_string());
        assert!(e.as_deref().is_some_and(|e| e.starts_with(&bad)), "the read that panicked is reported: {e:?}");
        assert!(!f.busy(), "the filter is no longer busy");
        assert!(f.video_effect().is_none());
        f.update(&with(&good)).unwrap();
        assert!(matches!(f.settle(), Ok(true)), "a later file is read");
        assert_eq!(f.file, good);
        let drawn = f.video_effect();
        assert_eq!(drawn.as_ref().map(|e| e.params[0]), Some(2.0));

        // A file chosen while a read panics is read next by the same thread, and the filter draws
        // its table meanwhile.
        f.update(&with(&bad)).unwrap();
        started.recv().unwrap();
        f.update(&with(&other)).unwrap();
        go.send(()).unwrap();
        assert_eq!(f.video_effect(), drawn, "the table stays while the files are read");
        assert!(matches!(f.settle(), Ok(true)), "the file chosen while the read panicked is read");
        assert_eq!(f.file, other);
        assert_eq!(f.video_effect().map(|e| e.params[0]), Some(3.0));
        assert!(!f.busy());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A table reader that sends each file it starts on to the first receiver and then waits for a
    /// word, or for the sender to be dropped, before it reads the file.
    fn gated() -> (ReadFile<Table>, std::sync::mpsc::Receiver<String>, std::sync::mpsc::Sender<()>) {
        use std::sync::{Mutex, mpsc};
        let (started_tx, started) = mpsc::channel();
        let (go, gate) = mpsc::channel::<()>();
        let (started_tx, gate) = (Mutex::new(started_tx), Mutex::new(gate));
        let read: ReadFile<Table> = Arc::new(move |file: &str| {
            let _ = started_tx.lock().unwrap().send(file.to_string());
            let _ = gate.lock().unwrap().recv();
            load_table(file)
        });
        (read, started, go)
    }

    /// An update returns while the new file is read on the loader thread, and the filter draws
    /// with its old table until the poll that takes the new one. Amount applies at once.
    #[test]
    fn the_filter_reads_a_new_file_off_the_caller_and_draws_the_old_table_meanwhile() {
        let dir = std::env::temp_dir().join(format!("studiocraft-lut-loader-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (first, second) = (dir.join("first.cube"), dir.join("second.cube"));
        std::fs::write(&first, identity_cube(2)).unwrap();
        std::fs::write(&second, identity_cube(3)).unwrap();
        let (first, second) = (first.to_string_lossy().into_owned(), second.to_string_lossy().into_owned());
        let with = |file: &str, amount: f64| Settings::new().with("file", file).with("amount", amount);

        let caller = std::thread::current().id();
        let (tx, readers) = std::sync::mpsc::channel();
        let tx = std::sync::Mutex::new(tx);
        let read: ReadFile<Table> = Arc::new(move |file: &str| {
            let _ = tx.lock().unwrap().send(std::thread::current().id());
            load_table(file)
        });
        let mut f = LutInstance::new(&with(&first, 100.0), read).unwrap();
        assert_ne!(readers.recv().unwrap(), caller, "the table is read on the caller's thread");
        assert!(matches!(f.settle(), Ok(true)));
        assert_eq!(f.video_effect().map(|e| e.params[0]), Some(2.0));

        let (read, started, go) = gated();
        let mut f = LutInstance::new(&with(&first, 100.0), read).unwrap();
        assert_eq!(started.recv().unwrap(), first);
        assert!(f.video_effect().is_none() && matches!(f.poll(), Ok(false)), "nothing is drawn before the table is read");
        go.send(()).unwrap();
        assert!(matches!(f.settle(), Ok(true)));
        let old = f.video_effect().unwrap();
        // The read of the second file waits at the gate after the update returned.
        f.update(&with(&second, 50.0)).unwrap();
        assert_eq!(started.recv().unwrap(), second);
        let drawn = f.video_effect().unwrap();
        assert_eq!((drawn.image.as_ref(), drawn.params[0]), (old.image.as_ref(), 2.0), "the old table stays");
        assert_eq!(drawn.params[1], 0.5, "Amount applies at once");
        assert!(matches!(f.poll(), Ok(false)));
        assert!(f.busy(), "the second file is read");
        // Amount changed during the read neither restarts it nor asks for it again.
        let reading = f.requests;
        f.update(&with(&second, 25.0)).unwrap();
        assert_eq!(f.requests, reading, "the file being read is not asked for again");
        assert!(f.loader.shared.requests.is_empty(), "no second read of the file waits");
        assert_eq!(f.video_effect().map(|e| e.params[1]), Some(0.25));
        go.send(()).unwrap();
        assert!(matches!(f.settle(), Ok(true)));
        assert!(!f.busy(), "the poll took the table");
        assert!(started.try_recv().is_err(), "the second file is read once");
        let new = f.video_effect().unwrap();
        assert_ne!(new.image, old.image);
        assert_eq!(new.params[..2], [3.0, 0.25]);
        assert!(matches!(f.poll(), Ok(false)), "a table is taken once");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A read that finished before the filter chose another file, and that no poll took yet, is
    /// not used for the new file. Going back to the drawn file drops the read that runs and the
    /// one that waits, and clearing the file removes the pass at once.
    #[test]
    fn the_filter_uses_only_the_read_of_the_file_it_wants() {
        let dir = std::env::temp_dir().join(format!("studiocraft-lut-wanted-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let [a, b, c] = [("a.cube", 2), ("b.cube", 3), ("c.cube", 4)].map(|(name, n)| {
            let path = dir.join(name);
            std::fs::write(&path, identity_cube(n)).unwrap();
            path.to_string_lossy().into_owned()
        });
        let (read, started, go) = gated();
        let mut f = LutInstance::new(&Settings::new().with("file", a.as_str()), read).unwrap();
        assert_eq!(started.recv().unwrap(), a);
        go.send(()).unwrap();
        f.loader.wait_for(f.requests);
        // The table of a waits for a poll when b is chosen.
        f.update(&Settings::new().with("file", b.as_str())).unwrap();
        assert_eq!(started.recv().unwrap(), b);
        assert!(matches!(f.poll(), Ok(false)), "the finished read of a is used for b");
        assert!(f.video_effect().is_none(), "nothing is drawn until b is read");
        assert!(f.busy(), "b is still read");
        go.send(()).unwrap();
        assert!(matches!(f.settle(), Ok(true)));
        assert_eq!(f.file, b);
        let drawn = f.video_effect();
        assert_eq!(drawn.as_ref().map(|e| e.params[0]), Some(3.0));

        // Back to the drawn file while a is read and c waits: neither is used.
        f.update(&Settings::new().with("file", a.as_str())).unwrap();
        let reading = f.requests;
        assert_eq!(started.recv().unwrap(), a);
        f.update(&Settings::new().with("file", c.as_str())).unwrap();
        f.update(&Settings::new().with("file", b.as_str())).unwrap();
        assert!(!f.busy(), "b is drawn already");
        assert!(f.loader.shared.requests.is_empty(), "the request for c was dropped while a is read");
        go.send(()).unwrap();
        f.loader.wait_for(reading);
        assert!(matches!(f.poll(), Ok(false)), "the finished read of a is dropped");
        assert_eq!(f.video_effect(), drawn);
        assert!(started.try_recv().is_err(), "c is not read");

        f.update(&Settings::new().with("file", "")).unwrap();
        assert!(f.video_effect().is_none(), "no file, no pass");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A file whose read cannot start is not read later, and the next file's request does not
    /// share its number.
    #[test]
    fn the_filter_drops_a_file_whose_read_cannot_start_and_does_not_reuse_its_number() {
        let dir = std::env::temp_dir().join(format!("studiocraft-lut-refused-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let [b, c] = [("b.cube", 3), ("c.cube", 4)].map(|(name, n)| {
            let path = dir.join(name);
            std::fs::write(&path, identity_cube(n)).unwrap();
            path.to_string_lossy().into_owned()
        });
        // Without a file no thread has started, so the next request has to start one.
        let mut f = LutInstance::new(&Settings::new().with("file", ""), Arc::new(load_table)).unwrap();
        let before = f.requests;
        f.loader.shared.refuse_thread.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(f.update(&Settings::new().with("file", b.as_str())).is_err(), "no thread reads b");
        assert!(f.loader.shared.requests.is_empty(), "no read of b waits for a thread");
        assert!(!f.busy(), "nothing is read");
        assert!(f.file.is_empty() && f.video_effect().is_none(), "the filter is as it was");
        let refused = f.requests;
        assert_ne!(refused, before, "the request for b used up its number");
        f.update(&Settings::new().with("file", c.as_str())).unwrap();
        assert!(f.pending.as_ref().is_some_and(|(id, _)| *id != refused), "the request for c has a number of its own");
        assert!(matches!(f.settle(), Ok(true)));
        assert_eq!(f.file, c);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_lut_file_larger_than_the_caps_is_refused_before_it_is_read() {
        let dir = std::env::temp_dir().join(format!("studiocraft-lut-large-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("large.cube");
        let f = std::fs::File::create(&file).unwrap();
        f.set_len(LUT_MAX_FILE + 1).unwrap();
        drop(f);
        let err = load_lut(&file.to_string_lossy()).unwrap_err();
        assert!(err.to_string().contains("larger than 64 MB"), "{err}");
        // A picture with more pixels than the largest table is refused before its layout is
        // checked, which needs it decoded.
        let big = dir.join("big.png");
        ::image::RgbaImage::new(1000, 1000).save(&big).unwrap();
        let err = load_lut(&big.to_string_lossy()).unwrap_err().to_string();
        assert!(err.contains("1000000 pixels exceed max 729000"), "{err}");
        let fits = dir.join("fits.png");
        ::image::RgbaImage::new(729, 729).save(&fits).unwrap();
        assert_eq!(load_lut(&fits.to_string_lossy()).unwrap().size, 81);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_non_finite_first_number_is_refused_with_its_line() {
        let seven = "0 0 0\n".repeat(7);
        for first in ["nan", "NaN", "inf", "-inf", "+Infinity"] {
            let err = parse_cube(&format!("LUT_3D_SIZE 2\n{first} 0 0\n{seven}0 0 0\n")).unwrap_err().to_string();
            assert!(err.contains(&format!("line 2: `{first}` is not a number")), "{first}: {err}");
        }
    }

    #[test]
    fn a_repeated_keyword_is_refused_with_its_line() {
        let eight = "0 0 0\n".repeat(8);
        let cases = [
            ("LUT_3D_SIZE 2\nLUT_3D_SIZE 2\n", "line 2: `LUT_3D_SIZE` appears more than once"),
            ("LUT_1D_SIZE 2\nLUT_1D_SIZE 2\n", "line 2: `LUT_1D_SIZE` appears more than once"),
            ("LUT_3D_SIZE 2\nDOMAIN_MAX 1 1 1\nDOMAIN_MAX 0.5 1 1\n", "line 3: `DOMAIN_MAX` gives the input range again after line 2"),
            ("DOMAIN_MIN 0 0 0\nLUT_3D_SIZE 2\nDOMAIN_MIN 0 0 0\n", "line 3: `DOMAIN_MIN` gives the input range again after line 1"),
            ("LUT_3D_SIZE 2\nDOMAIN_MIN 0 0 0\nLUT_3D_INPUT_RANGE 0 1\n", "line 3: `LUT_3D_INPUT_RANGE` gives the input range again after line 2"),
            ("LUT_3D_SIZE 2\nLUT_3D_INPUT_RANGE 0 1\nDOMAIN_MAX 1 1 1\n", "line 3: `DOMAIN_MAX` gives the input range again after line 2"),
        ];
        for (head, want) in cases {
            let text = if head.contains("1D") { format!("{head}0 0 0\n0 0 0\n") } else { format!("{head}{eight}") };
            let err = parse_cube(&text).unwrap_err().to_string();
            assert!(err.contains(want), "{head:?}: {err}");
        }
    }

    #[test]
    fn a_range_fault_names_the_line_and_the_channel() {
        let eight = "0 0 0\n".repeat(8);
        let kept = parse_cube(&format!("LUT_3D_SIZE 2\nDOMAIN_MAX 1 0 1\n{eight}")).unwrap_err();
        // The line, the fault and the channel are messages of their own, so each is translated.
        let channel = Message::plain("green");
        let fault = message!("the input range's {channel} maximum ({max}) must be above its minimum ({min})", max = 0, min = 0);
        assert_eq!(kept, message!("line {line}: {error}", line = 2).with("error", fault.with("channel", channel)));
        let err = kept.to_string();
        assert!(err.contains("line 2: the input range's green maximum (0) must be above its minimum (0)"), "{err}");
        let err = parse_cube(&format!("DOMAIN_MIN 0 0 0\nLUT_3D_SIZE 2\nDOMAIN_MAX 1 1 1e-45\n{eight}")).unwrap_err().to_string();
        assert!(err.contains("line 3: the blue input range from 0 to 0.000000000000000000000000000000000000000000001 is too"), "{err}");
    }

    #[test]
    fn a_1d_table_with_extreme_values_never_holds_a_value_that_is_not_a_number() {
        // Values near the largest number at both ends keep their ends, and every value between
        // them and every width the picture stores is a number.
        for (lo, hi) in [(-3e38f32, 3e38f32), (-1e30, 1e30)] {
            let lut = parse_cube(&format!("LUT_1D_SIZE 2\n{lo} 0 0\n{hi} 1 1\n")).unwrap();
            assert_eq!((lut.at(0, 0, 0)[0], lut.at(lut.size - 1, 0, 0)[0]), (lo, hi));
            assert!(lut.colors.iter().flatten().all(|v| v.is_finite()));
            let (above, below) = lut.outside_widths();
            assert!(above.iter().chain(&below).all(|w| w.is_finite()));
            assert!(lut.picture().is_some());
        }
    }

    #[test]
    fn table_values_outside_0_to_1_are_kept_until_after_they_are_blended() {
        let dir = std::env::temp_dir().join(format!("studiocraft-lut-wide-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // Red runs from -1 to 1 along the red index; green and blue are the identity.
        let file = dir.join("wide.cube");
        std::fs::write(&file, "LUT_3D_SIZE 2\n-1 0 0\n1 0 0\n-1 1 0\n1 1 0\n-1 0 1\n1 0 1\n-1 1 1\n1 1 1\n").unwrap();
        let s = Settings::new().with("file", &*file.to_string_lossy());
        let e = loaded(&s).unwrap().video_effect().unwrap();
        let image = e.image.clone().unwrap();
        // The value the shader reads back for red at red index `x`, from the high bytes of its
        // three parts: 0 to 1, the width above 1 (params[12]) and the width below 0 (params[16]).
        let part = |k: usize, x: usize| f32::from(image.rgba()[(k * 4 * 4 + x) * 4]) / 255.0;
        let red = |x: usize| part(0, x) + part(1, x) * e.params[12] - part(2, x) * e.params[16];
        let (low, high) = (red(0), red(1));
        assert_eq!((low, high), (-1.0, 1.0));
        assert!(((low + high) / 2.0).abs() < 0.01, "the middle of the red ramp is about 0");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A named pipe at `path` that a thread writes `data` into once a reader opens it.
    #[cfg(unix)]
    fn pipe_with(path: &std::path::Path, data: &'static [u8]) -> std::thread::JoinHandle<()> {
        let status = std::process::Command::new("mkfifo").arg(path).status().unwrap();
        assert!(status.success());
        let path = path.to_path_buf();
        std::thread::spawn(move || {
            use std::io::Write;
            if let Ok(mut w) = std::fs::OpenOptions::new().write(true).open(&path) {
                let _ = w.write_all(data);
            }
        })
    }

    /// Hold `path` open for reading until `writer` has opened it, written and closed it.
    #[cfg(unix)]
    fn release_writer(path: &std::path::Path, writer: std::thread::JoinHandle<()>) {
        use std::os::unix::fs::OpenOptionsExt;
        let reader = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(path).unwrap();
        writer.join().unwrap();
        drop(reader);
    }

    #[cfg(unix)]
    #[test]
    fn a_named_pipe_is_refused_without_waiting_for_a_writer() {
        let dir = std::env::temp_dir().join(format!("studiocraft-lut-pipe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for name in ["pipe.cube", "pipe.png"] {
            let path = dir.join(name);
            let writer = pipe_with(&path, b"LUT_3D_SIZE 2\n0 0 0\n1 0 0\n0 1 0\n1 1 0\n0 0 1\n1 0 1\n0 1 1\n1 1 1\n");
            let result = load_lut(&path.to_string_lossy());
            release_writer(&path, writer);
            let err = result.unwrap_err().to_string();
            assert!(err.contains("is not a file"), "{name}: {err}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
