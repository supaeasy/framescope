//! Decoder-Thread: öffnet die Datei, dekodiert Frames (swscale → RGBA) und
//! liefert sie über einen Channel an die UI. Seeks werden per Command gesendet.

use crate::index::{self, ratio, FrameIndex};
use anyhow::{anyhow, Context as _, Result};
use crossbeam_channel::{bounded, select, unbounded, Receiver, Sender, TryRecvError};
use eframe::egui::{Color32, ColorImage, Vec2};
use ffmpeg::{format, format::Pixel, media::Type, software::scaling, util::frame::video::Video};
use ffmpeg_next as ffmpeg;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;

const AV_TIME_BASE: f64 = 1_000_000.0;
/// Anzahl vorab dekodierter Frames, die in der UI-Queue warten dürfen.
const QUEUE_DEPTH: usize = 3;

#[derive(Clone, Debug)]
pub struct VideoInfo {
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    /// Dauer in Sekunden (0, falls unbekannt).
    pub duration: f64,
    pub codec: String,
    /// Halbbild-Reihenfolge laut Container (0 = unbekannt, 1 = progressiv, 2–5 = interlaced).
    pub field_order: i32,
    /// Technische Angaben zur Anzeige („Container“, „Profil“, …) in Anzeigereihenfolge.
    pub details: Vec<(&'static str, String)>,
}

/// Ein dekodierter Frame in Originalauflösung (aufrecht gedreht).
pub struct Frame {
    /// Seek-Generation, zu der der Frame gehört (veraltete werden verworfen).
    pub serial: u64,
    /// Präsentationszeit in Sekunden (relativ zum Streamstart).
    pub pts: f64,
    pub key: bool,
    /// Der Frame ist als Halbbild-Material (interlaced) markiert.
    pub interlaced: bool,
    pub image: Arc<ColorImage>,
    /// Breite eines Pixels im Verhältnis zur Höhe (PAL-Breitbild: 64/45, sonst meist 1).
    pub pixel_aspect: f32,
}

impl Frame {
    /// Größe, in der das Bild unverzerrt erscheint (in Bildschirmpixeln bei 100 %).
    pub fn display_size(&self) -> Vec2 {
        let [w, h] = self.image.size;
        Vec2::new(w as f32 * self.pixel_aspect, h as f32)
    }
}

pub enum Command {
    /// Springt zum Keyframe vor `from` und liefert alle Frames ab `from`.
    Seek { serial: u64, from: f64 },
}

pub enum Event {
    Opened(VideoInfo),
    Frame(Arc<Frame>),
    /// Ende des Streams erreicht (für die angegebene Seek-Generation).
    Eof(u64),
    Error(String),
}

pub struct DecoderHandle {
    pub cmd: Sender<Command>,
    pub events: Receiver<Event>,
    /// Frame-Index, sobald der Hintergrund-Scan fertig ist.
    pub index: Receiver<Arc<FrameIndex>>,
    /// Lebt so lange wie das Handle; der Index-Scan hört auf, wenn es weg ist.
    _alive: Arc<()>,
}

impl DecoderHandle {
    /// Startet den Decoder-Thread. `wake` weckt die UI (Repaint) bei neuen Events.
    /// Das Droppen des Handles beendet den Thread.
    pub fn spawn(path: PathBuf, wake: impl Fn() + Send + Sync + Clone + 'static) -> Self {
        let (cmd_tx, cmd_rx) = unbounded();
        let (ev_tx, ev_rx) = bounded(QUEUE_DEPTH);
        let (idx_tx, idx_rx) = bounded(1);
        let (idx_path, idx_wake) = (path.clone(), wake.clone());
        let alive = Arc::new(());
        let wanted = Arc::downgrade(&alive);
        let scan = thread::Builder::new().name("index".into()).spawn(move || {
            // Fehler sind hier unkritisch: ohne Index entfallen nur Framecount/Marker.
            if let Ok(index) = index::scan(&idx_path, || wanted.strong_count() > 0) {
                let _ = idx_tx.send(Arc::new(index));
                idx_wake();
            }
        });
        if scan.is_err() {
            eprintln!("Index-Thread konnte nicht gestartet werden");
        }
        let spawned = thread::Builder::new()
            .name("decoder".into())
            .spawn(move || {
                if let Err(e) = run(&path, &cmd_rx, &ev_tx, &wake) {
                    let _ = ev_tx.send(Event::Error(format!("{e:#}")));
                    wake();
                }
            });
        if spawned.is_err() {
            eprintln!("Decoder-Thread konnte nicht gestartet werden");
        }
        Self {
            cmd: cmd_tx,
            events: ev_rx,
            index: idx_rx,
            _alive: alive,
        }
    }
}

struct Source {
    input: format::context::Input,
    stream_index: usize,
    decoder: ffmpeg::decoder::Video,
    time_base: f64,
    start: f64,
    fps: f64,
    /// Vierteldrehungen im Uhrzeigersinn, die das Bild aufrecht stellen (Handyvideos).
    turns: u8,
    pixel_aspect: f32,
    scaler: Option<(scaling::Context, Pixel, u32, u32)>,
    decoded: Video,
    rgba: Video,
    eof_sent: bool,
    last_pts: f64,
}

/// Drehung laut Container in Vierteldrehungen im Uhrzeigersinn.
/// shortcut: Spiegelungen und schräge Winkel werden ignoriert, erst bei echtem Material nachrüsten.
fn quarter_turns(stream: &ffmpeg::format::stream::Stream) -> u8 {
    let Some(matrix) = stream
        .side_data()
        .find(|d| d.kind() == ffmpeg::packet::side_data::Type::DisplayMatrix)
    else {
        return 0;
    };
    let mut m = [0i32; 9];
    for (v, b) in m.iter_mut().zip(matrix.data().as_chunks::<4>().0) {
        *v = i32::from_ne_bytes(*b);
    }
    // SAFETY: `m` hat die verlangten 9 Einträge.
    let ccw = unsafe { ffmpeg::ffi::av_display_rotation_get(m.as_ptr()) };
    if ccw.is_finite() {
        (-ccw / 90.0).round().rem_euclid(4.0) as u8
    } else {
        0
    }
}

/// Kopiert ein Bild (Zeilenabstand `stride` Pixel) und dreht es dabei um `turns` Vierteldrehungen
/// im Uhrzeigersinn.
fn rotate(src: &[Color32], stride: usize, [w, h]: [usize; 2], turns: u8) -> ColorImage {
    let rows = src.chunks(stride).take(h).map(|line| &line[..w]);
    /// Kachelgröße: hält beim spaltenweisen Lesen beide Seiten im Prozessor-Cache.
    const TILE: usize = 16;
    /// Ein Kern allein schafft 4K nicht in Echtzeit.
    const THREADS: usize = 4;
    match turns {
        1 | 3 => {
            let mut out = vec![Color32::TRANSPARENT; w * h];
            // Zeile `row` des Ergebnisses (Breite `h`) ist eine Spalte der Quelle.
            let band_rows = w.div_ceil(THREADS).next_multiple_of(TILE);
            thread::scope(|s| {
                for (band, part) in out.chunks_mut(band_rows * h).enumerate() {
                    s.spawn(move || {
                        for (tile, lines) in part.chunks_mut(TILE * h).enumerate() {
                            let first = band * band_rows + tile * TILE;
                            for from in (0..h).step_by(TILE) {
                                let to = (from + TILE).min(h);
                                for (i, line) in lines.chunks_exact_mut(h).enumerate() {
                                    let row = first + i;
                                    for (col, px) in (from..to).zip(&mut line[from..to]) {
                                        *px = if turns == 1 {
                                            src[(h - 1 - col) * stride + row]
                                        } else {
                                            src[col * stride + (w - 1 - row)]
                                        };
                                    }
                                }
                            }
                        }
                    });
                }
            });
            ColorImage::new([h, w], out)
        }
        2 => {
            let mut out = Vec::with_capacity(w * h);
            rows.rev().for_each(|l| out.extend(l.iter().rev()));
            ColorImage::new([w, h], out)
        }
        _ => {
            let mut out = Vec::with_capacity(w * h);
            rows.for_each(|l| out.extend_from_slice(l));
            ColorImage::new([w, h], out)
        }
    }
}

/// Technische Angaben für die Codec-Anzeige.
fn describe(
    input: &format::context::Input,
    stream: &ffmpeg::format::stream::Stream,
    decoder: &ffmpeg::decoder::Video,
    codec: &str,
    (turns, pixel_aspect): (u8, f32),
) -> (i32, Vec<(&'static str, String)>) {
    use std::ffi::CStr;
    // SAFETY: die Parameter gehören zum geöffneten Stream und leben mindestens so lange.
    let par = unsafe { &*stream.parameters().as_ptr() };
    let mut rows: Vec<(&'static str, String)> = Vec::new();

    let container = input
        .format()
        .name()
        .split(',')
        .next()
        .unwrap_or("")
        .to_string();
    rows.push(("Container", container));

    let long_name = decoder
        .codec()
        .map(|c| c.description().to_string())
        .unwrap_or_default();
    rows.push((
        "Codec",
        if long_name.is_empty() {
            codec.to_string()
        } else {
            format!("{codec} · {long_name}")
        },
    ));
    // SAFETY: liefert einen statischen C-String oder NULL.
    let profile = unsafe {
        let p = ffmpeg::ffi::avcodec_profile_name(par.codec_id, par.profile);
        (!p.is_null()).then(|| CStr::from_ptr(p).to_string_lossy().into_owned())
    };
    if let Some(profile) = profile {
        let level = match (codec, par.level) {
            (_, l) if l <= 0 => String::new(),
            ("h264", l) => format!(" · Level {:.1}", f64::from(l) / 10.0),
            ("hevc", l) => format!(" · Level {:.1}", f64::from(l) / 30.0),
            _ => String::new(),
        };
        rows.push(("Profil", format!("{profile}{level}")));
    }
    let mut size = format!("{} × {}", decoder.width(), decoder.height());
    if turns != 0 {
        size += &format!(" · gedreht um {}°", u32::from(turns) * 90);
    }
    if (pixel_aspect - 1.0).abs() > 1e-3 {
        size += &format!(" · Pixelformat {pixel_aspect:.3}:1").replace('.', ",");
    }
    rows.push(("Auflösung", size));
    let order = par.field_order as i32;
    // Wert wird in der Anzeige aus Container-Angabe und Bild zusammengesetzt.
    rows.push(("Bildfolge", String::new()));
    let bits = if par.bits_per_raw_sample > 0 {
        format!(" · {} Bit", par.bits_per_raw_sample)
    } else {
        String::new()
    };
    rows.push((
        "Pixelformat",
        format!("{}{bits}", format!("{:?}", decoder.format()).to_lowercase()),
    ));
    let space = match par.color_space as i32 {
        1 => "BT.709",
        5 | 6 => "BT.601",
        9 | 10 => "BT.2020",
        _ => "nicht angegeben",
    };
    let range = match par.color_range as i32 {
        1 => "Limited (16–235)",
        2 => "Full (0–255)",
        _ => "Range nicht angegeben",
    };
    let transfer = match par.color_trc as i32 {
        16 => " · HDR PQ",
        18 => " · HDR HLG",
        _ => "",
    };
    rows.push(("Farbe", format!("{space} · {range}{transfer}")));
    let rate = if par.bit_rate > 0 {
        Some((par.bit_rate, ""))
    } else if input.bit_rate() > 0 {
        Some((input.bit_rate(), "≈ "))
    } else {
        None
    };
    if let Some((bps, approx)) = rate {
        rows.push((
            "Datenrate",
            format!("{approx}{:.2} Mbit/s", bps as f64 / 1e6),
        ));
    }
    if let Some(audio) = input.streams().best(Type::Audio) {
        // SAFETY: wie oben.
        let ap = unsafe { &*audio.parameters().as_ptr() };
        let name = ffmpeg::codec::Id::from(ap.codec_id).name().to_string();
        let kbps = if ap.bit_rate > 0 {
            format!(" · {} kbit/s", ap.bit_rate / 1000)
        } else {
            String::new()
        };
        rows.push((
            "Audio",
            format!(
                "{name} · {} · {} Hz{kbps}",
                match ap.ch_layout.nb_channels {
                    1 => "Mono".to_string(),
                    2 => "Stereo".to_string(),
                    n => format!("{n} Kanäle"),
                },
                ap.sample_rate
            ),
        ));
    }
    (order, rows)
}

impl Source {
    fn open(path: &Path) -> Result<(Self, VideoInfo)> {
        let input = format::input(path)
            .with_context(|| format!("Datei kann nicht geöffnet werden: {}", path.display()))?;
        let stream = input
            .streams()
            .best(Type::Video)
            .ok_or_else(|| anyhow!("Die Datei enthält keinen Videostream"))?;
        let stream_index = stream.index();
        let (time_base, start) = index::stream_clock(&stream);
        let turns = quarter_turns(&stream);
        // SAFETY: Kontext und Stream sind gültig; ohne Frame gilt die Angabe aus Container/Codec.
        let sar = ffmpeg::Rational::from(unsafe {
            ffmpeg::ffi::av_guess_sample_aspect_ratio(
                input.as_ptr().cast_mut(),
                stream.as_ptr().cast_mut(),
                std::ptr::null_mut(),
            )
        });
        let mut pixel_aspect = ratio(sar) as f32;
        if !(pixel_aspect.is_finite() && pixel_aspect > 0.0) {
            pixel_aspect = 1.0;
        } else if turns % 2 == 1 {
            pixel_aspect = 1.0 / pixel_aspect;
        }
        let mut fps = ratio(stream.avg_frame_rate());
        if !(fps.is_finite() && fps > 0.0) {
            fps = ratio(stream.rate());
        }
        if !(fps.is_finite() && fps > 0.0) {
            fps = 25.0;
        }
        let mut ctx = ffmpeg::codec::context::Context::from_parameters(stream.parameters())
            .context("Codec-Parameter ungültig")?;
        ctx.set_threading(ffmpeg::threading::Config {
            kind: ffmpeg::threading::Type::Frame,
            count: 0,
        });
        let decoder = ctx
            .decoder()
            .video()
            .context("Videocodec wird nicht unterstützt")?;
        let (width, height) = (decoder.width(), decoder.height());
        if width == 0 || height == 0 {
            return Err(anyhow!("Ungültige Videoauflösung"));
        }
        let duration = if input.duration() > 0 {
            input.duration() as f64 / AV_TIME_BASE
        } else {
            0.0
        };
        let codec = decoder.id().name().to_string();
        let (field_order, details) =
            describe(&input, &stream, &decoder, &codec, (turns, pixel_aspect));
        let info = VideoInfo {
            width,
            height,
            fps,
            duration,
            codec,
            field_order,
            details,
        };
        let src = Self {
            input,
            stream_index,
            decoder,
            time_base,
            start,
            fps,
            turns,
            pixel_aspect,
            scaler: None,
            decoded: Video::empty(),
            rgba: Video::empty(),
            eof_sent: false,
            last_pts: 0.0,
        };
        Ok((src, info))
    }

    fn is_interlaced(&self) -> bool {
        // SAFETY: `decoded` ist ein gültiger, vom Decoder befüllter AVFrame.
        let flags = unsafe { (*self.decoded.as_ptr()).flags };
        flags & ffmpeg::ffi::AV_FRAME_FLAG_INTERLACED != 0
    }

    fn seek(&mut self, time: f64) -> Result<()> {
        let ts = ((time.max(0.0) + self.start) * AV_TIME_BASE) as i64;
        // MPEG-TS findet den ersten Keyframe nicht über die Zeit: an den Dateianfang springen.
        // SAFETY: gültiger Kontext; schlägt der Byte-Sprung fehl, wird nach Zeit gesucht.
        let at_start = time <= 0.0
            && self.input.format().name() == "mpegts"
            && unsafe {
                let flags = ffmpeg::ffi::AVSEEK_FLAG_BYTE;
                ffmpeg::ffi::av_seek_frame(self.input.as_mut_ptr(), -1, 0, flags) >= 0
            };
        if !at_start {
            self.input.seek(ts, ..ts).context("Seek fehlgeschlagen")?;
        }
        self.decoder.flush();
        self.eof_sent = false;
        Ok(())
    }

    /// Dekodiert den nächsten Frame nach `self.decoded`. `None` = Stream-Ende.
    fn next_frame(&mut self) -> Result<Option<(f64, bool)>> {
        loop {
            match self.decoder.receive_frame(&mut self.decoded) {
                Ok(()) => {
                    let pts = match self.decoded.timestamp() {
                        Some(ts) => ts as f64 * self.time_base - self.start,
                        None => self.last_pts + 1.0 / self.fps,
                    };
                    self.last_pts = pts;
                    return Ok(Some((pts, self.decoded.is_key())));
                }
                Err(ffmpeg::Error::Eof) => return Ok(None),
                Err(ffmpeg::Error::Other { errno }) if errno == ffmpeg::error::EAGAIN => {}
                // Einzelne defekte Pakete überspringen statt abzubrechen.
                Err(ffmpeg::Error::InvalidData) => continue,
                Err(e) => return Err(e).context("Dekodierfehler"),
            }
            if self.eof_sent {
                return Ok(None);
            }
            match self.input.packets().next() {
                Some((stream, packet)) => {
                    if stream.index() == self.stream_index {
                        match self.decoder.send_packet(&packet) {
                            Ok(()) | Err(ffmpeg::Error::InvalidData) => {}
                            Err(e) => return Err(e).context("Dekodierfehler"),
                        }
                    }
                }
                None => {
                    self.decoder.send_eof().ok();
                    self.eof_sent = true;
                }
            }
        }
    }

    /// Konvertiert den zuletzt dekodierten Frame nach RGBA und stellt ihn aufrecht.
    fn convert_rgba(&mut self) -> Result<ColorImage> {
        let (w, h, fmt) = (
            self.decoded.width(),
            self.decoded.height(),
            self.decoded.format(),
        );
        let reusable =
            matches!(&self.scaler, Some((_, f, sw, sh)) if *f == fmt && *sw == w && *sh == h);
        if !reusable {
            let ctx = scaling::Context::get(fmt, w, h, Pixel::RGBA, w, h, scaling::Flags::BILINEAR)
                .context("Skalierer konnte nicht erstellt werden")?;
            let mut ctx = ctx;
            set_colorspace(&mut ctx, &self.decoded);
            self.scaler = Some((ctx, fmt, w, h));
            self.rgba = Video::new(Pixel::RGBA, w, h);
        }
        let (scaler, ..) = self
            .scaler
            .as_mut()
            .ok_or_else(|| anyhow!("Skalierer fehlt"))?;
        scaler
            .run(&self.decoded, &mut self.rgba)
            .context("Farbkonvertierung fehlgeschlagen")?;

        let (w, h) = (w as usize, h as usize);
        // RGBA ist opak (Alpha 255) → unmultiplied == premultiplied, direkter Cast.
        let pixels: &[Color32] = bytemuck::cast_slice(self.rgba.data(0));
        let stride = self.rgba.stride(0) / 4;
        if stride < w || pixels.len() < stride * h {
            return Err(anyhow!("Ungültiger Frame-Puffer"));
        }
        Ok(rotate(pixels, stride, [w, h], self.turns))
    }
}

/// Seek-Zustand des Decoder-Threads.
struct SeekState {
    serial: u64,
    /// Frames vor dieser Zeit werden nach einem Seek verworfen.
    skip_until: f64,
    /// Position des letzten Seeks, solange sein erster Frame noch aussteht.
    sought: Option<f64>,
}

impl SeekState {
    fn apply(&mut self, src: &mut Source, cmd: Command) -> Result<()> {
        let Command::Seek { serial, from } = cmd;
        src.seek(from)?;
        self.serial = serial;
        self.skip_until = from;
        self.sought = Some(from);
        Ok(())
    }

    /// Prüft den ersten Frame nach einem Seek (`None` = Stream-Ende). Manche Container (MPEG-TS)
    /// landen hinter dem Ziel; dann wird schrittweise weiter vorn neu angesetzt.
    fn retry_earlier(&mut self, src: &mut Source, first: Option<f64>) -> Result<bool> {
        let Some(at) = self.sought.take() else {
            return Ok(false);
        };
        if at <= 0.0 || first.is_some_and(|pts| pts <= self.skip_until + 2e-6) {
            return Ok(false);
        }
        let back = ((self.skip_until - at) * 2.0).max(1.0);
        let at = (self.skip_until - back).max(0.0);
        src.seek(at)?;
        self.sought = Some(at);
        Ok(true)
    }
}

fn run(
    path: &Path,
    cmd_rx: &Receiver<Command>,
    ev_tx: &Sender<Event>,
    wake: &impl Fn(),
) -> Result<()> {
    let (mut src, info) = Source::open(path)?;
    let mut st = SeekState {
        serial: 0,
        skip_until: f64::NEG_INFINITY,
        sought: None,
    };
    if ev_tx.send(Event::Opened(info)).is_err() {
        return Ok(());
    }
    wake();

    loop {
        // Nur das jeweils letzte Seek zählt.
        let mut latest = None;
        loop {
            match cmd_rx.try_recv() {
                Ok(c) => latest = Some(c),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return Ok(()),
            }
        }
        if let Some(c) = latest {
            st.apply(&mut src, c)?;
        }

        let next = src.next_frame()?;
        if st.retry_earlier(&mut src, next.map(|(pts, _)| pts))? {
            continue;
        }
        let Some((pts, key)) = next else {
            if ev_tx.send(Event::Eof(st.serial)).is_err() {
                return Ok(());
            }
            wake();
            match cmd_rx.recv() {
                Ok(c) => st.apply(&mut src, c)?,
                Err(_) => return Ok(()),
            }
            continue;
        };
        if pts < st.skip_until {
            continue;
        }
        let image = Arc::new(src.convert_rgba()?);
        let frame = Event::Frame(Arc::new(Frame {
            serial: st.serial,
            pts,
            key,
            interlaced: src.is_interlaced(),
            image,
            pixel_aspect: src.pixel_aspect,
        }));
        // Senden, aber auf Commands (Seek) reagieren, falls die Queue voll ist.
        select! {
            send(ev_tx, frame) -> r => {
                if r.is_err() { return Ok(()); }
                wake();
            }
            recv(cmd_rx) -> c => match c {
                Ok(c) => st.apply(&mut src, c)?,
                Err(_) => return Ok(()),
            },
        }
    }
}

/// Stellt Farbmatrix und Wertebereich der Quelle ein (swscale nimmt sonst BT.601).
fn set_colorspace(ctx: &mut scaling::Context, frame: &Video) {
    use ffmpeg::ffi;
    use ffmpeg::util::color::{Range, Space};
    let table = match frame.color_space() {
        Space::BT709 => ffi::SWS_CS_ITU709,
        Space::BT470BG | Space::SMPTE170M => ffi::SWS_CS_ITU601,
        Space::SMPTE240M => ffi::SWS_CS_SMPTE240M,
        Space::BT2020NCL | Space::BT2020CL => ffi::SWS_CS_BT2020,
        // Unbekannt: HD-Auflösungen sind üblicherweise BT.709.
        _ if frame.height() >= 720 => ffi::SWS_CS_ITU709,
        _ => ffi::SWS_CS_ITU601,
    };
    let full_range = i32::from(frame.color_range() == Range::JPEG);
    // SAFETY: `ctx` ist ein gültiger SwsContext; die Koeffiziententabellen sind statisch.
    unsafe {
        ffi::sws_setColorspaceDetails(
            ctx.as_mut_ptr(),
            ffi::sws_getCoefficients(table),
            full_range,
            ffi::sws_getCoefficients(ffi::SWS_CS_DEFAULT),
            1,
            0,
            1 << 16,
            1 << 16,
        );
    }
}

/// Entwickler-Benchmark (`framescope --bench <datei>`): dekodiert und konvertiert bis zu
/// 5 s lang so schnell wie möglich und baut den Frame-Index. Kein Fenster, kein Ton.
pub fn bench(path: &Path) -> Result<()> {
    let started = std::time::Instant::now();
    let index = index::scan(path, || true)?;
    let scan_time = started.elapsed();
    let (mut src, info) = Source::open(path)?;
    let (mut frames, mut keys) = (0u64, 0u64);
    let started = std::time::Instant::now();
    while started.elapsed() < std::time::Duration::from_secs(5) {
        let Some((_, key)) = src.next_frame()? else {
            break;
        };
        src.convert_rgba()?;
        frames += 1;
        keys += u64::from(key);
    }
    let secs = started.elapsed().as_secs_f64();
    println!(
        "{} | {}x{} {} {:.3} fps | Index: {} Frames, {} Keyframes in {:.2}s | Decode+RGBA: {} Frames in {:.2}s = {:.1} fps ({} Keyframes)",
        path.file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned()),
        info.width, info.height, info.codec, info.fps,
        index.len(), index.key_count(), scan_time.as_secs_f64(),
        frames, secs, frames as f64 / secs, keys
    );
    Ok(())
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn media(name: &str) -> PathBuf {
        let _ = ffmpeg::init();
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/media")
            .join(name)
    }

    /// Alle Frames eines Testclips, von vorn bis hinten dekodiert (Referenz für Sprünge).
    pub fn all_frames(name: &str) -> Vec<(f64, ColorImage)> {
        let (mut src, _) = Source::open(&media(name)).unwrap();
        let mut out = Vec::new();
        while let Some((pts, _)) = src.next_frame().unwrap() {
            out.push((pts, src.convert_rgba().unwrap()));
        }
        out
    }

    #[test]
    fn rotation_and_pixel_aspect_are_read() {
        // 160×96, im Container um 90° gegen den Uhrzeigersinn gedreht.
        let (src, _) = Source::open(&media("rot.mp4")).unwrap();
        assert_eq!((src.turns, src.pixel_aspect), (3, 1.0));
        assert_eq!(all_frames("rot.mp4")[0].1.size, [96, 160]);
        // 160×96 als 16:9 gekennzeichnet → Pixel sind 16/15 so breit wie hoch.
        let (src, _) = Source::open(&media("ts.ts")).unwrap();
        assert!((src.pixel_aspect - 16.0 / 15.0).abs() < 1e-3);
    }

    #[test]
    fn rotate_quarter_turns() {
        // 2×3:  a b      im Uhrzeigersinn:  e c a
        //       c d                         f d b
        //       e f
        // Zeilenabstand 3: je ein Füllpixel „-“ am Zeilenende.
        let px = |s: &str| -> Vec<Color32> { s.bytes().map(Color32::from_gray).collect() };
        for (turns, size, want) in [
            (0, [2, 3], "abcdef"),
            (1, [3, 2], "ecafdb"),
            (2, [2, 3], "fedcba"),
            (3, [3, 2], "bdface"),
        ] {
            let got = rotate(&px("ab-cd-ef-"), 3, [2, 3], turns);
            assert_eq!((got.size, got.pixels), (size, px(want)), "{turns}");
        }
    }

    #[test]
    fn index_scan_stops_when_video_is_closed() {
        assert!(index::scan(&media("cut.mp4"), || false).is_err());
    }
}
