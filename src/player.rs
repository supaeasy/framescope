//! Player-Zustand: Wiedergabeuhr, Frame-Cache, Seeking und Einzelbild-Schritte.
//!
//! Die UI fragt pro Frame `poll()` ab; der Decoder-Thread liefert Frames in
//! Präsentationsreihenfolge. Zeitstempel stammen aus derselben Berechnung wie im
//! Frame-Index und lassen sich daher exakt vergleichen (Toleranz `EPS`).

use crate::audio::AudioEngine;
use crate::decoder::{Command, DecoderHandle, Event, Frame, VideoInfo};
use crate::index::FrameIndex;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

const EPS: f64 = 1e-6;
/// So lange (Sekunden) wartet das Video nach dem Start auf den Ton, bevor die Systemuhr einspringt.
const AUDIO_START_WAIT: f64 = 0.4;
/// Ab dieser Abweichung (Sekunden) zwischen Ton und angezeigtem Frame wird der Ton neu ausgerichtet.
const AUDIO_ALIGN_TOLERANCE: f64 = 0.08;
/// Vorhalt (Sekunden), mit dem Ton nach einem Sprung auf die fremde Uhr wartet.
const AUDIO_LEAD: f64 = 0.15;
/// So lange (Sekunden) darf der Ton nach Start oder Sprung anlaufen, bevor neu ausgerichtet wird.
const AUDIO_SETTLE: f64 = 0.5;
/// Speicherbudget für den Frame-Cache (rückwärts Schritte ohne neues Decodieren).
const CACHE_BUDGET: usize = 256 * 1024 * 1024;
/// So weit (in Frames) darf der Decoder vorwärts „durchlaufen“, bevor ein Seek günstiger ist.
const MAX_WAIT_FRAMES: usize = 120;
/// Bis zu so viele Frames darf ein laufendes Ziel verlängert werden, ohne neu zu suchen.
const EXTEND_FRAMES: usize = 12;

/// Was der Ton tun soll, wenn das Video einer fremden Uhr folgt (Video B im Vergleich).
#[derive(Debug, PartialEq)]
enum Chase {
    Play,
    Wait,
    Seek(f64),
}

/// `pos`: Tonposition, `clock`: Sollzeit, `running`: Ton läuft, `settled`: letzter Start/Sprung ist
/// lange genug her, um erneut zu springen.
fn chase(pos: f64, clock: f64, running: bool, settled: bool) -> Chase {
    let goal = (clock + AUDIO_LEAD).max(0.0);
    let far = pos < clock - AUDIO_ALIGN_TOLERANCE || pos > clock + 1.0;
    if far && settled && (pos - goal).abs() > AUDIO_ALIGN_TOLERANCE {
        return Chase::Seek(goal);
    }
    // Zu weit voraus: anhalten, bis die Uhr den Ton eingeholt hat.
    let slack = if running { AUDIO_ALIGN_TOLERANCE } else { 0.0 };
    if pos > clock + slack {
        Chase::Wait
    } else {
        Chase::Play
    }
}

pub struct Player {
    handle: DecoderHandle,
    pub path: PathBuf,
    /// Angezeigte und verworfene (zu spät dekodierte) Frames, für die Performance-Anzeige.
    pub shown: u64,
    pub dropped: u64,
    /// Wie oft der Decoder beim Abspielen zu spät lieferte (kein Frame bereit, obwohl fällig).
    pub starved: u64,
    /// Geplanter gemeinsamer Start (Sync): Abspielen beginnt zu diesem Zeitpunkt.
    pending_start: Option<Instant>,
    /// Vorlauf, mit dem ein Start angekündigt wird, solange andere Fenster synchron laufen.
    pub play_delay: Option<std::time::Duration>,
    /// Anzahl Seeks über den Decoder (Sprünge, Schleifen, Sync-Korrekturen).
    pub hard_seeks: u64,
    starving: bool,
    /// Zähler für Zustandsänderungen (Play/Pause/Seek/Schritt); dient der Instanz-Synchronisierung.
    pub events: u64,
    /// Gemessene Dauer eines Seeks bis zum angezeigten Zielframe (Sekunden, geglättet).
    seek_latency: f64,
    seek_started: Option<Instant>,
    /// Fremde Uhr (Vergleichsmodus: Video B läuft auf der Uhr von Video A).
    pub external_clock: Option<f64>,
    /// Loop-Bereich (Frame-Nummern, inklusive) und Schalter.
    pub loop_in: Option<usize>,
    pub loop_out: Option<usize>,
    pub loop_on: bool,
    pub info: Option<VideoInfo>,
    pub index: Option<Arc<FrameIndex>>,
    /// Keyframe-Positionen als Anteil der Dauer (für die Timeline).
    pub key_fracs: Vec<f32>,
    pub playing: bool,
    pub error: Option<String>,
    pub current: Option<Arc<Frame>>,
    serial: u64,
    base_pos: f64,
    base_time: Instant,
    /// Nach einem Seek/Schritt: der erste Frame mit `pts >= target` wird angezeigt.
    target: Option<f64>,
    /// Startzeit des laufenden Hard-Seeks (der Decoder liefert ab hier lückenlos).
    inflight_from: Option<f64>,
    pending: Option<Arc<Frame>>,
    /// PTS des zuletzt vom Decoder empfangenen Frames.
    stream_pts: f64,
    /// PTS des zuletzt über den Decoder-Strom angezeigten Frames.
    stream_shown: f64,
    cache: VecDeque<Arc<Frame>>,
    eof: bool,
    audio: Option<AudioEngine>,
    /// Letzter Start oder Sprung des Tons beim Folgen einer fremden Uhr.
    audio_since: Instant,
    pub volume: f32,
    pub muted: bool,
}

/// Entwickler-Messung (`framescope --step-bench <datei> [Wiederholrate]`): hält die Taste
/// „Frame vor“ gedrückt und meldet, wie lange der angezeigte Frame stillsteht.
pub fn step_bench(path: PathBuf, rate: f64) {
    let mut p = Player::new(path, || {}, 0.0, true, false);
    let t0 = Instant::now();
    while p.frame_count().is_none() || p.current.is_none() {
        p.poll();
        std::thread::sleep(std::time::Duration::from_millis(2));
        if t0.elapsed().as_secs() > 20 {
            println!("Index/Frame nicht verfügbar");
            return;
        }
    }
    p.set_playing(false);
    let (mut last_step, mut last_change) = (Instant::now(), Instant::now());
    let mut worst = 0.0f64;
    let mut stalls = 0;
    let mut secs = 0;
    let start = Instant::now();
    let mut last_no = p.frame_no();
    while start.elapsed().as_secs() < 20 {
        if last_step.elapsed().as_secs_f64() >= 1.0 / rate {
            last_step = Instant::now();
            p.step(1);
        }
        p.poll();
        if start.elapsed().as_secs() > secs {
            secs = start.elapsed().as_secs();
            println!(
                "t={secs}s Frame {:?} Hard-Seeks {}",
                p.frame_no(),
                p.hard_seeks
            );
        }
        if p.frame_no() != last_no {
            let gap = last_change.elapsed().as_secs_f64();
            if gap > 0.15 {
                stalls += 1;
                println!(
                    "Stillstand {:.0} ms bei Frame {:?} (Hard-Seeks bisher {})",
                    gap * 1000.0,
                    last_no,
                    p.hard_seeks
                );
            }
            worst = worst.max(gap);
            last_change = Instant::now();
            last_no = p.frame_no();
        }
        std::thread::sleep(std::time::Duration::from_millis(16));
    }
    println!(
        "Ende bei Frame {:?}, {} Stillstände >150 ms, schlimmster {:.0} ms, Hard-Seeks {}",
        p.frame_no(),
        stalls,
        worst * 1000.0,
        p.hard_seeks
    );
}

impl Player {
    pub fn new(
        path: PathBuf,
        wake: impl Fn() + Send + Sync + Clone + 'static,
        volume: f32,
        muted: bool,
        with_audio: bool,
    ) -> Self {
        let audio = if with_audio {
            AudioEngine::start(&path, volume, muted)
        } else {
            None
        };
        Self {
            handle: DecoderHandle::spawn(path.clone(), wake),
            path,
            shown: 0,
            dropped: 0,
            starved: 0,
            pending_start: None,
            play_delay: None,
            hard_seeks: 0,
            starving: false,
            events: 0,
            seek_latency: 0.15,
            seek_started: None,
            external_clock: None,
            loop_in: None,
            loop_out: None,
            loop_on: false,
            info: None,
            index: None,
            key_fracs: Vec::new(),
            playing: true,
            error: None,
            current: None,
            serial: 0,
            base_pos: 0.0,
            base_time: Instant::now(),
            target: Some(f64::NEG_INFINITY),
            inflight_from: None,
            pending: None,
            stream_pts: f64::NEG_INFINITY,
            stream_shown: f64::NAN,
            cache: VecDeque::new(),
            eof: false,
            audio,
            audio_since: Instant::now(),
            volume,
            muted,
        }
    }

    pub fn fps(&self) -> f64 {
        self.info.as_ref().map_or(25.0, |i| i.fps)
    }

    pub fn duration(&self) -> f64 {
        match (&self.info, &self.index) {
            (Some(i), _) if i.duration > 0.0 => i.duration,
            (_, Some(idx)) => idx.last_pts() + 1.0 / self.fps(),
            _ => 0.0,
        }
    }

    /// Aktuelle Wiedergabeposition in Sekunden.
    pub fn position(&self) -> f64 {
        if self.playing && self.target.is_none() {
            if let Some(clock) = self.external_clock {
                return clock;
            }
            // Audio ist Master-Clock. Direkt nach dem Start wartet das Video, bis der Ton wirklich
            // läuft (sonst springt die Position zurück, sobald die Audio-Clock einsetzt). Ohne Ton,
            // oder wenn er nicht anspringt, läuft die Systemuhr.
            let elapsed = self.base_time.elapsed().as_secs_f64();
            match self.audio.as_ref() {
                Some(a) => a.clock().unwrap_or(if elapsed < AUDIO_START_WAIT {
                    self.base_pos
                } else {
                    self.base_pos + elapsed
                }),
                None => self.base_pos + elapsed,
            }
        } else {
            self.base_pos
        }
    }

    /// Nummer des angezeigten Frames (0-basiert), sobald der Index vorliegt.
    pub fn frame_no(&self) -> Option<usize> {
        let (idx, cur) = (self.index.as_ref()?, self.current.as_ref()?);
        Some(idx.frame_at(cur.pts))
    }

    pub fn frame_count(&self) -> Option<usize> {
        self.index.as_ref().map(|i| i.len())
    }

    /// Verarbeitet Decoder-Events. Rückgabe: `true`, wenn sich `current` geändert hat.
    pub fn poll(&mut self) -> bool {
        if let Ok(idx) = self.handle.index.try_recv() {
            self.index = Some(idx);
        }
        if self.audio.as_ref().is_some_and(AudioEngine::is_gone) {
            // Ohne Ton läuft die Systemuhr ab der aktuellen Position weiter.
            self.base_pos = self.position();
            self.base_time = Instant::now();
            self.audio = None;
        }
        if let Some(at) = self.pending_start {
            if Instant::now() >= at && self.target.is_none() {
                self.pending_start = None;
                // Der geplante Start ist keine neue Bedienung: Zähler zurücksetzen, damit ein
                // Folgefenster sich dadurch nicht selbst zum Führenden erklärt.
                let events = self.events;
                self.set_playing(true);
                self.events = events;
            }
        }
        let mut assigned = 0u64;
        loop {
            let (frame, fresh) = match self.pending.take() {
                Some(f) => (f, false),
                None => match self.handle.events.try_recv() {
                    Ok(Event::Opened(info)) => {
                        self.info = Some(info);
                        continue;
                    }
                    Ok(Event::Frame(f)) => (f, true),
                    Ok(Event::Eof(s)) => {
                        self.eof |= s == self.serial;
                        continue;
                    }
                    Ok(Event::Error(e)) => {
                        self.error = Some(e);
                        break;
                    }
                    Err(_) => break,
                },
            };
            if frame.serial != self.serial {
                continue; // vor einem Seek dekodiert
            }
            if fresh {
                self.stream_pts = frame.pts;
                self.cache_insert(&frame);
            }
            if let Some(t) = self.target {
                if frame.pts < t {
                    continue; // nur für den Cache (Prefetch vor dem Ziel)
                }
                self.target = None;
                self.inflight_from = None;
                if self.playing {
                    self.align_audio(frame.pts);
                }
                if let Some(started) = self.seek_started.take() {
                    let measured = started.elapsed().as_secs_f64();
                    self.seek_latency = (0.7 * self.seek_latency + 0.3 * measured).clamp(0.02, 0.8);
                }
                self.base_pos = frame.pts;
                self.base_time = Instant::now();
            } else {
                let due = self.playing && frame.pts <= self.position();
                if due && self.loop_end_reached(frame.pts) {
                    self.loop_jump();
                    continue;
                }
                if !due {
                    self.pending = Some(frame);
                    break;
                }
            }
            self.stream_shown = frame.pts;
            self.current = Some(frame);
            assigned += 1;
        }
        // Mehrere Frames in einem Durchlauf: nur der letzte wird tatsächlich gezeichnet.
        let changed = assigned > 0;
        self.shown += assigned.min(1);
        self.dropped += assigned.saturating_sub(1);
        // Decoder-Hunger: abgespielt, ein Frame wäre fällig, aber keiner liegt bereit.
        let overdue = self.playing
            && self.target.is_none()
            && !self.eof
            && self.pending.is_none()
            && assigned == 0
            && self
                .current
                .as_ref()
                .is_some_and(|c| self.position() > c.pts + 1.5 / self.fps());
        if overdue && !self.starving {
            self.starved += 1;
        }
        self.starving = overdue;
        self.fill_key_fracs();
        self.sync_audio();
        // Ende erreicht und letzter Frame angezeigt → stoppen.
        if self.eof && self.pending.is_none() && self.playing && self.target.is_none() {
            if self.loop_on {
                self.loop_jump();
            } else {
                self.base_pos = self.current.as_ref().map_or(self.base_pos, |c| c.pts);
                self.playing = false;
                self.events += 1;
            }
        }
        changed
    }

    /// Zeit, ab der die Wiedergabe am Loop-Ende umspringt (`None` = Streamende).
    fn loop_end_time(&self) -> Option<f64> {
        let idx = self.index.as_ref()?;
        idx.pts_of(self.loop_out? + 1)
    }

    /// Ist `pts` (ein fälliger Frame) hinter dem Loop-Ende?
    fn loop_end_reached(&self, pts: f64) -> bool {
        self.loop_on && self.loop_end_time().is_some_and(|end| pts >= end - EPS)
    }

    /// Springt zum Loop-Anfang (oder Videostart) und spielt weiter.
    fn loop_jump(&mut self) {
        let Some(idx) = self.index.clone() else {
            return;
        };
        let start = self.loop_in.unwrap_or(0);
        if let Some(t) = idx.pts_of(start) {
            self.hard_seek(t, t);
        }
    }

    pub fn set_loop_in(&mut self) {
        if let Some(n) = self.frame_no() {
            self.loop_in = Some(n);
            if self.loop_out.is_some_and(|o| o < n) {
                self.loop_out = None;
            }
        }
    }

    pub fn set_loop_out(&mut self) {
        if let Some(n) = self.frame_no() {
            self.loop_out = Some(n);
            if self.loop_in.is_some_and(|i| i > n) {
                self.loop_in = None;
            }
        }
    }

    pub fn clear_loop(&mut self) {
        self.loop_in = None;
        self.loop_out = None;
    }

    /// Loop-Bereich als Anteile der Dauer (nur, wenn mindestens ein Marker gesetzt ist).
    pub fn loop_band(&self) -> Option<(f32, f32)> {
        let idx = self.index.as_ref()?;
        let dur = self.duration();
        if (self.loop_in.is_none() && self.loop_out.is_none()) || dur <= 0.0 {
            return None;
        }
        let start = self.loop_in.and_then(|i| idx.pts_of(i)).unwrap_or(0.0);
        let end = self
            .loop_out
            .and_then(|o| idx.pts_of(o + 1).or(Some(dur)))
            .unwrap_or(dur);
        Some(((start / dur) as f32, (end / dur).min(1.0) as f32))
    }

    fn fill_key_fracs(&mut self) {
        let dur = self.duration();
        if !self.key_fracs.is_empty() || dur <= 0.0 {
            return;
        }
        if let Some(idx) = &self.index {
            self.key_fracs = idx.key_times().map(|t| (t / dur) as f32).collect();
        }
    }

    fn cache_insert(&mut self, frame: &Arc<Frame>) {
        if self.cache.iter().any(|f| (f.pts - frame.pts).abs() < EPS) {
            return;
        }
        self.cache.push_back(frame.clone());
        let cap = self.cache_capacity();
        while self.cache.len() > cap {
            self.cache.pop_front();
        }
    }

    fn cache_capacity(&self) -> usize {
        let bytes = self
            .current
            .as_ref()
            .or(self.cache.back())
            .map_or(1, |f| (f.image.pixels.len() * 4).max(1));
        (CACHE_BUDGET / bytes).clamp(2, 48)
    }

    fn cached(&self, pts: f64) -> Option<Arc<Frame>> {
        self.cache
            .iter()
            .find(|f| (f.pts - pts).abs() < EPS)
            .cloned()
    }

    /// Zeigt `frame` an einem Ziel an, ohne den Decoder-Strom zu berühren.
    fn show_cached(&mut self, frame: Arc<Frame>) {
        self.events += 1;
        self.base_pos = frame.pts;
        self.base_time = Instant::now();
        self.target = None;
        self.current = Some(frame);
    }

    /// Ist der Decoder-Strom direkt hinter dem angezeigten Frame positioniert?
    fn synced(&self) -> bool {
        self.current
            .as_ref()
            .is_some_and(|c| (c.pts - self.stream_shown).abs() < EPS)
    }

    /// Springt per Decoder zu `time`; liefert ab `from` alle Frames (Prefetch für den Cache).
    fn hard_seek(&mut self, time: f64, from: f64) {
        self.events += 1;
        self.hard_seeks += 1;
        crate::dlog::log(|| format!("hard_seek time={time:.3} from={from:.3}"));
        self.seek_started = Some(Instant::now());
        self.inflight_from = Some(from - EPS);
        self.serial += 1;
        self.target = Some(time - EPS);
        self.pending = None;
        self.eof = false;
        self.stream_pts = from - 1.0;
        self.base_pos = time;
        self.base_time = Instant::now();
        if let Some(a) = &self.audio {
            a.seek(time);
        }
        let _ = self.handle.cmd.send(Command::Seek {
            serial: self.serial,
            from: from - EPS,
        });
    }

    /// Seek auf eine Zeit (z. B. Scrubbing). Mit Index frame-genau.
    pub fn seek_time(&mut self, time: f64) {
        let time = time.clamp(0.0, self.duration().max(0.0));
        let was_playing = self.playing;
        match self.index.clone() {
            Some(idx) if !idx.is_empty() => self.goto_frame(idx.frame_at(time)),
            _ => {
                let tol = 0.5 / self.fps();
                self.hard_seek(time - tol, time - tol);
            }
        }
        if was_playing {
            self.set_playing(true);
        }
    }

    /// Zeigt Frame `n` an (aus dem Cache, durch Weiterlaufen des Decoders oder per Seek).
    pub fn goto_frame(&mut self, n: usize) {
        self.events += 1;
        self.pending_start = None;
        let Some(idx) = self.index.clone() else {
            return;
        };
        let Some(t) = idx.pts_of(n.min(idx.len().saturating_sub(1))) else {
            return;
        };
        self.set_playing(false);
        if let Some(f) = self.cached(t) {
            self.show_cached(f);
            return;
        }
        // Ist schon ein Ziel unterwegs (Seek oder Weiterlaufen) und liegt das neue knapp dahinter
        // oder gleich: nicht neu starten, sondern das Ziel verlängern. Sonst käme bei gehaltener
        // Pfeiltaste (Wiederholrate schneller als ein Seek) nie ein Frame an.
        if let Some(cur) = self.target.filter(|c| c.is_finite()) {
            let cf = idx.frame_at(cur.max(0.0) + EPS);
            let tf = idx.frame_at(t);
            if tf >= cf
                && tf - cf <= EXTEND_FRAMES
                && self.inflight_from.is_none_or(|from| t >= from)
            {
                self.target = Some(t - EPS);
                self.base_pos = t;
                return;
            }
        }
        self.inflight_from = None;
        // Weiterlaufen lohnt nur, wenn zwischen Decoder-Position und Ziel kein Keyframe liegt
        // (sonst ist ein Seek zum Keyframe schneller).
        if self.stream_pts.is_finite() && t > self.stream_pts && !self.eof {
            let (sf, tf) = (idx.frame_at(self.stream_pts.max(0.0)), idx.frame_at(t));
            let key_between = idx.next_key(sf).is_some_and(|k| k <= tf);
            // Wenige Frames weiter dekodieren ist immer billiger als ein Seek, auch über einen
            // Keyframe hinweg (der Seek müsste die GOP davor neu dekodieren).
            if (!key_between && tf - sf <= MAX_WAIT_FRAMES) || tf - sf <= EXTEND_FRAMES {
                self.target = Some(t - EPS);
                self.base_pos = t;
                return;
            }
        }
        let start = n.saturating_sub(self.cache_capacity() - 1);
        let from = idx.pts_of(start).unwrap_or(t);
        self.hard_seek(t, from);
    }

    /// Einzelbild vor/zurück.
    pub fn step(&mut self, delta: isize) {
        let (Some(n), Some(count)) = (self.frame_no(), self.frame_count()) else {
            return;
        };
        let new = n.saturating_add_signed(delta).min(count.saturating_sub(1));
        self.goto_frame(new);
    }

    /// `n` Keyframes vor (positiv) bzw. zurück (negativ) springen.
    pub fn step_key_n(&mut self, n: isize) {
        let (Some(mut frame), Some(idx)) = (self.frame_no(), self.index.clone()) else {
            return;
        };
        for _ in 0..n.unsigned_abs() {
            let next = if n > 0 {
                idx.next_key(frame)
            } else {
                idx.prev_key(frame)
            };
            match next {
                Some(k) => frame = k,
                None => break,
            }
        }
        self.goto_frame(frame);
    }

    fn at_end(&self) -> bool {
        match (self.frame_no(), self.frame_count()) {
            (Some(n), Some(count)) => n + 1 >= count,
            _ => self.eof && self.pending.is_none(),
        }
    }

    pub fn set_playing(&mut self, play: bool) {
        self.pending_start = None;
        crate::dlog::log(|| format!("set_playing {play} (war {})", self.playing));
        if play == self.playing {
            return;
        }
        self.events += 1;
        if let (true, true, false, Some(cur)) = (
            play,
            self.target.is_none(),
            self.synced(),
            self.current.clone(),
        ) {
            // Nach Cache-Schritten steht der Decoder woanders → neu ausrichten.
            self.hard_seek(cur.pts, cur.pts);
        }
        self.base_pos = self.position();
        self.base_time = Instant::now();
        self.playing = play;
        if play && self.target.is_none() {
            if let Some(c) = self.current.clone() {
                self.align_audio(c.pts);
            }
        }
        self.sync_audio();
    }

    /// Richtet den Ton auf die Zeit `pts` aus, falls er an einer anderen Stelle steht. Das passiert,
    /// wenn das Video ohne Seek nachgeholt wurde (Decoder läuft vorwärts oder Frame aus dem Cache).
    fn align_audio(&self, pts: f64) {
        if self.external_clock.is_some() {
            return; // `sync_audio` richtet den Ton an der fremden Uhr aus
        }
        if let Some(a) = &self.audio {
            if (a.position_hint() - pts).abs() > AUDIO_ALIGN_TOLERANCE {
                crate::dlog::log(|| {
                    format!("audio ausrichten: {:.3} -> {pts:.3}", a.position_hint())
                });
                a.seek(pts);
            }
        }
    }

    /// Ton läuft nur, wenn abgespielt wird und der Zielframe bereits angezeigt ist.
    fn sync_audio(&mut self) {
        let Some(a) = &self.audio else { return };
        let mut play = self.playing && self.target.is_none();
        if let (true, Some(clock)) = (play, self.external_clock) {
            let pos = a.clock().unwrap_or(a.position_hint());
            let settled = self.audio_since.elapsed().as_secs_f64() > AUDIO_SETTLE;
            let action = chase(pos, clock, a.is_playing(), settled);
            play = action == Chase::Play;
            if let Chase::Seek(to) = action {
                a.seek(to);
            }
            if matches!(action, Chase::Seek(_)) || (play && !a.is_playing()) {
                self.audio_since = Instant::now();
            }
        }
        a.set_playing(play);
    }

    /// Führt gerade die Audio-Clock die Wiedergabe?
    pub fn audio_is_master(&self) -> bool {
        self.playing
            && self.target.is_none()
            && self.audio.as_ref().is_some_and(|a| a.clock().is_some())
    }

    pub fn has_audio(&self) -> bool {
        self.audio.as_ref().is_some_and(AudioEngine::is_ready)
    }

    pub fn set_volume(&mut self, v: f32) {
        self.volume = v.clamp(0.0, 1.0);
        if let Some(a) = &self.audio {
            a.set_volume(self.volume);
        }
    }

    pub fn set_muted(&mut self, m: bool) {
        self.muted = m;
        if let Some(a) = &self.audio {
            a.set_muted(m);
        }
    }

    /// Richtet den Player hart auf `t`/`playing` aus (Vergleichsmodus, bei jeder Aktion des Masters).
    /// Rückgabe `false`: noch nicht vollständig ausgeführt (Index fehlt) – später erneut aufrufen.
    pub fn mirror(&mut self, t: f64, playing: bool) -> bool {
        self.follow(t, playing, 0.0, true, None);
        playing || self.index.is_some()
    }

    /// Steht der Player ruhig auf dem Frame zur Zeit `t`, und liegt der Decoder-Strom direkt dahinter?
    /// Dann kann die Wiedergabe ohne Seek sofort starten.
    fn ready_at(&self, t: f64) -> bool {
        self.target.is_none()
            && self.synced()
            && match (&self.index, self.frame_no()) {
                (Some(idx), Some(n)) => idx.frame_at(t) == n,
                _ => false,
            }
    }

    /// Zeitpunkt eines angekündigten Starts (nur solange er noch aussteht).
    pub fn scheduled_start(&self) -> Option<Instant> {
        self.pending_start
    }

    /// Folgt einer fremden Instanz: gleiche Position `t` (Sekunden) und gleicher Abspielzustand.
    ///
    /// * Mit `start_at` (angekündigter gemeinsamer Start): auf den Frame bei `t` vorbereiten und
    ///   zur Startzeit loslaufen.
    /// * Steht der Player schon auf dem richtigen Frame, startet er sofort ohne Seek.
    /// * Beim Abspielen wird nur bei Abweichung über `tol` (und erlaubter Korrektur) gesprungen;
    ///   dabei wird die gemessene Seek-Dauer vorgehalten.
    ///
    /// Rückgabe: `true`, wenn ein Sprung/Seek ausgelöst wurde.
    pub fn follow(
        &mut self,
        t: f64,
        playing: bool,
        tol: f64,
        may_correct: bool,
        start_at: Option<Instant>,
    ) -> bool {
        let dur = self.duration();
        // Nach einem Sprung beim Abspielen: um die Seek-Dauer vorhalten (`seek_time` begrenzt selbst).
        let ahead = t + self.seek_latency;
        let t = if dur > 0.0 {
            t.clamp(0.0, dur)
        } else {
            t.max(0.0)
        };
        crate::dlog::log(|| {
            format!(
                "follow t={t:.3} playing={playing} start_at={} (lokal: playing={} pos={:.3} target={:?})",
                start_at.is_some(),
                self.playing,
                self.position(),
                self.target
            )
        });
        if playing {
            if let Some(at) = start_at {
                if self.playing {
                    self.set_playing(false);
                }
                let moved = self.follow(t, false, 0.0, true, None);
                self.pending_start = Some(at);
                return moved;
            }
            if self.pending_start.is_some() {
                return false; // wartet auf den angekündigten Start
            }
            if !self.playing && self.ready_at(t) {
                self.set_playing(true);
                return false;
            }
            let off = if self.playing {
                (self.position() - t).abs()
            } else {
                f64::INFINITY
            };
            if self.playing && !(off > tol && may_correct) {
                return false;
            }
            let was_playing = self.playing;
            self.seek_time(ahead);
            if !was_playing {
                self.set_playing(true);
            }
            true
        } else {
            self.pending_start = None;
            if self.playing {
                self.set_playing(false);
            }
            let Some(idx) = self.index.clone() else {
                return false;
            };
            let n = idx.frame_at(t);
            if self.frame_no() == Some(n) && self.target.is_none() {
                return false;
            }
            self.goto_frame(n);
            true
        }
    }

    pub fn toggle(&mut self) {
        if !self.playing && self.at_end() {
            // Am Ende: von vorn beginnen.
            let t0 = self.index.as_ref().and_then(|i| i.pts_of(0)).unwrap_or(0.0);
            self.hard_seek(t0, t0);
        }
        if self.pending_start.take().is_some() {
            // Ein angekündigter Start wird durch erneutes Drücken abgebrochen.
            self.events += 1;
            return;
        }
        if !self.playing {
            if let Some(delay) = self.play_delay {
                // Andere Fenster laufen synchron: Start ankündigen, damit alle gemeinsam loslaufen.
                self.events += 1;
                self.pending_start = Some(Instant::now() + delay);
                return;
            }
        }
        self.set_playing(!self.playing);
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::decoder::tests::{all_frames, media};
    use std::time::Duration;

    /// Pollt, bis `done` gilt (höchstens 10 s).
    fn wait(p: &mut Player, done: impl Fn(&Player) -> bool) {
        let t = Instant::now();
        while !done(p) {
            assert!(t.elapsed() < Duration::from_secs(10), "Zeit abgelaufen");
            p.poll();
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Öffnet einen Testclip ohne Ton und hält ihn am ersten Frame an.
    pub fn open(name: &str) -> Player {
        let mut p = Player::new(media(name), || {}, 0.0, true, false);
        wait(&mut p, |p| p.index.is_some() && p.current.is_some());
        p.goto_frame(0);
        wait(&mut p, |p| p.target.is_none());
        p
    }

    /// Jeder Sprung muss genau das Bild zeigen, das beim Durchlauf von vorn an dieser Stelle kommt.
    #[test]
    fn seeks_are_frame_accurate() {
        for name in ["ts.ts", "cut.mp4"] {
            let all = all_frames(name);
            let mut p = open(name);
            assert_eq!(p.frame_count(), Some(all.len()), "{name}: Anzahl Frames");
            // Schrittweite teilerfremd zur Länge: jede Nummer kommt einmal, vor und zurück.
            for k in 0..all.len() {
                let n = (k * 37 + 13) % all.len();
                p.cache.clear();
                p.goto_frame(n);
                wait(&mut p, |p| p.target.is_none());
                assert_eq!(p.frame_no(), Some(n), "{name}: Nummer");
                let shown = p.current.as_ref().unwrap();
                assert!(
                    *shown.image == all[n].1,
                    "{name}: falsches Bild bei Frame {n}"
                );
            }
        }
    }

    #[test]
    fn audio_chases_foreign_clock() {
        // Passt: spielen, auch mit kleiner Abweichung.
        assert_eq!(chase(5.0, 5.0, false, true), Chase::Play);
        assert_eq!(chase(5.05, 5.0, true, true), Chase::Play);
        // Voraus: warten. Auch vor dem Anfang von B (negativer Versatz), ohne zu springen.
        assert_eq!(chase(5.15, 5.0, false, true), Chase::Wait);
        assert_eq!(chase(5.2, 5.0, true, true), Chase::Wait);
        assert_eq!(chase(0.0, -2.0, false, true), Chase::Wait);
        // Hinterher oder weit weg: springen, aber erst, wenn der letzte Sprung angelaufen ist.
        assert_eq!(chase(4.0, 5.0, true, true), Chase::Seek(5.0 + AUDIO_LEAD));
        assert_eq!(chase(9.0, 5.0, false, true), Chase::Seek(5.0 + AUDIO_LEAD));
        assert_eq!(chase(4.0, 5.0, true, false), Chase::Play);
    }
}
