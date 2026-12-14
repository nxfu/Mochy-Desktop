// one long-lived thread that turns the current song into samples at the speaker's rate, fades into the next one, and keeps the ring topped up

use super::stream::{Reader, StreamBuffer};
use super::Shared;
use rtrb::Producer;
use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Fft, FixedSync, Resampler};
use std::f32::consts::FRAC_PI_2;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use symphonia::core::codecs::audio::{AudioDecoder, AudioDecoderOptions};
use symphonia::core::codecs::registry::CodecRegistry;
use symphonia::core::common::Tier;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo, TrackType};
use symphonia::core::io::{MediaSourceStream, MediaSourceStreamOptions};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::units::{Time, TimeBase, Timestamp};
use openjoc_api::{BinauralConfig, OpenJocConfig, OpenJocPacket, OpenJocSession, RenderMode};

// the resampler takes the song this many frames at a time
const CHUNK: usize = 1024;

// the next song only opens once this much of it has arrived, so opening it never stalls the one still playing
const NEXT_READY_BYTES: usize = 192 * 1024;

pub(crate) enum Command {
    Load { buffer: Arc<StreamBuffer>, gain: f32, duration: f64 },
    // the song to fade into (or follow with no gap) once this one nears its end
    Queue { buffer: Arc<StreamBuffer>, gain: f32, duration: f64 },
    Unqueue,
    Seek(f64),
    Stop,
}

// the song being decoded, its demuxer, its decoder and the resampler between its rate and the speaker's
struct Session {
    format: Box<dyn FormatReader>,
    decoder: Option<Box<dyn AudioDecoder>>,
    joc: Option<OpenJocSession>,
    track: u32,
    meta: super::DecodedMeta,
    resampler: Option<Fft<f32>>,
    // decoded stereo waiting to fill a resampler chunk
    pending: Vec<f32>,
    // frames to throw away after a seek, which lands a little before where it was asked to
    skip: u64,
    scratch: Vec<f32>,
    dash_source: Option<(Arc<StreamBuffer>, u32)>,
    time_base: Option<TimeBase>,
    input_rate: u32,
    demux_failed: bool,
}

// a song with what it needs around its session, its bytes, its loudness evening, its length and how far it has been decoded
struct Track {
    session: Session,
    buffer: Arc<StreamBuffer>,
    gain: f32,
    duration: f64,
    // output frames made from it so far, which says where in the song the decoder is
    frames: u64,
}

// a song waiting its turn, not opened yet
struct Queued {
    buffer: Arc<StreamBuffer>,
    gain: f32,
    duration: f64,
}

// two songs overlapping, the outgoing one fading down while the next one comes up
struct Fade {
    next: Track,
    done: u64,
    total: u64,
    out: Vec<f32>,
    inc: Vec<f32>,
    out_ended: bool,
}

struct Decoder {
    shared: Arc<Shared>,
    rate: u32,
    channels: usize,
    current: Option<Track>,
    queued: Option<Queued>,
    fade: Option<Fade>,
    // samples ready for the ring, and the frames written into it so far
    ready: Vec<f32>,
    written: u64,
}

pub(crate) fn run(commands: Receiver<Command>, mut ring: Producer<f32>, shared: Arc<Shared>, out_rate: u32, out_channels: usize) {
    let mut d = Decoder { shared, rate: out_rate, channels: out_channels, current: None, queued: None, fade: None, ready: Vec::new(), written: 0 };
    loop {
        // when idle it sleeps until told to do something, and when busy it only glances at the mailbox between chunks
        let command = if d.current.is_none() && d.ready.is_empty() {
            match commands.recv() {
                Ok(c) => Some(c),
                Err(_) => return,
            }
        } else {
            match commands.recv_timeout(Duration::ZERO) {
                Ok(c) => Some(c),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => return,
            }
        };
        if let Some(command) = command {
            d.obey(command);
            continue;
        }

        // samples go into the ring in whole frames, as many as fit, and the rest waits for the speaker to make room
        if !d.ready.is_empty() {
            let fits = (ring.slots() / d.channels) * d.channels;
            let n = fits.min(d.ready.len());
            if n == 0 {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            }
            if let Ok(chunk) = ring.write_chunk_uninit(n) {
                chunk.fill_from_iter(d.ready.drain(..n));
                d.written += (n / d.channels) as u64;
            }
            continue;
        }
        d.produce();
    }
}

impl Decoder {
    fn obey(&mut self, command: Command) {
        match command {
            Command::Load { buffer, gain, duration } => {
                self.ready.clear();
                self.fade = None;
                self.queued = None;
                self.flush(0.0);
                self.shared.decoded_all.store(false, Ordering::Release);
                self.shared.ended.store(false, Ordering::Release);
                self.current = match open(buffer.clone(), self.rate) {
                    Ok(session) => {
                        session.log_dash_format();
                        if let Ok(mut slot) = self.shared.decoded.lock() {
                            *slot = session.meta.clone();
                        }
                        Some(Track { session, buffer, gain, duration, frames: 0 })
                    }
                    // a song skipped while it was still opening goes quietly, or its error would land on the next one
                    Err(e) => {
                        if !buffer.dropped() {
                            self.shared.fail(e);
                        }
                        None
                    }
                };
            }
            Command::Queue { buffer, gain, duration } => {
                if self.fade.is_none() {
                    self.queued = Some(Queued { buffer, gain, duration });
                }
            }
            Command::Unqueue => {
                if self.fade.is_none() {
                    self.queued = None;
                }
            }
            Command::Seek(seconds) => {
                // a switch the speaker hasn't reached yet happens now, so the ui and the sound agree on which song this seek is in
                if self.shared.switch_at.swap(u64::MAX, Ordering::AcqRel) != u64::MAX {
                    self.shared.switched.store(true, Ordering::Release);
                }
                // a fade in progress is called off, and the next song goes back to waiting
                if let Some(fade) = self.fade.take() {
                    self.queued = Some(Queued { buffer: fade.next.buffer, gain: fade.next.gain, duration: fade.next.duration });
                }
                if let Some(track) = &mut self.current {
                    let seconds = if track.session.dash_source.is_some() && track.duration > 0.0 {
                        seconds.min((track.duration - 1.0 / self.rate as f64).max(0.0))
                    } else {
                        seconds
                    };
                    if !track.session.seek(seconds) {
                        return;
                    }
                    self.ready.clear();
                    track.frames = (seconds * self.rate as f64) as u64;
                    self.flush(seconds);
                    self.shared.decoded_all.store(false, Ordering::Release);
                    self.shared.ended.store(false, Ordering::Release);
                }
            }
            Command::Stop => {
                self.current = None;
                self.queued = None;
                self.fade = None;
                self.ready.clear();
                self.flush(0.0);
            }
        }
    }

    // empties what's queued for the speaker and starts counting the position again from seconds
    fn flush(&self, seconds: f64) {
        self.shared.switch_at.store(u64::MAX, Ordering::Release);
        self.shared.base_ms.store((seconds * 1000.0) as u64, Ordering::Release);
        self.shared.flush.store(true, Ordering::Release);
        // the speaker drops what's queued on its next pass, which is a few milliseconds away
        for _ in 0..100 {
            if !self.shared.flush.load(Ordering::Acquire) {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    // where in the output the next sample to be made will land
    fn produced(&self) -> u64 {
        self.written + (self.ready.len() / self.channels) as u64
    }

    fn fade_secs(&self) -> f64 {
        self.shared.crossfade_ms.load(Ordering::Acquire) as f64 / 1000.0
    }

    fn produce(&mut self) {
        if self.fade.is_some() {
            self.produce_fade();
            return;
        }
        let Some(track) = &self.current else { return };
        // close enough to the end with the next song in hand, so start fading
        let fade = self.fade_secs();
        let at = track.frames as f64 / self.rate as f64;
        let due = fade > 0.05 && track.duration > fade * 2.0 && at >= track.duration - fade;
        if due && self.queued.as_ref().is_some_and(|q| q.buffer.has_enough(NEXT_READY_BYTES)) {
            if let Some(next) = self.open_queued() {
                let total = (fade * self.rate as f64) as u64;
                self.mark_switch();
                self.fade = Some(Fade { next, done: 0, total: total.max(1), out: Vec::new(), inc: Vec::new(), out_ended: false });
                return;
            }
        }
        let Some(track) = &mut self.current else { return };
        match track.session.next_stereo() {
            Some(mut stereo) => {
                scale(&mut stereo, track.gain);
                track.frames += (stereo.len() / 2) as u64;
                spread(&stereo, self.channels, &mut self.ready);
            }
            None => self.finish_current(),
        }
    }

    // the song ran out, a failed download says so unless the song was skipped, a queued song follows with no gap, otherwise the speaker plays out what's left
    fn finish_current(&mut self) {
        if let Some(track) = self.current.as_ref().filter(|t| t.buffer.failed() || t.session.demux_failed) {
            let skipped = track.buffer.dropped();
            let message = if track.buffer.failed() {
                track.buffer.error().unwrap_or("The connection dropped partway through this song.")
            } else {
                "This song has a damaged audio segment."
            };
            self.current = None;
            if !skipped {
                self.shared.fail(message.into());
            }
            return;
        }
        if self.queued.is_some() {
            if let Some(next) = self.open_queued() {
                if let Ok(mut slot) = self.shared.decoded.lock() {
                    *slot = next.session.meta.clone();
                }
                self.mark_switch();
                self.current = Some(next);
                return;
            }
        }
        self.current = None;
        self.shared.decoded_all.store(true, Ordering::Release);
    }

    fn open_queued(&mut self) -> Option<Track> {
        let q = self.queued.take()?;
        match open(q.buffer.clone(), self.rate) {
            Ok(session) => {
                session.log_dash_format();
                Some(Track { session, buffer: q.buffer, gain: q.gain, duration: q.duration, frames: 0 })
            }
            Err(_) => None,
        }
    }

    // the speaker counts the next song from here on
    fn mark_switch(&self) {
        self.shared.switch_at.store(self.produced(), Ordering::Release);
    }

    // both songs, mixed on equal-power curves, one chunk at a time
    fn produce_fade(&mut self) {
        let Some(fade) = &mut self.fade else { return };
        let Some(cur) = &mut self.current else {
            // nothing to fade from any more, the next song simply carries on
            if let Some(f) = self.fade.take() {
                self.current = Some(f.next);
            }
            return;
        };
        let want = CHUNK * 2;
        while fade.out.len() < want && !fade.out_ended {
            match cur.session.next_stereo() {
                Some(mut s) => {
                    scale(&mut s, cur.gain);
                    fade.out.extend_from_slice(&s);
                }
                None => fade.out_ended = true,
            }
        }
        let mut next_ended = false;
        while fade.inc.len() < want {
            match fade.next.session.next_stereo() {
                Some(mut s) => {
                    scale(&mut s, fade.next.gain);
                    fade.inc.extend_from_slice(&s);
                }
                None => {
                    next_ended = true;
                    break;
                }
            }
        }
        let frames = if fade.out_ended { fade.inc.len() / 2 } else { (fade.out.len() / 2).min(fade.inc.len() / 2) };
        let mut mixed = Vec::with_capacity(frames * 2);
        for k in 0..frames {
            let t = ((fade.done + k as u64) as f32 / fade.total as f32).min(1.0);
            let (down, up) = ((t * FRAC_PI_2).cos(), (t * FRAC_PI_2).sin());
            let a = |i: usize| fade.out.get(i).copied().unwrap_or(0.0);
            mixed.push(a(k * 2) * down + fade.inc[k * 2] * up);
            mixed.push(a(k * 2 + 1) * down + fade.inc[k * 2 + 1] * up);
        }
        fade.out.drain(..(frames * 2).min(fade.out.len()));
        fade.inc.drain(..frames * 2);
        fade.done += frames as u64;
        fade.next.frames += frames as u64;
        cur.frames += frames as u64;
        spread(&mixed, self.channels, &mut self.ready);
        let over = fade.done >= fade.total || (fade.out_ended && fade.out.is_empty()) || next_ended;
        if over {
            if let Some(f) = self.fade.take() {
                let mut rest = f.inc;
                if !rest.is_empty() {
                    spread(&std::mem::take(&mut rest), self.channels, &mut self.ready);
                }
                if let Ok(mut slot) = self.shared.decoded.lock() {
                    *slot = f.next.session.meta.clone();
                }
                self.current = Some(f.next);
            }
        }
    }
}

fn scale(stereo: &mut [f32], gain: f32) {
    if (gain - 1.0).abs() > 1e-4 {
        stereo.iter_mut().for_each(|s| *s *= gain);
    }
}

// symphonia's own decoders plus opus, built once, so a phone's opus files and webm downloads play like any other song
fn codecs() -> &'static CodecRegistry {
    static CODECS: OnceLock<CodecRegistry> = OnceLock::new();
    CODECS.get_or_init(|| {
        let mut registry = CodecRegistry::new();
        symphonia::default::register_enabled_codecs(&mut registry);
        registry.register_audio_decoder_at_tier::<symphonia_opus::OpusDecoder>(Tier::Fallback);
        registry
    })
}

fn open(buffer: Arc<StreamBuffer>, out_rate: u32) -> Result<Session, String> {
    let failed = buffer.clone();
    let reader = Reader::new(buffer);
    let probing = reader.probing.clone();
    probing.store(true, Ordering::Release);
    let source = MediaSourceStream::new(Box::new(reader), MediaSourceStreamOptions::default());
    let mut hint = Hint::new();
    hint.with_extension("m4a");
    let format = symphonia::default::get_probe().probe(&hint, source, FormatOptions::default(), MetadataOptions::default()).map_err(|_| {
        if failed.failed() {
            failed.error().unwrap_or("Couldn't download this song. Check your connection and try again.").to_string()
        } else {
            "This song's file looks damaged, so it can't play.".to_string()
        }
    })?;
    probing.store(false, Ordering::Release);
    let track = format.default_track(TrackType::Audio).ok_or("This song has no sound in it.")?;
    let track_id = track.id;
    let time_base = track.time_base;
    let params = track.codec_params.as_ref().and_then(|p| p.audio()).ok_or("This song has no sound in it.")?.clone();
    let is_eac3 = params.codec == symphonia::core::codecs::audio::well_known::CODEC_ID_EAC3;
    let (decoder, joc, codec_name) = if is_eac3 {
        let config = OpenJocConfig {
            render_mode: RenderMode::Binaural,
            speaker_layout: "7.1.4".to_owned(),
            binaural: Some(BinauralConfig::builtin_generic("7.1.4")),
            ..OpenJocConfig::default()
        };
        let session = OpenJocSession::new(config)
            .map_err(|error| format!("Dolby Atmos renderer could not start: {error}"))?;
        (None, Some(session), "DOLBY ATMOS (E-AC-3 JOC)".to_owned())
    } else {
        let decoder = codecs()
            .make_audio_decoder(&params, &AudioDecoderOptions::default())
            .map_err(|_| "This song comes in a format the app can't play yet.".to_string())?;
        let name = decoder.codec_info().short_name.to_uppercase();
        (Some(decoder), None, name)
    };
    let in_rate = params.sample_rate.unwrap_or(44_100);
    let in_rate = if is_eac3 { 48_000 } else { in_rate };
    let channels = if is_eac3 { Some(2) } else { params.channels.as_ref().map(|c| c.count()).filter(|&n| n > 0) };
    let meta = super::DecodedMeta {
        codec: Some(codec_name),
        sample_rate: Some(in_rate),
        channels,
        bit_depth: params.bits_per_sample,
        resampled_from: (in_rate != out_rate).then_some(in_rate),
        resampled_to: (in_rate != out_rate).then_some(out_rate),
    };
    let resampler = if in_rate == out_rate {
        None
    } else {
        Some(Fft::<f32>::new(in_rate as usize, out_rate as usize, CHUNK, 2, FixedSync::Input).map_err(|_| "Couldn't match the speaker's sample rate.".to_string())?)
    };
    Ok(Session {
        format, decoder, joc, track: track_id, meta, resampler, pending: Vec::new(),
        skip: 0, scratch: Vec::new(), dash_source: failed.fragmented().then_some((failed, out_rate)),
        time_base, input_rate: in_rate, demux_failed: false,
    })
}

impl Session {
    fn log_dash_format(&self) {
        if self.dash_source.is_some() {
            crate::diag::log(&format!(
                "DASH decoder opened {} at {} Hz, bit depth {:?}",
                self.meta.codec.as_deref().unwrap_or("unknown codec"),
                self.input_rate,
                self.meta.bit_depth,
            ));
        }
    }

    fn seek(&mut self, seconds: f64) -> bool {
        if let Some((buffer, out_rate)) = &self.dash_source {
            // Start the fragment scan at the initialization segment again.
            // Symphonia's MP4 iterator cannot reliably revisit fragments after EOF.
            let Ok(mut session) = open(buffer.clone(), *out_rate) else { return false };
            if !session.seek_in_place(seconds) {
                return false;
            }
            *self = session;
            return true;
        }
        self.seek_in_place(seconds)
    }

    fn seek_in_place(&mut self, seconds: f64) -> bool {
        let Some(time) = Time::try_from_secs_f64(seconds.max(0.0)) else { return false };
        match self.format.seek(SeekMode::Accurate, SeekTo::Time { time, track_id: Some(self.track) }) {
            Ok(seeked) => {
                let ticks = seeked.required_ts.get().saturating_sub(seeked.actual_ts.get()).max(0);
                self.skip = if self.dash_source.is_some() {
                    self.time_base.and_then(|base| base.calc_time(Timestamp::new(ticks)))
                        .map(|time| (time.as_secs_f64() * self.input_rate as f64).round() as u64)
                        .unwrap_or(ticks as u64)
                } else {
                    ticks as u64
                };
            }
            Err(_) if self.dash_source.is_some() => return false,
            Err(_) => {}
        }
        if let Some(decoder) = &mut self.decoder { decoder.reset(); }
        self.pending.clear();
        if let Some(r) = &mut self.resampler {
            r.reset();
        }
        true
    }

    // the next stretch of the song as interleaved stereo at the speaker's rate, or none at the end
    fn next_stereo(&mut self) -> Option<Vec<f32>> {
        loop {
            let packet = match self.format.next_packet() {
                Ok(Some(p)) => p,
                Ok(None) => return self.drain(),
                Err(_) => {
                    if self.dash_source.is_some() {
                        self.demux_failed = true;
                        crate::diag::log("DASH demuxer could not read the next audio packet");
                    }
                    return self.drain();
                }
            };
            if packet.track_id != self.track {
                continue;
            }
            // a damaged packet is skipped rather than ending the song
            if let Some(joc) = &mut self.joc {
                let result = joc.push_packet(OpenJocPacket {
                    data: &packet.data,
                    pts_samples: None,
                    discontinuity: false,
                    preroll: false,
                });
                if let Err(error) = result {
                    crate::diag::log(&format!("Dolby Atmos access unit rejected: {error}"));
                    continue;
                }
                match joc.receive_frame() {
                    Some(frame) => {
                        let mut stereo = frame.interleaved_f32;
                        if self.skip > 0 {
                            let drop = (self.skip as usize).min(stereo.len() / 2);
                            stereo.drain(..drop * 2);
                            self.skip -= drop as u64;
                        }
                        let out = self.resample(stereo, false);
                        if !out.is_empty() { return Some(out); }
                    }
                    None => continue,
                }
                continue;
            }
            let Some(decoder) = &mut self.decoder else { continue };
            let Ok(decoded) = decoder.decode(&packet) else { continue };
            let channels = decoded.spec().channels().count().max(1);
            self.scratch.clear();
            decoded.copy_to_vec_interleaved::<f32>(&mut self.scratch);
            let mut stereo = to_stereo(&self.scratch, channels);
            if self.skip > 0 {
                let drop = (self.skip as usize).min(stereo.len() / 2);
                stereo.drain(..drop * 2);
                self.skip -= drop as u64;
            }
            let out = self.resample(stereo, false);
            if !out.is_empty() {
                return Some(out);
            }
        }
    }

    // whatever the resampler is still holding once the song has run out
    fn drain(&mut self) -> Option<Vec<f32>> {
        if self.resampler.is_none() || self.pending.is_empty() {
            return None;
        }
        let out = self.resample(Vec::new(), true);
        (!out.is_empty()).then_some(out)
    }

    fn resample(&mut self, stereo: Vec<f32>, last: bool) -> Vec<f32> {
        let Some(resampler) = &mut self.resampler else { return stereo };
        self.pending.extend_from_slice(&stereo);
        let mut out = Vec::new();
        let mut chunk_out = vec![0.0f32; resampler.output_frames_max() * 2];
        while self.pending.len() >= CHUNK * 2 || (last && !self.pending.is_empty()) {
            let frames = (self.pending.len() / 2).min(CHUNK);
            let mut input = self.pending[..frames * 2].to_vec();
            // the final short chunk is padded with silence because the resampler only takes whole chunks
            input.resize(CHUNK * 2, 0.0);
            let Ok(input_adapter) = InterleavedSlice::new(&input, 2, CHUNK) else { break };
            let out_frames = resampler.output_frames_max();
            let Ok(mut output_adapter) = InterleavedSlice::new_mut(&mut chunk_out, 2, out_frames) else { break };
            let Ok((_, produced)) = resampler.process_into_buffer(&input_adapter, &mut output_adapter, None) else { break };
            out.extend_from_slice(&chunk_out[..produced * 2]);
            self.pending.drain(..frames * 2);
        }
        out
    }
}

fn to_stereo(samples: &[f32], channels: usize) -> Vec<f32> {
    match channels {
        2 => samples.to_vec(),
        1 => samples.iter().flat_map(|s| [*s, *s]).collect(),
        n => samples.chunks(n).flat_map(|f| [f[0], f[1]]).collect(),
    }
}

// stereo laid out for however many channels the speaker has, left and right first and any others silent
fn spread(stereo: &[f32], channels: usize, out: &mut Vec<f32>) {
    if channels == 2 {
        out.extend_from_slice(stereo);
        return;
    }
    for frame in stereo.chunks(2) {
        match channels {
            1 => out.push((frame[0] + frame[1]) * 0.5),
            _ => {
                out.push(frame[0]);
                out.push(frame[1]);
                out.extend(std::iter::repeat_n(0.0, channels - 2));
            }
        }
    }
}

#[cfg(test)]
mod dash_tests {
    use super::*;

    #[test]
    fn fragmented_flac_starts_before_completion_and_seeks_both_ways() {
        // One second of constant 0.25 PCM encoded as 24-bit, 96 kHz FLAC by FFmpeg.
        let buffer = StreamBuffer::new();
        buffer.mark_fragmented();
        buffer.push(include_bytes!("../../tests/fixtures/dash-flac-start.mp4"));
        let feeder = buffer.clone();
        let (finish, wait) = std::sync::mpsc::channel();
        let download = std::thread::spawn(move || {
            let early = wait.recv_timeout(Duration::from_secs(5)).is_ok();
            feeder.push(include_bytes!("../../tests/fixtures/dash-flac-end.m4s"));
            feeder.finish(true);
            early
        });
        let mut session = open(buffer, 96_000).unwrap();
        assert_eq!(session.meta.sample_rate, Some(96_000));
        assert_eq!(session.meta.bit_depth, Some(24));
        let samples = session.next_stereo().unwrap();
        assert!(samples.iter().all(|&sample| sample == 0.25));
        let _ = finish.send(());
        assert!(download.join().unwrap(), "decoder waited for the full track");
        assert!(session.seek(0.75));
        assert!(session.skip > 0);
        let mut frames = 0;
        while let Some(samples) = session.next_stereo() {
            frames += samples.len() / 2;
        }
        assert_eq!(frames, 24_000);
        assert!(session.seek(0.25));
        let mut frames = 0;
        while let Some(samples) = session.next_stereo() {
            frames += samples.len() / 2;
        }
        assert_eq!(frames, 72_000);
    }
}
