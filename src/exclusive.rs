//! Hardware-level Exclusive DAC Mode & Automatic Hardware Sample-Rate Switching.
//!
//! - **macOS:** Direct `CoreAudio.framework` FFI implementing `kAudioDevicePropertyHogMode`
//!   (exclusive PID lock bypassing system mixing) and `kAudioDevicePropertyNominalSampleRate`
//!   (switches the physical USB/Thunderbolt/built-in DAC hardware clock to match the track).
//!   An RAII guard guarantees Hog Mode is always released and the original clock restored on drop.
//! - **Windows:** True event-driven **WASAPI Exclusive Mode** (`AUDCLNT_SHAREMODE_EXCLUSIVE`)
//!   bypassing the Windows OS mixer completely and negotiating exact hardware DAC sample rate
//!   & bit-depth (`32-bit PCM`, `32-bit Float`, `24-bit PCM`, `16-bit PCM`) via `IAudioClient`
//!   and `WAVEFORMATEXTENSIBLE`.
//! - **Linux:** Automatic PipeWire hardware clock-rate switching (`pw-metadata clock.force-rate`)
//!   with RAII auto-restore on drop.

/// Live status returned when acquiring hardware exclusive/clock access for an output stream.
#[derive(Debug, Clone, Default)]
pub struct ExclusiveStatus {
    pub hog_acquired: bool,
    pub hw_rate_switched: bool,
    #[allow(dead_code)]
    pub active_hw_rate: Option<u32>,
}

/// RAII guard holding an exclusive DAC lock and/or switched hardware sample rate.
/// Dropping the guard immediately releases exclusive ownership cleanly.
pub struct ExclusiveDeviceGuard {
    pub status: ExclusiveStatus,
    #[cfg(target_os = "macos")]
    device_id: Option<u32>,
    #[cfg(target_os = "macos")]
    prev_rate: Option<f64>,
    #[cfg(target_os = "linux")]
    pipewire_rate_forced: bool,
}

impl ExclusiveDeviceGuard {
    pub fn acquire(
        device_name: &str,
        target_rate: u32,
        want_exclusive: bool,
        want_hw_rate_switch: bool,
    ) -> Self {
        #[cfg(target_os = "macos")]
        {
            macos::acquire_coreaudio(device_name, target_rate, want_exclusive, want_hw_rate_switch)
        }
        #[cfg(target_os = "linux")]
        {
            linux::acquire_pipewire_clock(device_name, target_rate, want_exclusive, want_hw_rate_switch)
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            let _ = (device_name, target_rate, want_exclusive, want_hw_rate_switch);
            Self {
                status: ExclusiveStatus::default(),
            }
        }
    }
}

impl Drop for ExclusiveDeviceGuard {
    fn drop(&mut self) {
        #[cfg(target_os = "macos")]
        if let Some(dev_id) = self.device_id {
            if self.status.hog_acquired {
                macos::set_hog_mode(dev_id, -1);
            }
            if let Some(orig) = self.prev_rate {
                let _ = macos::set_nominal_sample_rate(dev_id, orig);
            }
        }
        #[cfg(target_os = "linux")]
        if self.pipewire_rate_forced {
            linux::restore_pipewire_clock();
        }
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::process::{Command, Stdio};

    use super::{ExclusiveDeviceGuard, ExclusiveStatus};

    pub fn acquire_pipewire_clock(
        _device_name: &str,
        target_rate: u32,
        want_exclusive: bool,
        want_hw_rate_switch: bool,
    ) -> ExclusiveDeviceGuard {
        let mut guard = ExclusiveDeviceGuard {
            status: ExclusiveStatus::default(),
            pipewire_rate_forced: false,
        };
        if !want_exclusive && !want_hw_rate_switch {
            return guard;
        }
        // PipeWire supports dynamic hardware clock-rate switching via `pw-metadata`.
        let ok = Command::new("pw-metadata")
            .args([
                "-n",
                "settings",
                "0",
                "clock.force-rate",
                &target_rate.to_string(),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if ok {
            guard.pipewire_rate_forced = true;
            guard.status.hw_rate_switched = true;
            guard.status.hog_acquired = want_exclusive;
            guard.status.active_hw_rate = Some(target_rate);
        }
        guard
    }

    pub fn restore_pipewire_clock() {
        let _ = Command::new("pw-metadata")
            .args(["-n", "settings", "0", "clock.force-rate", "0"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// True Windows WASAPI Exclusive Mode (`AUDCLNT_SHAREMODE_EXCLUSIVE`) event-driven stream.
#[cfg(target_os = "windows")]
pub mod wasapi {
    use std::ptr;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
    use std::thread::{self, JoinHandle};
    use std::time::Duration;

    use anyhow::{Result, anyhow};
    use crossbeam_channel::Sender;
    use ringbuf::traits::{Consumer, Observer, Split};
    use ringbuf::{HeapCons, HeapProd, HeapRb};
    use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
    use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
    use windows::Win32::Media::Audio::{
        AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED, AUDCLNT_SHAREMODE_EXCLUSIVE,
        AUDCLNT_STREAMFLAGS_EVENTCALLBACK, DEVICE_STATE_ACTIVE, IAudioClient, IAudioRenderClient,
        IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator, WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
        WAVEFORMATEXTENSIBLE_0, eConsole, eRender,
    };
    use windows::Win32::Media::KernelStreaming::{
        KSDATAFORMAT_SUBTYPE_PCM, SPEAKER_FRONT_LEFT, SPEAKER_FRONT_RIGHT, WAVE_FORMAT_EXTENSIBLE,
    };
    use windows::Win32::Media::Multimedia::KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;
    use windows::Win32::System::Com::StructuredStorage::PropVariantToStringAlloc;
    use windows::Win32::System::Com::{
        CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
        CoUninitialize, STGM_READ,
    };
    use windows::Win32::System::Threading::{
        CreateEventW, SetEvent, WaitForSingleObject,
    };

    use crate::audio::{AudioEvent, VisualTap, volume_to_gain};
    use crate::dsp::{RealtimeDsp, SharedDspParams};

    const CMD_NONE: u8 = 0;
    const CMD_PLAY: u8 = 1;
    const CMD_PAUSE: u8 = 2;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum WasapiSampleFormat {
        I32,
        F32,
        I24Packed,
        I16,
    }

    impl WasapiSampleFormat {
        fn label(self) -> &'static str {
            match self {
                Self::I32 => "WASAPI Exclusive 32-bit int",
                Self::F32 => "WASAPI Exclusive 32-bit float",
                Self::I24Packed => "WASAPI Exclusive 24-bit int",
                Self::I16 => "WASAPI Exclusive 16-bit int",
            }
        }
    }

    pub struct WasapiExclusiveStream {
        playing: Arc<AtomicBool>,
        pending_cmd: Arc<AtomicU8>,
        stop_flag: Arc<AtomicBool>,
        wake_event_raw: usize,
        join: Option<JoinHandle<()>>,
    }

    impl WasapiExclusiveStream {
        pub fn play(&self) -> Result<()> {
            self.playing.store(true, Ordering::Release);
            self.pending_cmd.store(CMD_PLAY, Ordering::Release);
            unsafe {
                let _ = SetEvent(HANDLE(self.wake_event_raw as *mut _));
            }
            Ok(())
        }

        pub fn pause(&self) -> Result<()> {
            self.playing.store(false, Ordering::Release);
            self.pending_cmd.store(CMD_PAUSE, Ordering::Release);
            unsafe {
                let _ = SetEvent(HANDLE(self.wake_event_raw as *mut _));
            }
            Ok(())
        }
    }

    impl Drop for WasapiExclusiveStream {
        fn drop(&mut self) {
            self.playing.store(false, Ordering::Release);
            self.stop_flag.store(true, Ordering::Release);
            unsafe {
                let _ = SetEvent(HANDLE(self.wake_event_raw as *mut _));
            }
            if let Some(j) = self.join.take() {
                let _ = j.join();
            }
            if self.wake_event_raw != 0 {
                unsafe {
                    let _ = CloseHandle(HANDLE(self.wake_event_raw as *mut _));
                }
                self.wake_event_raw = 0;
            }
        }
    }

    fn build_wfex(rate: u32, channels: u16, fmt: WasapiSampleFormat) -> WAVEFORMATEXTENSIBLE {
        let (bits_per_sample, valid_bits, subformat) = match fmt {
            WasapiSampleFormat::I32 => (32u16, 32u16, KSDATAFORMAT_SUBTYPE_PCM),
            WasapiSampleFormat::F32 => (32u16, 32u16, KSDATAFORMAT_SUBTYPE_IEEE_FLOAT),
            WasapiSampleFormat::I24Packed => (24u16, 24u16, KSDATAFORMAT_SUBTYPE_PCM),
            WasapiSampleFormat::I16 => (16u16, 16u16, KSDATAFORMAT_SUBTYPE_PCM),
        };
        let block_align = channels * (bits_per_sample / 8);
        let avg_bytes = rate * block_align as u32;
        WAVEFORMATEXTENSIBLE {
            Format: WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_EXTENSIBLE as u16,
                nChannels: channels,
                nSamplesPerSec: rate,
                nAvgBytesPerSec: avg_bytes,
                nBlockAlign: block_align,
                wBitsPerSample: bits_per_sample,
                cbSize: 22,
            },
            Samples: WAVEFORMATEXTENSIBLE_0 {
                wValidBitsPerSample: valid_bits,
            },
            dwChannelMask: SPEAKER_FRONT_LEFT | SPEAKER_FRONT_RIGHT,
            SubFormat: subformat,
        }
    }

    unsafe fn find_mmdevice(device_name: &str) -> Result<IMMDevice> {
        let enumerator: IMMDeviceEnumerator =
            unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)? };
        if let Ok(collection) = unsafe { enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) }
            && let Ok(count) = unsafe { collection.GetCount() }
        {
            for idx in 0..count {
                let Ok(dev) = (unsafe { collection.Item(idx) }) else {
                    continue;
                };
                if let Ok(store) = unsafe { dev.OpenPropertyStore(STGM_READ) }
                    && let Ok(prop) = unsafe { store.GetValue(&PKEY_Device_FriendlyName) }
                    && let Ok(pwstr) = unsafe { PropVariantToStringAlloc(&prop) }
                {
                    let name = unsafe { pwstr.to_string().unwrap_or_default() };
                    unsafe { CoTaskMemFree(Some(pwstr.0 as *const _)) };
                    if name == device_name {
                        return Ok(dev);
                    }
                }
            }
        }
        unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole).map_err(Into::into) }
    }

    /// Attempts to open a true Windows WASAPI Exclusive (`AUDCLNT_SHAREMODE_EXCLUSIVE`) stream
    /// at the exact target hardware sample rate. Returns `Err` if the device rejects exclusive mode
    /// so `audio.rs` can seamlessly fall back to standard `cpal` shared output.
    #[allow(clippy::too_many_arguments)]
    pub fn open_wasapi_exclusive_stream(
        device_name: String,
        target_rate: u32,
        volume: &Arc<AtomicU32>,
        rg_gain: &Arc<AtomicU32>,
        linear_volume: &Arc<AtomicBool>,
        bit_perfect: &Arc<AtomicBool>,
        direct_volume_lock: &Arc<AtomicBool>,
        visual_tap: &Arc<VisualTap>,
        dsp_params: &Arc<SharedDspParams>,
        played_frames: &Arc<AtomicU64>,
        seek_generation: &Arc<AtomicU64>,
        reopen_needed: &Arc<AtomicBool>,
        events: &Sender<AudioEvent>,
    ) -> Result<(WasapiExclusiveStream, HeapProd<f32>, u32, usize, String)> {
        let channels: usize = 2;
        let rb_samples = (target_rate as usize) * channels * 3;
        let (producer, mut consumer): (HeapProd<f32>, HeapCons<f32>) =
            HeapRb::<f32>::new(rb_samples).split();

        let playing = Arc::new(AtomicBool::new(false));
        let pending_cmd = Arc::new(AtomicU8::new(CMD_NONE));
        let stop_flag = Arc::new(AtomicBool::new(false));

        let wake_event = unsafe { CreateEventW(None, false, false, None)? };
        let wake_raw = wake_event.0 as usize;

        let (init_tx, init_rx) = crossbeam_channel::bounded::<Result<String>>(1);

        let t_playing = Arc::clone(&playing);
        let t_cmd = Arc::clone(&pending_cmd);
        let t_stop = Arc::clone(&stop_flag);
        let volume = Arc::clone(volume);
        let rg_gain = Arc::clone(rg_gain);
        let linear_volume = Arc::clone(linear_volume);
        let bit_perfect = Arc::clone(bit_perfect);
        let direct_volume_lock = Arc::clone(direct_volume_lock);
        let visual_tap = Arc::clone(visual_tap);
        let dsp_params = Arc::clone(dsp_params);
        let played_frames = Arc::clone(played_frames);
        let seek_generation = Arc::clone(seek_generation);
        let reopen_needed = Arc::clone(reopen_needed);
        let _events = events.clone();

        let join = thread::Builder::new()
            .name("txplayer-wasapi-excl".into())
            .spawn(move || {
                unsafe {
                    let hr_com = CoInitializeEx(None, COINIT_MULTITHREADED);
                    let com_inited = hr_com.is_ok();

                    let setup_res: Result<(IAudioClient, IAudioRenderClient, u32, WasapiSampleFormat)> = (|| {
                        let dev = find_mmdevice(&device_name)?;
                        let client: IAudioClient = dev.Activate(CLSCTX_ALL, None)?;
                        let mut def_period: i64 = 0;
                        let mut min_period: i64 = 0;
                        client.GetDevicePeriod(Some(&mut def_period), Some(&mut min_period))?;
                        let period = if def_period > 0 { def_period } else { 100_000 };

                        let candidates = [
                            WasapiSampleFormat::I32,
                            WasapiSampleFormat::F32,
                            WasapiSampleFormat::I24Packed,
                            WasapiSampleFormat::I16,
                        ];
                        let mut chosen = None;
                        for fmt in candidates {
                            let wfex = build_wfex(target_rate, channels as u16, fmt);
                            let hr = client.IsFormatSupported(
                                AUDCLNT_SHAREMODE_EXCLUSIVE,
                                &wfex.Format as *const WAVEFORMATEX,
                                None,
                            );
                            if hr.is_ok() {
                                chosen = Some((fmt, wfex));
                                break;
                            }
                        }
                        let (fmt, wfex) = chosen.ok_or_else(|| {
                            anyhow!("Device does not support WASAPI Exclusive at {target_rate} Hz")
                        })?;

                        let init_hr = client.Initialize(
                            AUDCLNT_SHAREMODE_EXCLUSIVE,
                            AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                            period,
                            period,
                            &wfex.Format as *const WAVEFORMATEX,
                            None,
                        );
                        if let Err(ref e) = init_hr
                            && e.code() == AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED
                        {
                            // Retry with exact hardware-aligned buffer duration per MSDN WASAPI Exclusive spec
                            let aligned_frames = client.GetBufferSize()?;
                            let aligned_hns = ((10_000_000.0 * aligned_frames as f64)
                                / target_rate as f64
                                + 0.5) as i64;
                            let client2: IAudioClient = dev.Activate(CLSCTX_ALL, None)?;
                            client2.Initialize(
                                AUDCLNT_SHAREMODE_EXCLUSIVE,
                                AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                                aligned_hns,
                                aligned_hns,
                                &wfex.Format as *const WAVEFORMATEX,
                                None,
                            )?;
                            client2.SetEventHandle(HANDLE(wake_raw as *mut _))?;
                            let buf_frames = client2.GetBufferSize()?;
                            let render: IAudioRenderClient = client2.GetService()?;
                            return Ok((client2, render, buf_frames, fmt));
                        }
                        init_hr?;
                        client.SetEventHandle(HANDLE(wake_raw as *mut _))?;
                        let buf_frames = client.GetBufferSize()?;
                        let render: IAudioRenderClient = client.GetService()?;
                        Ok((client, render, buf_frames, fmt))
                    })();

                    let (client, render, buf_frames, fmt) = match setup_res {
                        Ok(tuple) => {
                            let _ = init_tx.send(Ok(tuple.3.label().to_string()));
                            tuple
                        }
                        Err(e) => {
                            let _ = init_tx.send(Err(e));
                            if com_inited {
                                CoUninitialize();
                            }
                            return;
                        }
                    };

                    // Pre-fill initial silence buffer before Start()
                    if let Ok(ptr_buf) = render.GetBuffer(buf_frames) {
                        let bytes = match fmt {
                            WasapiSampleFormat::I32 | WasapiSampleFormat::F32 => {
                                buf_frames as usize * channels * 4
                            }
                            WasapiSampleFormat::I24Packed => buf_frames as usize * channels * 3,
                            WasapiSampleFormat::I16 => buf_frames as usize * channels * 2,
                        };
                        ptr::write_bytes(ptr_buf, 0, bytes);
                        let _ = render.ReleaseBuffer(buf_frames, 0);
                    }

                    let mut dsp = RealtimeDsp::new(target_rate, &dsp_params);
                    let mut seen_gen = seek_generation.load(Ordering::Acquire);
                    let mut write_cursor = visual_tap.write_pos.load(Ordering::Relaxed);
                    let mut smoothed_gain = if direct_volume_lock.load(Ordering::Relaxed) {
                        1.0
                    } else {
                        volume_to_gain(
                            f32::from_bits(volume.load(Ordering::Relaxed)),
                            linear_volume.load(Ordering::Relaxed),
                        )
                    };
                    let gain_alpha =
                        (1.0 - (-1.0_f32 / (target_rate.max(8_000) as f32 * 0.0045)).exp())
                            .clamp(0.0005, 0.05);
                    let mut client_started = false;

                    while !t_stop.load(Ordering::Acquire) {
                        match t_cmd.swap(CMD_NONE, Ordering::AcqRel) {
                            CMD_PLAY if !client_started => {
                                if client.Start().is_ok() {
                                    client_started = true;
                                }
                            }
                            CMD_PAUSE if client_started => {
                                let _ = client.Stop();
                                client_started = false;
                            }
                            _ => {}
                        }

                        if !t_playing.load(Ordering::Acquire) {
                            let _ = WaitForSingleObject(HANDLE(wake_raw as *mut _), 25);
                            continue;
                        }

                        let wait = WaitForSingleObject(HANDLE(wake_raw as *mut _), 100);
                        if t_stop.load(Ordering::Acquire) {
                            break;
                        }
                        if wait != WAIT_OBJECT_0 {
                            continue;
                        }

                        let generation = seek_generation.load(Ordering::Acquire);
                        if generation != seen_gen {
                            consumer.clear();
                            dsp.reset_state();
                            seen_gen = generation;
                        }

                        let Ok(ptr_buf) = render.GetBuffer(buf_frames) else {
                            reopen_needed.store(true, Ordering::Release);
                            break;
                        };

                        dsp.sync(&dsp_params);
                        let bp = bit_perfect.load(Ordering::Relaxed);
                        let vol_lock = direct_volume_lock.load(Ordering::Relaxed);
                        let rg = if bp {
                            1.0
                        } else {
                            f32::from_bits(rg_gain.load(Ordering::Relaxed)).clamp(0.1, 4.0)
                        };
                        let target_gain = if vol_lock {
                            rg
                        } else {
                            volume_to_gain(
                                f32::from_bits(volume.load(Ordering::Relaxed)),
                                linear_volume.load(Ordering::Relaxed),
                            ) * rg
                        };

                        let mut sum_sq_l = 0.0_f32;
                        let mut sum_sq_r = 0.0_f32;
                        let mut sum_lr = 0.0_f32;
                        let mut peak_l = 0.0_f32;
                        let mut peak_r = 0.0_f32;
                        let mut frame_count = 0usize;

                        let frames = buf_frames as usize;
                        for fi in 0..frames {
                            smoothed_gain += (target_gain - smoothed_gain) * gain_alpha;
                            let effective_gain =
                                if vol_lock && bp && (smoothed_gain - 1.0).abs() < 1e-5 {
                                    1.0
                                } else {
                                    smoothed_gain
                                };

                            let (out_l, out_r) = if consumer.occupied_len() >= channels {
                                let raw_l = consumer.try_pop().unwrap_or(0.0);
                                let raw_r = consumer.try_pop().unwrap_or(0.0);
                                let (proc_l, proc_r) = if bp {
                                    (raw_l, raw_r)
                                } else {
                                    dsp.process_stereo(raw_l, raw_r)
                                };
                                let vis_scale = if target_gain <= 0.0001 { 0.12 } else { 1.0 };
                                let vl = proc_l * vis_scale;
                                let vr = proc_r * vis_scale;
                                visual_tap.push_callback_frame(&mut write_cursor, vl, vr);
                                sum_sq_l += vl * vl;
                                sum_sq_r += vr * vr;
                                sum_lr += vl * vr;
                                peak_l = peak_l.max(vl.abs());
                                peak_r = peak_r.max(vr.abs());
                                frame_count += 1;
                                (proc_l * effective_gain, proc_r * effective_gain)
                            } else {
                                visual_tap.push_callback_frame(&mut write_cursor, 0.0, 0.0);
                                (0.0, 0.0)
                            };

                            match fmt {
                                WasapiSampleFormat::F32 => {
                                    let dst = (ptr_buf as *mut f32).add(fi * 2);
                                    *dst = out_l.clamp(-1.0, 1.0);
                                    *dst.add(1) = out_r.clamp(-1.0, 1.0);
                                }
                                WasapiSampleFormat::I32 => {
                                    let dst = (ptr_buf as *mut i32).add(fi * 2);
                                    *dst = (out_l.clamp(-1.0, 1.0) as f64 * i32::MAX as f64) as i32;
                                    *dst.add(1) =
                                        (out_r.clamp(-1.0, 1.0) as f64 * i32::MAX as f64) as i32;
                                }
                                WasapiSampleFormat::I24Packed => {
                                    let dst = ptr_buf.add(fi * 6);
                                    let lv = (out_l.clamp(-1.0, 1.0) * 8_388_607.0).round() as i32;
                                    let rv = (out_r.clamp(-1.0, 1.0) * 8_388_607.0).round() as i32;
                                    let lb = lv.to_le_bytes();
                                    let rb = rv.to_le_bytes();
                                    *dst = lb[0];
                                    *dst.add(1) = lb[1];
                                    *dst.add(2) = lb[2];
                                    *dst.add(3) = rb[0];
                                    *dst.add(4) = rb[1];
                                    *dst.add(5) = rb[2];
                                }
                                WasapiSampleFormat::I16 => {
                                    let dst = (ptr_buf as *mut i16).add(fi * 2);
                                    *dst = (out_l.clamp(-1.0, 1.0) * i16::MAX as f32) as i16;
                                    *dst.add(1) = (out_r.clamp(-1.0, 1.0) * i16::MAX as f32) as i16;
                                }
                            }
                        }

                        if render.ReleaseBuffer(buf_frames, 0).is_err() {
                            reopen_needed.store(true, Ordering::Release);
                            break;
                        }

                        if frame_count > 0 {
                            played_frames.fetch_add(frame_count as u64, Ordering::Relaxed);
                            let n = frame_count as f32;
                            let rms_l = (sum_sq_l / n).sqrt().min(1.0);
                            let rms_r = (sum_sq_r / n).sqrt().min(1.0);
                            let denom = (sum_sq_l * sum_sq_r).sqrt();
                            let corr = if denom > 1e-7 {
                                (sum_lr / denom).clamp(-1.0, 1.0)
                            } else {
                                0.0
                            };
                            visual_tap.commit(write_cursor, rms_l, rms_r, peak_l, peak_r, corr);
                        }
                    }

                    if client_started {
                        let _ = client.Stop();
                    }
                    drop(render);
                    drop(client);
                    if com_inited {
                        CoUninitialize();
                    }
                }
            })?;

        match init_rx.recv_timeout(Duration::from_secs(3)) {
            Ok(Ok(fmt_label)) => Ok((
                WasapiExclusiveStream {
                    playing,
                    pending_cmd,
                    stop_flag,
                    wake_event_raw: wake_raw,
                    join: Some(join),
                },
                producer,
                target_rate,
                channels,
                fmt_label,
            )),
            Ok(Err(e)) => {
                stop_flag.store(true, Ordering::Release);
                let _ = join.join();
                unsafe {
                    let _ = CloseHandle(HANDLE(wake_raw as *mut _));
                }
                Err(e)
            }
            Err(_) => {
                stop_flag.store(true, Ordering::Release);
                unsafe {
                    let _ = SetEvent(HANDLE(wake_raw as *mut _));
                }
                let _ = join.join();
                unsafe {
                    let _ = CloseHandle(HANDLE(wake_raw as *mut _));
                }
                Err(anyhow!("Timed out initializing WASAPI Exclusive Mode"))
            }
        }
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::ffi::{CStr, c_char, c_void};
    use std::ptr;
    use std::thread;
    use std::time::Duration;

    use super::{ExclusiveDeviceGuard, ExclusiveStatus};

    type AudioObjectID = u32;
    type OSStatus = i32;

    const K_AUDIO_OBJECT_SYSTEM_OBJECT: AudioObjectID = 1;
    const K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL: u32 = u32::from_be_bytes(*b"glob");
    const K_AUDIO_OBJECT_PROPERTY_SCOPE_OUTPUT: u32 = u32::from_be_bytes(*b"outp");
    const K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN: u32 = 0;

    const K_AUDIO_HARDWARE_PROPERTY_DEVICES: u32 = u32::from_be_bytes(*b"dev#");
    const K_AUDIO_OBJECT_PROPERTY_NAME: u32 = u32::from_be_bytes(*b"lnam");
    const K_AUDIO_DEVICE_PROPERTY_NOMINAL_SAMPLE_RATE: u32 = u32::from_be_bytes(*b"nsrt");
    const K_AUDIO_DEVICE_PROPERTY_AVAILABLE_NOMINAL_SAMPLE_RATES: u32 =
        u32::from_be_bytes(*b"nsr#");
    const K_AUDIO_DEVICE_PROPERTY_HOG_MODE: u32 = u32::from_be_bytes(*b"oink");
    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct AudioObjectPropertyAddress {
        m_selector: u32,
        m_scope: u32,
        m_element: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct AudioValueRange {
        m_minimum: f64,
        m_maximum: f64,
    }

    #[link(name = "CoreAudio", kind = "framework")]
    unsafe extern "C" {
        fn AudioObjectGetPropertyDataSize(
            in_object_id: AudioObjectID,
            in_address: *const AudioObjectPropertyAddress,
            in_qualifier_data_size: u32,
            in_qualifier_data: *const c_void,
            out_data_size: *mut u32,
        ) -> OSStatus;

        fn AudioObjectGetPropertyData(
            in_object_id: AudioObjectID,
            in_address: *const AudioObjectPropertyAddress,
            in_qualifier_data_size: u32,
            in_qualifier_data: *const c_void,
            io_data_size: *mut u32,
            out_data: *mut c_void,
        ) -> OSStatus;

        fn AudioObjectSetPropertyData(
            in_object_id: AudioObjectID,
            in_address: *const AudioObjectPropertyAddress,
            in_qualifier_data_size: u32,
            in_qualifier_data: *const c_void,
            in_data_size: u32,
            in_data: *const c_void,
        ) -> OSStatus;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFStringGetCString(
            the_string: *const c_void,
            buffer: *mut c_char,
            buffer_size: isize,
            encoding: u32,
        ) -> u8;
        fn CFRelease(cf: *const c_void);
    }

    pub fn acquire_coreaudio(
        device_name: &str,
        target_rate: u32,
        want_exclusive: bool,
        want_hw_rate_switch: bool,
    ) -> ExclusiveDeviceGuard {
        let mut guard = ExclusiveDeviceGuard {
            status: ExclusiveStatus::default(),
            device_id: None,
            prev_rate: None,
        };
        if !want_exclusive && !want_hw_rate_switch {
            return guard;
        }
        let Some(dev_id) = find_device_by_name(device_name) else {
            return guard;
        };
        guard.device_id = Some(dev_id);

        if want_exclusive {
            let pid = std::process::id() as i32;
            if set_hog_mode(dev_id, pid) {
                guard.status.hog_acquired = true;
            }
        }

        if want_hw_rate_switch
            && let Some(cur_rate) = get_nominal_sample_rate(dev_id)
        {
            guard.status.active_hw_rate = Some(cur_rate.round() as u32);
            let want = target_rate as f64;
            if (cur_rate - want).abs() > 1.0 && device_supports_rate(dev_id, want) {
                if set_nominal_sample_rate(dev_id, want) {
                    // Allow USB/CoreAudio hardware PLL up to ~120ms to lock on the new clock
                    for _ in 0..8 {
                        if let Some(now) = get_nominal_sample_rate(dev_id)
                            && (now - want).abs() < 2.0
                        {
                            guard.status.hw_rate_switched = true;
                            guard.status.active_hw_rate = Some(target_rate);
                            guard.prev_rate = Some(cur_rate);
                            break;
                        }
                        thread::sleep(Duration::from_millis(15));
                    }
                }
            } else if (cur_rate - want).abs() <= 1.0 {
                guard.status.hw_rate_switched = true;
                guard.status.active_hw_rate = Some(target_rate);
            }
        }

        guard
    }

    fn find_device_by_name(wanted: &str) -> Option<AudioObjectID> {
        let addr = AudioObjectPropertyAddress {
            m_selector: K_AUDIO_HARDWARE_PROPERTY_DEVICES,
            m_scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
            m_element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
        };
        let mut size: u32 = 0;
        let st = unsafe {
            AudioObjectGetPropertyDataSize(
                K_AUDIO_OBJECT_SYSTEM_OBJECT,
                &addr,
                0,
                ptr::null(),
                &mut size,
            )
        };
        if st != 0 || size == 0 {
            return None;
        }
        let count = size as usize / std::mem::size_of::<AudioObjectID>();
        let mut devs = vec![0u32; count];
        let st = unsafe {
            AudioObjectGetPropertyData(
                K_AUDIO_OBJECT_SYSTEM_OBJECT,
                &addr,
                0,
                ptr::null(),
                &mut size,
                devs.as_mut_ptr() as *mut c_void,
            )
        };
        if st != 0 {
            return None;
        }
        for dev in devs {
            if let Some(name) = get_device_name(dev)
                && name == wanted
            {
                return Some(dev);
            }
        }
        None
    }

    fn get_device_name(dev_id: AudioObjectID) -> Option<String> {
        let addr = AudioObjectPropertyAddress {
            m_selector: K_AUDIO_OBJECT_PROPERTY_NAME,
            m_scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
            m_element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
        };
        let mut cf_str: *const c_void = ptr::null();
        let mut size = std::mem::size_of::<*const c_void>() as u32;
        let st = unsafe {
            AudioObjectGetPropertyData(
                dev_id,
                &addr,
                0,
                ptr::null(),
                &mut size,
                &mut cf_str as *mut _ as *mut c_void,
            )
        };
        if st != 0 || cf_str.is_null() {
            return None;
        }
        let mut buf = [0 as c_char; 256];
        let ok = unsafe {
            CFStringGetCString(
                cf_str,
                buf.as_mut_ptr(),
                buf.len() as isize,
                K_CF_STRING_ENCODING_UTF8,
            )
        };
        unsafe { CFRelease(cf_str) };
        if ok == 0 {
            return None;
        }
        let s = unsafe { CStr::from_ptr(buf.as_ptr()) }
            .to_string_lossy()
            .into_owned();
        Some(s)
    }

    fn get_nominal_sample_rate(dev_id: AudioObjectID) -> Option<f64> {
        let addr = AudioObjectPropertyAddress {
            m_selector: K_AUDIO_DEVICE_PROPERTY_NOMINAL_SAMPLE_RATE,
            m_scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
            m_element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
        };
        let mut rate: f64 = 0.0;
        let mut size = std::mem::size_of::<f64>() as u32;
        let st = unsafe {
            AudioObjectGetPropertyData(
                dev_id,
                &addr,
                0,
                ptr::null(),
                &mut size,
                &mut rate as *mut f64 as *mut c_void,
            )
        };
        (st == 0 && rate > 0.0).then_some(rate)
    }

    fn device_supports_rate(dev_id: AudioObjectID, target: f64) -> bool {
        let addr = AudioObjectPropertyAddress {
            m_selector: K_AUDIO_DEVICE_PROPERTY_AVAILABLE_NOMINAL_SAMPLE_RATES,
            m_scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_OUTPUT,
            m_element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
        };
        let mut size: u32 = 0;
        let st = unsafe {
            AudioObjectGetPropertyDataSize(dev_id, &addr, 0, ptr::null(), &mut size)
        };
        if st != 0 || size == 0 {
            return false;
        }
        let count = size as usize / std::mem::size_of::<AudioValueRange>();
        let mut ranges = vec![
            AudioValueRange {
                m_minimum: 0.0,
                m_maximum: 0.0,
            };
            count
        ];
        let st = unsafe {
            AudioObjectGetPropertyData(
                dev_id,
                &addr,
                0,
                ptr::null(),
                &mut size,
                ranges.as_mut_ptr() as *mut c_void,
            )
        };
        if st != 0 {
            return false;
        }
        ranges
            .iter()
            .any(|r| target >= r.m_minimum - 1.0 && target <= r.m_maximum + 1.0)
    }

    pub fn set_nominal_sample_rate(dev_id: AudioObjectID, rate: f64) -> bool {
        let addr = AudioObjectPropertyAddress {
            m_selector: K_AUDIO_DEVICE_PROPERTY_NOMINAL_SAMPLE_RATE,
            m_scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
            m_element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
        };
        let st = unsafe {
            AudioObjectSetPropertyData(
                dev_id,
                &addr,
                0,
                ptr::null(),
                std::mem::size_of::<f64>() as u32,
                &rate as *const f64 as *const c_void,
            )
        };
        st == 0
    }

    pub fn set_hog_mode(dev_id: AudioObjectID, pid: i32) -> bool {
        let addr = AudioObjectPropertyAddress {
            m_selector: K_AUDIO_DEVICE_PROPERTY_HOG_MODE,
            m_scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_OUTPUT,
            m_element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
        };
        let st = unsafe {
            AudioObjectSetPropertyData(
                dev_id,
                &addr,
                0,
                ptr::null(),
                std::mem::size_of::<i32>() as u32,
                &pid as *const i32 as *const c_void,
            )
        };
        st == 0
    }
}
