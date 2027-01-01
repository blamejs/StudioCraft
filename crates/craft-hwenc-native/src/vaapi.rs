//! The VA-API hardware H.264, HEVC and AV1 encoders on 64-bit Linux (Intel's and Mesa's drivers
//! among others). Frames go in as NV12 in system memory. H.264 and HEVC come out as 4-byte
//! length-prefixed samples, with the parameter sets in the `avcC` or `hvcC` record
//! ([`Encoder::codec_private`]). AV1 comes out as samples of OBUs that carry their sizes, with
//! the sequence header in the `av1C` record.
//!
//! - The encoder runs on the first `/dev/dri/renderD*` node, in number order, whose driver has an
//!   encode entry point for the codec: H.264 High, Main or Constrained Baseline, HEVC Main, AV1
//!   Main. An AV1 driver must take the sequence and frame headers from this crate (packed
//!   headers); `vaapi_ffi::av1` lists what the AV1 stream uses.
//! - Quality mode is constant QP at the level. A driver without constant QP gets a variable
//!   bitrate of a tenth of a bit per pixel per frame instead. Bitrate mode is constant bitrate with
//!   a one-second buffer. A driver without constant bitrate does not open for it.
//! - Every picture is an IDR picture (an AV1 key frame) or a P picture (an AV1 inter frame) that
//!   refers to the picture before it, so there are no B-frames and each packet's decoding time is
//!   its presentation time.
//! - HEVC takes widths and heights that are multiples of the driver's smallest coding block
//!   (8 × 8 unless the driver lists another).
//! - A stream whose picture size or picture rate is more than the codec's highest level allows
//!   (level 6.2 for H.264 and HEVC, 6.3 for AV1) is refused before VA-API is called. So are an AV1
//!   stream above 300 frames a second, below 16 pixels a side, or at a constant bitrate above
//!   160,000 kbit/s, the most AV1 Main tier allows.
//! - [`Encoder::new`] encodes one gray frame first and takes the parameter sets or the sequence
//!   header from its output; the stream that follows starts again at an IDR picture. An AV1
//!   driver that writes no sequence header gets the record of the one this crate wrote, and a
//!   gray frame that is not a key frame with its coded tiles is an error. A picture whose
//!   parameter sets or sequence header differ from the record is an error. Every AV1 key frame
//!   packet carries the sequence header OBU.
//!
//! Up to four frames are in flight: [`Encoder::encode`] copies a frame into a free surface and
//! submits it, and reads the oldest frame's coded data only when every surface is taken. Reading
//! is the one call that waits for the GPU, and it waits for a frame submitted three frames before.
//! With libva 2.9 or later and a driver that has `vaSyncSurface2`, a frame the GPU has not
//! finished after two seconds is an error.
//!
//! Frames can also stay on the GPU: [`Encoder::on_render_node`] opens the encoder on the render
//! node of the device that made them, [`Encoder::import`] imports an NV12 DMA-BUF as an input
//! surface (`VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2`, one object and one layer of two planes), and
//! [`Encoder::encode_surface`] encodes it without a copy, with at most [`SURFACE_DEPTH`] pictures
//! in flight.

use crate::mf::set_types;
use crate::vaapi_ffi::{self, OpenError, Params, Picture, Session};
use crate::{Codec, annexb, av1, avc, hevc};
pub use crate::{Color, Config, Error, Input, Packet, Rate};

impl From<OpenError> for Error {
    fn from(e: OpenError) -> Error {
        match e {
            OpenError::NoDevice(why) | OpenError::NoEncoder(why) => Error::NoDevice(why),
            OpenError::Unsupported(why) => Error::Unsupported(why),
            OpenError::Busy(why) => Error::Busy(why),
        }
    }
}

/// Whether libva is on this system: 64-bit Linux with `libva.so.2` and `libva-drm.so.2`. The
/// libraries are loaded once per process, so later calls cost nothing.
pub fn driver() -> Result<(), Error> {
    vaapi_ffi::driver().map_err(Error::NoDevice)
}

/// Whether a VA-API driver opens an encoder that writes `codec` for a 256 × 192 stream at 30
/// frames per second. It opens the encoder and closes it again.
pub fn available(codec: Codec) -> Result<(), Error> {
    driver()?;
    // Both sides are multiples of 64, the largest smallest coding block an HEVC driver reports.
    let cfg = Config { codec, input: Input::Nv12, width: 256, height: 192, fps: (30, 1), rate: Rate::Quality(23), keyint: 60, color: Color::Bt709 };
    check(&cfg)?;
    Session::open(&params(&cfg)).map(drop).map_err(Error::from)
}

/// Copy the packed NV12 `frame` of `width` × `height` into `dst`, a surface's mapped image of the
/// coded size `coded` (width, height) whose luma and chroma planes start at `offsets` and step
/// `pitches` bytes a row. The columns and rows past the frame repeat its last column and row.
/// [`Encoder`] copies each frame with it.
pub fn copy_nv12(
    frame: &[u8],
    width: usize,
    height: usize,
    coded: [usize; 2],
    dst: &mut [u8],
    pitches: [usize; 2],
    offsets: [usize; 2],
) -> Result<(), Error> {
    vaapi_ffi::copy_nv12(frame, width, height, coded, dst, pitches, offsets).map_err(Error::Failed)
}

fn params(cfg: &Config) -> Params {
    Params { codec: cfg.codec, width: cfg.width, height: cfg.height, fps: cfg.fps, rate: cfg.rate, gop: cfg.keyint.max(1) }
}

/// The widest and tallest frame this crate sends to a VA-API encoder.
const MAX_SIDE: u32 = 8192;

/// The highest AV1 bitrate, in kbit/s: level 6.3's Main tier limit.
const AV1_MAX_KBPS: u32 = vaapi_ffi::av1::MAX_MAIN_BPS / 1000;

/// Why AV1 has no Annex B packets or parameter sets.
const NO_ANNEX_B: &str = "AV1 is not written in Annex B";

/// Check `cfg` without VA-API: sizes, frame rate, rate and input.
fn check(cfg: &Config) -> Result<(), Error> {
    let bad = |e: String| Err(Error::Unsupported(e));
    let (w, h) = (cfg.width, cfg.height);
    if w == 0 || h == 0 || w % 2 != 0 || h % 2 != 0 {
        return bad(format!("{w}x{h}: the encoder needs even, nonzero dimensions"));
    }
    if w > MAX_SIDE || h > MAX_SIDE {
        return bad(format!("{w}x{h}: the encoders take at most {MAX_SIDE} pixels a side"));
    }
    let min = vaapi_ffi::av1::MIN_SIDE;
    if cfg.codec == Codec::Av1 && (w < min || h < min) {
        return bad(format!("{w}x{h}: the AV1 encoder takes at least {min} pixels a side"));
    }
    if cfg.fps.0 == 0 || cfg.fps.1 == 0 {
        return bad(format!("the frame rate {}/{} is not a rate", cfg.fps.0, cfg.fps.1));
    }
    if !vaapi_ffi::fits_a_level(cfg.codec, w, h, cfg.fps) {
        let (codec, level) = match cfg.codec {
            Codec::H264 => ("H.264", "6.2"),
            Codec::Hevc => ("HEVC", "6.2"),
            Codec::Av1 => ("AV1", "6.3"),
        };
        return bad(format!("{w}x{h} at {}/{} frames per second is more than {codec} level {level} allows", cfg.fps.0, cfg.fps.1));
    }
    if cfg.input != Input::Nv12 {
        return bad("the VA-API encoders take NV12 frames only".into());
    }
    if cfg.color != Color::Bt709 {
        return bad("the VA-API encoders write BT.709 only".into());
    }
    match cfg.rate {
        Rate::Quality(q) if !(1..=51).contains(&q) => bad(format!("the quality level {q} is outside 1 to 51")),
        Rate::Cbr(0) => bad("a bitrate of 0 kbit/s".into()),
        Rate::Cbr(kbps) if kbps > u32::MAX / 1000 => bad(format!("a bitrate of {kbps} kbit/s")),
        Rate::Cbr(kbps) if cfg.codec == Codec::Av1 && kbps > AV1_MAX_KBPS => {
            bad(format!("a bitrate of {kbps} kbit/s is more than AV1 Main tier allows ({AV1_MAX_KBPS} kbit/s)"))
        }
        _ => Ok(()),
    }
}

/// The pictures of a stream: an IDR picture every `keyint` pictures and P pictures between.
#[derive(Clone, Copy)]
struct Gop {
    keyint: u32,
    since_idr: u32,
    idrs: u32,
}

impl Gop {
    fn new(keyint: u32) -> Gop {
        Gop { keyint: keyint.max(1), since_idr: 0, idrs: 0 }
    }

    fn next(&mut self) -> Picture {
        let pic = Picture { idr: self.since_idr == 0, order: self.since_idr, idr_id: (self.idrs % 65536) as u16 };
        self.since_idr += 1;
        if self.since_idr >= self.keyint {
            self.restart();
        }
        pic
    }

    /// Pass the next picture to `send`, and move past it only when `send` succeeds: a picture the
    /// driver refuses is offered again on the next call.
    fn submit<E>(&mut self, send: impl FnOnce(&Picture) -> Result<(), E>) -> Result<(), E> {
        let mut after = *self;
        send(&after.next())?;
        *self = after;
        Ok(())
    }

    /// Make the next picture an IDR picture with a number its neighbor does not have.
    fn restart(&mut self) {
        self.since_idr = 0;
        self.idrs = self.idrs.wrapping_add(1);
    }
}

/// The `avcC` or `hvcC` record made of the parameter sets `sets`.
fn record_of(cfg: &Config, sets: &[Vec<u8>]) -> Result<Vec<u8>, Error> {
    match (cfg.codec, sets) {
        (Codec::H264, [sps, pps]) => avc::avcc(sps, pps),
        (Codec::Hevc, [vps, sps, pps]) => hevc::hvcc(vps, sps, pps, (cfg.width, cfg.height), 8),
        (Codec::Av1, _) => Err(NO_ANNEX_B.into()),
        _ => Err("the encoder returned no parameter sets".into()),
    }
    .map_err(Error::Failed)
}

/// The packet of one coded picture, `data` in Annex B, that went in with `pts` as an IDR picture
/// when `idr` is set. Its parameter sets must be `sets` (SPS and PPS, or VPS, SPS and PPS), the
/// ones in the record; the packet goes out without them. [`Encoder`] makes each H.264 and HEVC
/// packet with it; AV1 is [`Error::Unsupported`] here.
pub fn packet(codec: Codec, sets: &[Vec<u8>], data: &[u8], pts: i64, idr: bool) -> Result<Packet, Error> {
    if codec == Codec::Av1 {
        return Err(Error::Unsupported(NO_ANNEX_B.into()));
    }
    let types = set_types(codec);
    let mut keyframe = false;
    let mut out = Vec::with_capacity(data.len());
    for n in annexb::nals(data) {
        let t = annexb::nal_type(codec, n);
        if let Some(i) = t.and_then(|t| types.iter().position(|&(ty, _)| ty == t))
            && sets.get(i).map(Vec::as_slice) != Some(n)
        {
            let name = types.get(i).map_or("parameter sets", |&(_, name)| name);
            return Err(Error::Failed(format!("the encoder changed its {name}")));
        }
        let (dropped, key) = match (codec, t) {
            (_, None) | (Codec::Av1, _) => (true, false),
            (Codec::H264, Some(t)) => (matches!(t, 7..=9), t == 5),
            (Codec::Hevc, Some(t)) => (matches!(t, 32..=37), (16..=21).contains(&t)),
        };
        keyframe |= key;
        if !dropped {
            let len = u32::try_from(n.len()).map_err(|_| Error::Failed("a NAL unit longer than 4 GiB".into()))?;
            out.extend_from_slice(&len.to_be_bytes());
            out.extend_from_slice(n);
        }
    }
    if out.is_empty() {
        return Err(Error::Failed("the encoder produced no picture data".into()));
    }
    if idr && !keyframe {
        return Err(Error::Failed("the encoder wrote no IDR picture where one was asked for".into()));
    }
    Ok(Packet { data: out, pts, keyframe })
}

/// How an NV12 picture lies in a DMA-BUF that [`Encoder::import`] takes: the width and height of
/// the image in it, the buffer's size, the DRM format modifier of its layout, the offset and row
/// pitch of its luma and chroma planes, and the bytes of each plane as the exporting driver
/// reports them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PrimeFrame {
    pub width: u32,
    pub height: u32,
    pub size: u64,
    pub modifier: u64,
    pub offsets: [u32; 2],
    pub pitches: [u32; 2],
    pub plane_sizes: [u64; 2],
}

/// Pictures in DMA-BUFs ([`Encoder::encode_surface`]) in flight at a time. The caller's buffers
/// stay with the encoder until their packets come out, so this is fewer than the three buffers of
/// a graphics export ring, and the compositor always has one to write.
pub const SURFACE_DEPTH: usize = 2;

/// Keys [`Encoder::import`] takes: 0 up to this.
pub const IMPORT_KEYS: usize = vaapi_ffi::IMPORTS;

/// The `/dev/dri/renderD*` node whose device number (`st_rdev`) is `dev`.
pub fn render_node_with(dev: u64) -> Result<String, Error> {
    let nodes = vaapi_ffi::render_nodes().map_err(Error::NoDevice)?;
    vaapi_ffi::node_with(dev, nodes).ok_or_else(|| Error::NoDevice(format!("no render node is the device {:#x}", dev)))
}

/// The AV1 stream of the gray frame's temporal unit `data`, or of `ours`, the sequence header OBU
/// the session wrote, when the driver wrote none into `data`. `data` must be a key frame with its
/// coded tiles.
fn av1_stream(data: &[u8], ours: &[u8]) -> Result<av1::Stream, Error> {
    let written = av1::obus(data).map_err(Error::Failed)?.iter().any(|o| o.kind == av1::OBU_SEQUENCE_HEADER);
    let stream = av1::Stream::new(if written { data } else { ours }, 8).map_err(Error::Failed)?;
    av1_packet(&stream, data, 0, true)?;
    Ok(stream)
}

/// The packet of the AV1 temporal unit `data` of `stream` that went in with `pts` as a key frame
/// when `idr` is set. The unit must hold coded tiles: a frame OBU or a tile group OBU that is not
/// empty. A key frame packet starts with the stream's sequence header OBU when the driver wrote
/// none.
fn av1_packet(stream: &av1::Stream, data: &[u8], pts: i64, idr: bool) -> Result<Packet, Error> {
    let (data, keyframe) = stream.sample(data).map_err(Error::Failed)?;
    if idr && !keyframe {
        return Err(Error::Failed("the encoder wrote no key frame where one was asked for".into()));
    }
    let (tiles, sequence) = av1::obus(&data).map_err(Error::Failed)?.iter().fold((false, false), |(tiles, sequence), o| {
        let coded = matches!(o.kind, av1::OBU_FRAME | av1::OBU_TILE_GROUP) && !o.payload.is_empty();
        (tiles || coded, sequence || o.kind == av1::OBU_SEQUENCE_HEADER)
    });
    if !tiles {
        return Err(Error::Failed("the encoder wrote a frame header without its coded tiles".into()));
    }
    if keyframe && !sequence {
        let mut with = Vec::with_capacity(data.len().saturating_add(32));
        stream.write_sequence_header(&mut with);
        with.extend_from_slice(&data);
        return Ok(Packet { data: with, pts, keyframe });
    }
    Ok(Packet { data, pts, keyframe })
}

/// A VA-API hardware encoder.
pub struct Encoder {
    session: Session,
    cfg: Config,
    record: Vec<u8>,
    sets: Vec<Vec<u8>>,
    /// For AV1.
    av1: Option<av1::Stream>,
    gop: Gop,
    /// The coded data of the frame being read, kept between frames so reading allocates nothing.
    coded: Vec<u8>,
    /// Packets that came out during a call that then failed, returned first by the next call.
    kept: Vec<Packet>,
}

/// The packets of a call, `packets`, once it has run (`done`): returned on success, else kept in
/// `kept` for the next call, so a packet that came out before the error is not lost.
fn settle(kept: &mut Vec<Packet>, packets: Vec<Packet>, done: Result<(), Error>) -> Result<Vec<Packet>, Error> {
    match done {
        Ok(()) => Ok(packets),
        Err(e) => {
            *kept = packets;
            Err(e)
        }
    }
}

/// Whether the picture under `key` can be encoded with the timestamp `pts`: a buffer must be
/// `imported` there, and the timestamp must not be negative.
fn check_surface(imported: bool, key: usize, pts: i64) -> Result<(), Error> {
    if pts < 0 {
        return Err(Error::Failed(format!("the timestamp {pts} is negative")));
    }
    if !imported {
        return Err(Error::Failed(format!("nothing was imported under {key}")));
    }
    Ok(())
}

impl Encoder {
    /// Open an encoder for `cfg`, or say why this system cannot run it.
    pub fn new(cfg: &Config) -> Result<Encoder, Error> {
        check(cfg)?;
        let session = Session::open(&params(cfg))?;
        Encoder::start(cfg, session)
    }

    /// Open an encoder for `cfg` on the render node whose device number (`st_rdev`) is `dev`
    /// only: the GPU whose DMA-BUFs it imports. No such node is [`Error::NoDevice`].
    pub fn on_render_node(cfg: &Config, dev: u64) -> Result<Encoder, Error> {
        check(cfg)?;
        let node = render_node_with(dev)?;
        let session = Session::open_on(&params(cfg), &node)?;
        Encoder::start(cfg, session)
    }

    fn start(cfg: &Config, mut session: Session) -> Result<Encoder, Error> {
        let mut gop = Gop::new(cfg.keyint);
        // The gray frame and the buffer for its coded data are allocated fallibly: an 8192 × 8192
        // stream needs 96 MiB for each.
        let luma = (cfg.width as usize).saturating_mul(cfg.height as usize);
        let size = luma.saturating_add(luma / 2);
        let no_memory = |e| Error::Failed(format!("no memory for a {}x{} frame: {e}", cfg.width, cfg.height));
        let mut gray = Vec::new();
        gray.try_reserve_exact(size).map_err(no_memory)?;
        gray.resize(luma, 16u8);
        gray.resize(size, 128u8);
        session.submit(&gray, &gop.next(), (0, true)).map_err(Error::Failed)?;
        let mut coded = Vec::new();
        coded.try_reserve_exact(size).map_err(no_memory)?;
        if session.collect(&mut coded).map_err(Error::Failed)?.is_none() {
            return Err(Error::Failed("the encoder returned no frame".into()));
        }
        let (record, sets, av1) = if cfg.codec == Codec::Av1 {
            let stream = av1_stream(&coded, session.sequence_obu())?;
            (stream.record().to_vec(), Vec::new(), Some(stream))
        } else {
            let sets = annexb::parameter_sets(cfg.codec, &coded, set_types(cfg.codec)).map_err(Error::Failed)?;
            (record_of(cfg, &sets)?, sets, None)
        };
        gop.restart();
        Ok(Encoder { session, cfg: *cfg, record, sets, av1, gop, coded, kept: Vec::new() })
    }

    /// The `avcC` (H.264), `hvcC` (HEVC) or `av1C` (AV1) record a container stores with the track.
    pub fn codec_private(&self) -> &[u8] {
        &self.record
    }

    /// The settings the encoder runs with.
    pub fn config(&self) -> &Config {
        &self.cfg
    }

    /// Encode `frame` (NV12 of the configured size) with the timestamp `pts`, which must not be
    /// negative. Returns the packets that came out, oldest first. Packets that came out during a
    /// call that then failed are returned first by the next call that succeeds.
    pub fn encode(&mut self, frame: &[u8], pts: i64) -> Result<Vec<Packet>, Error> {
        let expected = Input::Nv12.frame_bytes(self.cfg.width, self.cfg.height);
        if frame.len() != expected {
            return Err(Error::Failed(format!("a frame of {} bytes is not an NV12 frame of {}x{}", frame.len(), self.cfg.width, self.cfg.height)));
        }
        if pts < 0 {
            return Err(Error::Failed(format!("the timestamp {pts} is negative")));
        }
        let mut packets = std::mem::take(&mut self.kept);
        let done = self.encode_into(frame, pts, &mut packets);
        settle(&mut self.kept, packets, done)
    }

    fn encode_into(&mut self, frame: &[u8], pts: i64, packets: &mut Vec<Packet>) -> Result<(), Error> {
        if self.session.full() {
            self.take(packets)?;
        }
        let session = &mut self.session;
        self.gop.submit(|pic| session.submit(frame, pic, (pts, pic.idr))).map_err(Error::Failed)
    }

    /// Import the NV12 picture in the DMA-BUF `fd`, laid out as `frame` says, under `key` (below
    /// [`IMPORT_KEYS`]) for [`Encoder::encode_surface`]. The image in the buffer holds the picture
    /// at its top left and is at least the coded size: for H.264 the configured size rounded up to
    /// multiples of 16, for HEVC and AV1 the configured size. The surface has the image's size. libva holds its
    /// own reference to the buffer afterward, so the caller may close `fd`; it must not free the
    /// memory while the encoder exists. A layout whose planes do not fit the buffer, a key already
    /// imported and a driver that refuses the buffer are errors.
    pub fn import(&mut self, key: usize, fd: i32, frame: &PrimeFrame) -> Result<(), Error> {
        self.session.import(key, fd, frame).map_err(Error::Failed)
    }

    /// Whether a buffer was imported under `key`.
    pub fn imported(&self, key: usize) -> bool {
        self.session.imported(key)
    }

    /// Encode the picture in the buffer imported under `key` with the timestamp `pts`, which must
    /// not be negative, without copying it. Returns the packets that came out, oldest first, one per
    /// picture in the order they went in. At most [`SURFACE_DEPTH`] pictures are in flight: once a
    /// picture's packet has come out, the encoder no longer reads its buffer. Packets that came out
    /// during a call that then failed are returned first by the next call that succeeds.
    pub fn encode_surface(&mut self, key: usize, pts: i64) -> Result<Vec<Packet>, Error> {
        check_surface(self.session.imported(key), key, pts)?;
        let mut packets = std::mem::take(&mut self.kept);
        let done = self.encode_surface_into(key, pts, &mut packets);
        settle(&mut self.kept, packets, done)
    }

    fn encode_surface_into(&mut self, key: usize, pts: i64, packets: &mut Vec<Packet>) -> Result<(), Error> {
        while self.session.in_flight() >= SURFACE_DEPTH || self.session.full() {
            if !self.take(packets)? {
                break;
            }
        }
        let session = &mut self.session;
        self.gop.submit(|pic| session.submit_imported(key, pic, (pts, pic.idr))).map_err(Error::Failed)
    }

    /// Whether [`Encoder::encode_surface`] takes a picture now without waiting for the GPU: fewer
    /// than [`SURFACE_DEPTH`] pictures are in flight, or the oldest one has been coded. With a
    /// driver that has no `vaSyncSurface2` the encoder cannot tell without waiting, and this is
    /// `true`.
    pub fn surface_ready(&mut self) -> bool {
        if self.session.in_flight() < SURFACE_DEPTH && !self.session.full() {
            return true;
        }
        self.session.oldest_coded() != Some(false)
    }

    /// The packets kept from a call that failed, which the next call would return first, for a
    /// caller that stops after the error.
    pub fn take_kept(&mut self) -> Vec<Packet> {
        std::mem::take(&mut self.kept)
    }

    /// Wait for every picture in flight without returning its packet, for an encoder that stops.
    /// `false` when one did not finish: the encoder may then still read the buffers of its
    /// pictures, and it is left open when dropped.
    pub fn wait_idle(&mut self) -> bool {
        self.session.wait_all()
    }

    /// End the stream: every frame still inside comes out, after the packets kept from a call that
    /// failed. A frame that cannot be read is an error; the packets before it are kept for the next
    /// call, and the frames after it stay inside, each with its own timestamp.
    pub fn flush(&mut self) -> Result<Vec<Packet>, Error> {
        let mut packets = std::mem::take(&mut self.kept);
        packets.reserve(vaapi_ffi::DEPTH);
        let done = loop {
            match self.take(&mut packets) {
                Ok(true) => {}
                Ok(false) => break Ok(()),
                Err(e) => break Err(e),
            }
        };
        settle(&mut self.kept, packets, done)
    }

    /// Read the oldest frame in flight into `packets`; `false` when none is in flight. The
    /// session gives each frame back with the timestamp it went in with, so a frame that fails to
    /// read leaves the later frames' timestamps as they were.
    fn take(&mut self, packets: &mut Vec<Packet>) -> Result<bool, Error> {
        self.coded.clear();
        let Some((pts, idr)) = self.session.collect(&mut self.coded).map_err(Error::Failed)? else { return Ok(false) };
        packets.push(match &self.av1 {
            Some(stream) => av1_packet(stream, &self.coded, pts, idr)?,
            None => packet(self.cfg.codec, &self.sets, &self.coded, pts, idr)?,
        });
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vaapi_ffi::abi::*;
    use crate::vaapi_ffi::{
        Blocks, Control, Imports, Slots, Waited, control, copy_nv12, frame_rate, h264_level, h264_picture, h264_sequence, h264_slice, hevc_blocks,
        hevc_level, hevc_picture, hevc_sequence, hevc_slice, open_error, rate_buffers, waited,
    };

    fn cfg(codec: Codec) -> Config {
        Config { codec, input: Input::Nv12, width: 256, height: 144, fps: (30, 1), rate: Rate::Quality(23), keyint: 60, color: Color::Bt709 }
    }

    fn p(codec: Codec, width: u32, height: u32, fps: (u32, u32)) -> Params {
        Params { codec, width, height, fps, rate: Rate::Quality(23), gop: 120 }
    }

    const SPS: &[u8] = &[0x67, 1];
    const PPS: &[u8] = &[0x68, 2];
    const IDR: &[u8] = &[0x65, 3];
    const P: &[u8] = &[0x41, 4];

    fn annex_b(nals: &[&[u8]]) -> Vec<u8> {
        nals.iter().flat_map(|n| [&[0, 0, 0, 1][..], n].concat()).collect()
    }

    #[test]
    fn configurations_the_encoder_cannot_take_are_refused_before_va_api() {
        let ok = cfg(Codec::Hevc);
        assert_eq!(check(&ok), Ok(()));
        for largest in [(Codec::Hevc, (60, 1)), (Codec::H264, (120, 1)), (Codec::Av1, (120, 1))] {
            let c = Config { codec: largest.0, width: 7680, height: 4320, fps: largest.1, ..ok };
            assert_eq!(check(&c), Ok(()), "{c:?} fits the highest level");
        }
        assert_eq!(check(&Config { codec: Codec::Av1, width: 8192, height: 4352, fps: (120, 1), ..ok }), Ok(()), "AV1 level 6.3");
        let av1 = cfg(Codec::Av1);
        for fits in [
            Config { width: 16, height: 16, ..av1 },
            Config { width: 160, height: 120, fps: (300, 1), ..av1 },
            Config { rate: Rate::Cbr(160_000), ..av1 },
            Config { rate: Rate::Cbr(160_001), ..ok },
            Config { width: 14, ..ok },
        ] {
            assert_eq!(check(&fits), Ok(()), "{fits:?}");
        }
        for bad in [
            Config { width: 255, ..ok },
            Config { height: 0, ..ok },
            Config { width: 8194, ..ok },
            Config { width: 8192, height: 8192, ..ok },
            Config { width: 8192, height: 4352, fps: (121, 1), ..ok },
            Config { width: 7680, height: 4320, fps: (130, 1), ..ok },
            Config { codec: Codec::H264, width: 8192, height: 8192, ..ok },
            Config { codec: Codec::H264, width: 7680, height: 4320, fps: (240, 1), ..ok },
            Config { fps: (30, 0), ..ok },
            Config { fps: (0, 1), ..ok },
            Config { input: Input::P010, ..ok },
            Config { color: Color::Hlg, ..ok },
            Config { color: Color::Pq { mastering: None, light: None }, ..ok },
            Config { rate: Rate::Quality(0), ..ok },
            Config { rate: Rate::Quality(52), ..ok },
            Config { rate: Rate::Cbr(0), ..ok },
            Config { rate: Rate::Cbr(u32::MAX / 1000 + 1), ..ok },
            Config { codec: Codec::Av1, width: 8192, height: 4352, fps: (121, 1), ..ok },
            Config { codec: Codec::Av1, width: 8192, height: 8192, ..ok },
            Config { codec: Codec::Av1, width: 255, ..ok },
            Config { codec: Codec::Av1, input: Input::P010, ..ok },
            Config { width: 14, ..av1 },
            Config { height: 14, ..av1 },
            Config { width: 160, height: 120, fps: (301, 1), ..av1 },
            Config { rate: Rate::Cbr(160_001), ..av1 },
        ] {
            assert!(matches!(check(&bad), Err(Error::Unsupported(_))), "{bad:?}");
            assert!(matches!(Encoder::new(&bad), Err(Error::Unsupported(_))), "{bad:?} reached VA-API");
        }
        let over = check(&Config { codec: Codec::Av1, width: 7680, height: 4320, fps: (130, 1), ..ok });
        assert!(matches!(&over, Err(Error::Unsupported(why)) if why.contains("AV1 level 6.3")), "{over:?}");
        assert!(matches!(packet(Codec::Av1, &[], &[0x12, 0], 0, true), Err(Error::Unsupported(_))), "AV1 has no Annex B packets");
    }

    #[test]
    fn av1_packets_carry_the_sizes_and_keep_the_sequence_header_in_the_record() {
        let ours = vaapi_ffi::av1::sequence_header(256, 144, 0);
        let tiles = vaapi_ffi::av1::Tiles::of(256, 144, (30, 1), u32::MAX).unwrap();
        let tools = vaapi_ffi::av1::tools(VA_ATTRIB_NOT_SUPPORTED, VA_ATTRIB_NOT_SUPPORTED, VA_ATTRIB_NOT_SUPPORTED).unwrap();
        let key = vaapi_ffi::av1::frame_header(&tiles, &tools, &Picture { idr: true, order: 0, idr_id: 0 }, Control::Cqp(23)).obu;
        let inter = vaapi_ffi::av1::frame_header(&tiles, &tools, &Picture { idr: false, order: 1, idr_id: 0 }, Control::Cqp(23)).obu;
        // A tile group OBU of three bytes.
        let tile_group = [(4 << 3) | 0x02, 3, 0xaa, 0xbb, 0xcc];
        let delimiter = [0x12, 0];

        // A driver that writes the sequence header, as most do, and one that writes none.
        let frame = [&key[..], &tile_group[..]].concat();
        let written = [&delimiter[..], &ours[..], &frame[..]].concat();
        let stream = av1_stream(&written, &[]).unwrap();
        assert_eq!(stream.record(), av1_stream(&frame, &ours).unwrap().record());
        assert_eq!(stream.sequence_header().max_width, 256);
        assert!(av1_stream(&frame, &[]).is_err(), "no sequence header anywhere");

        let k = av1_packet(&stream, &written, 7, true).unwrap();
        assert_eq!((k.pts, k.keyframe), (7, true));
        // The delimiter is left out, and the frame header's 4-byte size becomes 1 byte.
        let short_key = [&key[..1], &[(key.len() - 5) as u8][..], &key[5..]].concat();
        assert_eq!(k.data, [&ours[..], &short_key[..], &tile_group[..]].concat());
        let later = [&inter[..], &tile_group[..]].concat();
        let p = av1_packet(&stream, &later, 8, false).unwrap();
        assert_eq!((p.pts, p.keyframe), (8, false));
        assert!(av1_packet(&stream, &later, 9, true).is_err(), "no key frame where one was asked for");
        let other = vaapi_ffi::av1::sequence_header(256, 144, 4);
        assert!(av1_packet(&stream, &[&other[..], &frame[..]].concat(), 10, true).is_err(), "a changed sequence header");
        assert!(av1_packet(&stream, &delimiter, 11, false).is_err(), "no picture data");

        // A key frame the driver wrote without the sequence header gets the stream's.
        let bare = av1_packet(&stream, &[&delimiter[..], &frame[..]].concat(), 12, true).unwrap();
        assert_eq!((bare.keyframe, bare.data), (true, k.data.clone()));
        assert_eq!(p.data, [&inter[..1], &[(inter.len() - 5) as u8][..], &inter[5..], &tile_group[..]].concat(), "inter frames stay as written");
        // A frame header without its tile group is no coded picture.
        assert!(av1_packet(&stream, &[&ours[..], &key[..]].concat(), 13, true).is_err(), "a key frame header alone");
        assert!(av1_packet(&stream, &key, 13, true).is_err(), "a key frame header alone, without the sequence header");
        assert!(av1_packet(&stream, &inter, 13, false).is_err(), "an inter frame header alone");
        // A frame OBU: the key frame header's payload followed by the three bytes of tile data.
        let frame_payload = [&key[5..], &[0xaa, 0xbb, 0xcc][..]].concat();
        let combined = [&ours[..], &[(6 << 3) | 0x02, u8::try_from(frame_payload.len()).unwrap()][..], &frame_payload[..]].concat();
        let c = av1_packet(&stream, &combined, 14, true).unwrap();
        assert_eq!((c.keyframe, c.data), (true, combined), "a frame OBU holds its tiles");
        // A tile group OBU of no bytes holds no tiles.
        let empty_group = [(4 << 3) | 0x02, 0];
        assert!(av1_packet(&stream, &[&ours[..], &key[..], &empty_group[..]].concat(), 15, true).is_err(), "an empty tile group");
        assert!(av1_packet(&stream, &[&ours[..], &[(6 << 3) | 0x02, 0][..]].concat(), 15, true).is_err(), "an empty frame OBU");
    }

    #[test]
    fn the_gray_frame_must_be_a_key_frame_with_its_tiles() {
        let ours = vaapi_ffi::av1::sequence_header(256, 144, 0);
        let tiles = vaapi_ffi::av1::Tiles::of(256, 144, (30, 1), u32::MAX).unwrap();
        let tools = vaapi_ffi::av1::tools(VA_ATTRIB_NOT_SUPPORTED, VA_ATTRIB_NOT_SUPPORTED, VA_ATTRIB_NOT_SUPPORTED).unwrap();
        let inter = vaapi_ffi::av1::frame_header(&tiles, &tools, &Picture { idr: false, order: 1, idr_id: 0 }, Control::Cqp(23)).obu;
        let key = vaapi_ffi::av1::frame_header(&tiles, &tools, &Picture { idr: true, order: 0, idr_id: 0 }, Control::Cqp(23)).obu;
        let tile_group = [(4 << 3) | 0x02, 3, 0xaa, 0xbb, 0xcc];
        assert!(av1_stream(&[&ours[..], &inter[..], &tile_group[..]].concat(), &ours).is_err(), "an inter frame");
        assert!(av1_stream(&ours, &ours).is_err(), "a sequence header alone");
        assert!(av1_stream(&[&ours[..], &key[..]].concat(), &ours).is_err(), "a key frame header without its tiles");
        assert!(av1_stream(&[&ours[..], &key[..], &[(4 << 3) | 0x02, 0][..]].concat(), &ours).is_err(), "a key frame with an empty tile group");
        assert!(av1_stream(&[&key[..], &tile_group[..]].concat(), &ours).is_ok(), "a key frame without the sequence header takes ours");
    }

    /// With pictures A and B in flight, submitting C reads A's packet first; when C's submission
    /// then fails, A's packet comes out of the next call, once.
    #[test]
    fn a_packet_read_before_a_failed_submission_comes_out_of_the_next_call() {
        let packet = |pts| Packet { data: vec![1], pts, keyframe: false };
        let mut kept = Vec::new();
        let failed = settle(&mut kept, vec![packet(0)], Err(Error::Failed("vaEndPicture failed".into())));
        assert!(failed.is_err());
        assert_eq!(kept.iter().map(|p| p.pts).collect::<Vec<_>>(), vec![0], "A's packet is kept");
        let mut next = std::mem::take(&mut kept);
        next.push(packet(1));
        let out = settle(&mut kept, next, Ok(())).unwrap();
        assert_eq!(out.iter().map(|p| p.pts).collect::<Vec<_>>(), vec![0, 1]);
        assert!(kept.is_empty(), "nothing is returned twice");
    }

    #[test]
    fn an_idr_picture_comes_every_keyint_pictures_and_neighbors_have_other_numbers() {
        let mut g = Gop::new(3);
        let pics: Vec<_> = (0..7).map(|_| g.next()).collect();
        assert_eq!(
            pics.iter().map(|p| (p.idr, p.order)).collect::<Vec<_>>(),
            [(true, 0), (false, 1), (false, 2), (true, 0), (false, 1), (false, 2), (true, 0)]
        );
        assert_eq!([pics[0].idr_id, pics[3].idr_id, pics[6].idr_id], [0, 1, 2]);
        let mut g = Gop::new(60);
        let gray = g.next();
        g.restart();
        let first = g.next();
        assert!(first.idr && first.order == 0 && first.idr_id != gray.idr_id, "the stream starts again at a new IDR picture");
        let mut every = Gop::new(0);
        assert!((0..3).all(|_| every.next().idr), "an interval of 0 or 1 makes every picture an IDR picture");
    }

    /// A picture the driver refuses does not use up its place in the stream: the next try gets
    /// the same picture.
    #[test]
    fn a_refused_picture_is_offered_again() {
        let mut g = Gop::new(60);
        let refused = g.submit(|_| Err::<(), _>("refused"));
        assert_eq!(refused, Err("refused"));
        let mut sent = Vec::new();
        for _ in 0..2 {
            assert_eq!(
                g.submit(|pic| {
                    sent.push((pic.idr, pic.order));
                    Ok::<_, ()>(())
                }),
                Ok(())
            );
        }
        assert_eq!(sent, [(true, 0), (false, 1)], "the first picture is still the IDR picture");
    }

    #[test]
    fn quality_is_constant_qp_or_a_variable_bitrate_and_bitrate_is_constant() {
        assert_eq!(control(Rate::Quality(23), VA_RC_CQP | VA_RC_CBR, 9), Ok(Control::Cqp(23)));
        assert_eq!(control(Rate::Quality(23), VA_RC_VBR | VA_RC_CBR, 9), Ok(Control::Vbr(9)));
        assert!(control(Rate::Quality(23), VA_RC_CBR, 9).is_err());
        assert_eq!(control(Rate::Cbr(6000), VA_RC_CBR, 9), Ok(Control::Cbr(6_000_000)));
        assert!(control(Rate::Cbr(6000), VA_RC_CQP | VA_RC_VBR, 9).is_err());
        assert!(control(Rate::Cbr(6000), VA_ATTRIB_NOT_SUPPORTED, 9).is_err(), "no rate control attribute");
        assert_eq!(control(Rate::Cbr(u32::MAX / 1000), VA_RC_CBR, 9), Ok(Control::Cbr(u32::MAX / 1000 * 1000)));
        let nominal = vaapi_ffi::nominal_bitrate(&p(Codec::H264, 1920, 1080, (60, 1)));
        assert_eq!(nominal, 12_441_600);
        let fast = vaapi_ffi::nominal_bitrate(&p(Codec::Hevc, 4096, 4096, (240, 1)));
        assert_eq!(fast, 240_000_000, "at most the bitrate HEVC level 6.2 Main tier takes");
        assert_eq!(hevc_level(4096, 4096, (240, 1), fast), 186);
        assert_eq!(vaapi_ffi::nominal_bitrate(&p(Codec::H264, 8192, 4320, (240, 1))), 800_000_000);
    }

    #[test]
    fn levels_take_the_picture_size_rate_and_bitrate() {
        assert_eq!(h264_level(80 * 45, (30, 1), 0, true), 31, "720p30");
        assert_eq!(h264_level(120 * 68, (60, 1), 0, true), 42, "1080p60");
        assert_eq!(h264_level(240 * 135, (60, 1), 0, true), 52, "2160p60");
        assert_eq!(h264_level(120 * 68, (30, 1), 60_000_000, true), 41, "1080p30 at 60 Mbit/s fits 4.1's High profile bitrate");
        assert_eq!(h264_level(120 * 68, (30, 1), 60_000_000, false), 50, "Main profile's 4.1 and 4.2 allow 50 Mbit/s");
        assert_eq!(h264_level(120 * 68, (30, 1), 50_000_000, false), 41);
        assert_eq!(h264_level(u64::MAX, (u32::MAX, 1), u32::MAX, true), 62);
        assert_eq!(hevc_level(1920, 1080, (60, 1), 0), 123);
        assert_eq!(hevc_level(3840, 2160, (60, 1), 0), 153);
        assert_eq!(hevc_level(1280, 720, (30, 1), 0), 93);
        assert_eq!(hevc_level(8192, 8192, (240, 1), u32::MAX), 186);
    }

    #[test]
    fn frame_rates_pack_into_the_framerate_word() {
        assert_eq!(frame_rate((60, 1)), 60);
        assert_eq!(frame_rate((30000, 1001)), 1001 << 16 | 30000);
        assert_eq!(frame_rate((120_000, 2)), 60_000, "reduced to a whole rate");
        assert_eq!(frame_rate((60_000, 1001)), 1001 << 16 | 60_000);
        assert_eq!(frame_rate((120_000, 1001)), 342 << 16 | 40999, "the closest fraction with 16-bit terms");
        assert_eq!(frame_rate((100_001, 3)), 1 << 16 | 33334);
        assert_eq!(frame_rate((1, 100_000)), 65535 << 16 | 1, "a rate below 1/65535 is its smallest fraction");
        assert_eq!(frame_rate((u32::MAX, 1)), 0xffff, "a whole rate wider than 16 bits would read as a fraction");
    }

    #[test]
    fn hevc_block_sizes_come_from_the_driver_or_the_defaults() {
        assert_eq!(hevc_blocks(VA_ATTRIB_NOT_SUPPORTED), Blocks { ctb: 5, min_cb: 3, min_tb: 2, max_tb: 5, depth_inter: 3, depth_intra: 3 });
        // 64 × 64 coding tree blocks, 8 × 8 coding blocks, transforms 4 × 4 to 32 × 32, depth 2.
        let value = 3 | 3 << 6 | 2 << 10 | 2 << 14;
        assert_eq!(hevc_blocks(value), Blocks { ctb: 6, min_cb: 3, min_tb: 2, max_tb: 5, depth_inter: 2, depth_intra: 2 });
    }

    #[test]
    fn h264_parameters_describe_one_slice_of_ip_pictures() {
        let params = p(Codec::H264, 1920, 1080, (60, 1));
        let seq = h264_sequence(&params, VAProfileH264High, Control::Cqp(23));
        assert_eq!((seq.picture_width_in_mbs, seq.picture_height_in_mbs, seq.level_idc), (120, 68, 42));
        let p30 = p(Codec::H264, 1920, 1080, (30, 1));
        assert_eq!(h264_sequence(&p30, VAProfileH264High, Control::Cbr(60_000_000)).level_idc, 41);
        assert_eq!(h264_sequence(&p30, VAProfileH264Main, Control::Cbr(60_000_000)).level_idc, 50, "the level follows the profile");
        assert_eq!((seq.frame_cropping_flag, seq.frame_crop_right_offset, seq.frame_crop_bottom_offset), (1, 0, 4), "1088 rows cropped to 1080");
        assert_eq!((seq.intra_period, seq.intra_idr_period, seq.ip_period, seq.max_num_ref_frames), (120, 120, 1, 1));
        assert_eq!(seq.seq_fields, 1 | 1 << 2 | 1 << 5 | 12 << 6 | 12 << 12);
        assert_eq!(h264_sequence(&p(Codec::H264, 1280, 720, (30, 1)), VAProfileH264High, Control::Cqp(23)).frame_cropping_flag, 0);
        assert_eq!(seq.bits_per_second, 0);
        assert_eq!(h264_sequence(&params, VAProfileH264High, Control::Cbr(6_000_000)).bits_per_second, 6_000_000);

        let idr = Picture { idr: true, order: 0, idr_id: 1 };
        let pic = h264_picture(&idr, VAProfileH264High, Control::Cqp(23), 10, 9, 5);
        assert_eq!((pic.CurrPic.picture_id, pic.coded_buf, pic.frame_num, pic.pic_init_qp), (10, 5, 0, 23));
        assert_eq!(pic.pic_fields, 1 | 1 << 1 | 1 << 3 | 1 << 8 | 1 << 9, "IDR, reference, CABAC, 8x8 transform, deblocking control");
        let main = h264_picture(&idr, VAProfileH264Main, Control::Cqp(23), 10, 9, 5);
        assert_eq!(main.pic_fields, 1 | 1 << 1 | 1 << 3 | 1 << 9, "no 8x8 transform in Main");
        assert!(pic.ReferenceFrames.iter().all(|r| r.picture_id == VA_INVALID_SURFACE));
        let slice = h264_slice(&idr, 8160, 9);
        assert_eq!((slice.slice_type, slice.num_macroblocks, slice.idr_pic_id, slice.pic_order_cnt_lsb), (2, 8160, 1, 0));
        assert!(slice.RefPicList0.iter().all(|r| r.picture_id == VA_INVALID_SURFACE));

        let p5 = Picture { idr: false, order: 5, idr_id: 1 };
        let pic = h264_picture(&p5, VAProfileH264ConstrainedBaseline, Control::Cbr(1000), 11, 10, 6);
        assert_eq!((pic.frame_num, pic.pic_init_qp, pic.CurrPic.TopFieldOrderCnt), (5, 26, 10));
        assert_eq!(pic.pic_fields, 1 << 1 | 1 << 9, "no CABAC or 8x8 transform in Constrained Baseline");
        assert_eq!((pic.ReferenceFrames[0].picture_id, pic.ReferenceFrames[0].frame_idx, pic.ReferenceFrames[0].TopFieldOrderCnt), (10, 4, 8));
        assert_eq!(pic.ReferenceFrames[0].flags, VA_PICTURE_H264_SHORT_TERM_REFERENCE);
        let slice = h264_slice(&p5, 8160, 10);
        assert_eq!((slice.slice_type, slice.pic_order_cnt_lsb, slice.RefPicList0[0].picture_id), (0, 10, 10));
        assert_eq!(slice.RefPicList1[0].picture_id, VA_INVALID_SURFACE);
        let late = h264_slice(&Picture { idr: false, order: 40_000, idr_id: 0 }, 1, 1);
        assert_eq!(late.pic_order_cnt_lsb, 14464, "the order count wraps at 16 bits");
    }

    #[test]
    fn hevc_parameters_describe_one_slice_of_ip_pictures() {
        let params = p(Codec::Hevc, 1920, 1080, (60, 1));
        let b = hevc_blocks(VA_ATTRIB_NOT_SUPPORTED);
        let seq = hevc_sequence(&params, b, Control::Cqp(23));
        assert_eq!((seq.general_profile_idc, seq.general_level_idc, seq.general_tier_flag), (1, 123, 0));
        assert_eq!((seq.pic_width_in_luma_samples, seq.pic_height_in_luma_samples), (1920, 1080));
        assert_eq!((seq.log2_min_luma_coding_block_size_minus3, seq.log2_diff_max_min_luma_coding_block_size), (0, 2));
        assert_eq!((seq.log2_min_transform_block_size_minus2, seq.log2_diff_max_min_transform_block_size), (0, 3));
        assert_eq!(seq.seq_fields, 1 | 1 << 16, "4:2:0, low delay");

        let idr = Picture { idr: true, order: 0, idr_id: 0 };
        let pic = hevc_picture(&idr, Control::Cqp(23), 10, 9, 5);
        assert_eq!((pic.nal_unit_type, pic.pic_init_qp, pic.coded_buf, pic.collocated_ref_pic_index), (19, 23, 5, 0xff));
        assert_eq!(pic.pic_fields, 1 | 1 << 1 | 1 << 4, "IDR, intra, reference");
        assert!(pic.reference_frames.iter().all(|r| r.picture_id == VA_INVALID_SURFACE));
        let slice = hevc_slice(&idr, 510, 9);
        assert_eq!((slice.slice_type, slice.num_ctu_in_slice, slice.max_num_merge_cand), (2, 510, 5));
        assert_eq!(slice.slice_fields & 1, 1, "the one slice is the last one");

        let p7 = Picture { idr: false, order: 7, idr_id: 0 };
        let pic = hevc_picture(&p7, Control::Vbr(1000), 11, 10, 6);
        assert_eq!((pic.nal_unit_type, pic.pic_init_qp, pic.decoded_curr_pic.pic_order_cnt), (1, 26, 7));
        assert_eq!(pic.pic_fields, 2 << 1 | 1 << 4 | 1 << 9, "P, reference, QP changes within the picture");
        assert_eq!((pic.reference_frames[0].picture_id, pic.reference_frames[0].pic_order_cnt), (10, 6));
        let slice = hevc_slice(&p7, 510, 10);
        assert_eq!((slice.slice_type, slice.ref_pic_list0[0].picture_id, slice.ref_pic_list0[1].picture_id), (1, 10, VA_INVALID_SURFACE));
    }

    #[test]
    fn rate_controlled_streams_get_a_one_second_buffer() {
        assert!(rate_buffers(Control::Cqp(23)).is_none());
        let (rc, hrd) = rate_buffers(Control::Cbr(8_000_000)).unwrap();
        assert_eq!(
            (rc.type_, rc.data.bits_per_second, rc.data.target_percentage, rc.data.window_size),
            (VAEncMiscParameterTypeRateControl, 8_000_000, 100, 1000)
        );
        assert_eq!((hrd.type_, hrd.data.buffer_size, hrd.data.initial_buffer_fullness), (VAEncMiscParameterTypeHRD, 8_000_000, 6_000_000));
    }

    #[test]
    fn frames_are_copied_into_pitched_planes() {
        // A 4 × 2 frame in a 6 × 4 coded surface with 8-byte rows; the chroma plane starts at 32.
        let (w, h, coded) = (4, 2, [6, 4]);
        let frame: Vec<u8> = (0..12).collect();
        let mut dst = vec![0xee; 64];
        copy_nv12(&frame, w, h, coded, &mut dst, [8, 8], [0, 32]).unwrap();
        assert_eq!(&dst[0..6], &[0, 1, 2, 3, 3, 3], "the last column repeats");
        assert_eq!(&dst[6..8], &[0xee; 2], "bytes past the coded width are left alone");
        assert_eq!(&dst[8..14], &[4, 5, 6, 7, 7, 7]);
        assert_eq!((&dst[16..22], &dst[24..30]), (&dst[8..14], &dst[8..14]), "the last row repeats");
        assert_eq!(&dst[32..38], &[8, 9, 10, 11, 10, 11], "the last chroma pair repeats");
        assert_eq!(&dst[40..46], &[8, 9, 10, 11, 10, 11]);
        assert_eq!(&dst[46..], &[0xee; 18]);
        let mut exact = vec![0xee; 64];
        copy_nv12(&frame, w, h, [4, 2], &mut exact, [8, 8], [0, 32]).unwrap();
        assert_eq!((&exact[0..4], &exact[4..8], &exact[32..36]), (&[0, 1, 2, 3][..], &[0xee; 4][..], &[8, 9, 10, 11][..]));
        assert!(copy_nv12(&frame, w, h, coded, &mut dst[..45], [8, 8], [0, 32]).is_err(), "a mapped image too small");
        assert!(copy_nv12(&frame, w, h, coded, &mut dst, [5, 8], [0, 32]).is_err(), "rows narrower than the coded width");
        assert!(copy_nv12(&frame, w, h, [2, 4], &mut dst, [8, 8], [0, 32]).is_err(), "a coded size smaller than the frame");
        assert!(copy_nv12(&frame, w, h, [5, 4], &mut dst, [8, 8], [0, 32]).is_err(), "an odd coded width");
        assert!(copy_nv12(&frame[1..], w, h, coded, &mut dst, [8, 8], [0, 32]).is_err(), "a short frame");
        assert!(copy_nv12(&frame, w, h, coded, &mut dst, [8, 8], [usize::MAX - 2, 32]).is_err(), "an offset past the end");
        assert!(copy_nv12(&frame, usize::MAX, usize::MAX, coded, &mut dst, [8, 8], [0, 32]).is_err(), "a size that overflows");
        assert!(copy_nv12(&[], 0, 0, coded, &mut dst, [8, 8], [0, 32]).is_err(), "an empty frame");
        assert!(copy_nv12(&frame[..6], 4, 1, coded, &mut dst, [8, 8], [0, 32]).is_err(), "an odd height");
    }

    #[test]
    fn surfaces_are_whole_macroblocks_for_h264_and_coded_buffers_fit_a_picture() {
        assert_eq!(vaapi_ffi::coded_size(Codec::H264, 1920, 1080), (1920, 1088));
        assert_eq!(vaapi_ffi::coded_size(Codec::Hevc, 1920, 1080), (1920, 1080));
        assert_eq!(vaapi_ffi::coded_bytes(1920, 1088), 1920 * 1088 * 2 + 65536, "more than a raw 4:2:0 picture");
        assert_eq!(vaapi_ffi::coded_bytes(u32::MAX, u32::MAX), u32::MAX);
    }

    #[test]
    fn no_reconstructed_surface_is_reused_while_a_frame_in_flight_uses_it() {
        // While frame n goes in, the frames n - DEPTH + 1 to n - 1 may still be encoding.
        for n in vaapi_ffi::DEPTH..vaapi_ffi::DEPTH + 2 * vaapi_ffi::RECON {
            let (written, read) = vaapi_ffi::recon_slots(n);
            assert_eq!(read, vaapi_ffi::recon_slots(n - 1).0, "frame {n} reads what frame {} wrote", n - 1);
            for earlier in n + 1 - vaapi_ffi::DEPTH..n {
                let (w, r) = vaapi_ffi::recon_slots(earlier);
                assert!(written != w && written != r, "frame {n} writes a surface frame {earlier} uses");
            }
        }
    }

    #[test]
    fn a_frame_that_fails_to_read_leaves_the_later_frames_their_own_timestamps() {
        let mut slots = Slots::new();
        assert_eq!(slots.pop(), None);
        for pts in 0..vaapi_ffi::DEPTH as i64 {
            assert_eq!(slots.push((pts, pts == 0)), Ok(pts as usize));
        }
        assert!(slots.full() && slots.free().is_none());
        assert!(slots.push((9, false)).is_err(), "every slot is taken");
        // The oldest frame leaves its slot before its read, which then fails: the next read gets
        // the next frame's slot and timestamp.
        assert_eq!(slots.pop(), Some((0, (0, true))));
        assert_eq!(slots.free(), Some(0), "the freed slot takes the next frame");
        assert_eq!(slots.push((4, false)), Ok(0));
        let rest: Vec<_> = std::iter::from_fn(|| slots.pop()).collect();
        assert_eq!(rest, [(1, (1, false)), (2, (2, false)), (3, (3, false)), (0, (4, false))]);
        assert_eq!(slots.free(), Some(1), "no frame is in flight");
    }

    #[test]
    fn after_a_failure_on_the_gpu_no_frame_goes_in_and_the_frames_inside_keep_their_tags() {
        let mut slots = Slots::new();
        slots.push((0, true)).unwrap();
        slots.push((1, false)).unwrap();
        assert!(!slots.stalled());
        // A picture failed after vaBeginPicture, or a wait failed: the GPU may still use a surface.
        slots.stall();
        assert!(slots.stalled(), "the session's objects are left in place when it drops");
        assert_eq!(slots.free(), None);
        assert!(slots.push((2, false)).is_err(), "no frame goes in after it");
        assert_eq!(slots.pop(), Some((0, (0, true))));
        assert_eq!(slots.pop(), Some((1, (1, false))));
        assert_eq!(slots.pop(), None);
        assert!(slots.stalled(), "reading every frame out does not clear it");
    }

    #[test]
    fn a_wait_for_the_gpu_times_out_where_the_driver_can() {
        assert_eq!(waited(VA_STATUS_SUCCESS), Waited::Done);
        assert_eq!(waited(VA_STATUS_ERROR_TIMEDOUT), Waited::TimedOut);
        assert_eq!(waited(VA_STATUS_ERROR_UNIMPLEMENTED), Waited::Unbounded, "a driver without vaSyncSurface2");
        assert_eq!(waited(VA_STATUS_ERROR_HW_BUSY), Waited::Failed);
        assert_eq!(vaapi_ffi::SYNC_TIMEOUT_NS, 2_000_000_000);
    }

    #[test]
    fn segments_that_overflowed_or_that_the_driver_marks_bad_are_refused() {
        assert_eq!(vaapi_ffi::segment_error(0), None);
        assert_eq!(vaapi_ffi::segment_error(26), None, "the low byte holds the picture's average QP");
        assert!(vaapi_ffi::segment_error(VA_CODED_BUF_STATUS_SLICE_OVERFLOW_MASK).is_some());
        assert!(vaapi_ffi::segment_error(VA_CODED_BUF_STATUS_BAD_BITSTREAM | 26).is_some());
    }

    #[test]
    fn an_encoder_taken_by_other_programs_is_busy() {
        assert!(matches!(Error::from(open_error(VA_STATUS_ERROR_HW_BUSY, "taken".into(), OpenError::Unsupported)), Error::Busy(_)));
        assert!(matches!(Error::from(open_error(VA_STATUS_ERROR_MAX_NUM_EXCEEDED, "taken".into(), OpenError::Unsupported)), Error::Busy(_)));
        let other = open_error(VA_STATUS_ERROR_RESOLUTION_NOT_SUPPORTED, "too big".into(), OpenError::Unsupported);
        assert_eq!(Error::from(other), Error::Unsupported("too big".into()));
    }

    #[test]
    fn a_busy_render_node_outranks_later_nodes_that_cannot_encode_the_stream() {
        use vaapi_ffi::telling;
        let (none, unsupported, busy) = (|| OpenError::NoDevice("a".into()), || OpenError::Unsupported("b".into()), || OpenError::Busy("c".into()));
        assert_eq!(Error::from(telling(busy(), unsupported())), Error::Busy("c".into()), "a busy node, then a node refusing the size");
        assert_eq!(Error::from(telling(telling(busy(), none()), unsupported())), Error::Busy("c".into()));
        assert_eq!(Error::from(telling(none(), unsupported())), Error::Unsupported("b".into()));
        assert_eq!(Error::from(telling(unsupported(), none())), Error::Unsupported("b".into()));
        assert_eq!(Error::from(telling(unsupported(), busy())), Error::Busy("c".into()));
        assert_eq!(Error::from(telling(none(), OpenError::NoDevice("later".into()))), Error::NoDevice("a".into()), "the first of a kind is kept");
    }

    #[test]
    fn no_encoder_on_any_render_node_stands_and_other_failures_are_tried_again() {
        use vaapi_ffi::no_session;
        let lacks = |n: &str| OpenError::NoEncoder(format!("{n} has no HEVC encoder"));
        let (why, stands) = no_session([lacks("renderD128"), lacks("renderD129")]);
        assert!(stands, "every driver initialized and lists no encoder");
        assert_eq!(Error::from(why), Error::NoDevice("renderD128 has no HEVC encoder".into()));
        let (why, stands) = no_session([lacks("renderD128"), OpenError::NoDevice("renderD129: vaInitialize failed".into())]);
        assert!(!stands, "a node that did not open may open later");
        assert_eq!(Error::from(why), Error::NoDevice("renderD128 has no HEVC encoder".into()));
        assert!(!no_session([lacks("renderD128"), OpenError::Busy("taken".into())]).1);
        assert!(!no_session([OpenError::Unsupported("vaCreateContext".into())]).1, "a driver that failed to start");
        let (why, stands) = no_session([]);
        assert!(!stands && matches!(why, OpenError::NoDevice(_)), "no render node");
    }

    #[test]
    fn packets_leave_the_parameter_sets_in_the_record() {
        let sets = vec![SPS.to_vec(), PPS.to_vec()];
        let key = packet(Codec::H264, &sets, &annex_b(&[&[0x09, 0x10], SPS, PPS, IDR]), 7, true).unwrap();
        assert_eq!((key.pts, key.keyframe), (7, true));
        assert_eq!(key.data, [0, 0, 0, 2, 0x65, 3], "the delimiter and parameter sets are dropped");
        let p = packet(Codec::H264, &sets, &annex_b(&[P]), 8, false).unwrap();
        assert_eq!((p.pts, p.keyframe, p.data.len()), (8, false, 6));
        let changed = packet(Codec::H264, &sets, &annex_b(&[SPS, &[0x68, 9], IDR]), 9, true);
        assert!(matches!(changed, Err(Error::Failed(why)) if why.contains("changed its PPS")));
        let no_key = packet(Codec::H264, &sets, &annex_b(&[P]), 10, true);
        assert!(matches!(no_key, Err(Error::Failed(why)) if why.contains("no IDR picture")));
        assert!(packet(Codec::H264, &sets, &annex_b(&[SPS, PPS]), 11, false).is_err(), "no picture data");
        assert!(packet(Codec::H264, &sets, &[], 12, false).is_err());
        let hevc_sets = vec![vec![0x40, 1, 1], vec![0x42, 1, 2], vec![0x44, 1, 3]];
        let cra = packet(Codec::Hevc, &hevc_sets, &annex_b(&[&[0x40, 1, 1], &[0x26, 1, 5]]), 0, true).unwrap();
        assert_eq!((cra.keyframe, cra.data), (true, vec![0, 0, 0, 3, 0x26, 1, 5]));
    }

    #[test]
    fn a_system_without_a_va_api_encoder_says_so() {
        // Off 64-bit Linux, and on a system without libva or a driver with an encoder, opening is
        // a `NoDevice` or `Unsupported` error, never a panic; with one, it opens and writes its
        // record.
        for codec in [Codec::H264, Codec::Hevc, Codec::Av1] {
            match Encoder::new(&cfg(codec)) {
                Ok(e) => assert!(!e.codec_private().is_empty()),
                Err(Error::NoDevice(why) | Error::Unsupported(why) | Error::Busy(why)) => assert!(!why.is_empty()),
                Err(other) => panic!("{codec:?}: {other}"),
            }
            match available(codec) {
                Ok(()) => {}
                Err(Error::NoDevice(why) | Error::Unsupported(why) | Error::Busy(why)) => assert!(!why.is_empty()),
                Err(other) => panic!("{codec:?}: {other}"),
            }
        }
        #[cfg(not(all(target_os = "linux", target_pointer_width = "64")))]
        assert_eq!(driver(), Err(Error::NoDevice("VA-API runs on 64-bit Linux only".into())));
    }

    #[test]
    fn an_encoder_round_trips_frames_when_a_hardware_encoder_is_present() {
        for codec in [Codec::H264, Codec::Hevc, Codec::Av1] {
            let Ok(mut e) = Encoder::new(&Config { keyint: 4, ..cfg(codec) }) else { continue };
            let frame = vec![128u8; Input::Nv12.frame_bytes(256, 144)];
            let mut packets = Vec::new();
            for pts in 0..10 {
                packets.extend(e.encode(&frame, pts).unwrap());
            }
            packets.extend(e.flush().unwrap());
            assert_eq!(packets.iter().map(|p| p.pts).collect::<Vec<_>>(), (0..10).collect::<Vec<_>>());
            assert_eq!(packets.iter().map(|p| p.keyframe).collect::<Vec<_>>(), (0..10).map(|i| i % 4 == 0).collect::<Vec<_>>());
            assert!(e.encode(&frame[1..], 10).is_err(), "a short frame");
            assert!(e.encode(&frame, -1).is_err(), "a negative timestamp");
        }
    }

    fn linear(width: u32, height: u32) -> PrimeFrame {
        let luma = width * height;
        PrimeFrame {
            width,
            height,
            size: u64::from(luma + luma / 2),
            modifier: 0,
            offsets: [0, luma],
            pitches: [width, width],
            plane_sizes: [u64::from(luma), u64::from(luma / 2)],
        }
    }

    #[test]
    fn a_dmabuf_is_described_as_one_object_with_one_nv12_layer_of_two_planes() {
        let frame = PrimeFrame { modifier: 0x0100_0000_0000_0001, ..linear(256, 144) };
        let d = crate::vaapi_ffi::prime_descriptor(9, 256, 144, &frame).unwrap();
        assert_eq!((d.fourcc, d.width, d.height, d.num_objects, d.num_layers), (VA_FOURCC_NV12, 256, 144, 1, 1));
        assert_eq!(d.objects[0], VADRMPRIMEObject { fd: 9, size: 256 * 144 * 3 / 2, drm_format_modifier: 0x0100_0000_0000_0001 });
        assert_eq!(d.objects[1], VADRMPRIMEObject::default(), "the other objects are empty");
        let layer = d.layers[0];
        assert_eq!((layer.drm_format, layer.num_planes, layer.object_index), (DRM_FORMAT_NV12, 2, [0; 4]));
        assert_eq!((layer.offset, layer.pitch), ([0, 256 * 144, 0, 0], [256, 256, 0, 0]));
    }

    #[test]
    fn a_dmabuf_whose_planes_do_not_fit_is_refused_before_va_api() {
        let ok = linear(256, 144);
        let d = |fd, w, h, f: PrimeFrame| crate::vaapi_ffi::prime_descriptor(fd, w, h, &f);
        assert!(d(3, 256, 144, ok).is_ok());
        assert!(d(-1, 256, 144, ok).is_err(), "no descriptor");
        assert!(d(3, 0, 144, ok).is_err(), "an empty picture");
        assert!(d(3, 256, 144, PrimeFrame { size: ok.size - 1, ..ok }).is_err(), "the chroma plane ends past the buffer");
        assert!(d(3, 256, 144, PrimeFrame { pitches: [255, 256], ..ok }).is_err(), "linear rows shorter than the picture");
        assert!(d(3, 256, 144, PrimeFrame { pitches: [0, 256], modifier: 7, ..ok }).is_err(), "a pitch of 0");
        assert!(d(3, 256, 144, PrimeFrame { pitches: [128, 128], modifier: 7, ..ok }).is_ok(), "a tiled pitch is the driver's");
        assert!(d(3, 256, 144, PrimeFrame { offsets: [0, u32::MAX], ..ok }).is_err(), "a plane past the end");
        assert!(d(3, 256, 144, PrimeFrame { size: 1 << 32, ..ok }).is_err(), "a buffer libva cannot describe");
        assert!(d(3, u32::MAX, u32::MAX, PrimeFrame { size: u64::from(u32::MAX), pitches: [u32::MAX; 2], ..ok }).is_err(), "no overflow");
        assert!(d(3, 256, 144, PrimeFrame { plane_sizes: [0, 18432], ..ok }).is_err(), "a plane of no bytes");
        assert!(d(3, 255, 144, PrimeFrame { pitches: [255, 255], ..ok }).is_err(), "an odd width needs a whole chroma pair");
        // Linear rows must lie inside their plane's reported bytes, not only inside the buffer.
        assert!(d(3, 256, 144, PrimeFrame { plane_sizes: [1, 1], ..ok }).is_err(), "no reported plane holds a row");
        assert!(d(3, 256, 144, PrimeFrame { plane_sizes: [36864, 18431], ..ok }).is_err(), "the chroma plane is one byte short");
        // The last row needs only its own bytes, not a whole pitch after it.
        let short = PrimeFrame { size: 20, offsets: [0, 16], pitches: [8, 8], plane_sizes: [12, 4], ..ok };
        assert!(d(3, 4, 2, short).is_ok(), "a last row without padding after it");
    }

    /// A tiled plane's extent is the size the exporting driver reports, not pitch x rows.
    #[test]
    fn a_tiled_dmabuf_fits_by_the_plane_sizes_the_driver_reports() {
        // 256 x 144 in 32-row tile bands: the 72 chroma rows take 96 rows, 24,576 bytes, so the
        // chroma plane at 40,960 ends at 65,536, past a 61,440-byte buffer.
        let tiled =
            PrimeFrame { size: 61_440, modifier: 9, offsets: [0, 40_960], pitches: [256, 256], plane_sizes: [40_960, 24_576], ..linear(256, 144) };
        let d = |f: PrimeFrame| crate::vaapi_ffi::prime_descriptor(3, 256, 144, &f);
        assert!(d(tiled).is_err(), "the reported chroma plane ends past the buffer");
        assert!(d(PrimeFrame { size: 65_536, ..tiled }).is_ok());
        // A tiled pitch times rows past the buffer, with reported planes inside it.
        assert!(d(PrimeFrame { size: 65_536, pitches: [4096, 4096], ..tiled }).is_ok(), "pitch x rows is not a tiled plane's extent");
    }

    #[test]
    fn an_h264_import_needs_a_buffer_that_holds_the_coded_size() {
        let (cw, ch) = crate::vaapi_ffi::coded_size(Codec::H264, 1920, 1080);
        assert_eq!((cw, ch), (1920, 1088));
        assert!(crate::vaapi_ffi::prime_descriptor(3, cw, ch, &linear(1920, 1080)).is_err(), "the padded rows are not in the buffer");
        assert!(crate::vaapi_ffi::prime_descriptor(3, cw, ch, &linear(1920, 1088)).is_ok());
        assert_eq!(crate::vaapi_ffi::coded_size(Codec::Hevc, 1920, 1080), (1920, 1080));
        // The surface has the image's size, at least the coded size of either codec.
        let import = |codec, frame: PrimeFrame| crate::vaapi_ffi::import_size(&p(codec, 1920, 1080, (30, 1)), &frame);
        assert_eq!(import(Codec::H264, linear(1920, 1088)), Ok((1920, 1088)));
        assert!(import(Codec::H264, linear(1920, 1080)).is_err(), "an image without the padded rows");
        assert_eq!(import(Codec::Hevc, linear(1920, 1088)), Ok((1920, 1088)), "a padded image keeps its size");
        assert_eq!(import(Codec::Hevc, linear(1920, 1080)), Ok((1920, 1080)));
        assert!(import(Codec::Hevc, linear(1918, 1080)).is_err());
        assert_eq!(crate::vaapi_ffi::coded_size(Codec::Av1, 1920, 1080), (1920, 1080));
        assert_eq!(import(Codec::Av1, linear(1920, 1088)), Ok((1920, 1088)), "a padded AV1 image keeps its size");
        assert_eq!(import(Codec::Av1, linear(1920, 1080)), Ok((1920, 1080)));
        assert!(import(Codec::Av1, linear(1920, 1078)).is_err());
    }

    #[test]
    fn an_av1_encoder_opens_on_a_render_node_like_the_others() {
        // A node that does not exist: every codec gets the same answer, so AV1 is not refused
        // before the node is opened.
        for codec in [Codec::H264, Codec::Hevc, Codec::Av1] {
            let opened = crate::vaapi_ffi::Session::open_on(&p(codec, 256, 144, (30, 1)), "/dev/dri/renderD-none");
            assert!(matches!(opened, Err(OpenError::NoDevice(_))), "{codec:?}");
        }
    }

    #[test]
    fn the_encoder_for_a_dmabuf_runs_on_the_render_node_of_its_device() {
        let nodes = vec![("/dev/dri/renderD128".to_string(), 0xe280), ("/dev/dri/renderD129".to_string(), 0xe281)];
        assert_eq!(crate::vaapi_ffi::node_with(0xe281, nodes.clone()).as_deref(), Some("/dev/dri/renderD129"));
        assert_eq!(crate::vaapi_ffi::node_with(0xe282, nodes), None);
        assert_eq!(crate::vaapi_ffi::node_with(0xe280, Vec::new()), None);
        // No device has the number 0 here, so no encoder opens on it; a configuration the encoder
        // cannot take is refused first.
        assert!(matches!(render_node_with(0), Err(Error::NoDevice(_))));
        assert!(matches!(Encoder::on_render_node(&cfg(Codec::H264), 0), Err(Error::NoDevice(_))));
        assert!(matches!(Encoder::on_render_node(&Config { width: 255, ..cfg(Codec::H264) }, 0), Err(Error::Unsupported(_))));
    }

    /// The checks before every VA-API call, which need no encoder.
    #[test]
    fn a_surface_is_encoded_only_from_a_key_that_holds_one() {
        let mut imports = Imports::new();
        assert_eq!((imports.get(0), imports.get(IMPORT_KEYS)), (None, None));
        *imports.vacant(IMPORT_KEYS - 1).unwrap() = 7;
        assert_eq!(imports.get(IMPORT_KEYS - 1), Some(7));
        assert_eq!(imports.get(0), None, "the other keys stay empty");
        assert_eq!(imports.vacant(IMPORT_KEYS - 1), Err(format!("import slot {} already holds a surface", IMPORT_KEYS - 1)));
        assert_eq!(imports.vacant(IMPORT_KEYS), Err(format!("no import slot {IMPORT_KEYS}")));
        assert_eq!(imports.iter_mut().map(|s| *s).collect::<Vec<_>>(), [7], "only imported surfaces are destroyed");
        let failed = |why: &str| Err(Error::Failed(why.into()));
        assert_eq!(check_surface(true, 0, 0), Ok(()));
        assert_eq!(check_surface(false, 3, 0), failed("nothing was imported under 3"));
        assert_eq!(check_surface(true, 0, -1), failed("the timestamp -1 is negative"));
    }

    #[test]
    fn an_encoder_takes_only_buffers_it_imported_when_a_hardware_encoder_is_present() {
        let mut e = match Encoder::new(&cfg(Codec::H264)) {
            Ok(e) => e,
            Err(Error::NoDevice(why) | Error::Unsupported(why) | Error::Busy(why)) => {
                eprintln!("no H.264 encoder is free on this machine ({why}): this test is skipped");
                return;
            }
            Err(other) => panic!("the encoder failed to open: {other}"),
        };
        assert!(!e.imported(0));
        assert!(matches!(e.encode_surface(0, 0), Err(Error::Failed(_))), "nothing imported");
        assert!(matches!(e.encode_surface(0, -1), Err(Error::Failed(_))), "a negative timestamp");
        assert!(e.import(IMPORT_KEYS, 3, &linear(256, 144)).is_err(), "a key past the end");
        assert!(e.import(0, -1, &linear(256, 144)).is_err(), "no descriptor");
        assert!(!e.imported(0));
    }
}
