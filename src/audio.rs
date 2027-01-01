use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Device, SampleFormat, Stream, StreamConfig};
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, unbounded};
use ringbuf::traits::{Consumer, Observer, Producer, Split};
use ringbuf::{HeapCons, HeapProd, HeapRb};
use rubato::{
    Resampler, SincFixedIn, SincInterpolationParameters, SincInterpolationType, WindowFunction,
};
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{CODEC_TYPE_NULL, Decoder, DecoderOptions};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo};
use symphonia::core::io::{MediaSourceStream, MediaSourceStreamOptions};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use symphonia::core::units::{Time, TimeBase};

use crate::archive::{ArchivePcmDecoder, is_archive_codec_path};
#[cfg(not(target_os = "windows"))]
use crate::dsd::DsdDopReader;
use crate::dsd::{
    DsdPcmDecoder, RawCdBinDecoder, SacdIsoPcmDecoder, is_dsd_path, is_raw_cd_bin,
    open_sacd_dst_pcm_decoder, probe_sacd_iso,
};
use crate::dsp::{RealtimeDsp, SharedDspParams};
use crate::exclusive::ExclusiveDeviceGuard;
use crate::plugins::{DspConfig, OversamplingMode, ResamplerQuality, SurroundDownmixMode};
use crate::stream_source::{HttpStreamDecoder, is_stream_url};

const BUFFER_SECONDS: usize = 3;
const STATS_WINDOW_SECONDS: f64 = 0.5;
const MAX_PACKET_ERROR_STREAK: usize = 5;
const POSITION_UPDATE_INTERVAL: Duration = Duration::from_millis(40);
pub const VISUAL_BUFFER_LEN: usize = 16_384;

/// Lock-free real-time stereo tap fed directly by the audio output callback.
pub struct VisualTap {
    left: Box<[AtomicU32; VISUAL_BUFFER_LEN]>,
    right: Box<[AtomicU32; VISUAL_BUFFER_LEN]>,
    pub(crate) write_pos: AtomicUsize,
    sample_rate: AtomicU32,
    peak_left: AtomicU32,
    peak_right: AtomicU32,
    rms_left: AtomicU32,
    rms_right: AtomicU32,
    correlation: AtomicU32,
    active: AtomicBool,
}

impl VisualTap {
    pub fn new() -> Self {
        let make_buf = || -> Box<[AtomicU32; VISUAL_BUFFER_LEN]> {
            let mut vec = Vec::with_capacity(VISUAL_BUFFER_LEN);
            for _ in 0..VISUAL_BUFFER_LEN {
                vec.push(AtomicU32::new(0));
            }
            vec.into_boxed_slice()
                .try_into()
                .unwrap_or_else(|_| unreachable!())
        };
        Self {
            left: make_buf(),
            right: make_buf(),
            write_pos: AtomicUsize::new(0),
            sample_rate: AtomicU32::new(44_100),
            peak_left: AtomicU32::new(0),
            peak_right: AtomicU32::new(0),
            rms_left: AtomicU32::new(0),
            rms_right: AtomicU32::new(0),
            correlation: AtomicU32::new(1.0_f32.to_bits()),
            active: AtomicBool::new(false),
        }
    }

    pub fn set_active(&self, active: bool) {
        self.active.store(active, Ordering::Relaxed);
        if !active {
            self.peak_left.store(0, Ordering::Relaxed);
            self.peak_right.store(0, Ordering::Relaxed);
            self.rms_left.store(0, Ordering::Relaxed);
            self.rms_right.store(0, Ordering::Relaxed);
        }
    }

    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Relaxed)
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate.load(Ordering::Relaxed).max(8_000)
    }

    pub fn set_sample_rate(&self, rate: u32) {
        self.sample_rate.store(rate, Ordering::Relaxed);
    }

    pub fn levels(&self) -> (f32, f32, f32, f32, f32) {
        if !self.is_active() {
            return (0.0, 0.0, 0.0, 0.0, 0.0);
        }
        (
            f32::from_bits(self.rms_left.load(Ordering::Relaxed)),
            f32::from_bits(self.rms_right.load(Ordering::Relaxed)),
            f32::from_bits(self.peak_left.load(Ordering::Relaxed)),
            f32::from_bits(self.peak_right.load(Ordering::Relaxed)),
            f32::from_bits(self.correlation.load(Ordering::Relaxed)),
        )
    }

    pub fn read_latest_mono(&self, out: &mut [f32]) {
        if !self.is_active() {
            out.fill(0.0);
            return;
        }
        let end = self.write_pos.load(Ordering::Acquire);
        let len = out.len().min(VISUAL_BUFFER_LEN);
        let start = end.wrapping_sub(len);
        for (i, slot) in out.iter_mut().take(len).enumerate() {
            let idx = start.wrapping_add(i) & (VISUAL_BUFFER_LEN - 1);
            let l = f32::from_bits(self.left[idx].load(Ordering::Relaxed));
            let r = f32::from_bits(self.right[idx].load(Ordering::Relaxed));
            *slot = (l + r) * 0.5;
        }
        if len < out.len() {
            out[len..].fill(0.0);
        }
    }

    pub fn read_latest_stereo(&self, out_l: &mut [f32], out_r: &mut [f32]) {
        let len = out_l.len().min(out_r.len()).min(VISUAL_BUFFER_LEN);
        if !self.is_active() {
            out_l.fill(0.0);
            out_r.fill(0.0);
            return;
        }
        let end = self.write_pos.load(Ordering::Acquire);
        let start = end.wrapping_sub(len);
        for i in 0..len {
            let idx = start.wrapping_add(i) & (VISUAL_BUFFER_LEN - 1);
            out_l[i] = f32::from_bits(self.left[idx].load(Ordering::Relaxed));
            out_r[i] = f32::from_bits(self.right[idx].load(Ordering::Relaxed));
        }
    }

    /// Reads only the newly arrived stereo samples since `cursor`, updating `cursor` to the latest
    /// write position. Used for continuous sample-accurate real-time EBU R128 LUFS & True Peak metering.
    pub fn read_new_stereo(
        &self,
        cursor: &mut usize,
        out_l: &mut Vec<f32>,
        out_r: &mut Vec<f32>,
    ) -> usize {
        out_l.clear();
        out_r.clear();
        if !self.is_active() {
            return 0;
        }
        let end = self.write_pos.load(Ordering::Acquire);
        let avail = end.wrapping_sub(*cursor);
        if avail == 0 {
            return 0;
        }
        let count = avail.min(VISUAL_BUFFER_LEN);
        let start = end.wrapping_sub(count);
        out_l.reserve(count);
        out_r.reserve(count);
        for i in 0..count {
            let idx = start.wrapping_add(i) & (VISUAL_BUFFER_LEN - 1);
            out_l.push(f32::from_bits(self.left[idx].load(Ordering::Relaxed)));
            out_r.push(f32::from_bits(self.right[idx].load(Ordering::Relaxed)));
        }
        *cursor = end;
        count
    }

    pub(crate) fn push_callback_frame(&self, write_cursor: &mut usize, l: f32, r: f32) {
        let idx = *write_cursor & (VISUAL_BUFFER_LEN - 1);
        self.left[idx].store(l.to_bits(), Ordering::Relaxed);
        self.right[idx].store(r.to_bits(), Ordering::Relaxed);
        *write_cursor = write_cursor.wrapping_add(1);
    }

    pub(crate) fn commit(
        &self,
        write_cursor: usize,
        rms_l: f32,
        rms_r: f32,
        peak_l: f32,
        peak_r: f32,
        corr: f32,
    ) {
        self.write_pos.store(write_cursor, Ordering::Release);
        self.rms_left.store(rms_l.to_bits(), Ordering::Relaxed);
        self.rms_right.store(rms_r.to_bits(), Ordering::Relaxed);
        self.peak_left.store(peak_l.to_bits(), Ordering::Relaxed);
        self.peak_right.store(peak_r.to_bits(), Ordering::Relaxed);
        self.correlation.store(corr.to_bits(), Ordering::Relaxed);
    }

    #[cfg(test)]
    pub(crate) fn push_stereo(&self, left: &[f32], right: &[f32]) {
        let mut cursor = self.write_pos.load(Ordering::Relaxed);
        let n = left.len().min(right.len());
        for i in 0..n {
            self.push_callback_frame(&mut cursor, left[i], right[i]);
        }
        self.write_pos.store(cursor, Ordering::Release);
    }
}

impl Default for VisualTap {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone)]
pub struct PlaybackSpec {
    pub path: PathBuf,
    /// Track display metadata & optional cover path for LAN speakers / Web Remote.
    pub title: String,
    pub artist: String,
    pub album: String,
    pub cover_path: Option<PathBuf>,
    /// Virtual track start offset in the underlying file (0.0 for regular files, INDEX 01 for CUE).
    pub cue_start: f64,
    /// Optional virtual track end offset in the underlying file (Some for CUE tracks).
    pub cue_end: Option<f64>,
    /// Track-relative initial seek position (e.g. session resume).
    pub start_offset: f64,
    pub start_paused: bool,
    /// Effective linear ReplayGain multiplier (1.0 when off/neutral).
    pub rg_gain_linear: f32,
    /// Display ReplayGain offset in dB (None when off/absent).
    pub rg_gain_db: Option<f32>,
}

impl PlaybackSpec {
    pub fn file_start_secs(&self) -> f64 {
        (self.cue_start + self.start_offset).max(0.0)
    }

    pub fn effective_duration(&self, file_duration: Option<f64>) -> Option<f64> {
        let end = self.cue_end.or(file_duration)?;
        Some((end - self.cue_start).max(0.0))
    }
}

#[derive(Debug)]
pub enum AudioCommand {
    Play(PlaybackSpec),
    PreloadNext(Option<PlaybackSpec>),
    Pause,
    Resume,
    Stop,
    Seek(f64),
    SelectDevice(Option<String>),
    SetSpeed(f32),
    SetAbLoop(Option<(f64, f64)>),
    SetGapless(bool),
    SetCrossfade(f32),
    SetReplayGainLinear(f32),
    SetRamPlayback {
        enabled: bool,
        max_mb: u32,
    },
    SetOversampling {
        mode: OversamplingMode,
        quality: ResamplerQuality,
    },
    SetExclusiveMode(bool),
    SetDsdDop(bool),
    SetSurroundDownmix {
        mode: SurroundDownmixMode,
        lfe: bool,
    },
    Shutdown,
}

#[derive(Debug, Clone)]
pub enum AudioEvent {
    Started {
        source_sample_rate: u32,
        output_sample_rate: u32,
        output_format: String,
        channels: u16,
        bit_depth: Option<u32>,
        duration: Option<f64>,
        device_name: String,
        bit_perfect: bool,
        exclusive_active: bool,
        hw_rate_switched: bool,
        rg_gain_db: Option<f32>,
        ram_bytes: Option<usize>,
        oversampling: OversamplingMode,
        resampler_quality: ResamplerQuality,
    },
    GaplessTransitioned {
        source_sample_rate: u32,
        output_sample_rate: u32,
        output_format: String,
        channels: u16,
        bit_depth: Option<u32>,
        duration: Option<f64>,
        device_name: String,
        bit_perfect: bool,
        exclusive_active: bool,
        hw_rate_switched: bool,
        rg_gain_db: Option<f32>,
        ram_bytes: Option<usize>,
        oversampling: OversamplingMode,
        resampler_quality: ResamplerQuality,
    },
    DeviceRouted(String),
    Playing(bool),
    Stopped,
    Position(f64),
    Bitrate {
        kbps: u32,
        variable: bool,
    },
    Ended,
    Error(String),
}

pub struct AudioHandle {
    commands: Sender<AudioCommand>,
    events: Receiver<AudioEvent>,
    volume: Arc<AtomicU32>,
    rg_gain: Arc<AtomicU32>,
    linear_volume: Arc<AtomicBool>,
    bit_perfect: Arc<AtomicBool>,
    direct_volume_lock: Arc<AtomicBool>,
    visual_tap: Arc<VisualTap>,
    dsp: Arc<SharedDspParams>,
    _join: JoinHandle<()>,
}

impl AudioHandle {
    pub fn spawn() -> Self {
        let (command_tx, command_rx) = unbounded();
        let (event_tx, event_rx) = unbounded();
        let volume = Arc::new(AtomicU32::new(0.75_f32.to_bits()));
        let rg_gain = Arc::new(AtomicU32::new(1.0_f32.to_bits()));
        let linear_volume = Arc::new(AtomicBool::new(false));
        let bit_perfect = Arc::new(AtomicBool::new(false));
        let direct_volume_lock = Arc::new(AtomicBool::new(false));
        let visual_tap = Arc::new(VisualTap::new());
        let dsp = Arc::new(SharedDspParams::new(&DspConfig::default()));
        let thread_volume = Arc::clone(&volume);
        let thread_rg = Arc::clone(&rg_gain);
        let thread_linear = Arc::clone(&linear_volume);
        let thread_bp = Arc::clone(&bit_perfect);
        let thread_vol_lock = Arc::clone(&direct_volume_lock);
        let thread_tap = Arc::clone(&visual_tap);
        let thread_dsp = Arc::clone(&dsp);
        let join = thread::Builder::new()
            .name("txplayer-audio".into())
            .spawn(move || {
                if let Err(error) = run_audio_thread(
                    command_rx,
                    event_tx.clone(),
                    thread_volume,
                    thread_rg,
                    thread_linear,
                    thread_bp,
                    thread_vol_lock,
                    thread_tap,
                    thread_dsp,
                ) {
                    let _ = event_tx.send(AudioEvent::Error(error.to_string()));
                }
            })
            .expect("audio thread should start");
        Self {
            commands: command_tx,
            events: event_rx,
            volume,
            rg_gain,
            linear_volume,
            bit_perfect,
            direct_volume_lock,
            visual_tap,
            dsp,
            _join: join,
        }
    }

    pub fn play_spec(&self, spec: PlaybackSpec) {
        let _ = self.commands.send(AudioCommand::Play(spec));
    }

    pub fn preload_next(&self, spec: Option<PlaybackSpec>) {
        let _ = self.commands.send(AudioCommand::PreloadNext(spec));
    }

    pub fn pause(&self) {
        let _ = self.commands.send(AudioCommand::Pause);
    }

    pub fn resume(&self) {
        let _ = self.commands.send(AudioCommand::Resume);
    }

    pub fn stop(&self) {
        let _ = self.commands.send(AudioCommand::Stop);
    }

    pub fn seek(&self, seconds: f64) {
        let _ = self.commands.send(AudioCommand::Seek(seconds.max(0.0)));
    }

    pub fn select_device(&self, name: Option<String>) {
        let _ = self.commands.send(AudioCommand::SelectDevice(name));
    }

    pub fn set_volume(&self, volume: f32) {
        self.volume
            .store(volume.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }

    pub fn set_linear_volume(&self, linear: bool) {
        self.linear_volume.store(linear, Ordering::Relaxed);
    }

    pub fn set_speed(&self, speed: f32) {
        let _ = self
            .commands
            .send(AudioCommand::SetSpeed(speed.clamp(0.5, 2.0)));
    }

    pub fn set_ab_loop(&self, loop_range: Option<(f64, f64)>) {
        let _ = self.commands.send(AudioCommand::SetAbLoop(loop_range));
    }

    pub fn set_replay_gain_linear(&self, gain: f32) {
        let clamped = gain.clamp(0.1, 4.0);
        self.rg_gain.store(clamped.to_bits(), Ordering::Relaxed);
        let _ = self
            .commands
            .send(AudioCommand::SetReplayGainLinear(clamped));
    }

    pub fn update_dsp(&self, cfg: &DspConfig) {
        self.bit_perfect
            .store(cfg.bit_perfect_mode, Ordering::Relaxed);
        self.direct_volume_lock
            .store(cfg.direct_volume_lock, Ordering::Relaxed);
        self.dsp.update(cfg);
        let _ = self
            .commands
            .send(AudioCommand::SetGapless(cfg.gapless_enabled));
        let _ = self
            .commands
            .send(AudioCommand::SetCrossfade(cfg.crossfade_secs.clamp(0.0, 6.0)));
        let _ = self.commands.send(AudioCommand::SetRamPlayback {
            enabled: cfg.ram_playback,
            max_mb: cfg.ram_buffer_mb.clamp(64, 4096),
        });
        let _ = self.commands.send(AudioCommand::SetOversampling {
            mode: cfg.oversampling,
            quality: cfg.resampler_quality,
        });
        let _ = self
            .commands
            .send(AudioCommand::SetExclusiveMode(cfg.exclusive_mode));
        let _ = self.commands.send(AudioCommand::SetDsdDop(cfg.dsd_dop));
        let _ = self.commands.send(AudioCommand::SetSurroundDownmix {
            mode: cfg.surround_downmix,
            lfe: cfg.surround_lfe_mix,
        });
    }

    pub fn visual_tap(&self) -> Arc<VisualTap> {
        Arc::clone(&self.visual_tap)
    }

    pub fn try_event(&self) -> Option<AudioEvent> {
        self.events.try_recv().ok()
    }
}

impl Drop for AudioHandle {
    fn drop(&mut self) {
        let _ = self.commands.send(AudioCommand::Shutdown);
    }
}

pub fn list_output_devices() -> Vec<String> {
    let host = cpal::default_host();
    let Ok(devices) = host.output_devices() else {
        return Vec::new();
    };
    let mut names: Vec<String> = devices.map(|d| d.to_string()).collect();
    names.sort();
    names.dedup();
    #[cfg(target_os = "linux")]
    {
        let filtered: Vec<String> = names
            .iter()
            .filter(|n| !is_linux_virtual_alsa_plugin(n))
            .cloned()
            .collect();
        if !filtered.is_empty() {
            return filtered;
        }
    }
    names
}

#[cfg(target_os = "linux")]
pub(crate) fn is_linux_virtual_alsa_plugin(name: &str) -> bool {
    let lc = name.to_ascii_lowercase();
    lc.starts_with("discard all samples")
        || lc.starts_with("plugin for channel ")
        || lc.starts_with("plugin using speex")
        || lc.starts_with("rate converter plugin")
        || lc == "open sound system"
        || lc == "null"
}

pub fn default_output_device_name() -> Option<String> {
    cpal::default_host()
        .default_output_device()
        .map(|d| d.to_string())
}

/// Fast background acoustic envelope extraction (normalised 0.0..1.0 bins) for waveform seekbar.
pub fn compute_waveform(path: &Path, bins: usize) -> Option<Vec<f32>> {
    let bins = bins.max(32);
    if is_dsd_path(path) || is_raw_cd_bin(path) || is_archive_codec_path(path) {
        let mut dec = DecoderState::open(path).ok()?;
        let mut raw_peaks: Vec<f32> = Vec::with_capacity(bins * 4);
        let mut decode_buf = None;
        let mut scratch = Vec::new();
        let mut errs = 0usize;
        let mut chunk_i = 0usize;
        while let Ok(chunk) = dec.decode_chunk(&mut decode_buf, &mut scratch, &mut errs) {
            match chunk {
                DecodeChunk::Frames { channels, .. } => {
                    chunk_i += 1;
                    if chunk_i.is_multiple_of(2) && dec.duration.unwrap_or(0.0) > 240.0 {
                        continue;
                    }
                    let ch = channels.max(1);
                    if scratch.is_empty() {
                        continue;
                    }
                    let mut sum_sq = 0.0_f32;
                    let mut peak = 0.0_f32;
                    for &s in scratch.iter().step_by(ch) {
                        let a = s.abs();
                        sum_sq += a * a;
                        peak = peak.max(a);
                    }
                    let n = (scratch.len() / ch).max(1) as f32;
                    raw_peaks.push(((sum_sq / n).sqrt() * 0.7 + peak * 0.3).min(1.0));
                }
                DecodeChunk::Reset => continue,
                DecodeChunk::Eof => break,
            }
        }
        return finish_waveform_bins(&raw_peaks, bins);
    }

    let file = std::fs::File::open(path).ok()?;
    let source = MediaSourceStream::new(Box::new(file), MediaSourceStreamOptions::default());
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }
    let probed = symphonia::default::get_probe()
        .format(
            &hint,
            source,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .ok()?;
    let mut format = probed.format;
    let track = format.default_track()?;
    let track_id = track.id;
    let params = track.codec_params.clone();
    let total_frames = params.n_frames;
    let mut decoder = symphonia::default::get_codecs()
        .make(&params, &DecoderOptions::default())
        .ok()?;

    let mut raw_peaks: Vec<f32> = Vec::with_capacity(bins * 4);
    let mut sample_buf: Option<(usize, usize, SampleBuffer<f32>)> = None;
    let mut packet_idx = 0usize;
    let decimate_stride = match total_frames {
        Some(f) if f > 44_100 * 600 => 4,
        Some(f) if f > 44_100 * 240 => 2,
        _ => 1,
    };

    let mut decode_err_streak = 0usize;
    while let Ok(packet) = format.next_packet() {
        if packet.track_id() != track_id {
            continue;
        }
        packet_idx += 1;
        if decimate_stride > 1 && !packet_idx.is_multiple_of(decimate_stride) {
            continue;
        }
        let Ok(audio) = decoder.decode(&packet) else {
            decode_err_streak += 1;
            if decode_err_streak >= MAX_PACKET_ERROR_STREAK {
                break;
            }
            continue;
        };
        decode_err_streak = 0;
        let spec = *audio.spec();
        let cap = audio.capacity();
        let ch = spec.channels.count().max(1);
        let samples = match &mut sample_buf {
            Some((cur_cap, cur_ch, sb)) if *cur_cap >= cap && *cur_ch == ch => sb,
            slot => {
                *slot = Some((cap, ch, SampleBuffer::<f32>::new(cap as u64, spec)));
                &mut slot.as_mut().unwrap().2
            }
        };
        samples.copy_interleaved_ref(audio);
        let data = samples.samples();
        if data.is_empty() {
            continue;
        }
        // Compute RMS + peak blend for musical dynamics (classical crescendos read beautifully)
        let mut sum_sq = 0.0_f32;
        let mut peak = 0.0_f32;
        for &s in data.iter().step_by(ch) {
            let a = s.abs();
            sum_sq += a * a;
            if a > peak {
                peak = a;
            }
        }
        let n = (data.len() / ch).max(1) as f32;
        let rms = (sum_sq / n).sqrt();
        raw_peaks.push((rms * 0.7 + peak * 0.3).min(1.0));
    }

    if raw_peaks.len() < 8
        && let Ok(mut fallback) = ArchivePcmDecoder::open_pcm_fallback(
            path,
            params.sample_rate.unwrap_or(44_100),
            params.channels.map(|c| c.count() as u16).unwrap_or(2),
            0.0,
        )
    {
        raw_peaks.clear();
        let mut scratch = Vec::new();
        let ch = fallback.info.channels.max(1) as usize;
        let mut chunk_i = 0usize;
        while let Ok(frames) = fallback.read_pcm_frames(4096, &mut scratch) {
            if frames == 0 {
                break;
            }
            chunk_i += 1;
            if chunk_i.is_multiple_of(2) && total_frames.unwrap_or(0) > 44_100 * 240 {
                continue;
            }
            let mut sum_sq = 0.0_f32;
            let mut peak = 0.0_f32;
            for &s in scratch.iter().step_by(ch) {
                let a = s.abs();
                sum_sq += a * a;
                peak = peak.max(a);
            }
            let n = (scratch.len() / ch).max(1) as f32;
            raw_peaks.push(((sum_sq / n).sqrt() * 0.7 + peak * 0.3).min(1.0));
        }
    }

    finish_waveform_bins(&raw_peaks, bins)
}

fn finish_waveform_bins(raw_peaks: &[f32], bins: usize) -> Option<Vec<f32>> {
    if raw_peaks.is_empty() {
        return None;
    }

    let mut out = vec![0.0_f32; bins];
    let step = raw_peaks.len() as f32 / bins as f32;
    for (i, slot) in out.iter_mut().enumerate() {
        let start = (i as f32 * step).floor() as usize;
        let end = (((i + 1) as f32 * step).ceil() as usize)
            .max(start + 1)
            .min(raw_peaks.len());
        let mut acc = 0.0_f32;
        let mut max_v = 0.0_f32;
        for &v in &raw_peaks[start..end] {
            acc += v;
            max_v = max_v.max(v);
        }
        let avg = acc / (end - start).max(1) as f32;
        *slot = avg * 0.55 + max_v * 0.45;
    }

    let global_max = out.iter().copied().fold(0.0_f32, f32::max).max(0.02);
    for v in &mut out {
        // Gentle perceptual compression so pianissimo passages remain visible alongside fortissimo
        *v = (*v / global_max).powf(0.72).clamp(0.06, 1.0);
    }
    Some(out)
}

fn resolve_output_device(
    preferred: Option<&str>,
) -> Result<(Device, String, Option<cpal::DeviceId>)> {
    let host = cpal::default_host();
    if let Some(wanted) = preferred
        && let Ok(devices) = host.output_devices()
    {
        for device in devices {
            let name = device.to_string();
            if name == wanted {
                let id = device.id().ok();
                return Ok((device, name, id));
            }
        }
    }
    let default_dev = host
        .default_output_device()
        .context("No audio output device is available")?;
    let default_name = default_dev.to_string();
    let default_id = default_dev.id().ok();

    // Resolve the concrete output device from `output_devices()` so CoreAudio pins
    // an explicit HalOutput unit (`kAudioOutputUnitProperty_CurrentDevice`) to the exact
    // active hardware (e.g. Bluetooth A2DP speakers like Klipsch) rather than a stale
    // DefaultOutput unit. Live default-device changes are tracked explicitly in `play_file`.
    if let Some(ref wanted_id) = default_id
        && let Ok(devices) = host.output_devices()
    {
        for device in devices {
            if device.id().ok().as_ref() == Some(wanted_id) {
                return Ok((device, default_name, default_id));
            }
        }
    }
    Ok((default_dev, default_name, default_id))
}

enum ResolvedTarget {
    Local {
        device: Device,
        name: String,
        id: Option<cpal::DeviceId>,
    },
    Lan(crate::lan_audio::LanDevice),
}

fn resolve_playback_target(preferred: Option<&str>) -> Result<ResolvedTarget> {
    if let Some(wanted) = preferred
        && crate::lan_audio::is_lan_device_id(wanted)
    {
        let dev = crate::lan_audio::LanDeviceRegistry::global()
            .find_by_id(wanted)
            .ok_or_else(|| {
                anyhow!(
                    "LAN speaker '{wanted}' is not currently reachable — click Refresh LAN Speakers"
                )
            })?;
        return Ok(ResolvedTarget::Lan(dev));
    }
    let (device, name, id) = resolve_output_device(preferred)?;
    Ok(ResolvedTarget::Local { device, name, id })
}

enum PlaybackExit {
    Ended,
    Stopped,
    Command(AudioCommand),
    ReopenSpec(PlaybackSpec),
}

struct AudioEnginePrefs {
    preferred_device: Option<String>,
    gapless_enabled: bool,
    crossfade_secs: f32,
    speed: f32,
    ab_loop: Option<(f64, f64)>,
    next_spec: Option<PlaybackSpec>,
    ram_playback: bool,
    ram_max_bytes: usize,
    oversampling: OversamplingMode,
    resampler_quality: ResamplerQuality,
    exclusive_mode: bool,
    dsd_dop: bool,
    surround_downmix: SurroundDownmixMode,
    surround_lfe_mix: bool,
}

#[allow(clippy::too_many_arguments)]
fn run_audio_thread(
    commands: Receiver<AudioCommand>,
    events: Sender<AudioEvent>,
    volume: Arc<AtomicU32>,
    rg_gain: Arc<AtomicU32>,
    linear_volume: Arc<AtomicBool>,
    bit_perfect: Arc<AtomicBool>,
    direct_volume_lock: Arc<AtomicBool>,
    visual_tap: Arc<VisualTap>,
    dsp: Arc<SharedDspParams>,
) -> Result<()> {
    let mut prefs = AudioEnginePrefs {
        preferred_device: None,
        gapless_enabled: true,
        crossfade_secs: 0.0,
        speed: 1.0,
        ab_loop: None,
        next_spec: None,
        ram_playback: true,
        ram_max_bytes: 512 * 1024 * 1024,
        oversampling: OversamplingMode::Native,
        resampler_quality: ResamplerQuality::LinearPhaseStudio,
        exclusive_mode: false,
        dsd_dop: false,
        surround_downmix: SurroundDownmixMode::ItuStereo,
        surround_lfe_mix: true,
    };
    let mut next = commands.recv();
    while let Ok(command) = next {
        match command {
            AudioCommand::Play(spec) => {
                let target = match resolve_playback_target(prefs.preferred_device.as_deref()) {
                    Ok(t) => t,
                    Err(error) => {
                        visual_tap.set_active(false);
                        let _ = events.send(AudioEvent::Error(format!("{error:#}")));
                        next = commands.recv();
                        continue;
                    }
                };
                next = match play_file(
                    &target,
                    spec,
                    &commands,
                    &events,
                    &volume,
                    &rg_gain,
                    &linear_volume,
                    &bit_perfect,
                    &direct_volume_lock,
                    &visual_tap,
                    &dsp,
                    &mut prefs,
                ) {
                    Ok(PlaybackExit::Command(command)) => Ok(command),
                    Ok(PlaybackExit::ReopenSpec(new_spec)) => Ok(AudioCommand::Play(new_spec)),
                    Ok(PlaybackExit::Ended | PlaybackExit::Stopped) => {
                        visual_tap.set_active(false);
                        commands.recv()
                    }
                    Err(error) => {
                        visual_tap.set_active(false);
                        let _ = events
                            .send(AudioEvent::Error(format!("Could not play file: {error:#}")));
                        commands.recv()
                    }
                };
            }
            AudioCommand::PreloadNext(spec) => {
                prefs.next_spec = spec;
                next = commands.recv();
            }
            AudioCommand::SelectDevice(name) => {
                prefs.preferred_device = name;
                next = commands.recv();
            }
            AudioCommand::SetSpeed(s) => {
                prefs.speed = s.clamp(0.5, 2.0);
                next = commands.recv();
            }
            AudioCommand::SetAbLoop(l) => {
                prefs.ab_loop = l;
                next = commands.recv();
            }
            AudioCommand::SetGapless(g) => {
                prefs.gapless_enabled = g;
                next = commands.recv();
            }
            AudioCommand::SetCrossfade(c) => {
                prefs.crossfade_secs = c.clamp(0.0, 6.0);
                next = commands.recv();
            }
            AudioCommand::SetReplayGainLinear(g) => {
                rg_gain.store(g.clamp(0.1, 4.0).to_bits(), Ordering::Relaxed);
                next = commands.recv();
            }
            AudioCommand::SetRamPlayback { enabled, max_mb } => {
                prefs.ram_playback = enabled;
                prefs.ram_max_bytes = (max_mb.clamp(64, 4096) as usize) * 1024 * 1024;
                next = commands.recv();
            }
            AudioCommand::SetOversampling { mode, quality } => {
                prefs.oversampling = mode;
                prefs.resampler_quality = quality;
                next = commands.recv();
            }
            AudioCommand::SetExclusiveMode(excl) => {
                prefs.exclusive_mode = excl;
                next = commands.recv();
            }
            AudioCommand::SetDsdDop(dop) => {
                prefs.dsd_dop = dop;
                next = commands.recv();
            }
            AudioCommand::SetSurroundDownmix { mode, lfe } => {
                prefs.surround_downmix = mode;
                prefs.surround_lfe_mix = lfe;
                next = commands.recv();
            }
            AudioCommand::Stop => {
                visual_tap.set_active(false);
                let _ = events.send(AudioEvent::Stopped);
                next = commands.recv();
            }
            AudioCommand::Shutdown => {
                visual_tap.set_active(false);
                return Ok(());
            }
            _ => next = commands.recv(),
        }
    }
    visual_tap.set_active(false);
    Ok(())
}

enum DecoderBackend {
    Symphonia {
        format: Box<dyn FormatReader>,
        decoder: Box<dyn Decoder>,
        track_id: u32,
        path: PathBuf,
        decoded_frames: u64,
    },
    Dsd(DsdPcmDecoder),
    SacdIso(SacdIsoPcmDecoder),
    RawCdBin(RawCdBinDecoder),
    Archive(ArchivePcmDecoder),
    HttpStream(HttpStreamDecoder),
}

enum DecodeChunk {
    Frames {
        channels: usize,
        packet_bytes: usize,
        packet_dur: u64,
    },
    Reset,
    Eof,
}

struct DecoderState {
    backend: DecoderBackend,
    source_sample_rate: u32,
    source_channels: usize,
    bit_depth: Option<u32>,
    duration: Option<f64>,
    time_base: Option<TimeBase>,
    is_variable_bitrate: bool,
    nominal_kbps: Option<u32>,
    /// True when `open_with_cue` already extracted an individual track starting at `0.0s`
    /// (e.g. DST-compressed SACD ISO extracted to a standalone `.dsf`), so callers must NOT
    /// seek a second time to the disc-wide `cue_start`.
    cue_already_applied: bool,
}

impl DecoderState {
    fn open(path: &Path) -> Result<Self> {
        Self::open_with_cue(path, 0.0)
    }

    fn open_with_cue(path: &Path, cue_start_secs: f64) -> Result<Self> {
        if is_stream_url(path) {
            let url = path.to_string_lossy();
            let dec = HttpStreamDecoder::open(&url)?;
            let sr = dec.sample_rate;
            let ch = dec.channels.max(1);
            let bd = dec.bit_depth;
            return Ok(Self {
                backend: DecoderBackend::HttpStream(dec),
                source_sample_rate: sr,
                source_channels: ch,
                bit_depth: bd,
                duration: None,
                time_base: Some(TimeBase::new(1, sr)),
                is_variable_bitrate: true,
                nominal_kbps: None,
                cue_already_applied: false,
            });
        }
        if is_archive_codec_path(path) {
            let dec = ArchivePcmDecoder::open(path)?;
            let sr = dec.info.sample_rate;
            let ch = dec.info.channels.max(1) as usize;
            let bd = dec.info.bit_depth;
            let dur = dec.info.duration_secs;
            let kbps = dec.info.nominal_bitrate;
            return Ok(Self {
                backend: DecoderBackend::Archive(dec),
                source_sample_rate: sr,
                source_channels: ch,
                bit_depth: bd,
                duration: dur,
                time_base: Some(TimeBase::new(1, sr)),
                is_variable_bitrate: true,
                nominal_kbps: kbps,
                cue_already_applied: false,
            });
        }
        if is_dsd_path(path) {
            let dec = DsdPcmDecoder::open(path)?;
            let sr = dec.info.pcm_sample_rate;
            let ch = dec.info.channels;
            let dur = dec.info.duration_secs;
            let kbps = ((dec.info.sample_rate_hz as u64 * ch as u64) / 1000) as u32;
            return Ok(Self {
                backend: DecoderBackend::Dsd(dec),
                source_sample_rate: sr,
                source_channels: ch,
                bit_depth: Some(24),
                duration: Some(dur),
                time_base: Some(TimeBase::new(1, sr)),
                is_variable_bitrate: false,
                nominal_kbps: Some(kbps),
                cue_already_applied: false,
            });
        }
        if path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("iso"))
        {
            let info = probe_sacd_iso(path)?;
            if info.is_dst_compressed {
                let (dec, _) = open_sacd_dst_pcm_decoder(path, cue_start_secs, &info)?;
                let sr = dec.info.pcm_sample_rate;
                let ch = dec.info.channels;
                let dur = dec.info.duration_secs;
                return Ok(Self {
                    backend: DecoderBackend::Dsd(dec),
                    source_sample_rate: sr,
                    source_channels: ch,
                    bit_depth: Some(24),
                    duration: Some(dur),
                    time_base: Some(TimeBase::new(1, sr)),
                    is_variable_bitrate: false,
                    nominal_kbps: Some(5645),
                    cue_already_applied: true,
                });
            }
            let first = info
                .tracks
                .first()
                .ok_or_else(|| anyhow!("No stereo DSD tracks found in SACD ISO"))?;
            let total_sectors: u32 = info
                .tracks
                .iter()
                .map(|t| t.length_sectors)
                .fold(0u32, u32::saturating_add);
            let total_dur: f64 = info.tracks.iter().map(|t| t.duration_secs).sum();
            let dec = SacdIsoPcmDecoder::open_range(path, first.start_lsn, total_sectors)?;
            let sr = dec.pcm_sample_rate();
            return Ok(Self {
                backend: DecoderBackend::SacdIso(dec),
                source_sample_rate: sr,
                source_channels: 2,
                bit_depth: Some(24),
                duration: Some(total_dur.max(0.1)),
                time_base: Some(TimeBase::new(1, sr)),
                is_variable_bitrate: false,
                nominal_kbps: Some(5645),
                cue_already_applied: false,
            });
        }
        if is_raw_cd_bin(path) {
            let dec = RawCdBinDecoder::open(path, false)?;
            let dur = dec.duration_secs();
            return Ok(Self {
                backend: DecoderBackend::RawCdBin(dec),
                source_sample_rate: 44_100,
                source_channels: 2,
                bit_depth: Some(16),
                duration: Some(dur),
                time_base: Some(TimeBase::new(1, 44_100)),
                is_variable_bitrate: false,
                nominal_kbps: Some(1411),
                cue_already_applied: false,
            });
        }

        let file =
            std::fs::File::open(path).with_context(|| format!("Opening {}", path.display()))?;
        let source = MediaSourceStream::new(Box::new(file), MediaSourceStreamOptions::default());
        let mut hint = Hint::new();
        if let Some(extension) = path.extension().and_then(|value| value.to_str()) {
            hint.with_extension(extension);
        }
        let probed = symphonia::default::get_probe()
            .format(
                &hint,
                source,
                &FormatOptions::default(),
                &MetadataOptions::default(),
            )
            .context("Recognizing audio format")?;
        let format = probed.format;
        let track = format
            .default_track()
            .ok_or_else(|| anyhow!("The file contains no default audio track"))?;
        let params = track.codec_params.clone();
        if params.codec == CODEC_TYPE_NULL {
            return Err(anyhow!("The audio codec is not supported"));
        }
        let track_id = track.id;
        let source_sample_rate = params.sample_rate.unwrap_or(44_100);
        let source_channels = params
            .channels
            .map(|channels| channels.count())
            .unwrap_or(2);
        let bit_depth = params.bits_per_sample.or(params.bits_per_coded_sample);
        let time_base = params
            .time_base
            .or(Some(TimeBase::new(1, source_sample_rate)));
        let duration = params.time_base.and_then(|base| {
            params.n_frames.map(|frames| {
                let time = base.calc_time(frames);
                time.seconds as f64 + time.frac
            })
        });
        let is_vbr = is_variable_lossless(params.codec);
        let decoder = symphonia::default::get_codecs()
            .make(&params, &DecoderOptions::default())
            .context("Creating audio decoder")?;
        Ok(Self {
            backend: DecoderBackend::Symphonia {
                format,
                decoder,
                track_id,
                path: path.to_path_buf(),
                decoded_frames: 0,
            },
            source_sample_rate,
            source_channels,
            bit_depth,
            duration,
            time_base,
            is_variable_bitrate: is_vbr,
            nominal_kbps: None,
            cue_already_applied: false,
        })
    }

    fn seek(&mut self, seconds: f64) -> Result<()> {
        let clamped = seconds.max(0.0);
        match &mut self.backend {
            DecoderBackend::Symphonia {
                format,
                decoder,
                track_id,
                decoded_frames,
                ..
            } => {
                let time = Time::new(clamped.trunc() as u64, clamped.fract());
                if format
                    .seek(
                        SeekMode::Accurate,
                        SeekTo::Time {
                            time,
                            track_id: Some(*track_id),
                        },
                    )
                    .is_err()
                {
                    format.seek(
                        SeekMode::Coarse,
                        SeekTo::Time {
                            time,
                            track_id: Some(*track_id),
                        },
                    )?;
                }
                decoder.reset();
                *decoded_frames = (clamped * self.source_sample_rate.max(1) as f64).round() as u64;
                Ok(())
            }
            DecoderBackend::Dsd(dec) => dec.seek(clamped),
            DecoderBackend::SacdIso(dec) => dec.seek(clamped),
            DecoderBackend::RawCdBin(dec) => dec.seek(clamped),
            DecoderBackend::Archive(dec) => dec.seek(clamped),
            DecoderBackend::HttpStream(_) => Ok(()),
        }
    }

    /// Decodes the next chunk of interleaved `f32` PCM into `pcm_out`.
    fn decode_chunk(
        &mut self,
        decode_buf: &mut Option<(usize, usize, SampleBuffer<f32>)>,
        pcm_out: &mut Vec<f32>,
        packet_errors: &mut usize,
    ) -> Result<DecodeChunk> {
        pcm_out.clear();
        match &mut self.backend {
            DecoderBackend::Dsd(dec) => {
                let frames = dec.read_pcm_frames(2048, pcm_out)?;
                if frames == 0 {
                    Ok(DecodeChunk::Eof)
                } else {
                    let bytes = (frames * dec.info.decimation_factor / 8) * dec.info.channels;
                    Ok(DecodeChunk::Frames {
                        channels: dec.info.channels,
                        packet_bytes: bytes,
                        packet_dur: frames as u64,
                    })
                }
            }
            DecoderBackend::SacdIso(dec) => {
                let frames = dec.read_pcm_frames(2048, pcm_out)?;
                if frames == 0 {
                    Ok(DecodeChunk::Eof)
                } else {
                    Ok(DecodeChunk::Frames {
                        channels: 2,
                        packet_bytes: frames * 8,
                        packet_dur: frames as u64,
                    })
                }
            }
            DecoderBackend::RawCdBin(dec) => {
                let frames = dec.read_pcm_frames(2048, pcm_out)?;
                if frames == 0 {
                    Ok(DecodeChunk::Eof)
                } else {
                    Ok(DecodeChunk::Frames {
                        channels: 2,
                        packet_bytes: frames * 4,
                        packet_dur: frames as u64,
                    })
                }
            }
            DecoderBackend::Archive(dec) => {
                let frames = dec.read_pcm_frames(2048, pcm_out)?;
                if frames == 0 {
                    Ok(DecodeChunk::Eof)
                } else {
                    let ch = dec.info.channels.max(1) as usize;
                    Ok(DecodeChunk::Frames {
                        channels: ch,
                        packet_bytes: frames * ch * 2,
                        packet_dur: frames as u64,
                    })
                }
            }
            DecoderBackend::HttpStream(dec) => {
                let frames = dec.read_pcm_frames(2048, pcm_out)?;
                if frames == 0 {
                    Ok(DecodeChunk::Eof)
                } else {
                    let ch = dec.channels.max(1);
                    Ok(DecodeChunk::Frames {
                        channels: ch,
                        packet_bytes: frames * ch * 2,
                        packet_dur: frames as u64,
                    })
                }
            }
            DecoderBackend::Symphonia {
                format,
                decoder,
                track_id,
                path,
                decoded_frames,
            } => {
                let mut fallback_request: Option<(PathBuf, f64)> = None;
                let loop_res: Result<DecodeChunk> = loop {
                    let packet = match format.next_packet() {
                        Ok(packet) => packet,
                        Err(SymphoniaError::IoError(error))
                            if error.kind() == std::io::ErrorKind::UnexpectedEof =>
                        {
                            break Ok(DecodeChunk::Eof);
                        }
                        Err(SymphoniaError::ResetRequired) => {
                            decoder.reset();
                            break Ok(DecodeChunk::Reset);
                        }
                        Err(error) => break Err(error.into()),
                    };
                    if packet.track_id() != *track_id {
                        continue;
                    }
                    let packet_bytes = packet.buf().len();
                    let packet_dur = packet.dur();
                    match decoder.decode(&packet) {
                        Ok(audio) => {
                            *packet_errors = 0;
                            let spec_audio = *audio.spec();
                            let channels = spec_audio.channels.count().max(1);
                            let frames_in_pkt = audio.frames() as u64;
                            let cap = audio.capacity();
                            let buf = match decode_buf {
                                Some((cur_cap, cur_ch, sb))
                                    if *cur_cap >= cap && *cur_ch == channels =>
                                {
                                    sb
                                }
                                slot => {
                                    *slot = Some((
                                        cap,
                                        channels,
                                        SampleBuffer::<f32>::new(cap as u64, spec_audio),
                                    ));
                                    &mut slot.as_mut().unwrap().2
                                }
                            };
                            buf.copy_interleaved_ref(audio);
                            pcm_out.extend_from_slice(buf.samples());
                            *decoded_frames = decoded_frames.saturating_add(frames_in_pkt);
                            break Ok(DecodeChunk::Frames {
                                channels,
                                packet_bytes,
                                packet_dur,
                            });
                        }
                        Err(SymphoniaError::DecodeError(msg)) => {
                            *packet_errors += 1;
                            if *packet_errors >= MAX_PACKET_ERROR_STREAK {
                                let resume_secs = *decoded_frames as f64
                                    / self.source_sample_rate.max(1) as f64;
                                crate::debug_log::warn(format!(
                                    "Symphonia decoder error ({msg}); switching to ffmpeg PCM fallback at {resume_secs:.2}s for {}",
                                    path.display()
                                ));
                                fallback_request = Some((path.clone(), resume_secs));
                                break Ok(DecodeChunk::Reset);
                            }
                        }
                        Err(SymphoniaError::IoError(error))
                            if error.kind() == std::io::ErrorKind::UnexpectedEof =>
                        {
                            break Ok(DecodeChunk::Eof);
                        }
                        Err(error) => break Err(error.into()),
                    }
                };
                if let Some((fb_path, resume_secs)) = fallback_request {
                    let mut fb = ArchivePcmDecoder::open_pcm_fallback(
                        &fb_path,
                        self.source_sample_rate,
                        self.source_channels.max(1) as u16,
                        resume_secs,
                    )?;
                    let frames = fb.read_pcm_frames(2048, pcm_out)?;
                    let ch = fb.info.channels.max(1) as usize;
                    self.backend = DecoderBackend::Archive(fb);
                    *packet_errors = 0;
                    if frames == 0 {
                        Ok(DecodeChunk::Eof)
                    } else {
                        Ok(DecodeChunk::Frames {
                            channels: ch,
                            packet_bytes: frames * ch * 2,
                            packet_dur: frames as u64,
                        })
                    }
                } else {
                    loop_res
                }
            }
        }
    }
}

enum OutputStreamInner {
    Cpal {
        stream: Stream,
        paused: Arc<AtomicBool>,
    },
    #[cfg(target_os = "windows")]
    WasapiExclusive(crate::exclusive::wasapi::WasapiExclusiveStream),
    Lan(crate::lan_audio::LanOutputStream),
}

impl OutputStreamInner {
    fn play(&self) -> Result<()> {
        match self {
            Self::Cpal { stream, paused } => {
                paused.store(false, Ordering::Release);
                stream.play().map_err(Into::into)
            }
            #[cfg(target_os = "windows")]
            Self::WasapiExclusive(s) => s.play(),
            Self::Lan(s) => s.play(),
        }
    }

    fn pause(&self) -> Result<()> {
        match self {
            Self::Cpal { stream, paused } => {
                // Software-guarded pause guarantees instant, zero-drain silence even on Linux
                // ALSA/PipeWire/PulseAudio plugins where `snd_pcm_pause` returns EBADFD / unsupported.
                paused.store(true, Ordering::Release);
                let _ = stream.pause();
                Ok(())
            }
            #[cfg(target_os = "windows")]
            Self::WasapiExclusive(s) => s.pause(),
            Self::Lan(s) => s.pause(),
        }
    }
}

struct OutputStream {
    stream: OutputStreamInner,
    sample_rate: u32,
    channels: usize,
    format_label: String,
    exclusive_active: bool,
    hw_rate_switched: bool,
    is_passthrough: bool,
    _exclusive_guard: Option<ExclusiveDeviceGuard>,
    played_frames: Arc<AtomicU64>,
    seek_generation: Arc<AtomicU64>,
    seek_acked_generation: Arc<AtomicU64>,
    seek_target_secs: Arc<AtomicU64>,
    reopen_needed: Arc<AtomicBool>,
}

impl OutputStream {
    /// Waits briefly (up to 60 ms) for the local audio callback to acknowledge `consumer.clear()`
    /// for `target_gen` so fresh post-seek audio is never wiped by a racing callback flush.
    fn wait_for_seek_ack(&self, target_gen: u64) {
        if matches!(self.stream, OutputStreamInner::Lan(_)) {
            return;
        }
        let deadline = Instant::now() + Duration::from_millis(60);
        while self.seek_acked_generation.load(Ordering::Acquire) < target_gen
            && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(1));
        }
    }

    fn bump_seek_generation_and_wait(&self, is_playing: bool) {
        let next_gen = self.seek_generation.fetch_add(1, Ordering::AcqRel) + 1;
        if is_playing {
            self.wait_for_seek_ack(next_gen);
        }
    }
}

/// Lightweight immutable stream metadata extracted from an opened `DecoderState`
/// so the decoder can be moved into an asynchronous background RAM loader thread.
#[derive(Clone)]
struct TrackStreamMeta {
    source_sample_rate: u32,
    source_channels: usize,
    bit_depth: Option<u32>,
    duration: Option<f64>,
    time_base: Option<TimeBase>,
    is_variable_bitrate: bool,
    nominal_kbps: Option<u32>,
    cue_already_applied: bool,
}

impl TrackStreamMeta {
    fn from_decoder(dec: &DecoderState) -> Self {
        Self {
            source_sample_rate: dec.source_sample_rate,
            source_channels: dec.source_channels,
            bit_depth: dec.bit_depth,
            duration: dec.duration,
            time_base: dec.time_base,
            is_variable_bitrate: dec.is_variable_bitrate,
            nominal_kbps: dec.nominal_kbps,
            cue_already_applied: dec.cue_already_applied,
        }
    }

    fn effective_duration(&self, spec: &PlaybackSpec) -> Option<f64> {
        if self.cue_already_applied && spec.cue_end.is_none() {
            self.duration
        } else {
            spec.effective_duration(self.duration)
        }
    }

    fn decoder_start_secs(&self, spec: &PlaybackSpec) -> f64 {
        if self.cue_already_applied {
            spec.start_offset.max(0.0)
        } else {
            spec.file_start_secs()
        }
    }
}

/// Queries available physical system RAM in bytes so RAM playback never starves the OS
/// or forces heavy swap thrashing when playing huge DSD/SACD queues.
pub fn available_system_ram_bytes() -> Option<u64> {
    #[cfg(target_os = "windows")]
    {
        #[repr(C)]
        struct MemoryStatusEx {
            dw_length: u32,
            dw_memory_load: u32,
            ull_total_phys: u64,
            ull_avail_phys: u64,
            ull_total_page_file: u64,
            ull_avail_page_file: u64,
            ull_total_virtual: u64,
            ull_avail_virtual: u64,
            ull_avail_extended_virtual: u64,
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GlobalMemoryStatusEx(lp_buffer: *mut MemoryStatusEx) -> i32;
        }
        let mut status = MemoryStatusEx {
            dw_length: std::mem::size_of::<MemoryStatusEx>() as u32,
            dw_memory_load: 0,
            ull_total_phys: 0,
            ull_avail_phys: 0,
            ull_total_page_file: 0,
            ull_avail_page_file: 0,
            ull_total_virtual: 0,
            ull_avail_virtual: 0,
            ull_avail_extended_virtual: 0,
        };
        let ok = unsafe { GlobalMemoryStatusEx(&mut status) };
        if ok != 0 && status.ull_avail_phys > 0 {
            Some(status.ull_avail_phys)
        } else {
            None
        }
    }
    #[cfg(target_os = "linux")]
    {
        let txt = std::fs::read_to_string("/proc/meminfo").ok()?;
        for line in txt.lines() {
            if let Some(rest) = line.strip_prefix("MemAvailable:") {
                let kb: u64 = rest.split_whitespace().next()?.parse().ok()?;
                return Some(kb.saturating_mul(1024));
            }
        }
        None
    }
    #[cfg(target_os = "macos")]
    {
        use std::ffi::c_void;
        unsafe extern "C" {
            fn sysctlbyname(
                name: *const std::ffi::c_char,
                oldp: *mut c_void,
                oldlenp: *mut usize,
                newp: *mut c_void,
                newlen: usize,
            ) -> i32;
        }
        let mut total: u64 = 0;
        let mut len = std::mem::size_of::<u64>();
        let rc = unsafe {
            sysctlbyname(
                c"hw.memsize".as_ptr(),
                (&mut total as *mut u64).cast::<c_void>(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc == 0 && total > 0 {
            // Conservative half-of-physical-RAM estimate on macOS unified memory
            Some(total / 2)
        } else {
            None
        }
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
    {
        None
    }
}

/// Computes a safe per-track RAM budget respecting both the user's configured ceiling
/// and live free OS memory (always keeping at least 512 MB free headroom for the OS).
pub fn effective_ram_budget_bytes(
    user_max_bytes: usize,
    avail_sys_bytes: Option<u64>,
    is_next_preload: bool,
) -> usize {
    if user_max_bytes == 0 {
        return 0;
    }
    const OS_HEADROOM: u64 = 512 * 1024 * 1024;
    if let Some(avail) = avail_sys_bytes {
        let usable = avail.saturating_sub(OS_HEADROOM);
        let share = if is_next_preload {
            usable / 6
        } else {
            usable / 4
        };
        user_max_bytes.min(share.min(usize::MAX as u64) as usize)
    } else if is_next_preload {
        user_max_bytes / 2
    } else {
        user_max_bytes
    }
}

/// Asynchronous progressive RAM PCM buffer filled by a background thread while playback
/// starts immediately (~15 ms even on 200 MB DSD files!). Once finished, the full track is
/// resident in memory for zero-disk-I/O playback and instant seeking.
struct ProgressiveRamBuffer {
    samples: Mutex<Vec<f32>>,
    channels: usize,
    ready_frames: AtomicUsize,
    finished: AtomicBool,
    overflowed: AtomicBool,
    cancelled: AtomicBool,
    bitrate_timeline: Mutex<Vec<u32>>,
    variable_bitrate: AtomicBool,
    estimated_bytes: usize,
}

impl ProgressiveRamBuffer {
    fn ready_frames(&self) -> usize {
        self.ready_frames.load(Ordering::Acquire)
    }

    fn is_finished(&self) -> bool {
        self.finished.load(Ordering::Acquire)
    }

    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    fn current_byte_len(&self) -> usize {
        let loaded = self.ready_frames() * self.channels * std::mem::size_of::<f32>();
        if self.is_finished() {
            loaded
        } else {
            loaded.max(self.estimated_bytes)
        }
    }

    /// Copies up to `max_frames` interleaved PCM frames starting at `start_frame` into `dst`.
    /// Returns the actual number of frames copied.
    fn copy_frames(&self, start_frame: usize, max_frames: usize, dst: &mut Vec<f32>) -> usize {
        dst.clear();
        let avail = self.ready_frames().saturating_sub(start_frame);
        let take = avail.min(max_frames);
        if take == 0 {
            return 0;
        }
        let ch = self.channels;
        if let Ok(guard) = self.samples.lock() {
            let max_in_vec = guard.len() / ch;
            let safe_take = max_in_vec.saturating_sub(start_frame).min(take);
            if safe_take == 0 {
                return 0;
            }
            let s0 = start_frame * ch;
            let s1 = (start_frame + safe_take) * ch;
            dst.extend_from_slice(&guard[s0..s1]);
            safe_take
        } else {
            0
        }
    }

    fn bitrate_at_bucket(&self, bucket: usize) -> Option<(u32, bool)> {
        let guard = self.bitrate_timeline.lock().ok()?;
        if guard.is_empty() {
            return None;
        }
        let idx = bucket.min(guard.len() - 1);
        Some((guard[idx], self.variable_bitrate.load(Ordering::Relaxed)))
    }
}

struct RamPlaybackCursor {
    buf: Arc<ProgressiveRamBuffer>,
    frame_cursor: usize,
    last_emitted_bucket: Option<usize>,
}

impl RamPlaybackCursor {
    fn new(buf: Arc<ProgressiveRamBuffer>, start_frame: usize) -> Self {
        Self {
            buf,
            frame_cursor: start_frame,
            last_emitted_bucket: None,
        }
    }
}

impl Drop for RamPlaybackCursor {
    fn drop(&mut self) {
        self.buf.cancel();
    }
}

enum ActiveTrackSource {
    Ram(RamPlaybackCursor),
    Direct(Box<DecoderState>),
}

/// Spawns an asynchronous background thread to progressively decode a track into RAM.
/// Returns `Err(decoder)` immediately (without spawning) if the track exceeds `max_bytes`,
/// allowing instant zero-overhead fallback to direct streaming.
fn spawn_progressive_ram_loader(
    mut decoder: DecoderState,
    max_bytes: usize,
    spec: PlaybackSpec,
) -> std::result::Result<Arc<ProgressiveRamBuffer>, Box<DecoderState>> {
    let ch = decoder.source_channels.max(1);
    let sr = decoder.source_sample_rate.max(1);
    let max_samples = max_bytes / std::mem::size_of::<f32>();
    if max_samples < sr as usize * ch * 2 {
        return Err(Box::new(decoder));
    }
    let track_dur = if decoder.cue_already_applied && spec.cue_end.is_none() {
        decoder.duration
    } else {
        spec.effective_duration(decoder.duration)
    };
    let est_bytes = track_dur
        .map(|dur| (dur * sr as f64 * ch as f64 * 4.0) as usize)
        .unwrap_or(sr as usize * ch * 4 * 180);
    if let Some(dur) = track_dur
        && (est_bytes > max_bytes || dur > 3600.0)
    {
        return Err(Box::new(decoder));
    }
    if !decoder.cue_already_applied && spec.cue_start > 0.05 && decoder.seek(spec.cue_start).is_err()
    {
        return Err(Box::new(decoder));
    }
    let max_track_frames: Option<usize> = spec
        .cue_end
        .map(|end| ((end - spec.cue_start).max(0.0) * sr as f64).round() as usize);

    let prealloc_samples = track_dur
        .map(|d| ((d * sr as f64 * ch as f64) as usize).min(max_samples))
        .unwrap_or(sr as usize * ch * 30)
        .min(8 * 1024 * 1024);

    let initial_timeline = decoder
        .nominal_kbps
        .map(|k| vec![k])
        .unwrap_or_default();
    let buf = Arc::new(ProgressiveRamBuffer {
        samples: Mutex::new(Vec::with_capacity(prealloc_samples)),
        channels: ch,
        ready_frames: AtomicUsize::new(0),
        finished: AtomicBool::new(false),
        overflowed: AtomicBool::new(false),
        cancelled: AtomicBool::new(false),
        bitrate_timeline: Mutex::new(initial_timeline),
        variable_bitrate: AtomicBool::new(decoder.is_variable_bitrate),
        estimated_bytes: est_bytes.min(max_bytes),
    });

    let loader_buf = Arc::clone(&buf);
    let _ = thread::Builder::new()
        .name("txplayer-ram-loader".into())
        .spawn(move || {
            let mut sample_buf: Option<(usize, usize, SampleBuffer<f32>)> = None;
            let mut pcm_scratch: Vec<f32> = Vec::with_capacity(8192);
            let mut batch: Vec<f32> = Vec::with_capacity(16_384 * ch);
            let mut packet_errors = 0usize;
            let mut total_samples_written = 0usize;
            let mut acc_bytes: usize = 0;
            let mut acc_frames: u64 = 0;
            let mut min_kbps: Option<u32> = None;
            let mut max_kbps: Option<u32> = None;
            let mut variable = decoder.is_variable_bitrate;
            let flush_threshold_samples = 4096 * ch;

            loop {
                if loader_buf.cancelled.load(Ordering::Acquire) {
                    break;
                }
                if let Some(limit_f) = max_track_frames
                    && (total_samples_written + batch.len()) / ch >= limit_f
                {
                    break;
                }
                match decoder.decode_chunk(&mut sample_buf, &mut pcm_scratch, &mut packet_errors) {
                    Ok(DecodeChunk::Frames {
                        channels: pkt_ch,
                        packet_bytes,
                        packet_dur,
                    }) => {
                        acc_bytes += packet_bytes;
                        acc_frames += packet_dur;
                        if let Some(tb) = decoder.time_base
                            && acc_frames > 0
                        {
                            let t = tb.calc_time(acc_frames);
                            let secs = t.seconds as f64 + t.frac;
                            if secs >= STATS_WINDOW_SECONDS {
                                let kbps = decoder.nominal_kbps.unwrap_or_else(|| {
                                    ((acc_bytes as f64 * 8.0 / secs) / 1000.0)
                                        .round()
                                        .max(1.0) as u32
                                });
                                min_kbps = Some(min_kbps.map_or(kbps, |m| m.min(kbps)));
                                max_kbps = Some(max_kbps.map_or(kbps, |m| m.max(kbps)));
                                if let (Some(lo), Some(hi)) = (min_kbps, max_kbps) {
                                    variable |= hi > lo.saturating_add((lo / 20).max(8));
                                    loader_buf.variable_bitrate.store(variable, Ordering::Relaxed);
                                }
                                if let Ok(mut tl) = loader_buf.bitrate_timeline.lock() {
                                    tl.push(kbps);
                                }
                                acc_bytes = 0;
                                acc_frames = 0;
                            }
                        }

                        let raw = pcm_scratch.as_slice();
                        let mut take_frames = raw.len() / pkt_ch.max(1);
                        if let Some(limit_f) = max_track_frames {
                            let cur_f = (total_samples_written + batch.len()) / ch;
                            take_frames = take_frames.min(limit_f.saturating_sub(cur_f));
                        }
                        if total_samples_written + batch.len() + take_frames * ch > max_samples {
                            loader_buf.overflowed.store(true, Ordering::Release);
                            break;
                        }
                        let raw_slice = &raw[..take_frames * pkt_ch.max(1)];
                        if pkt_ch == ch {
                            batch.extend_from_slice(raw_slice);
                        } else {
                            for frame in raw_slice.chunks_exact(pkt_ch.max(1)) {
                                for c in 0..ch {
                                    batch.push(frame.get(c).copied().unwrap_or(frame[0]));
                                }
                            }
                        }

                        if batch.len() >= flush_threshold_samples {
                            if let Ok(mut guard) = loader_buf.samples.lock() {
                                guard.extend_from_slice(&batch);
                                total_samples_written = guard.len();
                            }
                            batch.clear();
                            loader_buf
                                .ready_frames
                                .store(total_samples_written / ch, Ordering::Release);
                        }
                    }
                    Ok(DecodeChunk::Reset) => continue,
                    Ok(DecodeChunk::Eof) => break,
                    Err(e) => {
                        crate::debug_log::error(format!("RAM loader decode error: {e}"));
                        loader_buf.overflowed.store(true, Ordering::Release);
                        break;
                    }
                }
            }

            if !batch.is_empty() && !loader_buf.cancelled.load(Ordering::Acquire) {
                if let Ok(mut guard) = loader_buf.samples.lock() {
                    guard.extend_from_slice(&batch);
                    total_samples_written = guard.len();
                }
                loader_buf
                    .ready_frames
                    .store(total_samples_written / ch, Ordering::Release);
            }
            loader_buf.finished.store(true, Ordering::Release);
        });

    Ok(buf)
}

enum PrimeOutcome {
    Ready,
    Interrupted(AudioCommand),
}

/// Waits briefly until `buf` has decoded at least `target_frames` (typically ~0.25s = ~15 ms)
/// or finished, checking `commands` every 2 ms so skip/stop remains instantaneous while
/// preserving non-interrupting commands (`Pause`, `Seek`, `SetSpeed`, etc.) in `pending_cmds`.
fn wait_for_ram_frames(
    buf: &ProgressiveRamBuffer,
    target_frames: usize,
    commands: &Receiver<AudioCommand>,
    pending_cmds: &mut std::collections::VecDeque<AudioCommand>,
) -> PrimeOutcome {
    while buf.ready_frames() < target_frames && !buf.is_finished() {
        while let Ok(cmd) = commands.try_recv() {
            match cmd {
                AudioCommand::Play(_) | AudioCommand::Stop | AudioCommand::Shutdown => {
                    buf.cancel();
                    return PrimeOutcome::Interrupted(cmd);
                }
                AudioCommand::Seek(s) => {
                    // Supersede any queued seek and return immediately so the caller handles the new target
                    pending_cmds.retain(|c| !matches!(c, AudioCommand::Seek(_)));
                    pending_cmds.push_back(AudioCommand::Seek(s));
                    return PrimeOutcome::Ready;
                }
                other => {
                    pending_cmds.push_back(other);
                }
            }
        }
        thread::sleep(Duration::from_millis(2));
    }
    PrimeOutcome::Ready
}

#[derive(Clone, PartialEq)]
struct NextSpecKey {
    path: PathBuf,
    cue_start_ms: u64,
    cue_end_ms: Option<u64>,
}

impl NextSpecKey {
    fn from_spec(spec: &PlaybackSpec) -> Self {
        Self {
            path: spec.path.clone(),
            cue_start_ms: (spec.cue_start * 1000.0).round() as u64,
            cue_end_ms: spec.cue_end.map(|e| (e * 1000.0).round() as u64),
        }
    }
}

#[allow(clippy::large_enum_variant)]
enum PreloadedNextTrack {
    Ready {
        spec: PlaybackSpec,
        meta: TrackStreamMeta,
        source: ActiveTrackSource,
    },
    NeedsRateSwitch,
    Failed,
}

/// Background preloader for the upcoming track: opens & starts buffering the next track
/// ~15 seconds before the current track finishes so gapless & crossfade transitions have
/// ZERO pause even on huge 200 MB DSD files!
struct NextPreloadJob {
    key: NextSpecKey,
    cancelled: Arc<AtomicBool>,
    result: Arc<Mutex<Option<PreloadedNextTrack>>>,
}

impl NextPreloadJob {
    fn spawn(
        next_spec: PlaybackSpec,
        output_rate: u32,
        bit_perfect: bool,
        ram_enabled: bool,
        user_ram_max_bytes: usize,
    ) -> Self {
        let key = NextSpecKey::from_spec(&next_spec);
        let cancelled = Arc::new(AtomicBool::new(false));
        let result = Arc::new(Mutex::new(None));
        let bg_cancel = Arc::clone(&cancelled);
        let bg_res = Arc::clone(&result);

        let _ = thread::Builder::new()
            .name("txplayer-next-preload".into())
            .spawn(move || {
                if bg_cancel.load(Ordering::Acquire) {
                    return;
                }
                let Ok(mut next_dec) =
                    DecoderState::open_with_cue(&next_spec.path, next_spec.cue_start)
                else {
                    if let Ok(mut g) = bg_res.lock() {
                        *g = Some(PreloadedNextTrack::Failed);
                    }
                    return;
                };
                if bg_cancel.load(Ordering::Acquire) {
                    return;
                }
                let rate_switch_needed =
                    bit_perfect && next_dec.source_sample_rate != output_rate;
                if rate_switch_needed {
                    if let Ok(mut g) = bg_res.lock() {
                        *g = Some(PreloadedNextTrack::NeedsRateSwitch);
                    }
                    return;
                }
                let meta = TrackStreamMeta::from_decoder(&next_dec);
                let budget = if ram_enabled {
                    effective_ram_budget_bytes(
                        user_ram_max_bytes,
                        available_system_ram_bytes(),
                        true,
                    )
                } else {
                    0
                };
                let start_frame =
                    (next_spec.start_offset.max(0.0) * meta.source_sample_rate as f64).round()
                        as usize;
                let source = if budget > 0 {
                    match spawn_progressive_ram_loader(next_dec, budget, next_spec.clone()) {
                        Ok(buf) => {
                            if bg_cancel.load(Ordering::Acquire) {
                                buf.cancel();
                                return;
                            }
                            ActiveTrackSource::Ram(RamPlaybackCursor::new(buf, start_frame))
                        }
                        Err(mut dec) => {
                            let start_f = meta.decoder_start_secs(&next_spec);
                            if start_f > 0.05 {
                                let _ = dec.seek(start_f);
                            }
                            ActiveTrackSource::Direct(dec)
                        }
                    }
                } else {
                    let start_f = meta.decoder_start_secs(&next_spec);
                    if start_f > 0.05 {
                        let _ = next_dec.seek(start_f);
                    }
                    ActiveTrackSource::Direct(Box::new(next_dec))
                };
                if bg_cancel.load(Ordering::Acquire) {
                    return;
                }
                if let Ok(mut g) = bg_res.lock() {
                    *g = Some(PreloadedNextTrack::Ready {
                        spec: next_spec,
                        meta,
                        source,
                    });
                }
            });

        Self {
            key,
            cancelled,
            result,
        }
    }

    fn take_ready(&self) -> Option<PreloadedNextTrack> {
        self.result.lock().ok()?.take()
    }

    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        if let Ok(mut g) = self.result.lock() {
            *g = None;
        }
    }
}

impl Drop for NextPreloadJob {
    fn drop(&mut self) {
        self.cancel();
    }
}

struct PendingGapless {
    boundary_frame: u64,
    spec: PlaybackSpec,
    source_sample_rate: u32,
    channels: u16,
    bit_depth: Option<u32>,
    duration: Option<f64>,
    ram_bytes: Option<usize>,
}

#[allow(clippy::too_many_arguments)]
fn play_file(
    target: &ResolvedTarget,
    mut spec: PlaybackSpec,
    commands: &Receiver<AudioCommand>,
    events: &Sender<AudioEvent>,
    volume: &Arc<AtomicU32>,
    rg_gain: &Arc<AtomicU32>,
    linear_volume: &Arc<AtomicBool>,
    bit_perfect: &Arc<AtomicBool>,
    direct_volume_lock: &Arc<AtomicBool>,
    visual_tap: &Arc<VisualTap>,
    dsp: &Arc<SharedDspParams>,
    prefs: &mut AudioEnginePrefs,
) -> Result<PlaybackExit> {
    let (device_name, active_device_id) = match target {
        ResolvedTarget::Local { name, id, .. } => (name.clone(), id.clone()),
        ResolvedTarget::Lan(lan_dev) => (lan_dev.short_display_name(), None),
    };

    // True Native DSD over PCM (DoP v1.1) bit-exact I32 Exclusive DAC path when enabled & supported
    if let ResolvedTarget::Local { device, .. } = target
        && prefs.dsd_dop
        && prefs.exclusive_mode
        && bit_perfect.load(Ordering::Relaxed)
        && direct_volume_lock.load(Ordering::Relaxed)
        && is_dsd_path(&spec.path)
        && let Some(exit) = try_play_dsd_dop(
            device,
            device_name.clone(),
            spec.clone(),
            commands,
            events,
            bit_perfect,
            direct_volume_lock,
            visual_tap,
            prefs,
        )
    {
        return Ok(exit);
    }

    let mut initial_decoder = DecoderState::open_with_cue(&spec.path, spec.cue_start)?;
    let mut meta = TrackStreamMeta::from_decoder(&initial_decoder);
    let initial_decoder_pos = meta.decoder_start_secs(&spec);
    let is_live_stream = is_stream_url(&spec.path);
    let avail_ram = available_system_ram_bytes();
    let ram_budget = if prefs.ram_playback && !is_live_stream {
        effective_ram_budget_bytes(prefs.ram_max_bytes, avail_ram, false)
    } else {
        0
    };
    let mut pending_cmds: std::collections::VecDeque<AudioCommand> =
        std::collections::VecDeque::new();
    let mut source: ActiveTrackSource = if ram_budget > 0 {
        match spawn_progressive_ram_loader(initial_decoder, ram_budget, spec.clone()) {
            Ok(buf) => {
                let start_frame =
                    (spec.start_offset.max(0.0) * meta.source_sample_rate as f64).round() as usize;
                let prime_target = start_frame + (meta.source_sample_rate as usize / 4).max(2048);
                match wait_for_ram_frames(&buf, prime_target, commands, &mut pending_cmds) {
                    PrimeOutcome::Ready => {
                        crate::debug_log::audio(format!(
                            "Async RAM buffer primed (~{} MB est, budget {} MB, avail {} MB)",
                            buf.estimated_bytes / (1024 * 1024),
                            ram_budget / (1024 * 1024),
                            avail_ram.unwrap_or(0) / (1024 * 1024)
                        ));
                        ActiveTrackSource::Ram(RamPlaybackCursor::new(buf, start_frame))
                    }
                    PrimeOutcome::Interrupted(cmd) => return Ok(PlaybackExit::Command(cmd)),
                }
            }
            Err(mut dec) => {
                crate::debug_log::audio(format!(
                    "Direct disk streaming (track exceeds safe RAM budget {} MB; avail {} MB)",
                    ram_budget / (1024 * 1024),
                    avail_ram.unwrap_or(0) / (1024 * 1024)
                ));
                if initial_decoder_pos > 0.05 {
                    let _ = dec.seek(initial_decoder_pos);
                }
                ActiveTrackSource::Direct(dec)
            }
        }
    } else {
        if initial_decoder_pos > 0.05 {
            let _ = initial_decoder.seek(initial_decoder_pos);
        }
        ActiveTrackSource::Direct(Box::new(initial_decoder))
    };

    rg_gain.store(spec.rg_gain_linear.clamp(0.1, 4.0).to_bits(), Ordering::Relaxed);

    let effective_oversampling = if bit_perfect.load(Ordering::Relaxed) {
        OversamplingMode::Native
    } else {
        prefs.oversampling
    };
    // Publish active track metadata & cover art for LAN speakers (DLNA, Cast, AirPlay) & Web Remote
    let display_title = if spec.title.is_empty() {
        spec.path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("TxPlayer Stream")
            .to_string()
    } else {
        spec.title.clone()
    };
    crate::lan_audio::LiveMetaHub::global().update(
        display_title,
        spec.artist.clone(),
        spec.album.clone(),
        spec.cover_path.as_deref(),
    );

    let (output, mut producer) = match target {
        ResolvedTarget::Local { device, .. } => create_output_stream(
            device,
            &device_name,
            meta.source_sample_rate,
            meta.source_channels,
            prefs.surround_downmix,
            effective_oversampling,
            prefs.exclusive_mode,
            volume,
            rg_gain,
            linear_volume,
            bit_perfect,
            direct_volume_lock,
            visual_tap,
            dsp,
            events,
        )?,
        ResolvedTarget::Lan(lan_dev) => {
            let played_frames = Arc::new(AtomicU64::new(0));
            let seek_generation = Arc::new(AtomicU64::new(0));
            let seek_acked_generation = Arc::new(AtomicU64::new(0));
            let seek_target_secs = Arc::new(AtomicU64::new(spec.start_offset.max(0.0).to_bits()));
            let reopen_needed = Arc::new(AtomicBool::new(false));
            let passthrough_candidate = if (prefs.speed - 1.0).abs() < 0.001 {
                crate::lan_audio::passthrough_file_for_spec(
                    &spec.path,
                    spec.cue_start,
                    spec.cue_end,
                    spec.start_offset,
                )
            } else {
                None
            };
            let (lan_stream, prod, rate, ch, fmt_label, is_passthrough) =
                crate::lan_audio::open_lan_output_stream(
                    lan_dev,
                    meta.source_sample_rate,
                    effective_oversampling,
                    prefs.exclusive_mode,
                    passthrough_candidate,
                    volume,
                    rg_gain,
                    linear_volume,
                    bit_perfect,
                    direct_volume_lock,
                    visual_tap,
                    dsp,
                    &played_frames,
                    &seek_generation,
                    &seek_target_secs,
                    events,
                )?;
            (
                OutputStream {
                    stream: OutputStreamInner::Lan(lan_stream),
                    sample_rate: rate,
                    channels: ch,
                    format_label: fmt_label,
                    exclusive_active: false,
                    hw_rate_switched: rate == meta.source_sample_rate,
                    is_passthrough,
                    _exclusive_guard: None,
                    played_frames,
                    seek_generation,
                    seek_acked_generation,
                    seek_target_secs,
                    reopen_needed,
                },
                prod,
            )
        }
    };
    let output_rate = output.sample_rate;
    let output_format_label = output.format_label.clone();
    let exclusive_active = output.exclusive_active;
    let hw_rate_switched = output.hw_rate_switched;
    visual_tap.set_sample_rate(output_rate);

    let effective_downmix =
        |mode: SurroundDownmixMode, out_ch: usize, src_ch: usize| -> SurroundDownmixMode {
            if mode == SurroundDownmixMode::DirectPassThrough && src_ch > 2 && out_ch <= 2 {
                SurroundDownmixMode::ItuStereo
            } else {
                mode
            }
        };

    let mut track_origin_secs = spec.start_offset.max(0.0);
    let mut track_origin_frame: u64 = 0;
    let mut written_frames: u64 = 0;
    let mut decoded_source_frames: u64 =
        (initial_decoder_pos * meta.source_sample_rate as f64).round() as u64;
    let mut fade_in_remaining: usize = 0;
    let mut fade_in_total: usize = 0;
    let mut pending_gapless: Option<PendingGapless> = None;
    let mut next_preload: Option<NextPreloadJob> = None;
    let mut next_ready: Option<PreloadedNextTrack> = None;
    let mut did_overlap_crossfade = false;

    let ram_bytes_now = match &source {
        ActiveTrackSource::Ram(rb) => Some(rb.buf.current_byte_len()),
        ActiveTrackSource::Direct(_) => None,
    };
    let eff_dur = meta.effective_duration(&spec);
    let bp_active = bit_perfect.load(Ordering::Relaxed)
        && meta.source_sample_rate == output_rate
        && (prefs.speed - 1.0).abs() < 0.001;
    let _ = events.send(AudioEvent::Started {
        source_sample_rate: meta.source_sample_rate,
        output_sample_rate: output_rate,
        output_format: output_format_label.clone(),
        channels: meta.source_channels.min(u16::MAX as usize) as u16,
        bit_depth: meta.bit_depth,
        duration: eff_dur,
        device_name: device_name.clone(),
        bit_perfect: bp_active,
        exclusive_active,
        hw_rate_switched,
        rg_gain_db: if bit_perfect.load(Ordering::Relaxed) {
            None
        } else {
            spec.rg_gain_db
        },
        ram_bytes: ram_bytes_now,
        oversampling: effective_oversampling,
        resampler_quality: prefs.resampler_quality,
    });
    let mut resampler = StreamResampler::new(
        meta.source_sample_rate,
        output_rate,
        output.channels,
        prefs.speed,
        prefs.resampler_quality,
        effective_downmix(prefs.surround_downmix, output.channels, meta.source_channels),
        prefs.surround_lfe_mix,
    )?;
    let mut stats = BitrateMonitor::new(meta.time_base, meta.is_variable_bitrate);
    if let Some(nom) = meta.nominal_kbps {
        let _ = events.send(AudioEvent::Bitrate {
            kbps: nom,
            variable: false,
        });
    }
    let mut current_block = Vec::new();
    let mut block_offset = 0;
    let mut decode_buf: Option<(usize, usize, SampleBuffer<f32>)> = None;
    let mut pcm_scratch: Vec<f32> = Vec::with_capacity(8192);
    let mut ram_chunk_scratch: Vec<f32> = Vec::with_capacity(8192);
    let mut xfade_next_scratch: Vec<f32> = Vec::with_capacity(8192);
    let mut paused = spec.start_paused;
    let mut decoder_finished = false;
    let mut packet_errors = 0;
    let mut last_position_update = Instant::now();
    let mut last_device_check = Instant::now();

    let calc_position = |played: u64, origin_frame: u64, origin_secs: f64, speed: f32| -> f64 {
        let delta_frames = played.saturating_sub(origin_frame);
        origin_secs + (delta_frames as f64 / output_rate as f64) * speed as f64
    };

    if paused {
        visual_tap.set_active(false);
        let _ = events.send(AudioEvent::Playing(false));
        let _ = events.send(AudioEvent::Position(track_origin_secs));
    } else {
        output.stream.play()?;
        visual_tap.set_active(true);
        let _ = events.send(AudioEvent::Playing(true));
    }

    loop {
        // Detect audible gapless transition boundary as soon as played_frames reaches the splice!
        let played_now = output.played_frames.load(Ordering::Relaxed);
        if let Some(ref pending) = pending_gapless
            && played_now >= pending.boundary_frame
        {
            let trans = pending_gapless.take().unwrap();
            spec = trans.spec;
            let gapless_title = if spec.title.is_empty() {
                spec.path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("TxPlayer Stream")
                    .to_string()
            } else {
                spec.title.clone()
            };
            crate::lan_audio::LiveMetaHub::global().update(
                gapless_title,
                spec.artist.clone(),
                spec.album.clone(),
                spec.cover_path.as_deref(),
            );
            track_origin_frame = trans.boundary_frame;
            track_origin_secs = spec.start_offset.max(0.0);
            rg_gain.store(spec.rg_gain_linear.clamp(0.1, 4.0).to_bits(), Ordering::Relaxed);
            let bp = bit_perfect.load(Ordering::Relaxed)
                && trans.source_sample_rate == output_rate
                && (prefs.speed - 1.0).abs() < 0.001;
            let eff_os = if bit_perfect.load(Ordering::Relaxed) {
                OversamplingMode::Native
            } else {
                prefs.oversampling
            };
            let _ = events.send(AudioEvent::GaplessTransitioned {
                source_sample_rate: trans.source_sample_rate,
                output_sample_rate: output_rate,
                output_format: output_format_label.clone(),
                channels: trans.channels,
                bit_depth: trans.bit_depth,
                duration: trans.duration,
                device_name: device_name.clone(),
                bit_perfect: bp,
                exclusive_active,
                hw_rate_switched,
                rg_gain_db: if bit_perfect.load(Ordering::Relaxed) {
                    None
                } else {
                    spec.rg_gain_db
                },
                ram_bytes: trans.ram_bytes,
                oversampling: eff_os,
                resampler_quality: prefs.resampler_quality,
            });
            let _ = events.send(AudioEvent::Position(track_origin_secs));
        }

        // Detect default-device switches or device disconnects and seamlessly reopen
        let mut should_reopen = output.reopen_needed.swap(false, Ordering::AcqRel);
        if !should_reopen
            && !paused
            && prefs.preferred_device.is_none()
            && last_device_check.elapsed() >= Duration::from_millis(1500)
        {
            last_device_check = Instant::now();
            let current_default_id = cpal::default_host()
                .default_output_device()
                .and_then(|d| d.id().ok());
            if current_default_id.is_some() && current_default_id != active_device_id {
                should_reopen = true;
            }
        }
        if should_reopen {
            let pos = calc_position(played_now, track_origin_frame, track_origin_secs, prefs.speed);
            visual_tap.set_active(false);
            if let Some(new_name) = default_output_device_name()
                && prefs.preferred_device.is_none()
            {
                let _ = events.send(AudioEvent::DeviceRouted(new_name));
            }
            let mut reopen = spec;
            reopen.start_offset = pos;
            reopen.start_paused = paused;
            return Ok(PlaybackExit::ReopenSpec(reopen));
        }

        let command = if let Some(cmd) = pending_cmds.pop_front() {
            Some(cmd)
        } else if paused {
            match commands.recv_timeout(Duration::from_millis(60)) {
                Ok(command) => Some(command),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => Some(AudioCommand::Shutdown),
            }
        } else {
            commands.try_recv().ok()
        };

        if let Some(command) = command {
            match command {
                AudioCommand::Pause => {
                    if !paused {
                        let _ = output.stream.pause();
                        paused = true;
                        visual_tap.set_active(false);
                        let _ = events.send(AudioEvent::Playing(false));
                    }
                }
                AudioCommand::Resume => {
                    if paused {
                        output.stream.play()?;
                        // Ensure any seek performed while paused is flushed by the callback
                        // before the producer pushes fresh post-seek audio into the ring buffer.
                        let target_gen = output.seek_generation.load(Ordering::Acquire);
                        output.wait_for_seek_ack(target_gen);
                        paused = false;
                        visual_tap.set_active(true);
                        let _ = events.send(AudioEvent::Playing(true));
                    }
                }
                AudioCommand::Stop => {
                    let _ = output.stream.pause();
                    visual_tap.set_active(false);
                    let _ = events.send(AudioEvent::Stopped);
                    return Ok(PlaybackExit::Stopped);
                }
                AudioCommand::Seek(rel_seconds) => {
                    let clamped_rel = rel_seconds.max(0.0);
                    let decoder_target = if meta.cue_already_applied {
                        clamped_rel
                    } else {
                        spec.cue_start + clamped_rel
                    };
                    let seek_res = match &mut source {
                        ActiveTrackSource::Ram(rb) => {
                            let target_f =
                                (clamped_rel * meta.source_sample_rate as f64).round() as usize;
                            if target_f > rb.buf.ready_frames()
                                && !rb.buf.is_finished()
                                && let PrimeOutcome::Interrupted(cmd) = wait_for_ram_frames(
                                    &rb.buf,
                                    target_f,
                                    commands,
                                    &mut pending_cmds,
                                )
                            {
                                visual_tap.set_active(false);
                                return Ok(PlaybackExit::Command(cmd));
                            }
                            rb.frame_cursor = target_f.min(rb.buf.ready_frames());
                            rb.last_emitted_bucket = None;
                            Ok(())
                        }
                        ActiveTrackSource::Direct(dec) => dec.seek(decoder_target),
                    };
                    match seek_res {
                        Ok(()) => {
                            resampler.reset();
                            current_block.clear();
                            block_offset = 0;
                            decoder_finished = false;
                            pending_gapless = None;
                            if did_overlap_crossfade {
                                // Rewind preloaded next track if we seeked out of an active crossfade
                                if let Some(PreloadedNextTrack::Ready {
                                    spec: ref ns,
                                    meta: ref nm,
                                    source: ActiveTrackSource::Ram(ref mut nrb),
                                }) = next_ready
                                {
                                    nrb.frame_cursor = (ns.start_offset.max(0.0)
                                        * nm.source_sample_rate as f64)
                                        .round()
                                        as usize;
                                }
                                did_overlap_crossfade = false;
                            }
                            stats.reset();
                            decoded_source_frames =
                                (decoder_target * meta.source_sample_rate as f64).round() as u64;
                            let cur_played = output.played_frames.load(Ordering::Relaxed);
                            track_origin_frame = cur_played;
                            track_origin_secs = clamped_rel;
                            written_frames = cur_played;
                            output
                                .seek_target_secs
                                .store(clamped_rel.to_bits(), Ordering::Release);
                            output.bump_seek_generation_and_wait(!paused);
                            let _ = events.send(AudioEvent::Position(clamped_rel));
                        }
                        Err(err) => {
                            let _ = events.send(AudioEvent::Error(format!("Seek failed: {err}")));
                        }
                    }
                }
                AudioCommand::PreloadNext(next_s) => {
                    let new_key = next_s.as_ref().map(NextSpecKey::from_spec);
                    if next_preload
                        .as_ref()
                        .is_some_and(|job| Some(&job.key) != new_key.as_ref())
                    {
                        next_preload = None;
                    }
                    if let Some(PreloadedNextTrack::Ready { spec: ref rs, .. }) = next_ready
                        && Some(NextSpecKey::from_spec(rs)) != new_key
                    {
                        next_ready = None;
                        did_overlap_crossfade = false;
                    }
                    prefs.next_spec = next_s;
                }
                AudioCommand::SetSpeed(new_speed) => {
                    let new_speed = new_speed.clamp(0.5, 2.0);
                    if (new_speed - prefs.speed).abs() > 0.001 {
                        let cur_played = output.played_frames.load(Ordering::Relaxed);
                        track_origin_secs =
                            calc_position(cur_played, track_origin_frame, track_origin_secs, prefs.speed);
                        track_origin_frame = cur_played;
                        prefs.speed = new_speed;
                        if let Ok(new_r) = StreamResampler::new(
                            meta.source_sample_rate,
                            output_rate,
                            output.channels,
                            prefs.speed,
                            prefs.resampler_quality,
                            effective_downmix(
                                prefs.surround_downmix,
                                output.channels,
                                meta.source_channels,
                            ),
                            prefs.surround_lfe_mix,
                        ) {
                            resampler = new_r;
                        }
                    }
                }
                AudioCommand::SetAbLoop(l) => {
                    prefs.ab_loop = l;
                }
                AudioCommand::SetGapless(g) => {
                    prefs.gapless_enabled = g;
                }
                AudioCommand::SetCrossfade(c) => {
                    let new_xfade = c.clamp(0.0, 6.0);
                    if new_xfade <= 0.05 && did_overlap_crossfade {
                        if let Some(PreloadedNextTrack::Ready {
                            spec: ref ns,
                            meta: ref nm,
                            source: ActiveTrackSource::Ram(ref mut nrb),
                        }) = next_ready
                        {
                            nrb.frame_cursor = (ns.start_offset.max(0.0)
                                * nm.source_sample_rate as f64)
                                .round()
                                as usize;
                        }
                        did_overlap_crossfade = false;
                    }
                    prefs.crossfade_secs = new_xfade;
                }
                AudioCommand::SetReplayGainLinear(g) => {
                    let clamped = g.clamp(0.1, 4.0);
                    spec.rg_gain_linear = clamped;
                    rg_gain.store(clamped.to_bits(), Ordering::Relaxed);
                }
                AudioCommand::SetRamPlayback { enabled, max_mb } => {
                    prefs.ram_playback = enabled;
                    prefs.ram_max_bytes = (max_mb.clamp(64, 4096) as usize) * 1024 * 1024;
                }
                AudioCommand::SetOversampling { mode, quality } => {
                    let changed = prefs.oversampling != mode || prefs.resampler_quality != quality;
                    prefs.oversampling = mode;
                    prefs.resampler_quality = quality;
                    if changed {
                        let pos = calc_position(
                            played_now,
                            track_origin_frame,
                            track_origin_secs,
                            prefs.speed,
                        );
                        visual_tap.set_active(false);
                        let mut reopen = spec;
                        reopen.start_offset = pos;
                        reopen.start_paused = paused;
                        return Ok(PlaybackExit::ReopenSpec(reopen));
                    }
                }
                AudioCommand::SetExclusiveMode(excl) => {
                    let changed = prefs.exclusive_mode != excl;
                    prefs.exclusive_mode = excl;
                    if changed {
                        let pos = calc_position(
                            played_now,
                            track_origin_frame,
                            track_origin_secs,
                            prefs.speed,
                        );
                        visual_tap.set_active(false);
                        let mut reopen = spec;
                        reopen.start_offset = pos;
                        reopen.start_paused = paused;
                        return Ok(PlaybackExit::ReopenSpec(reopen));
                    }
                }
                AudioCommand::SetDsdDop(dop) => {
                    let changed = prefs.dsd_dop != dop;
                    prefs.dsd_dop = dop;
                    if changed && is_dsd_path(&spec.path) {
                        let pos = calc_position(
                            played_now,
                            track_origin_frame,
                            track_origin_secs,
                            prefs.speed,
                        );
                        visual_tap.set_active(false);
                        let mut reopen = spec;
                        reopen.start_offset = pos;
                        reopen.start_paused = paused;
                        return Ok(PlaybackExit::ReopenSpec(reopen));
                    }
                }
                AudioCommand::SetSurroundDownmix { mode, lfe } => {
                    let mode_changed = prefs.surround_downmix != mode;
                    prefs.surround_downmix = mode;
                    prefs.surround_lfe_mix = lfe;
                    if mode_changed
                        && meta.source_channels > 2
                        && (mode == SurroundDownmixMode::DirectPassThrough || output.channels > 2)
                    {
                        let pos = calc_position(
                            played_now,
                            track_origin_frame,
                            track_origin_secs,
                            prefs.speed,
                        );
                        visual_tap.set_active(false);
                        let mut reopen = spec;
                        reopen.start_offset = pos;
                        reopen.start_paused = paused;
                        return Ok(PlaybackExit::ReopenSpec(reopen));
                    }
                    resampler.set_downmix(
                        effective_downmix(mode, output.channels, meta.source_channels),
                        lfe,
                    );
                }
                AudioCommand::SelectDevice(name) => {
                    prefs.preferred_device = name;
                    let pos =
                        calc_position(played_now, track_origin_frame, track_origin_secs, prefs.speed);
                    visual_tap.set_active(false);
                    let mut reopen = spec;
                    reopen.start_offset = pos;
                    reopen.start_paused = paused;
                    return Ok(PlaybackExit::ReopenSpec(reopen));
                }
                command @ (AudioCommand::Play(_) | AudioCommand::Shutdown) => {
                    visual_tap.set_active(false);
                    return Ok(PlaybackExit::Command(command));
                }
            }
            continue;
        }

        if paused {
            continue;
        }

        let current_pos =
            calc_position(played_now, track_origin_frame, track_origin_secs, prefs.speed);

        // Enforce A-B section loop cleanly in real time
        if let Some((a, b)) = prefs.ab_loop
            && b > a + 0.1
            && current_pos >= b
        {
            let clamped_a = a.max(0.0);
            let decoder_a = if meta.cue_already_applied {
                clamped_a
            } else {
                spec.cue_start + clamped_a
            };
            let seek_ok = match &mut source {
                ActiveTrackSource::Ram(rb) => {
                    let target_f = (clamped_a * meta.source_sample_rate as f64).round() as usize;
                    rb.frame_cursor = target_f.min(rb.buf.ready_frames());
                    true
                }
                ActiveTrackSource::Direct(dec) => dec.seek(decoder_a).is_ok(),
            };
            if seek_ok {
                resampler.reset();
                current_block.clear();
                block_offset = 0;
                decoder_finished = false;
                pending_gapless = None;
                decoded_source_frames =
                    (decoder_a * meta.source_sample_rate as f64).round() as u64;
                let cur_played = output.played_frames.load(Ordering::Relaxed);
                track_origin_frame = cur_played;
                track_origin_secs = clamped_a;
                written_frames = cur_played;
                output.bump_seek_generation_and_wait(true);
                let _ = events.send(AudioEvent::Position(track_origin_secs));
                continue;
            }
        }

        // Poll or trigger background next-track preloader ~15s before current track ends
        // so even 200 MB DSD transitions & crossfades happen with ZERO pause!
        if let Some(ref job) = next_preload
            && let Some(res) = job.take_ready()
        {
            next_ready = Some(res);
            next_preload = None;
        }
        if next_preload.is_none()
            && next_ready.is_none()
            && pending_gapless.is_none()
            && (prefs.gapless_enabled || prefs.crossfade_secs > 0.05)
            && let Some(ref next_s) = prefs.next_spec
        {
            let est_dur = meta.effective_duration(&spec).or_else(|| match &source {
                ActiveTrackSource::Ram(rb) if rb.buf.is_finished() => {
                    Some(rb.buf.ready_frames() as f64 / meta.source_sample_rate.max(1) as f64)
                }
                _ => None,
            });
            let lead_window = match &source {
                ActiveTrackSource::Ram(rb) if rb.buf.is_finished() => 25.0,
                _ => 15.0,
            };
            let should_preload = est_dur.is_some_and(|d| (d - current_pos) <= lead_window);
            if should_preload {
                next_preload = Some(NextPreloadJob::spawn(
                    next_s.clone(),
                    output_rate,
                    bit_perfect.load(Ordering::Relaxed),
                    prefs.ram_playback,
                    prefs.ram_max_bytes,
                ));
            }
        }

        if last_position_update.elapsed() >= POSITION_UPDATE_INTERVAL {
            let _ = events.send(AudioEvent::Position(current_pos));
            // Emit live VBR/CBR kbps telemetry from async RAM timeline
            if let ActiveTrackSource::Ram(ref mut rb) = source {
                let bucket = (current_pos / STATS_WINDOW_SECONDS).floor().max(0.0) as usize;
                if rb.last_emitted_bucket != Some(bucket)
                    && let Some((kbps, variable)) = rb.buf.bitrate_at_bucket(bucket)
                {
                    rb.last_emitted_bucket = Some(bucket);
                    let _ = events.send(AudioEvent::Bitrate { kbps, variable });
                }
            }
            last_position_update = Instant::now();
        }

        if block_offset < current_block.len() {
            let pushed = producer.push_slice(&current_block[block_offset..]);
            block_offset += pushed;
            written_frames += (pushed / output.channels.max(1)) as u64;
            if pushed == 0 {
                thread::sleep(Duration::from_millis(2));
            }
            continue;
        }
        current_block.clear();
        block_offset = 0;
        if let Some(mut block) = resampler.next_block() {
            // Apply smooth equal-power fade-in right after a non-overlapping crossfade transition
            if fade_in_remaining > 0 && fade_in_total > 0 {
                let ch = output.channels.max(1);
                for frame in block.chunks_mut(ch) {
                    if fade_in_remaining == 0 {
                        break;
                    }
                    let done = fade_in_total - fade_in_remaining;
                    let t = (done as f32 / fade_in_total as f32).clamp(0.0, 1.0);
                    let gain = (t * std::f32::consts::FRAC_PI_2).sin();
                    for s in frame.iter_mut() {
                        *s *= gain;
                    }
                    fade_in_remaining -= 1;
                }
            }
            current_block = block;
            continue;
        }
        if decoder_finished {
            // Attempt seamless gapless/crossfade splice into the preloaded next track inside the same OutputStream!
            // Skip gapless splice in LAN Bit-Perfect Pass-Through mode so the renderer loads the next original file cleanly.
            if !output.is_passthrough
                && (prefs.gapless_enabled || prefs.crossfade_secs > 0.05)
                && pending_gapless.is_none()
            {
                // If background preloader is still finishing file open, give it a brief window before fallback
                if next_ready.is_none()
                    && let Some(ref job) = next_preload
                {
                    for _ in 0..40 {
                        if let Some(res) = job.take_ready() {
                            next_ready = Some(res);
                            next_preload = None;
                            break;
                        }
                        thread::sleep(Duration::from_millis(2));
                    }
                }

                // Fallback open if track had unknown duration and preload didn't start early
                if next_ready.is_none()
                    && let Some(next_s) = prefs.next_spec.clone()
                    && let Ok(mut next_dec) = DecoderState::open_with_cue(&next_s.path, next_s.cue_start)
                {
                    let rate_switch_needed = bit_perfect.load(Ordering::Relaxed)
                        && next_dec.source_sample_rate != output_rate;
                    if rate_switch_needed {
                        next_ready = Some(PreloadedNextTrack::NeedsRateSwitch);
                    } else {
                        let next_meta = TrackStreamMeta::from_decoder(&next_dec);
                        let next_budget = if prefs.ram_playback {
                            effective_ram_budget_bytes(
                                prefs.ram_max_bytes,
                                available_system_ram_bytes(),
                                true,
                            )
                        } else {
                            0
                        };
                        let start_f = next_meta.decoder_start_secs(&next_s);
                        let start_frame = (next_s.start_offset.max(0.0)
                            * next_meta.source_sample_rate as f64)
                            .round() as usize;
                        let next_src = if next_budget > 0 {
                            match spawn_progressive_ram_loader(
                                next_dec,
                                next_budget,
                                next_s.clone(),
                            ) {
                                Ok(buf) => {
                                    let prime = start_frame
                                        + (next_meta.source_sample_rate as usize / 8).max(1024);
                                    if let PrimeOutcome::Interrupted(cmd) = wait_for_ram_frames(
                                        &buf,
                                        prime,
                                        commands,
                                        &mut pending_cmds,
                                    ) {
                                        visual_tap.set_active(false);
                                        return Ok(PlaybackExit::Command(cmd));
                                    }
                                    ActiveTrackSource::Ram(RamPlaybackCursor::new(buf, start_frame))
                                }
                                Err(mut dec) => {
                                    if start_f > 0.05 {
                                        let _ = dec.seek(start_f);
                                    }
                                    ActiveTrackSource::Direct(dec)
                                }
                            }
                        } else {
                            if start_f > 0.05 {
                                let _ = next_dec.seek(start_f);
                            }
                            ActiveTrackSource::Direct(Box::new(next_dec))
                        };
                        next_ready = Some(PreloadedNextTrack::Ready {
                            spec: next_s,
                            meta: next_meta,
                            source: next_src,
                        });
                    }
                }

                if let Some(preloaded) = next_ready.take() {
                    match preloaded {
                        PreloadedNextTrack::Ready {
                            spec: mut next_s,
                            meta: next_meta,
                            source: next_src,
                        } => {
                            if let Ok(next_resampler) = StreamResampler::new(
                                next_meta.source_sample_rate,
                                output_rate,
                                output.channels,
                                prefs.speed,
                                prefs.resampler_quality,
                                effective_downmix(
                                    prefs.surround_downmix,
                                    output.channels,
                                    next_meta.source_channels,
                                ),
                                prefs.surround_lfe_mix,
                            ) {
                                // Clear prefs.next_spec since we're consuming it now
                                if prefs.next_spec.as_ref().map(NextSpecKey::from_spec)
                                    == Some(NextSpecKey::from_spec(&next_s))
                                {
                                    prefs.next_spec = None;
                                }
                                next_preload = None;
                                let next_ram_bytes = match &next_src {
                                    ActiveTrackSource::Ram(rb) => Some(rb.buf.current_byte_len()),
                                    ActiveTrackSource::Direct(_) => None,
                                };
                                // If we already overlap-crossfaded the intro of track 2, advance its
                                // start_offset so the UI timeline matches the exact audible position!
                                if did_overlap_crossfade
                                    && let ActiveTrackSource::Ram(ref rb) = next_src
                                {
                                    next_s.start_offset = rb.frame_cursor as f64
                                        / next_meta.source_sample_rate.max(1) as f64;
                                }
                                let next_dur = next_meta.effective_duration(&next_s);
                                pending_gapless = Some(PendingGapless {
                                    boundary_frame: written_frames,
                                    spec: next_s.clone(),
                                    source_sample_rate: next_meta.source_sample_rate,
                                    channels: next_meta.source_channels.min(u16::MAX as usize)
                                        as u16,
                                    bit_depth: next_meta.bit_depth,
                                    duration: next_dur,
                                    ram_bytes: next_ram_bytes,
                                });
                                if prefs.crossfade_secs > 0.05 && !did_overlap_crossfade {
                                    let fade_f = ((prefs.crossfade_secs * 0.5)
                                        * output_rate as f32)
                                        .round() as usize;
                                    fade_in_total = fade_f;
                                    fade_in_remaining = fade_f;
                                } else {
                                    fade_in_total = 0;
                                    fade_in_remaining = 0;
                                }
                                did_overlap_crossfade = false;
                                let start_f = next_meta.decoder_start_secs(&next_s);
                                source = next_src;
                                meta = next_meta;
                                resampler = next_resampler;
                                stats = BitrateMonitor::new(
                                    meta.time_base,
                                    meta.is_variable_bitrate,
                                );
                                if let Some(nom) = meta.nominal_kbps {
                                    let _ = events.send(AudioEvent::Bitrate {
                                        kbps: nom,
                                        variable: false,
                                    });
                                }
                                decoded_source_frames =
                                    (start_f * meta.source_sample_rate as f64).round() as u64;
                                decoder_finished = false;
                                continue;
                            }
                        }
                        PreloadedNextTrack::NeedsRateSwitch | PreloadedNextTrack::Failed => {
                            // Keep prefs.next_spec intact so the UI advances & reopens the DAC cleanly
                        }
                    }
                }
            }

            if producer.is_empty() {
                visual_tap.set_active(false);
                let _ = events.send(AudioEvent::Ended);
                return Ok(PlaybackExit::Ended);
            }
            thread::sleep(Duration::from_millis(2));
            continue;
        }

        // Feed directly from async RAM PCM buffer when Play-from-RAM is active!
        if let ActiveTrackSource::Ram(ref mut rb) = source {
            let ready = rb.buf.ready_frames();
            let done = rb.buf.is_finished();
            if rb.frame_cursor >= ready {
                if done {
                    if rb.buf.overflowed.load(Ordering::Acquire) {
                        // RAM buffer stopped early due to memory budget or decode error: seamlessly
                        // fall back to direct disk streaming at the exact resume position instead
                        // of silently truncating the track mid-song!
                        let resume_rel = ready as f64 / meta.source_sample_rate.max(1) as f64;
                        match DecoderState::open_with_cue(&spec.path, spec.cue_start) {
                            Ok(mut dec) => {
                                let resume_target = if dec.cue_already_applied {
                                    resume_rel
                                } else {
                                    spec.cue_start + resume_rel
                                };
                                if dec.seek(resume_target).is_ok() {
                                    crate::debug_log::warn(format!(
                                        "RAM buffer reached limit at {resume_target:.1}s; continuing via direct stream"
                                    ));
                                    source = ActiveTrackSource::Direct(Box::new(dec));
                                    continue;
                                }
                            }
                            Err(e) => {
                                crate::debug_log::error(format!(
                                    "RAM fallback direct reopen failed: {e}"
                                ));
                            }
                        }
                        let _ = events.send(AudioEvent::Error(
                            "RAM playback buffer overflowed/failed mid-track".into(),
                        ));
                    }
                    resampler.finish();
                    decoder_finished = true;
                } else {
                    // Background loader is still decoding ahead of us (rare on slow storage)
                    thread::sleep(Duration::from_millis(2));
                }
                continue;
            }
            let chunk_frames = rb.buf.copy_frames(rb.frame_cursor, 4096, &mut ram_chunk_scratch);
            if chunk_frames == 0 {
                thread::sleep(Duration::from_millis(2));
                continue;
            }
            let ch = rb.buf.channels;
            let sr = meta.source_sample_rate.max(1) as f64;
            let end_secs = if done {
                Some(ready as f64 / sr)
            } else {
                meta.effective_duration(&spec)
            };

            let xfade_s = prefs.crossfade_secs as f64;
            let pkt_end_s = (rb.frame_cursor + chunk_frames) as f64 / sr;
            if prefs.crossfade_secs > 0.05
                && let Some(end_s) = end_secs
                && pkt_end_s > (end_s - xfade_s).max(0.0)
            {
                let fade_start = (end_s - xfade_s).max(0.0);
                let overlap_start_idx = (0..chunk_frames)
                    .find(|&fi| (rb.frame_cursor + fi) as f64 / sr > fade_start)
                    .unwrap_or(chunk_frames);
                let overlap_frames = chunk_frames - overlap_start_idx;
                // True equal-power overlap crossfade only when next track has enough decoded RAM
                // frames ready to cover this entire overlap slice (prevents silence stutter).
                let can_overlap = overlap_frames > 0
                    && matches!(
                        next_ready,
                        Some(PreloadedNextTrack::Ready {
                            meta: ref nm,
                            source: ActiveTrackSource::Ram(ref nrb),
                            ..
                        }) if nm.source_sample_rate == meta.source_sample_rate
                            && nm.source_channels == ch
                            && nrb.buf.ready_frames() >= nrb.frame_cursor + overlap_frames
                    );
                if can_overlap {
                    if let Some(PreloadedNextTrack::Ready {
                        source: ActiveTrackSource::Ram(ref mut nrb),
                        ..
                    }) = next_ready
                    {
                        let copied = nrb.buf.copy_frames(
                            nrb.frame_cursor,
                            overlap_frames,
                            &mut xfade_next_scratch,
                        );
                        nrb.frame_cursor += copied;
                        if copied > 0 {
                            did_overlap_crossfade = true;
                        }
                        for fi in overlap_start_idx..chunk_frames {
                            let t_s = (rb.frame_cursor + fi) as f64 / sr;
                            let prog = ((t_s - fade_start) / xfade_s).clamp(0.0, 1.0) as f32;
                            let g_out = (prog * std::f32::consts::FRAC_PI_2).cos();
                            let g_in = (prog * std::f32::consts::FRAC_PI_2).sin();
                            let next_fi = fi - overlap_start_idx;
                            for c in 0..ch {
                                let s1 = ram_chunk_scratch[fi * ch + c] * g_out;
                                let s2 = if next_fi < copied {
                                    xfade_next_scratch[next_fi * ch + c] * g_in
                                } else {
                                    0.0
                                };
                                ram_chunk_scratch[fi * ch + c] = (s1 + s2).clamp(-1.0, 1.0);
                            }
                        }
                    }
                    resampler.push_interleaved(&ram_chunk_scratch, ch);
                } else {
                    let fade_s = xfade_s * 0.5;
                    let fade_start = (end_s - fade_s).max(0.0);
                    if pkt_end_s > fade_start {
                        for fi in 0..chunk_frames {
                            let t_s = (rb.frame_cursor + fi) as f64 / sr;
                            if t_s > fade_start {
                                let rem = ((end_s - t_s) / fade_s).clamp(0.0, 1.0) as f32;
                                let gain = (rem * std::f32::consts::FRAC_PI_2).sin();
                                for c in 0..ch {
                                    ram_chunk_scratch[fi * ch + c] *= gain;
                                }
                            }
                        }
                    }
                    resampler.push_interleaved(&ram_chunk_scratch, ch);
                }
            } else {
                resampler.push_interleaved(&ram_chunk_scratch, ch);
            }
            rb.frame_cursor += chunk_frames;
            decoded_source_frames += chunk_frames as u64;
            continue;
        }

        // Enforce CUE virtual track end boundary cleanly for Direct disk streaming
        if let Some(cue_end) = spec.cue_end {
            let decoded_secs =
                decoded_source_frames as f64 / meta.source_sample_rate.max(1) as f64;
            let end_limit = if meta.cue_already_applied {
                (cue_end - spec.cue_start).max(0.0)
            } else {
                cue_end
            };
            if decoded_secs >= end_limit {
                resampler.finish();
                decoder_finished = true;
                continue;
            }
        }

        let ActiveTrackSource::Direct(ref mut decoder) = source else {
            unreachable!()
        };
        match decoder.decode_chunk(&mut decode_buf, &mut pcm_scratch, &mut packet_errors)? {
            DecodeChunk::Frames {
                channels,
                packet_bytes,
                packet_dur,
            } => {
                if meta.nominal_kbps.is_none() {
                    stats.push(packet_bytes, packet_dur, events);
                }
                let raw_samples = pcm_scratch.as_slice();
                let frames_in_pkt = raw_samples.len() / channels.max(1);

                // Optional smooth fade-out / overlap crossfade near end of track
                let (end_secs, base_start) = if meta.cue_already_applied {
                    (meta.effective_duration(&spec), 0.0)
                } else {
                    (spec.cue_end.or(meta.duration), spec.cue_start)
                };
                let sr = meta.source_sample_rate.max(1) as f64;
                let fade_s = (prefs.crossfade_secs * 0.5) as f64;
                let pkt_end_s = (decoded_source_frames + frames_in_pkt as u64) as f64 / sr;
                if prefs.crossfade_secs > 0.05
                    && let Some(end_s) = end_secs
                    && pkt_end_s > (end_s - fade_s).max(base_start)
                {
                    let fade_start = (end_s - fade_s).max(base_start);
                    let mut faded = raw_samples.to_vec();
                    for f_idx in 0..frames_in_pkt {
                        let t_s = (decoded_source_frames + f_idx as u64) as f64 / sr;
                        if t_s > fade_start {
                            let rem = ((end_s - t_s) / fade_s).clamp(0.0, 1.0) as f32;
                            let gain = (rem * std::f32::consts::FRAC_PI_2).sin();
                            for c in 0..channels {
                                faded[f_idx * channels + c] *= gain;
                            }
                        }
                    }
                    resampler.push_interleaved(&faded, channels);
                } else {
                    resampler.push_interleaved(raw_samples, channels);
                }

                decoded_source_frames += frames_in_pkt as u64;
            }
            DecodeChunk::Reset => {
                resampler.reset();
            }
            DecodeChunk::Eof => {
                resampler.finish();
                decoder_finished = true;
            }
        }
    }
}

struct OutputConfig {
    config: StreamConfig,
    format: SampleFormat,
}

/// Selects the optimal DAC hardware sample rate based on the audiophile oversampling policy.
pub fn choose_target_sample_rate(
    source_rate: u32,
    supported_ranges: &[(u32, u32)],
    mode: OversamplingMode,
) -> Option<u32> {
    if supported_ranges.is_empty() {
        return None;
    }
    let supports = |rate: u32| -> bool {
        supported_ranges
            .iter()
            .any(|&(lo, hi)| rate >= lo && rate <= hi)
    };
    const MAX_CAP: u32 = 384_000;
    match mode {
        OversamplingMode::Native => {
            if supports(source_rate) {
                Some(source_rate)
            } else {
                None
            }
        }
        OversamplingMode::PowerOf2 => {
            // Try highest synchronous integer power-of-2 multiple (8x, 4x, 2x, 1x) up to 384 kHz
            for mult in [8_u32, 4, 2, 1] {
                let candidate = source_rate.saturating_mul(mult);
                if candidate <= MAX_CAP && supports(candidate) {
                    return Some(candidate);
                }
            }
            None
        }
        OversamplingMode::MaxDeviceRate => {
            // Prefer standard audiophile rates from highest to lowest within supported ranges
            for &rate in &[384_000_u32, 352_800, 192_000, 176_400, 96_000, 88_200, 48_000, 44_100] {
                if supports(rate) {
                    return Some(rate);
                }
            }
            supported_ranges
                .iter()
                .map(|&(_, hi)| hi.min(MAX_CAP))
                .max()
        }
    }
}

fn format_sample_format_label(fmt: SampleFormat) -> String {
    match fmt {
        SampleFormat::F32 => "32-bit float".into(),
        SampleFormat::F64 => "64-bit float".into(),
        SampleFormat::I32 => "32-bit int".into(),
        SampleFormat::U32 => "32-bit uint".into(),
        SampleFormat::I16 => "16-bit int".into(),
        SampleFormat::U16 => "16-bit uint".into(),
        SampleFormat::I8 => "8-bit int".into(),
        SampleFormat::U8 => "8-bit uint".into(),
        other => format!("{other}"),
    }
}

/// Attempts native bit-exact DSD over PCM (DoP v1.1 — 0x05/0xFA 24-bit in I32) playback when
/// Exclusive Mode + Bit-Perfect + 0.0 dBFS Direct Volume Lock are active and the DAC supports
/// `SampleFormat::I32` at `176.4 kHz` (DSD64) or `352.8 kHz` (DSD128).
/// Returns `None` if hardware cannot accept DoP I32 so `play_file` transparently falls back to 64-bit FIR PCM.
#[allow(clippy::too_many_arguments)]
fn try_play_dsd_dop(
    device: &Device,
    device_name: String,
    spec: PlaybackSpec,
    commands: &Receiver<AudioCommand>,
    events: &Sender<AudioEvent>,
    bit_perfect: &Arc<AtomicBool>,
    direct_volume_lock: &Arc<AtomicBool>,
    visual_tap: &Arc<VisualTap>,
    prefs: &mut AudioEnginePrefs,
) -> Option<PlaybackExit> {
    // Safety gate: DoP v1.1 packs 1-bit sigma-delta DSD into 24-bit PCM words. If ANY OS mixer,
    // resampler, or volume control touches those samples, the DAC interprets them as full-scale
    // broadband/ultrasonic noise capable of damaging tweeters and hearing.
    // On Windows, `cpal` runs in WASAPI Shared Mode (`ExclusiveDeviceGuard::acquire` is a no-op),
    // so refuse DoP on shared `cpal` and safely fall back to 64-bit FIR DSD-to-PCM decoding.
    #[cfg(target_os = "windows")]
    {
        let _ = (device, device_name, spec, commands, events, bit_perfect, direct_volume_lock, visual_tap, prefs);
        crate::debug_log::warn(
            "DoP disabled on Windows shared cpal path for acoustic safety; falling back to 64-bit FIR PCM",
        );
        None
    }

    #[cfg(not(target_os = "windows"))]
    {
    let mut reader = DsdDopReader::open(&spec.path).ok()?;
    let dop_rate = reader.dop_sample_rate;

    // Verify hardware supports stereo I32 at exact DoP rate
    let supports_i32_dop = device
        .supported_output_configs()
        .ok()?
        .any(|r| {
            r.sample_format() == SampleFormat::I32
                && r.channels() == 2
                && dop_rate >= r.min_sample_rate()
                && dop_rate <= r.max_sample_rate()
        });
    if !supports_i32_dop {
        return None;
    }

    let exclusive_guard = ExclusiveDeviceGuard::acquire(&device_name, dop_rate, true, true);
    let exclusive_active = exclusive_guard.status.hog_acquired;
    let hw_rate_switched = exclusive_guard.status.hw_rate_switched;
    if !exclusive_active || !hw_rate_switched {
        crate::debug_log::warn(format!(
            "Refusing DoP on '{device_name}' without verified exclusive hog ({exclusive_active}) and hardware rate lock ({hw_rate_switched}); falling back to 64-bit FIR PCM"
        ));
        return None;
    }

    let stream_cfg = StreamConfig {
        channels: 2,
        sample_rate: dop_rate,
        buffer_size: cpal::BufferSize::Default,
    };
    let rb_samples = (dop_rate as usize) * 2 * BUFFER_SECONDS;
    let (mut dop_prod, mut dop_cons) = HeapRb::<i32>::new(rb_samples).split();
    let (mut vis_prod, mut vis_cons) = HeapRb::<f32>::new(rb_samples).split();
    let played_frames = Arc::new(AtomicU64::new(0));
    let seek_gen = Arc::new(AtomicU64::new(0));
    let dop_paused = Arc::new(AtomicBool::new(spec.start_paused));

    let cb_played = Arc::clone(&played_frames);
    let cb_seek_gen = Arc::clone(&seek_gen);
    let cb_paused = Arc::clone(&dop_paused);
    let cb_vis = Arc::clone(visual_tap);
    let cb_events = events.clone();
    let mut cb_gen = 0u64;
    let mut cb_vis_cursor = 0usize;
    let mut idle_marker_toggle = false;

    let stream = device
        .build_output_stream(
            stream_cfg,
            move |data: &mut [i32], _| {
                let g = cb_seek_gen.load(Ordering::Acquire);
                if g != cb_gen {
                    dop_cons.clear();
                    vis_cons.clear();
                    cb_gen = g;
                }
                if cb_paused.load(Ordering::Acquire) {
                    for frame in data.as_chunks_mut::<2>().0 {
                        let sil: i32 = if idle_marker_toggle {
                            0xFA69_6900_u32 as i32
                        } else {
                            0x0569_6900_u32 as i32
                        };
                        idle_marker_toggle = !idle_marker_toggle;
                        frame[0] = sil;
                        frame[1] = sil;
                    }
                    return;
                }
                let mut sum_sq_l = 0.0_f32;
                let mut sum_sq_r = 0.0_f32;
                let mut sum_lr = 0.0_f32;
                let mut pk_l = 0.0_f32;
                let mut pk_r = 0.0_f32;
                let mut fcnt = 0usize;

                for frame in data.as_chunks_mut::<2>().0 {
                    if dop_cons.occupied_len() >= 2 {
                        frame[0] = dop_cons.try_pop().unwrap_or(0x0569_6900_u32 as i32);
                        frame[1] = dop_cons.try_pop().unwrap_or(0x0569_6900_u32 as i32);
                        let vl = vis_cons.try_pop().unwrap_or(0.0);
                        let vr = vis_cons.try_pop().unwrap_or(0.0);
                        cb_vis.push_callback_frame(&mut cb_vis_cursor, vl, vr);
                        sum_sq_l += vl * vl;
                        sum_sq_r += vr * vr;
                        sum_lr += vl * vr;
                        pk_l = pk_l.max(vl.abs());
                        pk_r = pk_r.max(vr.abs());
                        fcnt += 1;
                    } else {
                        // Valid DoP silence word (0x6969 DSD idle alternating 0x05 / 0xFA markers)
                        let sil: i32 = if idle_marker_toggle {
                            0xFA69_6900_u32 as i32
                        } else {
                            0x0569_6900_u32 as i32
                        };
                        idle_marker_toggle = !idle_marker_toggle;
                        frame[0] = sil;
                        frame[1] = sil;
                    }
                }
                if fcnt > 0 {
                    cb_played.fetch_add(fcnt as u64, Ordering::Relaxed);
                    let inv = 1.0 / fcnt as f32;
                    let rl = (sum_sq_l * inv).sqrt();
                    let rr = (sum_sq_r * inv).sqrt();
                    let corr = if sum_sq_l > 1e-9 && sum_sq_r > 1e-9 {
                        (sum_lr / (sum_sq_l * sum_sq_r).sqrt()).clamp(-1.0, 1.0)
                    } else {
                        1.0
                    };
                    cb_vis.commit(cb_vis_cursor, rl, rr, pk_l, pk_r, corr);
                }
            },
            move |err| {
                let _ = cb_events.send(AudioEvent::Error(format!("DoP output error: {err}")));
            },
            None,
        )
        .ok()?;

    let initial_pos = spec.file_start_secs();
    if initial_pos > 0.05 {
        let _ = reader.seek(initial_pos);
    }
    visual_tap.set_sample_rate(dop_rate);
    let mut paused = spec.start_paused;
    if !paused {
        if stream.play().is_err() {
            return None;
        }
        visual_tap.set_active(true);
    } else {
        let _ = stream.pause();
        visual_tap.set_active(false);
    }

    let _ = events.send(AudioEvent::Started {
        source_sample_rate: reader.info.sample_rate_hz,
        output_sample_rate: dop_rate,
        output_format: format!("DoP v1.1 24-bit ({})", reader.info.dsd_label),
        channels: 2,
        bit_depth: Some(1),
        duration: Some(reader.info.duration_secs),
        device_name,
        bit_perfect: true,
        exclusive_active,
        hw_rate_switched,
        rg_gain_db: None,
        ram_bytes: None,
        oversampling: OversamplingMode::Native,
        resampler_quality: prefs.resampler_quality,
    });

    let mut origin_secs = spec.start_offset.max(0.0);
    let mut origin_frame = 0u64;
    let mut eof = false;
    let mut last_pos_emit = Instant::now();
    let mut dop_buf = Vec::with_capacity(4096);
    let mut vis_buf = Vec::with_capacity(4096);

    loop {
        let played_now = played_frames.load(Ordering::Relaxed);
        let cur_pos = origin_secs + played_now.saturating_sub(origin_frame) as f64 / dop_rate as f64;

        // If user disables Bit-Perfect or Direct Volume Lock mid-stream, reopen safely as PCM
        if !bit_perfect.load(Ordering::Relaxed) || !direct_volume_lock.load(Ordering::Relaxed) {
            visual_tap.set_active(false);
            let mut reopen = spec;
            reopen.start_offset = cur_pos;
            reopen.start_paused = paused;
            drop(stream);
            drop(exclusive_guard);
            return Some(PlaybackExit::ReopenSpec(reopen));
        }

        while let Ok(cmd) = commands.try_recv() {
            match cmd {
                AudioCommand::Pause => {
                    paused = true;
                    dop_paused.store(true, Ordering::Release);
                    let _ = stream.pause();
                    visual_tap.set_active(false);
                    let _ = events.send(AudioEvent::Playing(false));
                }
                AudioCommand::Resume => {
                    paused = false;
                    dop_paused.store(false, Ordering::Release);
                    let _ = stream.play();
                    visual_tap.set_active(true);
                    let _ = events.send(AudioEvent::Playing(true));
                }
                AudioCommand::Stop => {
                    visual_tap.set_active(false);
                    let _ = events.send(AudioEvent::Stopped);
                    drop(stream);
                    drop(exclusive_guard);
                    return Some(PlaybackExit::Stopped);
                }
                AudioCommand::Seek(secs) => {
                    let target = secs.clamp(0.0, reader.info.duration_secs.max(0.0));
                    let _ = reader.seek(target);
                    seek_gen.fetch_add(1, Ordering::Release);
                    origin_secs = target;
                    origin_frame = played_frames.load(Ordering::Relaxed);
                    eof = false;
                    let _ = events.send(AudioEvent::Position(target));
                }
                AudioCommand::SetDsdDop(false) | AudioCommand::SetExclusiveMode(false) => {
                    if let AudioCommand::SetDsdDop(v) = cmd {
                        prefs.dsd_dop = v;
                    } else {
                        prefs.exclusive_mode = false;
                    }
                    visual_tap.set_active(false);
                    let mut reopen = spec;
                    reopen.start_offset = cur_pos;
                    reopen.start_paused = paused;
                    drop(stream);
                    drop(exclusive_guard);
                    return Some(PlaybackExit::ReopenSpec(reopen));
                }
                AudioCommand::SelectDevice(name) => {
                    prefs.preferred_device = name;
                    visual_tap.set_active(false);
                    let mut reopen = spec;
                    reopen.start_offset = cur_pos;
                    reopen.start_paused = paused;
                    drop(stream);
                    drop(exclusive_guard);
                    return Some(PlaybackExit::ReopenSpec(reopen));
                }
                AudioCommand::Play(_) | AudioCommand::Shutdown => {
                    visual_tap.set_active(false);
                    drop(stream);
                    drop(exclusive_guard);
                    return Some(PlaybackExit::Command(cmd));
                }
                AudioCommand::PreloadNext(next) => prefs.next_spec = next,
                AudioCommand::SetGapless(v) => prefs.gapless_enabled = v,
                AudioCommand::SetCrossfade(v) => prefs.crossfade_secs = v,
                AudioCommand::SetSpeed(v) => prefs.speed = v,
                AudioCommand::SetAbLoop(v) => prefs.ab_loop = v,
                AudioCommand::SetReplayGainLinear(_) => {}
                AudioCommand::SetRamPlayback { enabled, max_mb } => {
                    prefs.ram_playback = enabled;
                    prefs.ram_max_bytes = (max_mb as usize) * 1024 * 1024;
                }
                AudioCommand::SetOversampling { mode, quality } => {
                    prefs.oversampling = mode;
                    prefs.resampler_quality = quality;
                }
                AudioCommand::SetExclusiveMode(true) | AudioCommand::SetDsdDop(true) => {}
                AudioCommand::SetSurroundDownmix { mode, lfe } => {
                    prefs.surround_downmix = mode;
                    prefs.surround_lfe_mix = lfe;
                }
            }
        }

        if !eof && dop_prod.vacant_len() >= 4096 {
            match reader.read_dop_frames(2048, &mut dop_buf, &mut vis_buf) {
                Ok(0) => eof = true,
                Ok(_) => {
                    for (&dw, &vw) in dop_buf.iter().zip(vis_buf.iter()) {
                        let _ = dop_prod.try_push(dw);
                        let _ = vis_prod.try_push(vw);
                    }
                }
                Err(_) => eof = true,
            }
        } else {
            thread::sleep(Duration::from_millis(8));
        }

        if !paused && last_pos_emit.elapsed() >= POSITION_UPDATE_INTERVAL {
            let _ = events.send(AudioEvent::Position(cur_pos));
            last_pos_emit = Instant::now();
        }
        if eof && dop_prod.is_empty() {
            visual_tap.set_active(false);
            let _ = events.send(AudioEvent::Ended);
            drop(stream);
            drop(exclusive_guard);
            return Some(PlaybackExit::Ended);
        }
    }
    }
}

#[allow(clippy::too_many_arguments)]
fn create_output_stream(
    device: &Device,
    device_name: &str,
    source_rate: u32,
    source_channels: usize,
    downmix_mode: SurroundDownmixMode,
    oversampling: OversamplingMode,
    exclusive_mode: bool,
    volume: &Arc<AtomicU32>,
    rg_gain: &Arc<AtomicU32>,
    linear_volume: &Arc<AtomicBool>,
    bit_perfect: &Arc<AtomicBool>,
    direct_volume_lock: &Arc<AtomicBool>,
    visual_tap: &Arc<VisualTap>,
    dsp: &Arc<SharedDspParams>,
    events: &Sender<AudioEvent>,
) -> Result<(OutputStream, HeapProd<f32>)> {
    let default = device.default_output_config()?;
    let ranges_vec: Vec<cpal::SupportedStreamConfigRange> = device
        .supported_output_configs()
        .map(|it| it.filter(|r| r.channels() >= 1).collect())
        .unwrap_or_default();
    let rate_bounds: Vec<(u32, u32)> = ranges_vec
        .iter()
        .map(|r| (r.min_sample_rate(), r.max_sample_rate()))
        .collect();
    let target_rate = choose_target_sample_rate(source_rate, &rate_bounds, oversampling)
        .unwrap_or(source_rate);

    // Windows True WASAPI Exclusive Mode (`AUDCLNT_SHAREMODE_EXCLUSIVE`) with exact hardware sample rate
    #[cfg(target_os = "windows")]
    if exclusive_mode {
        let played_frames = Arc::new(AtomicU64::new(0));
        let seek_generation = Arc::new(AtomicU64::new(0));
        let seek_acked_generation = Arc::new(AtomicU64::new(0));
        let reopen_needed = Arc::new(AtomicBool::new(false));
        if let Ok((ws, prod, rate, ch, fmt_label)) =
            crate::exclusive::wasapi::open_wasapi_exclusive_stream(
                device_name.to_string(),
                target_rate,
                volume,
                rg_gain,
                linear_volume,
                bit_perfect,
                direct_volume_lock,
                visual_tap,
                dsp,
                &played_frames,
                &seek_generation,
                &seek_acked_generation,
                &reopen_needed,
                events,
            )
        {
            return Ok((
                OutputStream {
                    stream: OutputStreamInner::WasapiExclusive(ws),
                    sample_rate: rate,
                    channels: ch,
                    format_label: fmt_label,
                    exclusive_active: true,
                    hw_rate_switched: true,
                    is_passthrough: false,
                    _exclusive_guard: None,
                    played_frames,
                    seek_generation,
                    seek_acked_generation,
                    seek_target_secs: Arc::new(AtomicU64::new(0)),
                    reopen_needed,
                },
                prod,
            ));
        }
    }

    // Acquire hardware Exclusive Hog Mode & native hardware DAC sample-rate clock BEFORE opening stream
    let want_hw_clock = exclusive_mode
        || bit_perfect.load(Ordering::Relaxed)
        || oversampling != OversamplingMode::Native;
    let exclusive_guard =
        ExclusiveDeviceGuard::acquire(device_name, target_rate, exclusive_mode, want_hw_clock);

    let desired_channels: u32 = if downmix_mode == SurroundDownmixMode::DirectPassThrough {
        source_channels.clamp(1, 8) as u32
    } else {
        2
    };

    let preferred_config = ranges_vec
        .into_iter()
        .filter(|range| {
            target_rate >= range.min_sample_rate() && target_rate <= range.max_sample_rate()
        })
        .min_by_key(|range| {
            let chan_diff = (range.channels() as u32).abs_diff(desired_channels);
            let fmt_rank = match range.sample_format() {
                SampleFormat::F32 => 0,
                SampleFormat::I32 => 1,
                SampleFormat::I16 => 2,
                _ => 3,
            };
            (chan_diff, fmt_rank)
        })
        .map(|range| range.with_sample_rate(target_rate))
        .unwrap_or(default);

    let primary = OutputConfig {
        config: StreamConfig {
            channels: preferred_config.channels(),
            sample_rate: preferred_config.sample_rate(),
            buffer_size: cpal::BufferSize::Default,
        },
        format: preferred_config.sample_format(),
    };

    match open_with_config(
        device,
        &primary,
        exclusive_guard,
        volume,
        rg_gain,
        linear_volume,
        bit_perfect,
        direct_volume_lock,
        visual_tap,
        dsp,
        events,
    ) {
        Ok(res) => Ok(res),
        Err((primary_err, guard_back)) => {
            let fallback = OutputConfig {
                config: StreamConfig {
                    channels: default.channels(),
                    sample_rate: default.sample_rate(),
                    buffer_size: cpal::BufferSize::Default,
                },
                format: default.sample_format(),
            };
            if fallback.config.sample_rate == primary.config.sample_rate
                && fallback.config.channels == primary.config.channels
                && fallback.format == primary.format
            {
                return Err(primary_err);
            }
            open_with_config(
                device,
                &fallback,
                guard_back,
                volume,
                rg_gain,
                linear_volume,
                bit_perfect,
                direct_volume_lock,
                visual_tap,
                dsp,
                events,
            )
            .map_err(|(e, _)| e)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn open_with_config(
    device: &Device,
    output: &OutputConfig,
    exclusive_guard: ExclusiveDeviceGuard,
    volume: &Arc<AtomicU32>,
    rg_gain: &Arc<AtomicU32>,
    linear_volume: &Arc<AtomicBool>,
    bit_perfect: &Arc<AtomicBool>,
    direct_volume_lock: &Arc<AtomicBool>,
    visual_tap: &Arc<VisualTap>,
    dsp: &Arc<SharedDspParams>,
    events: &Sender<AudioEvent>,
) -> std::result::Result<(OutputStream, HeapProd<f32>), (anyhow::Error, ExclusiveDeviceGuard)> {
    let output_rate = output.config.sample_rate;
    let channels = output.config.channels as usize;
    let ring = HeapRb::<f32>::new(output_rate as usize * channels * BUFFER_SECONDS);
    let (producer, consumer) = ring.split();
    let played_frames = Arc::new(AtomicU64::new(0));
    let seek_generation = Arc::new(AtomicU64::new(0));
    let seek_acked_generation = Arc::new(AtomicU64::new(0));
    let reopen_needed = Arc::new(AtomicBool::new(false));
    let stream_paused = Arc::new(AtomicBool::new(true));

    macro_rules! mk {
        ($ty:ty) => {
            match build_stream::<$ty>(
                device,
                &output.config,
                consumer,
                volume,
                rg_gain,
                linear_volume,
                bit_perfect,
                direct_volume_lock,
                visual_tap,
                dsp,
                &played_frames,
                &seek_generation,
                &seek_acked_generation,
                &stream_paused,
                &reopen_needed,
                events,
            ) {
                Ok(s) => s,
                Err(e) => return Err((e, exclusive_guard)),
            }
        };
    }

    let stream = match output.format {
        SampleFormat::F32 => mk!(f32),
        SampleFormat::F64 => mk!(f64),
        SampleFormat::I32 => mk!(i32),
        SampleFormat::U32 => mk!(u32),
        SampleFormat::I16 => mk!(i16),
        SampleFormat::U16 => mk!(u16),
        SampleFormat::I8 => mk!(i8),
        SampleFormat::U8 => mk!(u8),
        format => {
            return Err((
                anyhow!("Unsupported output sample format: {format}"),
                exclusive_guard,
            ));
        }
    };
    let exclusive_active = exclusive_guard.status.hog_acquired;
    let hw_rate_switched = exclusive_guard.status.hw_rate_switched;
    Ok((
        OutputStream {
            stream: OutputStreamInner::Cpal {
                stream,
                paused: stream_paused,
            },
            sample_rate: output_rate,
            channels,
            format_label: format_sample_format_label(output.format),
            exclusive_active,
            hw_rate_switched,
            is_passthrough: false,
            _exclusive_guard: Some(exclusive_guard),
            played_frames,
            seek_generation,
            seek_acked_generation,
            seek_target_secs: Arc::new(AtomicU64::new(0)),
            reopen_needed,
        },
        producer,
    ))
}

trait CpalSample: cpal::SizedSample + Send + 'static {
    fn from_float(sample: f32) -> Self;
}

impl CpalSample for f32 {
    fn from_float(sample: f32) -> Self {
        sample
    }
}
impl CpalSample for f64 {
    fn from_float(sample: f32) -> Self {
        sample as f64
    }
}
impl CpalSample for i32 {
    fn from_float(sample: f32) -> Self {
        (sample.clamp(-1.0, 1.0) as f64 * i32::MAX as f64) as i32
    }
}
impl CpalSample for u32 {
    fn from_float(sample: f32) -> Self {
        ((sample.clamp(-1.0, 1.0) as f64 * 0.5 + 0.5) * u32::MAX as f64) as u32
    }
}
impl CpalSample for i16 {
    fn from_float(sample: f32) -> Self {
        (sample.clamp(-1.0, 1.0) * i16::MAX as f32) as i16
    }
}
impl CpalSample for u16 {
    fn from_float(sample: f32) -> Self {
        ((sample.clamp(-1.0, 1.0) * 0.5 + 0.5) * u16::MAX as f32) as u16
    }
}
impl CpalSample for i8 {
    fn from_float(sample: f32) -> Self {
        (sample.clamp(-1.0, 1.0) * i8::MAX as f32) as i8
    }
}
impl CpalSample for u8 {
    fn from_float(sample: f32) -> Self {
        ((sample.clamp(-1.0, 1.0) * 0.5 + 0.5) * u8::MAX as f32) as u8
    }
}

pub(crate) fn volume_to_gain(volume: f32, linear: bool) -> f32 {
    if volume <= 0.0001 {
        0.0
    } else if linear {
        volume.clamp(0.0, 1.0)
    } else {
        volume.clamp(0.0, 1.0).powf(1.8)
    }
}

/// Shared real-time audio callback processor encapsulating DSP sync, seek flush ack,
/// smoothed gain/volume ramping, visual tap metering, and played-frame accounting.
/// Used by both `cpal` (`audio.rs::build_stream`) and Windows WASAPI Exclusive
/// (`exclusive.rs::wasapi::open_wasapi_exclusive_stream`) so both output paths stay identical.
pub(crate) struct AudioCallbackProcessor {
    dsp: RealtimeDsp,
    dsp_params: Arc<SharedDspParams>,
    volume: Arc<AtomicU32>,
    rg_gain: Arc<AtomicU32>,
    linear_volume: Arc<AtomicBool>,
    bit_perfect: Arc<AtomicBool>,
    direct_volume_lock: Arc<AtomicBool>,
    visual_tap: Arc<VisualTap>,
    played_frames: Arc<AtomicU64>,
    seek_generation: Arc<AtomicU64>,
    seek_acked_generation: Arc<AtomicU64>,
    seen_gen: u64,
    write_cursor: usize,
    smoothed_gain: f32,
    gain_alpha: f32,
}

impl AudioCallbackProcessor {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        sample_rate: u32,
        volume: Arc<AtomicU32>,
        rg_gain: Arc<AtomicU32>,
        linear_volume: Arc<AtomicBool>,
        bit_perfect: Arc<AtomicBool>,
        direct_volume_lock: Arc<AtomicBool>,
        visual_tap: Arc<VisualTap>,
        dsp_params: Arc<SharedDspParams>,
        played_frames: Arc<AtomicU64>,
        seek_generation: Arc<AtomicU64>,
        seek_acked_generation: Arc<AtomicU64>,
    ) -> Self {
        let dsp = RealtimeDsp::new(sample_rate, &dsp_params);
        let seen_gen = seek_generation.load(Ordering::Acquire);
        seek_acked_generation.store(seen_gen, Ordering::Release);
        let write_cursor = visual_tap.write_pos.load(Ordering::Relaxed);
        let smoothed_gain = if direct_volume_lock.load(Ordering::Relaxed) {
            1.0
        } else {
            volume_to_gain(
                f32::from_bits(volume.load(Ordering::Relaxed)),
                linear_volume.load(Ordering::Relaxed),
            )
        };
        // Sample-rate-independent ~4.5 ms volume ramp constant (identical feel from 44.1 kHz to 192 kHz)
        let gain_alpha = (1.0 - (-1.0_f32 / (sample_rate.max(8_000) as f32 * 0.0045)).exp())
            .clamp(0.0005, 0.05);
        Self {
            dsp,
            dsp_params,
            volume,
            rg_gain,
            linear_volume,
            bit_perfect,
            direct_volume_lock,
            visual_tap,
            played_frames,
            seek_generation,
            seek_acked_generation,
            seen_gen,
            write_cursor,
            smoothed_gain,
            gain_alpha,
        }
    }

    pub(crate) fn check_seek_flush(&mut self, consumer: &mut HeapCons<f32>) {
        let generation = self.seek_generation.load(Ordering::Acquire);
        if generation != self.seen_gen {
            consumer.clear();
            self.dsp.reset_state();
            self.seen_gen = generation;
            self.seek_acked_generation
                .store(generation, Ordering::Release);
        }
    }

    #[inline]
    fn begin_block(&mut self) -> (bool, bool, f32) {
        self.dsp.sync(&self.dsp_params);
        let bp = self.bit_perfect.load(Ordering::Relaxed);
        let vol_lock = self.direct_volume_lock.load(Ordering::Relaxed);
        let rg = if bp {
            1.0
        } else {
            f32::from_bits(self.rg_gain.load(Ordering::Relaxed)).clamp(0.1, 4.0)
        };
        let target_gain = if vol_lock {
            rg
        } else {
            volume_to_gain(
                f32::from_bits(self.volume.load(Ordering::Relaxed)),
                self.linear_volume.load(Ordering::Relaxed),
            ) * rg
        };
        (bp, vol_lock, target_gain)
    }

    #[inline(always)]
    fn step_gain(&mut self, target_gain: f32, vol_lock: bool, bp: bool) -> f32 {
        self.smoothed_gain += (target_gain - self.smoothed_gain) * self.gain_alpha;
        if vol_lock && bp && (self.smoothed_gain - 1.0).abs() < 1e-5 {
            1.0
        } else {
            self.smoothed_gain
        }
    }

    #[inline]
    fn commit_block(
        &self,
        frame_count: usize,
        sum_sq_l: f32,
        sum_sq_r: f32,
        sum_lr: f32,
        peak_l: f32,
        peak_r: f32,
    ) {
        if frame_count > 0 {
            // Single batched atomic update per callback buffer (eliminates up to 192k atomic RMW/sec)
            self.played_frames
                .fetch_add(frame_count as u64, Ordering::Relaxed);
            let n = frame_count as f32;
            let rms_l = (sum_sq_l / n).sqrt().min(1.0);
            let rms_r = (sum_sq_r / n).sqrt().min(1.0);
            let denom = (sum_sq_l * sum_sq_r).sqrt();
            let corr = if denom > 1e-7 {
                (sum_lr / denom).clamp(-1.0, 1.0)
            } else {
                0.0
            };
            self.visual_tap.commit(
                self.write_cursor,
                rms_l,
                rms_r,
                peak_l.min(1.0),
                peak_r.min(1.0),
                corr,
            );
        } else {
            self.visual_tap
                .commit(self.write_cursor, 0.0, 0.0, 0.0, 0.0, 0.0);
        }
    }

    pub(crate) fn process_stereo_frames(
        &mut self,
        consumer: &mut HeapCons<f32>,
        frames: usize,
        mut write_frame: impl FnMut(usize, f32, f32),
    ) {
        let (bp, vol_lock, target_gain) = self.begin_block();
        let vis_scale = if target_gain <= 0.0001 { 0.12 } else { 1.0 };
        let mut sum_sq_l = 0.0_f32;
        let mut sum_sq_r = 0.0_f32;
        let mut sum_lr = 0.0_f32;
        let mut peak_l = 0.0_f32;
        let mut peak_r = 0.0_f32;
        let mut frame_count = 0_usize;

        for fi in 0..frames {
            let effective_gain = self.step_gain(target_gain, vol_lock, bp);
            let (out_l, out_r) = if consumer.occupied_len() >= 2 {
                let raw_l = consumer.try_pop().unwrap_or(0.0);
                let raw_r = consumer.try_pop().unwrap_or(0.0);
                let (proc_l, proc_r) = if bp {
                    (raw_l, raw_r)
                } else {
                    self.dsp.process_stereo(raw_l, raw_r)
                };
                // Tap full-resolution pre-fader musical signal (muted gently only if muted)
                let vl = proc_l * vis_scale;
                let vr = proc_r * vis_scale;
                self.visual_tap
                    .push_callback_frame(&mut self.write_cursor, vl, vr);
                sum_sq_l += vl * vl;
                sum_sq_r += vr * vr;
                sum_lr += vl * vr;
                peak_l = peak_l.max(vl.abs());
                peak_r = peak_r.max(vr.abs());
                frame_count += 1;
                (proc_l * effective_gain, proc_r * effective_gain)
            } else {
                self.visual_tap
                    .push_callback_frame(&mut self.write_cursor, 0.0, 0.0);
                (0.0, 0.0)
            };
            write_frame(fi, out_l, out_r);
        }

        self.commit_block(frame_count, sum_sq_l, sum_sq_r, sum_lr, peak_l, peak_r);
    }

    fn process_interleaved_frames<T: CpalSample>(
        &mut self,
        consumer: &mut HeapCons<f32>,
        data: &mut [T],
        channels: usize,
    ) {
        if channels == 2 {
            let frames = data.len() / 2;
            self.process_stereo_frames(consumer, frames, |fi, out_l, out_r| {
                data[fi * 2] = T::from_float(out_l);
                data[fi * 2 + 1] = T::from_float(out_r);
            });
            return;
        }

        let (bp, vol_lock, target_gain) = self.begin_block();
        let vis_scale = if target_gain <= 0.0001 { 0.12 } else { 1.0 };
        let mut sum_sq_l = 0.0_f32;
        let mut sum_sq_r = 0.0_f32;
        let mut sum_lr = 0.0_f32;
        let mut peak_l = 0.0_f32;
        let mut peak_r = 0.0_f32;
        let mut frame_count = 0_usize;

        for frame in data.chunks_mut(channels) {
            let effective_gain = self.step_gain(target_gain, vol_lock, bp);
            if consumer.occupied_len() >= channels {
                let mut raw_l = 0.0_f32;
                let mut raw_r = 0.0_f32;
                let mut extras = [0.0_f32; 6];
                for ch_idx in 0..channels {
                    let s = consumer.try_pop().unwrap_or(0.0);
                    if ch_idx == 0 {
                        raw_l = s;
                    } else if ch_idx == 1 {
                        raw_r = s;
                    } else if ch_idx - 2 < extras.len() {
                        extras[ch_idx - 2] = s;
                    }
                }
                if channels == 1 {
                    raw_r = raw_l;
                }
                // Bypass stereo-only DSP on discrete >2-channel output to avoid
                // phase/latency skew between FL/FR and C/LFE/Ls/Rs.
                let (proc_l, proc_r) = if bp || channels > 2 {
                    (raw_l, raw_r)
                } else {
                    self.dsp.process_stereo(raw_l, raw_r)
                };
                for (ch_idx, sample) in frame.iter_mut().enumerate() {
                    let out = if ch_idx == 0 {
                        proc_l
                    } else if ch_idx == 1 {
                        proc_r
                    } else if ch_idx - 2 < extras.len() {
                        extras[ch_idx - 2]
                    } else {
                        0.0
                    };
                    *sample = T::from_float(out * effective_gain);
                }
                // Tap full-resolution pre-fader musical signal (muted gently only if muted)
                let left = proc_l * vis_scale;
                let right = proc_r * vis_scale;
                self.visual_tap
                    .push_callback_frame(&mut self.write_cursor, left, right);
                sum_sq_l += left * left;
                sum_sq_r += right * right;
                sum_lr += left * right;
                peak_l = peak_l.max(left.abs());
                peak_r = peak_r.max(right.abs());
                frame_count += 1;
            } else {
                for sample in frame.iter_mut() {
                    *sample = T::from_float(0.0);
                }
                self.visual_tap
                    .push_callback_frame(&mut self.write_cursor, 0.0, 0.0);
            }
        }

        self.commit_block(frame_count, sum_sq_l, sum_sq_r, sum_lr, peak_l, peak_r);
    }
}

#[allow(clippy::too_many_arguments)]
fn build_stream<T: CpalSample>(
    device: &Device,
    config: &StreamConfig,
    mut consumer: HeapCons<f32>,
    volume: &Arc<AtomicU32>,
    rg_gain: &Arc<AtomicU32>,
    linear_volume: &Arc<AtomicBool>,
    bit_perfect: &Arc<AtomicBool>,
    direct_volume_lock: &Arc<AtomicBool>,
    visual_tap: &Arc<VisualTap>,
    dsp_params: &Arc<SharedDspParams>,
    played_frames: &Arc<AtomicU64>,
    seek_generation: &Arc<AtomicU64>,
    seek_acked_generation: &Arc<AtomicU64>,
    stream_paused: &Arc<AtomicBool>,
    reopen_needed: &Arc<AtomicBool>,
    events: &Sender<AudioEvent>,
) -> Result<Stream> {
    let channels = config.channels as usize;
    let stream_paused = Arc::clone(stream_paused);
    let reopen_flag = Arc::clone(reopen_needed);
    let mut processor = AudioCallbackProcessor::new(
        config.sample_rate,
        Arc::clone(volume),
        Arc::clone(rg_gain),
        Arc::clone(linear_volume),
        Arc::clone(bit_perfect),
        Arc::clone(direct_volume_lock),
        Arc::clone(visual_tap),
        Arc::clone(dsp_params),
        Arc::clone(played_frames),
        Arc::clone(seek_generation),
        Arc::clone(seek_acked_generation),
    );
    let error_events = events.clone();

    let stream = device.build_output_stream(
        *config,
        move |data: &mut [T], _| {
            processor.check_seek_flush(&mut consumer);
            if stream_paused.load(Ordering::Acquire) {
                data.fill(T::from_float(0.0));
                return;
            }
            processor.process_interleaved_frames(&mut consumer, data, channels);
        },
        move |error| {
            if matches!(
                error.kind(),
                cpal::ErrorKind::DeviceChanged | cpal::ErrorKind::DeviceNotAvailable
            ) {
                reopen_flag.store(true, Ordering::Release);
            } else {
                let _ =
                    error_events.send(AudioEvent::Error(format!("Audio output error: {error}")));
            }
        },
        Some(Duration::from_millis(800)),
    )?;
    Ok(stream)
}

/// Folds multi-channel audio (`3.0` / `4.0` / `5.0` / `5.1` / `6.1` / `7.1` in standard SMPTE/FLAC order)
/// down to stereo `(L, R)` using ITU-R BS.775-3 coefficients or Binaural headphone interaural shading.
pub fn downmix_multichannel_frame(
    frame: &[f32],
    mode: SurroundDownmixMode,
    include_lfe: bool,
) -> (f32, f32) {
    const SQRT_HALF: f32 = std::f32::consts::FRAC_1_SQRT_2; // -3.01 dB
    let ch = frame.len();
    if ch == 0 {
        return (0.0, 0.0);
    }
    if ch == 1 {
        return (frame[0], frame[0]);
    }
    if ch == 2 || mode == SurroundDownmixMode::DirectPassThrough {
        return (frame[0], frame[1]);
    }

    let fl = frame[0];
    let fr = frame[1];
    let (fc, lfe, sl, sr, bl, br) = match ch {
        3 => (frame[2], 0.0, 0.0, 0.0, 0.0, 0.0), // L, R, C
        4 => (0.0, 0.0, frame[2], frame[3], 0.0, 0.0), // Quad: L, R, Ls, Rs
        5 => (frame[2], 0.0, frame[3], frame[4], 0.0, 0.0), // 5.0: L, R, C, Ls, Rs
        6 => (frame[2], frame[3], frame[4], frame[5], 0.0, 0.0), // 5.1: L, R, C, LFE, Ls, Rs
        7 => (frame[2], frame[3], frame[5], frame[6], frame[4], frame[4]), // 6.1
        _ => (frame[2], frame[3], frame[6], frame[7], frame[4], frame[5]), // 7.1: FL, FR, FC, LFE, BL, BR, SL, SR
    };

    let lfe_term = if include_lfe { lfe * 0.5 } else { 0.0 };
    let (raw_l, raw_r, norm) = match mode {
        SurroundDownmixMode::ItuStereo => {
            let l = fl + fc * SQRT_HALF + sl * SQRT_HALF + bl * 0.5 + lfe_term;
            let r = fr + fc * SQRT_HALF + sr * SQRT_HALF + br * 0.5 + lfe_term;
            let max_sum = 1.0
                + if ch >= 3 && ch != 4 { SQRT_HALF } else { 0.0 }
                + if ch >= 4 { SQRT_HALF } else { 0.0 }
                + if ch >= 7 { 0.5 } else { 0.0 }
                + if include_lfe && ch >= 6 { 0.5 } else { 0.0 };
            (l, r, 1.0 / max_sum.max(1.0))
        }
        SurroundDownmixMode::BinauralHeadphone => {
            // Subtle head-shadow interaural cross-bleed for surround & rear channels
            let l = fl
                + fc * SQRT_HALF
                + sl * 0.72
                + sr * 0.22
                + bl * 0.58
                + br * 0.18
                + lfe_term;
            let r = fr
                + fc * SQRT_HALF
                + sr * 0.72
                + sl * 0.22
                + br * 0.58
                + bl * 0.18
                + lfe_term;
            let max_sum = 1.0
                + if ch >= 3 && ch != 4 { SQRT_HALF } else { 0.0 }
                + if ch >= 4 { 0.94 } else { 0.0 }
                + if ch >= 7 { 0.76 } else { 0.0 }
                + if include_lfe && ch >= 6 { 0.5 } else { 0.0 };
            (l, r, 1.0 / max_sum.max(1.0))
        }
        SurroundDownmixMode::DirectPassThrough => (fl, fr, 1.0),
    };
    ((raw_l * norm).clamp(-1.0, 1.0), (raw_r * norm).clamp(-1.0, 1.0))
}

/// Streams interleaved `f32` PCM chunks for a file (or CUE time range) directly to a callback
/// without buffering the entire track in RAM. Respects `cue_already_applied` for DST SACD ISOs.
pub fn stream_decode_pcm_f32<F>(
    path: &Path,
    cue_start: f64,
    cue_end: Option<f64>,
    mut on_chunk: F,
) -> Result<(u32, usize)>
where
    F: FnMut(u32, usize, &[f32]) -> Result<()>,
{
    let mut dec = DecoderState::open_with_cue(path, cue_start)?;
    let sr = dec.source_sample_rate;
    let ch = dec.source_channels.max(1);
    if !dec.cue_already_applied && cue_start > 0.01 {
        let _ = dec.seek(cue_start);
    }

    let mut decode_buf = None;
    let mut scratch = Vec::with_capacity(8192);
    let mut remapped = Vec::with_capacity(8192);
    let mut errs = 0usize;
    let mut decoded_frames = 0u64;
    let max_frames = cue_end.map(|e| ((e - cue_start).max(0.0) * sr as f64).round() as u64);

    loop {
        if let Some(mf) = max_frames
            && decoded_frames >= mf
        {
            break;
        }
        match dec.decode_chunk(&mut decode_buf, &mut scratch, &mut errs)? {
            DecodeChunk::Frames { channels, .. } => {
                let c = channels.max(1);
                let mut frames_in = (scratch.len() / c) as u64;
                if let Some(mf) = max_frames
                    && decoded_frames + frames_in > mf
                {
                    frames_in = mf.saturating_sub(decoded_frames);
                }
                let sample_count = (frames_in as usize) * c;
                if sample_count > 0 {
                    if c == ch {
                        on_chunk(sr, ch, &scratch[..sample_count])?;
                    } else {
                        remapped.clear();
                        remapped.reserve((frames_in as usize) * ch);
                        for frame in scratch[..sample_count].chunks_exact(c) {
                            for idx in 0..ch {
                                remapped.push(frame.get(idx).copied().unwrap_or(0.0));
                            }
                        }
                        on_chunk(sr, ch, &remapped)?;
                    }
                }
                decoded_frames += frames_in;
            }
            DecodeChunk::Reset => continue,
            DecodeChunk::Eof => break,
        }
    }
    Ok((sr, ch))
}

/// Decodes a file (or CUE time range) to interleaved `f32` PCM for TxPlayer's pure-Rust Converter & CUE Splitter.
#[allow(dead_code)]
pub fn decode_range_pcm_f32(
    path: &Path,
    cue_start: f64,
    cue_end: Option<f64>,
) -> Result<(Vec<f32>, u32, usize)> {
    let mut out = Vec::new();
    let (sr, ch) = stream_decode_pcm_f32(path, cue_start, cue_end, |_, _, chunk| {
        out.extend_from_slice(chunk);
        Ok(())
    })?;
    Ok((out, sr, ch))
}

struct StreamResampler {
    channels: usize,
    resampler: Option<SincFixedIn<f32>>,
    pending: Vec<Vec<f32>>,
    ready: VecDeque<Vec<f32>>,
    chunk_size: usize,
    downmix_mode: SurroundDownmixMode,
    downmix_lfe: bool,
}

impl StreamResampler {
    fn new(
        source_rate: u32,
        output_rate: u32,
        channels: usize,
        speed: f32,
        quality: ResamplerQuality,
        downmix_mode: SurroundDownmixMode,
        downmix_lfe: bool,
    ) -> Result<Self> {
        let channels = channels.max(1);
        let chunk_size = 1024;
        let speed = speed.clamp(0.5, 2.0) as f64;
        let ratio = output_rate as f64 / (source_rate.max(1) as f64 * speed);
        let resampler = if (ratio - 1.0).abs() > 1e-4 {
            let parameters = match quality {
                ResamplerQuality::LinearPhaseStudio => SincInterpolationParameters {
                    sinc_len: 256,
                    f_cutoff: 0.95,
                    interpolation: SincInterpolationType::Linear,
                    oversampling_factor: 256,
                    window: WindowFunction::BlackmanHarris2,
                },
                ResamplerQuality::SharpPrecision => SincInterpolationParameters {
                    sinc_len: 256,
                    f_cutoff: 0.97,
                    interpolation: SincInterpolationType::Cubic,
                    oversampling_factor: 256,
                    window: WindowFunction::Hann2,
                },
                ResamplerQuality::GentleAnalog => SincInterpolationParameters {
                    sinc_len: 128,
                    f_cutoff: 0.91,
                    interpolation: SincInterpolationType::Linear,
                    oversampling_factor: 128,
                    window: WindowFunction::Blackman,
                },
            };
            Some(SincFixedIn::new(
                ratio,
                2.5,
                parameters,
                chunk_size,
                channels,
            )?)
        } else {
            None
        };
        Ok(Self {
            channels,
            resampler,
            pending: vec![Vec::with_capacity(chunk_size * 2); channels],
            ready: VecDeque::new(),
            chunk_size,
            downmix_mode,
            downmix_lfe,
        })
    }

    fn set_downmix(&mut self, mode: SurroundDownmixMode, lfe: bool) {
        self.downmix_mode = mode;
        self.downmix_lfe = lfe;
    }

    fn push_interleaved(&mut self, samples: &[f32], packet_channels: usize) {
        if packet_channels == 0 || samples.is_empty() {
            return;
        }
        // Fast 1:1 passthrough path: zero planar deinterleave/reinterleave overhead!
        if self.resampler.is_none() && packet_channels == self.channels {
            let valid_len = (samples.len() / packet_channels) * packet_channels;
            if valid_len > 0 {
                self.ready.push_back(samples[..valid_len].to_vec());
            }
            return;
        }
        for frame in samples
            .chunks(packet_channels)
            .filter(|frame| frame.len() == packet_channels)
        {
            if packet_channels > 2 && self.channels == 2 {
                // If output device only supports 2 channels while DirectPassThrough is selected,
                // fold down via ITU-R stereo instead of silently dropping Center/LFE/Surrounds.
                let eff_mode = if self.downmix_mode == SurroundDownmixMode::DirectPassThrough {
                    SurroundDownmixMode::ItuStereo
                } else {
                    self.downmix_mode
                };
                let (l, r) = downmix_multichannel_frame(frame, eff_mode, self.downmix_lfe);
                self.pending[0].push(l);
                self.pending[1].push(r);
                continue;
            }
            for target in 0..self.channels {
                let value = if packet_channels == 1 {
                    frame[0]
                } else if self.channels == 1 {
                    frame.iter().sum::<f32>() / packet_channels as f32
                } else {
                    frame.get(target).copied().unwrap_or(0.0)
                };
                self.pending[target].push(value);
            }
        }
        self.process_blocks(false);
    }

    fn next_block(&mut self) -> Option<Vec<f32>> {
        self.ready.pop_front()
    }

    fn process_blocks(&mut self, finish: bool) {
        if self.resampler.is_none() {
            if !self.pending[0].is_empty() {
                self.ready.push_back(interleave(&self.pending));
                for channel in &mut self.pending {
                    channel.clear();
                }
            }
            return;
        }
        loop {
            let available = self.pending[0].len();
            if available < self.chunk_size && !(finish && available > 0) {
                break;
            }
            let input: Vec<Vec<f32>> = self
                .pending
                .iter()
                .map(|channel| channel.iter().copied().take(self.chunk_size).collect())
                .collect();
            let resampler = self.resampler.as_mut().expect("resampler exists");
            let result = if available < self.chunk_size {
                resampler.process_partial(Some(&input), None)
            } else {
                resampler.process(&input, None)
            };
            match result {
                Ok(output) => {
                    let consumed = available.min(self.chunk_size);
                    for channel in &mut self.pending {
                        channel.drain(..consumed);
                    }
                    self.ready.push_back(interleave(&output));
                }
                Err(_) => {
                    for channel in &mut self.pending {
                        channel.clear();
                    }
                    break;
                }
            }
            if available < self.chunk_size {
                break;
            }
        }
        if finish
            && self.pending[0].is_empty()
            && let Some(resampler) = self.resampler.as_mut()
            && let Ok(output) = resampler.process_partial::<Vec<f32>>(None, None)
        {
            self.ready.push_back(interleave(&output));
        }
    }

    fn finish(&mut self) {
        self.process_blocks(true);
    }

    fn reset(&mut self) {
        for channel in &mut self.pending {
            channel.clear();
        }
        self.ready.clear();
        if let Some(resampler) = self.resampler.as_mut() {
            resampler.reset();
        }
    }
}

fn interleave(planar: &[Vec<f32>]) -> Vec<f32> {
    let frames = planar.first().map_or(0, Vec::len);
    let mut output = Vec::with_capacity(frames * planar.len());
    for frame in 0..frames {
        for channel in planar {
            output.push(channel.get(frame).copied().unwrap_or(0.0));
        }
    }
    output
}

struct BitrateMonitor {
    time_base: Option<TimeBase>,
    accumulated_bytes: usize,
    accumulated_frames: u64,
    min_kbps: Option<u32>,
    max_kbps: Option<u32>,
    variable: bool,
    last_kbps: Option<u32>,
    last_variable: bool,
}

impl BitrateMonitor {
    fn new(time_base: Option<TimeBase>, variable: bool) -> Self {
        Self {
            time_base,
            accumulated_bytes: 0,
            accumulated_frames: 0,
            min_kbps: None,
            max_kbps: None,
            variable,
            last_kbps: None,
            last_variable: false,
        }
    }

    fn push(&mut self, bytes: usize, frames: u64, events: &Sender<AudioEvent>) {
        self.accumulated_bytes += bytes;
        self.accumulated_frames += frames;
        let Some(time_base) = self.time_base else {
            return;
        };
        if self.accumulated_frames == 0 {
            return;
        }
        let time = time_base.calc_time(self.accumulated_frames);
        let seconds = time.seconds as f64 + time.frac;
        if seconds < STATS_WINDOW_SECONDS {
            return;
        }
        let kbps = ((self.accumulated_bytes as f64 * 8.0 / seconds) / 1000.0)
            .round()
            .max(1.0) as u32;
        self.accumulated_bytes = 0;
        self.accumulated_frames = 0;
        self.min_kbps = Some(self.min_kbps.map_or(kbps, |old| old.min(kbps)));
        self.max_kbps = Some(self.max_kbps.map_or(kbps, |old| old.max(kbps)));
        if let (Some(min), Some(max)) = (self.min_kbps, self.max_kbps) {
            self.variable |= max > min.saturating_add((min / 20).max(8));
        }
        if self.last_kbps != Some(kbps) || self.last_variable != self.variable {
            self.last_kbps = Some(kbps);
            self.last_variable = self.variable;
            let _ = events.send(AudioEvent::Bitrate {
                kbps,
                variable: self.variable,
            });
        }
    }

    fn reset(&mut self) {
        self.accumulated_bytes = 0;
        self.accumulated_frames = 0;
        self.last_kbps = None;
    }
}

fn is_variable_lossless(codec: symphonia::core::codecs::CodecType) -> bool {
    codec == symphonia::core::codecs::CODEC_TYPE_FLAC
        || codec == symphonia::core::codecs::CODEC_TYPE_ALAC
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volume_curve_bounds_and_monotonicity() {
        assert_eq!(volume_to_gain(0.0, false), 0.0);
        assert!((volume_to_gain(1.0, false) - 1.0).abs() < 1e-6);
        assert!(volume_to_gain(0.5, false) < 0.5);
        assert!((volume_to_gain(0.5, true) - 0.5).abs() < 1e-6);
    }

    #[test]
    fn stereo_visual_tap_roundtrip() {
        let tap = VisualTap::new();
        tap.set_active(true);
        let mut cursor = 0;
        for i in 0..64 {
            tap.push_callback_frame(&mut cursor, i as f32 / 64.0, -(i as f32 / 64.0));
        }
        tap.commit(cursor, 0.5, 0.4, 0.9, 0.8, -0.95);
        let mut out_l = [0.0_f32; 64];
        let mut out_r = [0.0_f32; 64];
        tap.read_latest_stereo(&mut out_l, &mut out_r);
        assert!((out_l[63] - 63.0 / 64.0).abs() < 1e-6);
        assert!((out_r[63] + 63.0 / 64.0).abs() < 1e-6);
        assert_eq!(tap.levels(), (0.5, 0.4, 0.9, 0.8, -0.95));
    }

    #[test]
    fn oversampling_picks_synchronous_power_of_2_and_max_dac_rates() {
        let dac_192k = &[(44_100, 192_000)];
        assert_eq!(
            choose_target_sample_rate(44_100, dac_192k, OversamplingMode::Native),
            Some(44_100)
        );
        assert_eq!(
            choose_target_sample_rate(44_100, dac_192k, OversamplingMode::PowerOf2),
            Some(176_400)
        );
        assert_eq!(
            choose_target_sample_rate(48_000, dac_192k, OversamplingMode::PowerOf2),
            Some(192_000)
        );
        assert_eq!(
            choose_target_sample_rate(44_100, dac_192k, OversamplingMode::MaxDeviceRate),
            Some(192_000)
        );
        let dac_96k = &[(44_100, 96_000)];
        assert_eq!(
            choose_target_sample_rate(44_100, dac_96k, OversamplingMode::PowerOf2),
            Some(88_200)
        );
    }

    #[test]
    fn ram_budget_respects_free_system_ram_and_next_preload_cap() {
        const MB: usize = 1024 * 1024;
        // Tight system (700 MB free, 512 MB OS headroom -> 188 MB usable -> 47 MB active, 31 MB next)
        let tight_active = effective_ram_budget_bytes(1024 * MB, Some(700 * MB as u64), false);
        let tight_next = effective_ram_budget_bytes(1024 * MB, Some(700 * MB as u64), true);
        assert_eq!(tight_active, 47 * MB);
        assert_eq!(tight_next, (188 * MB) / 6);

        // Critically low free RAM (<= 512 MB) -> 0 bytes (forces safe direct disk streaming!)
        assert_eq!(
            effective_ram_budget_bytes(512 * MB, Some(400 * MB as u64), false),
            0
        );

        // Plentiful RAM (16 GB free) -> respects user's 512 MB ceiling
        assert_eq!(
            effective_ram_budget_bytes(512 * MB, Some(16 * 1024 * MB as u64), false),
            512 * MB
        );
    }

    #[test]
    fn surround_5_1_and_7_1_downmix_preserves_center_and_bounds_peaks() {
        // 5.1 frame: pure Center vocal only [FL=0, FR=0, FC=1.0, LFE=0, Ls=0, Rs=0]
        let center_only = [0.0, 0.0, 1.0, 0.0, 0.0, 0.0];
        let (l, r) = downmix_multichannel_frame(&center_only, SurroundDownmixMode::ItuStereo, true);
        assert!((l - r).abs() < 1e-6);
        assert!(l > 0.2, "center vocal must fold cleanly into both L and R");

        // Full-scale all-channel 7.1 burst must never clip beyond [-1.0, 1.0]
        let hot_7_1 = [1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0];
        let (l7, r7) = downmix_multichannel_frame(&hot_7_1, SurroundDownmixMode::ItuStereo, true);
        assert!(l7 <= 1.0 && r7 <= 1.0 && l7 > 0.9);

        // Binaural surround-left should produce stronger left than right plus gentle cross-bleed
        let ls_only = [0.0, 0.0, 0.0, 0.0, 1.0, 0.0];
        let (bl, br) =
            downmix_multichannel_frame(&ls_only, SurroundDownmixMode::BinauralHeadphone, false);
        assert!(bl > br && br > 0.05);
    }

    #[test]
    fn audio_callback_processor_processes_stereo_and_flushes_on_seek() {
        let (mut prod, mut cons) = HeapRb::<f32>::new(64).split();
        for _ in 0..8 {
            let _ = prod.try_push(0.5);
            let _ = prod.try_push(-0.25);
        }

        let volume = Arc::new(AtomicU32::new(1.0_f32.to_bits()));
        let rg_gain = Arc::new(AtomicU32::new(1.0_f32.to_bits()));
        let linear_volume = Arc::new(AtomicBool::new(true));
        let bit_perfect = Arc::new(AtomicBool::new(true));
        let direct_volume_lock = Arc::new(AtomicBool::new(true));
        let visual_tap = Arc::new(VisualTap::new());
        visual_tap.set_active(true);
        let dsp_params = Arc::new(SharedDspParams::new(&DspConfig::default()));
        let played_frames = Arc::new(AtomicU64::new(0));
        let seek_generation = Arc::new(AtomicU64::new(0));
        let seek_acked_generation = Arc::new(AtomicU64::new(0));

        let mut proc = AudioCallbackProcessor::new(
            48_000,
            volume,
            rg_gain,
            linear_volume,
            bit_perfect,
            direct_volume_lock,
            Arc::clone(&visual_tap),
            dsp_params,
            Arc::clone(&played_frames),
            Arc::clone(&seek_generation),
            Arc::clone(&seek_acked_generation),
        );

        let mut out = [(0.0_f32, 0.0_f32); 4];
        proc.process_stereo_frames(&mut cons, 4, |fi, l, r| {
            out[fi] = (l, r);
        });
        assert_eq!(played_frames.load(Ordering::Relaxed), 4);
        assert_eq!(out[0], (0.5, -0.25));
        assert_eq!(out[3], (0.5, -0.25));
        let (rms_l, rms_r, peak_l, peak_r, _) = visual_tap.levels();
        assert!((rms_l - 0.5).abs() < 1e-5 && (rms_r - 0.25).abs() < 1e-5);
        assert!((peak_l - 0.5).abs() < 1e-5 && (peak_r - 0.25).abs() < 1e-5);

        // Trigger a seek flush: remaining queued samples must be discarded and generation acked
        assert!(cons.occupied_len() > 0);
        seek_generation.store(7, Ordering::Release);
        proc.check_seek_flush(&mut cons);
        assert_eq!(cons.occupied_len(), 0);
        assert_eq!(seek_acked_generation.load(Ordering::Acquire), 7);
    }
}
