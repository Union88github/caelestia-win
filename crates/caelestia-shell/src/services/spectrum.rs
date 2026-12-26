//! Real-time WASAPI loopback audio spectrum engine.
//!
//! Captures the default render endpoint in shared loopback mode on a dedicated
//! worker thread only while active. When inactive, the audio client is released
//! and the worker parks on a condvar (0% CPU).

use std::f32::consts::TAU;
use std::ffi::c_void;
use std::mem::size_of;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::core::GUID;
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK,
    IAudioCaptureClient, IAudioClient, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator,
    WAVE_FORMAT_PCM, WAVEFORMATEX, WAVEFORMATEXTENSIBLE, eConsole, eRender,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize,
};

const FFT_SIZE: usize = 2048;
const NUM_BINS: usize = FFT_SIZE / 2 + 1;
const INTERNAL_BANDS: usize = 64;

const MIN_FREQ_HZ: f32 = 40.0;
const MAX_FREQ_HZ: f32 = 14_000.0;

const NOISE_FLOOR_DB: f32 = -70.0;
const DYNAMIC_RANGE_DB: f32 = 45.0;
const REF_DB_INIT: f32 = -18.0;
const REF_DB_MIN: f32 = -38.0;
const REF_DB_MAX: f32 = 0.0;

const TAU_ATTACK_SECS: f32 = 0.025;
const TAU_RELEASE_SECS: f32 = 0.160;
const TAU_AGC_UP_SECS: f32 = 0.25;
const TAU_AGC_DOWN_SECS: f32 = 2.5;
const SILENCE_GRACE_SECS: f32 = 0.035;
const ZERO_SNAP_EPS: f32 = 1e-4;

const TICK_INTERVAL: Duration = Duration::from_millis(10);
const DEVICE_CHECK_INTERVAL: Duration = Duration::from_secs(1);
const RETRY_INTERVAL: Duration = Duration::from_millis(500);
const LOOPBACK_BUFFER_HNS: i64 = 1_000_000; // 100 ms in 100-ns units
const MAX_PACKETS_PER_TICK: usize = 32;

const WAVE_FORMAT_IEEE_FLOAT: u16 = 0x0003;
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
const KSDATAFORMAT_SUBTYPE_PCM: GUID = GUID::from_u128(0x00000001_0000_0010_8000_00aa00389b71);
const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: GUID =
    GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);

struct WakeState {
    active: bool,
    shutdown: bool,
}

struct Shared {
    active: AtomicBool,
    shutdown: AtomicBool,
    capturing: AtomicBool,
    wake_mu: Mutex<WakeState>,
    wake_cv: Condvar,
    bands: Mutex<[f32; INTERNAL_BANDS]>,
}

pub struct Spectrum {
    shared: Arc<Shared>,
    worker: Option<JoinHandle<()>>,
}

impl Spectrum {
    /// Starts the worker thread parked (no audio client, no CPU) until activated.
    pub fn new() -> Self {
        let shared = Arc::new(Shared {
            active: AtomicBool::new(false),
            shutdown: AtomicBool::new(false),
            capturing: AtomicBool::new(false),
            wake_mu: Mutex::new(WakeState {
                active: false,
                shutdown: false,
            }),
            wake_cv: Condvar::new(),
            bands: Mutex::new([0.0; INTERNAL_BANDS]),
        });
        let worker_shared = Arc::clone(&shared);
        let worker = thread::Builder::new()
            .name("spectrum".into())
            .spawn(move || worker_main(worker_shared))
            .ok();
        Self { shared, worker }
    }

    /// Start or stop capturing. Called every UI frame, so it must be very cheap when unchanged.
    pub fn set_active(&self, active: bool) {
        if self.shared.active.load(Ordering::Acquire) == active {
            return;
        }
        let mut wake = self.shared.wake_mu.lock().unwrap_or_else(|e| e.into_inner());
        if wake.active == active {
            return;
        }
        wake.active = active;
        self.shared.active.store(active, Ordering::Release);
        self.shared.wake_cv.notify_one();
    }

    /// Fills `out` with 0.0..=1.0 levels for `out.len()` log-spaced bands, low to high
    /// (about 40 Hz to 14 kHz), already smoothed (fast attack, slower release).
    /// Returns false when there is nothing to show (inactive or capture failed).
    pub fn read(&self, out: &mut [f32]) -> bool {
        if !self.shared.active.load(Ordering::Acquire)
            || !self.shared.capturing.load(Ordering::Acquire)
        {
            out.fill(0.0);
            return false;
        }
        let snapshot = *self.shared.bands.lock().unwrap_or_else(|e| e.into_inner());
        resample_bands(&snapshot, out);
        true
    }
}

impl Default for Spectrum {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Spectrum {
    fn drop(&mut self) {
        {
            let mut wake = self.shared.wake_mu.lock().unwrap_or_else(|e| e.into_inner());
            wake.shutdown = true;
            wake.active = false;
            self.shared.shutdown.store(true, Ordering::Release);
            self.shared.active.store(false, Ordering::Release);
            self.shared.wake_cv.notify_one();
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

// ---------------------------------------------------------------------------
// WASAPI capture session & worker thread
// ---------------------------------------------------------------------------

struct ComGuard;

impl Drop for ComGuard {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

struct CoTaskMemGuard(*const c_void);

impl Drop for CoTaskMemGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CoTaskMemFree(Some(self.0)) };
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SampleKind {
    F32,
    F64,
    U8,
    I16,
    I24,
    I32,
}

impl SampleKind {
    const fn bytes_per_sample(self) -> usize {
        match self {
            Self::U8 => 1,
            Self::I16 => 2,
            Self::I24 => 3,
            Self::F32 | Self::I32 => 4,
            Self::F64 => 8,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct MixFormat {
    sample_rate: u32,
    channels: usize,
    block_align: usize,
    kind: SampleKind,
}

struct CaptureSession {
    device_id: Vec<u16>,
    client: IAudioClient,
    capture: IAudioCaptureClient,
    format: MixFormat,
}

impl Drop for CaptureSession {
    fn drop(&mut self) {
        let _ = unsafe { self.client.Stop() };
    }
}

impl CaptureSession {
    fn open(enumerator: &IMMDeviceEnumerator) -> Option<Self> {
        let device: IMMDevice =
            unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole).ok()? };
        let device_id = read_device_id(&device)?;
        let client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None).ok()? };

        let pwfx = unsafe { client.GetMixFormat().ok()? };
        let _wfx_guard = CoTaskMemGuard(pwfx.cast());
        let format = unsafe { parse_mix_format(pwfx)? };

        unsafe {
            client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_LOOPBACK,
                    LOOPBACK_BUFFER_HNS,
                    0,
                    pwfx,
                    None,
                )
                .ok()?;
        }
        let capture: IAudioCaptureClient = unsafe { client.GetService().ok()? };
        unsafe { client.Start().ok()? };

        Some(Self {
            device_id,
            client,
            capture,
            format,
        })
    }
}

fn read_device_id(device: &IMMDevice) -> Option<Vec<u16>> {
    let pwstr = unsafe { device.GetId().ok()? };
    if pwstr.is_null() {
        return None;
    }
    let _guard = CoTaskMemGuard(pwstr.0.cast());
    Some(unsafe { pwstr.as_wide() }.to_vec())
}

fn default_device_id(enumerator: &IMMDeviceEnumerator) -> Option<Vec<u16>> {
    let device: IMMDevice = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole).ok()? };
    read_device_id(&device)
}

/// Parses a WASAPI `WAVEFORMATEX` (including `WAVEFORMATEXTENSIBLE`) without panicking.
///
/// # Safety
/// `pwfx` must either be null or point to a valid `WAVEFORMATEX` allocation whose
/// trailing bytes match `cbSize`.
unsafe fn parse_mix_format(pwfx: *const WAVEFORMATEX) -> Option<MixFormat> {
    if pwfx.is_null() {
        return None;
    }
    // WAVEFORMATEX is #[repr(C, packed(1))]; copy by value via read_unaligned.
    let wfx = unsafe { ptr::read_unaligned(pwfx) };
    let channels = wfx.nChannels as usize;
    let sample_rate = wfx.nSamplesPerSec;
    let bits = wfx.wBitsPerSample;
    let block_align = wfx.nBlockAlign as usize;

    if channels == 0 || !(8_000..=768_000).contains(&sample_rate) || bits == 0 || bits % 8 != 0 {
        return None;
    }
    let bytes_per_sample = (bits / 8) as usize;
    let min_block_align = channels.checked_mul(bytes_per_sample)?;
    if block_align < min_block_align {
        return None;
    }

    let format_tag = wfx.wFormatTag;
    let is_float = match format_tag {
        t if t == WAVE_FORMAT_PCM as u16 => false,
        WAVE_FORMAT_IEEE_FLOAT => true,
        WAVE_FORMAT_EXTENSIBLE => {
            let min_ext = size_of::<WAVEFORMATEXTENSIBLE>() - size_of::<WAVEFORMATEX>();
            if (wfx.cbSize as usize) < min_ext {
                return None;
            }
            let ext = unsafe { ptr::read_unaligned(pwfx.cast::<WAVEFORMATEXTENSIBLE>()) };
            let sub = ext.SubFormat;
            if sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT {
                true
            } else if sub == KSDATAFORMAT_SUBTYPE_PCM {
                false
            } else {
                return None;
            }
        }
        _ => return None,
    };

    let kind = match (is_float, bits) {
        (true, 32) => SampleKind::F32,
        (true, 64) => SampleKind::F64,
        (false, 8) => SampleKind::U8,
        (false, 16) => SampleKind::I16,
        (false, 24) => SampleKind::I24,
        (false, 32) => SampleKind::I32,
        _ => return None,
    };

    Some(MixFormat {
        sample_rate,
        channels,
        block_align,
        kind,
    })
}

fn decode_frames(bytes: &[u8], fmt: MixFormat, mut push: impl FnMut(f32)) {
    let min_align = fmt.channels.saturating_mul(fmt.kind.bytes_per_sample());
    if fmt.channels == 0 || fmt.block_align == 0 || fmt.block_align < min_align {
        return;
    }
    let total_frames = bytes.len() / fmt.block_align;
    // Only the last FFT_SIZE frames affect the analysis window.
    let skip_frames = total_frames.saturating_sub(FFT_SIZE);
    let bytes = &bytes[skip_frames * fmt.block_align..];
    let inv_ch = 1.0 / fmt.channels as f32;

    for frame in bytes.chunks_exact(fmt.block_align) {
        let mut sum = 0.0f32;
        match fmt.kind {
            SampleKind::F32 => {
                for ch in 0..fmt.channels {
                    let o = ch * 4;
                    let v = f32::from_le_bytes([frame[o], frame[o + 1], frame[o + 2], frame[o + 3]]);
                    if v.is_finite() {
                        sum += v;
                    }
                }
            }
            SampleKind::F64 => {
                for ch in 0..fmt.channels {
                    let o = ch * 8;
                    let v = f64::from_le_bytes([
                        frame[o],
                        frame[o + 1],
                        frame[o + 2],
                        frame[o + 3],
                        frame[o + 4],
                        frame[o + 5],
                        frame[o + 6],
                        frame[o + 7],
                    ]) as f32;
                    if v.is_finite() {
                        sum += v;
                    }
                }
            }
            SampleKind::U8 => {
                for &b in &frame[..fmt.channels] {
                    sum += (b as f32 - 128.0) / 128.0;
                }
            }
            SampleKind::I16 => {
                for ch in 0..fmt.channels {
                    let o = ch * 2;
                    let v = i16::from_le_bytes([frame[o], frame[o + 1]]);
                    sum += v as f32 / 32_768.0;
                }
            }
            SampleKind::I24 => {
                for ch in 0..fmt.channels {
                    let o = ch * 3;
                    let raw = ((frame[o] as i32) << 8)
                        | ((frame[o + 1] as i32) << 16)
                        | ((frame[o + 2] as i32) << 24);
                    sum += (raw >> 8) as f32 / 8_388_608.0;
                }
            }
            SampleKind::I32 => {
                for ch in 0..fmt.channels {
                    let o = ch * 4;
                    let v = i32::from_le_bytes([frame[o], frame[o + 1], frame[o + 2], frame[o + 3]]);
                    sum += v as f32 / 2_147_483_648.0;
                }
            }
        }
        push(sum * inv_ch);
    }
}

/// Drains available WASAPI packets into `processor`. Returns `Ok(frames_read)` or `Err(())`
/// if the capture stream failed / was invalidated and must be reopened.
fn drain_session(session: &CaptureSession, processor: &mut SpectrumProcessor) -> Result<usize, ()> {
    let mut total_frames = 0usize;
    let silent_flag = AUDCLNT_BUFFERFLAGS_SILENT.0 as u32;

    for _ in 0..MAX_PACKETS_PER_TICK {
        let next = unsafe { session.capture.GetNextPacketSize() }.map_err(|_| ())?;
        if next == 0 {
            break;
        }
        let mut data: *mut u8 = ptr::null_mut();
        let mut frames: u32 = 0;
        let mut flags: u32 = 0;
        unsafe {
            session
                .capture
                .GetBuffer(&mut data, &mut frames, &mut flags, None, None)
        }
        .map_err(|_| ())?;

        if frames > 0 {
            if (flags & silent_flag) != 0 || data.is_null() {
                processor.push_zeros((frames as usize).min(FFT_SIZE));
            } else if let Some(byte_len) = (frames as usize).checked_mul(session.format.block_align)
            {
                let slice = unsafe { std::slice::from_raw_parts(data, byte_len) };
                decode_frames(slice, session.format, |s| processor.push_sample(s));
            }
            total_frames += frames as usize;
        }

        let release_res = unsafe { session.capture.ReleaseBuffer(frames) };
        if release_res.is_err() {
            return Err(());
        }
        if frames == 0 {
            break;
        }
    }

    Ok(total_frames)
}

fn wait_while_parked(shared: &Shared) -> bool {
    let mut wake = shared.wake_mu.lock().unwrap_or_else(|e| e.into_inner());
    while !wake.active && !wake.shutdown {
        wake = shared.wake_cv.wait(wake).unwrap_or_else(|e| e.into_inner());
    }
    !wake.shutdown
}

/// Sleeps for up to `dur`, waking immediately if deactivated or shutting down.
fn sleep_while_active(shared: &Shared, dur: Duration) -> bool {
    let wake = shared.wake_mu.lock().unwrap_or_else(|e| e.into_inner());
    if !wake.active || wake.shutdown {
        return false;
    }
    let (wake, _) = shared
        .wake_cv
        .wait_timeout(wake, dur)
        .unwrap_or_else(|e| e.into_inner());
    wake.active && !wake.shutdown
}

fn clear_published(shared: &Shared) {
    shared.capturing.store(false, Ordering::Release);
    shared
        .bands
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .fill(0.0);
}

fn worker_main(shared: Arc<Shared>) {
    let _com = if unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok() {
        ComGuard
    } else {
        return;
    };

    let mut processor = SpectrumProcessor::new();

    while wait_while_parked(&shared) {
        let mut enumerator: Option<IMMDeviceEnumerator> = None;
        let mut session: Option<CaptureSession> = None;
        let mut last_tick = Instant::now();
        let mut last_device_check = Instant::now();
        let mut consecutive_errors = 0u32;

        while shared.active.load(Ordering::Acquire) && !shared.shutdown.load(Ordering::Acquire) {
            if enumerator.is_none() {
                enumerator =
                    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok() };
            }

            if session.is_none() {
                session = enumerator.as_ref().and_then(CaptureSession::open);
                if session.is_some() {
                    shared.capturing.store(true, Ordering::Release);
                    last_tick = Instant::now();
                    last_device_check = Instant::now();
                } else {
                    clear_published(&shared);
                    processor.reset();
                    enumerator = None;
                    if !sleep_while_active(&shared, RETRY_INTERVAL) {
                        break;
                    }
                    continue;
                }
            }

            // Periodically check whether the default render endpoint changed.
            if last_device_check.elapsed() >= DEVICE_CHECK_INTERVAL {
                last_device_check = Instant::now();
                let changed = match (enumerator.as_ref().and_then(default_device_id), &session) {
                    (Some(cur_id), Some(s)) => cur_id != s.device_id,
                    (None, Some(_)) => true,
                    _ => false,
                };
                if changed {
                    session = None;
                    processor.clear_ring();
                    consecutive_errors = 0;
                    continue;
                }
            }

            let drain_res = session
                .as_ref()
                .map(|s| drain_session(s, &mut processor))
                .unwrap_or(Err(()));

            let now = Instant::now();
            let dt = now.duration_since(last_tick).as_secs_f32().clamp(0.001, 0.1);
            last_tick = now;

            match drain_res {
                Ok(frames) => {
                    consecutive_errors = 0;
                    let sr = session.as_ref().map(|s| s.format.sample_rate).unwrap_or(48_000);
                    if frames > 0 {
                        processor.process_audio(sr, dt);
                    } else {
                        processor.process_silence(dt);
                    }
                    *shared.bands.lock().unwrap_or_else(|e| e.into_inner()) = *processor.levels();
                    if !sleep_while_active(&shared, TICK_INTERVAL) {
                        break;
                    }
                }
                Err(()) => {
                    // Device invalidated or audio service restarted; reopen once immediately,
                    // then back off on repeated failures to prevent a spin loop.
                    session = None;
                    processor.clear_ring();
                    consecutive_errors = consecutive_errors.saturating_add(1);
                    if consecutive_errors >= 2 {
                        clear_published(&shared);
                        enumerator = None;
                        if !sleep_while_active(&shared, RETRY_INTERVAL) {
                            break;
                        }
                    }
                }
            }
        }

        // Release all COM audio objects and reset state before parking.
        drop(session);
        drop(enumerator);
        clear_published(&shared);
        processor.reset();
    }
}

// ---------------------------------------------------------------------------
// Pure DSP: Hann-windowed radix-2 FFT, log band mapping, AGC & smoothing
// ---------------------------------------------------------------------------

struct Fft {
    window: [f32; FFT_SIZE],
    twiddle_re: [f32; FFT_SIZE / 2],
    twiddle_im: [f32; FFT_SIZE / 2],
    re: [f32; FFT_SIZE],
    im: [f32; FFT_SIZE],
}

impl Fft {
    fn new() -> Box<Self> {
        let mut fft = Box::new(Self {
            window: [0.0; FFT_SIZE],
            twiddle_re: [0.0; FFT_SIZE / 2],
            twiddle_im: [0.0; FFT_SIZE / 2],
            re: [0.0; FFT_SIZE],
            im: [0.0; FFT_SIZE],
        });
        for i in 0..FFT_SIZE {
            fft.window[i] = 0.5 * (1.0 - (TAU * i as f32 / FFT_SIZE as f32).cos());
        }
        for i in 0..(FFT_SIZE / 2) {
            let angle = TAU * i as f32 / FFT_SIZE as f32;
            fft.twiddle_re[i] = angle.cos();
            fft.twiddle_im[i] = -angle.sin();
        }
        fft
    }

    /// Computes normalized single-sided power spectrum of `ring` starting at `ring_pos`
    /// (oldest sample first), applying the Hann window. A full-scale bin-centered sine
    /// has power ~= 1.0 (0 dBFS).
    fn power_spectrum_ring(
        &mut self,
        ring: &[f32; FFT_SIZE],
        ring_pos: usize,
        out_power: &mut [f32; NUM_BINS],
    ) {
        let first_len = FFT_SIZE - ring_pos;
        for i in 0..first_len {
            self.re[i] = ring[ring_pos + i] * self.window[i];
            self.im[i] = 0.0;
        }
        for i in 0..ring_pos {
            let dst = first_len + i;
            self.re[dst] = ring[i] * self.window[dst];
            self.im[dst] = 0.0;
        }

        // Bit-reversal permutation.
        let shift = usize::BITS - FFT_SIZE.trailing_zeros();
        for i in 0..FFT_SIZE {
            let j = i.reverse_bits() >> shift;
            if i < j {
                self.re.swap(i, j);
                self.im.swap(i, j);
            }
        }

        // Iterative radix-2 Cooley-Tukey butterflies.
        let mut len = 2;
        while len <= FFT_SIZE {
            let half = len / 2;
            let step = FFT_SIZE / len;
            let mut start = 0;
            while start < FFT_SIZE {
                for k in 0..half {
                    let tw = k * step;
                    let wr = self.twiddle_re[tw];
                    let wi = self.twiddle_im[tw];
                    let idx_a = start + k;
                    let idx_b = idx_a + half;
                    let u_re = self.re[idx_a];
                    let u_im = self.im[idx_a];
                    let v_re = self.re[idx_b];
                    let v_im = self.im[idx_b];
                    let t_re = v_re * wr - v_im * wi;
                    let t_im = v_re * wi + v_im * wr;
                    self.re[idx_a] = u_re + t_re;
                    self.im[idx_a] = u_im + t_im;
                    self.re[idx_b] = u_re - t_re;
                    self.im[idx_b] = u_im - t_im;
                }
                start += len;
            }
            len *= 2;
        }

        // Hann coherent gain is N/2; single-sided sine amplitude is N/4 -> scale = 4/N.
        let scale = 4.0 / FFT_SIZE as f32;
        let power_scale = scale * scale;
        let dc_scale = (2.0 / FFT_SIZE as f32) * (2.0 / FFT_SIZE as f32);

        out_power[0] = (self.re[0] * self.re[0] + self.im[0] * self.im[0]) * dc_scale;
        for k in 1..(NUM_BINS - 1) {
            out_power[k] = (self.re[k] * self.re[k] + self.im[k] * self.im[k]) * power_scale;
        }
        let nyq = NUM_BINS - 1;
        out_power[nyq] = (self.re[nyq] * self.re[nyq] + self.im[nyq] * self.im[nyq]) * dc_scale;
    }
}

/// Maps single-sided FFT power bins into `out.len()` log-spaced frequency bands
/// covering ~40 Hz to ~14 kHz (clamped safely below Nyquist).
fn map_bins_to_bands(power: &[f32; NUM_BINS], sample_rate: u32, out: &mut [f32]) {
    let n = out.len();
    if n == 0 {
        return;
    }
    if sample_rate == 0 {
        out.fill(0.0);
        return;
    }
    let nyquist = sample_rate as f32 * 0.5;
    let f_max = MAX_FREQ_HZ.min(nyquist * 0.98);
    let f_min = MIN_FREQ_HZ.min(f_max * 0.5);
    if f_min <= 0.0 || f_max <= f_min {
        out.fill(0.0);
        return;
    }

    let ratio = f_max / f_min;
    let hz_per_bin = sample_rate as f32 / FFT_SIZE as f32;
    let max_bin_idx = NUM_BINS - 1;
    let max_bin_f = max_bin_idx as f32;

    for (i, slot) in out.iter_mut().enumerate() {
        let f0 = f_min * ratio.powf(i as f32 / n as f32);
        let f1 = f_min * ratio.powf((i + 1) as f32 / n as f32);
        let b0 = (f0 / hz_per_bin).clamp(1.0, max_bin_f);
        let b1 = (f1 / hz_per_bin).clamp(b0, max_bin_f);
        let width = b1 - b0;

        if width < 1.0 {
            let center = 0.5 * (b0 + b1);
            let k0 = (center.floor() as usize).min(max_bin_idx);
            let k1 = (k0 + 1).min(max_bin_idx);
            let frac = center - k0 as f32;
            *slot = power[k0] * (1.0 - frac) + power[k1] * frac;
        } else {
            let k_start = ((b0 - 0.5).floor().max(1.0) as usize).min(max_bin_idx);
            let k_end = ((b1 + 0.5).ceil() as usize).min(max_bin_idx);
            let mut sum = 0.0f32;
            for (k, &p) in power.iter().enumerate().take(k_end + 1).skip(k_start) {
                let ov_lo = b0.max(k as f32 - 0.5);
                let ov_hi = b1.min(k as f32 + 0.5);
                if ov_hi > ov_lo {
                    sum += (ov_hi - ov_lo) * p;
                }
            }
            *slot = sum;
        }
    }
}

/// Resamples normalized `0.0..=1.0` bands from `src` to `dst`.
fn resample_bands(src: &[f32], dst: &mut [f32]) {
    let m = src.len();
    let k = dst.len();
    if k == 0 {
        return;
    }
    if m == 0 {
        dst.fill(0.0);
        return;
    }
    if k == m {
        for (d, &s) in dst.iter_mut().zip(src.iter()) {
            *d = s.clamp(0.0, 1.0);
        }
        return;
    }
    if k < m {
        let span = m as f32 / k as f32;
        for (i, slot) in dst.iter_mut().enumerate() {
            let lo = i as f32 * span;
            let hi = (i + 1) as f32 * span;
            let j_start = (lo.floor() as usize).min(m - 1);
            let j_end = (hi.ceil() as usize).min(m);
            let mut sq_sum = 0.0f32;
            let mut w_sum = 0.0f32;
            for (j, &v) in src.iter().enumerate().take(j_end).skip(j_start) {
                let ov = (hi.min((j + 1) as f32) - lo.max(j as f32)).max(0.0);
                sq_sum += ov * v * v;
                w_sum += ov;
            }
            *slot = if w_sum > 0.0 {
                (sq_sum / w_sum).sqrt().clamp(0.0, 1.0)
            } else {
                0.0
            };
        }
    } else if m == 1 {
        dst.fill(src[0].clamp(0.0, 1.0));
    } else {
        let scale = (m - 1) as f32 / (k - 1) as f32;
        for (i, slot) in dst.iter_mut().enumerate() {
            let pos = i as f32 * scale;
            let j0 = (pos.floor() as usize).min(m - 1);
            let j1 = (j0 + 1).min(m - 1);
            let frac = pos - j0 as f32;
            *slot = (src[j0] * (1.0 - frac) + src[j1] * frac).clamp(0.0, 1.0);
        }
    }
}

struct SpectrumProcessor {
    fft: Box<Fft>,
    ring: Box<[f32; FFT_SIZE]>,
    ring_pos: usize,
    power: Box<[f32; NUM_BINS]>,
    raw_bands: [f32; INTERNAL_BANDS],
    smoothed: [f32; INTERNAL_BANDS],
    ref_db: f32,
    idle_secs: f32,
}

impl SpectrumProcessor {
    fn new() -> Self {
        Self {
            fft: Fft::new(),
            ring: Box::new([0.0; FFT_SIZE]),
            ring_pos: 0,
            power: Box::new([0.0; NUM_BINS]),
            raw_bands: [0.0; INTERNAL_BANDS],
            smoothed: [0.0; INTERNAL_BANDS],
            ref_db: REF_DB_INIT,
            idle_secs: 0.0,
        }
    }

    fn clear_ring(&mut self) {
        self.ring.fill(0.0);
        self.ring_pos = 0;
    }

    fn reset(&mut self) {
        self.clear_ring();
        self.power.fill(0.0);
        self.raw_bands.fill(0.0);
        self.smoothed.fill(0.0);
        self.ref_db = REF_DB_INIT;
        self.idle_secs = 0.0;
    }

    #[inline]
    fn push_sample(&mut self, sample: f32) {
        self.ring[self.ring_pos] = sample;
        self.ring_pos = (self.ring_pos + 1) & (FFT_SIZE - 1);
    }

    fn push_zeros(&mut self, count: usize) {
        if count >= FFT_SIZE {
            self.clear_ring();
            return;
        }
        for _ in 0..count {
            self.push_sample(0.0);
        }
    }

    fn process_audio(&mut self, sample_rate: u32, dt: f32) {
        self.idle_secs = 0.0;
        self.fft
            .power_spectrum_ring(&self.ring, self.ring_pos, &mut self.power);
        map_bins_to_bands(&self.power, sample_rate, &mut self.raw_bands);

        let mut band_db = [NOISE_FLOOR_DB - 20.0; INTERNAL_BANDS];
        let mut frame_peak_db = f32::NEG_INFINITY;
        for (dst, &p) in band_db.iter_mut().zip(self.raw_bands.iter()) {
            let db = 10.0 * p.max(1e-12).log10();
            *dst = db;
            if db > frame_peak_db {
                frame_peak_db = db;
            }
        }

        // Adapt reference ceiling only when real audio is above the noise floor.
        if frame_peak_db > NOISE_FLOOR_DB + 6.0 {
            let target_ref = frame_peak_db.clamp(REF_DB_MIN, REF_DB_MAX);
            let tau = if target_ref > self.ref_db {
                TAU_AGC_UP_SECS
            } else {
                TAU_AGC_DOWN_SECS
            };
            let alpha = 1.0 - (-dt / tau).exp();
            self.ref_db = (self.ref_db + alpha * (target_ref - self.ref_db))
                .clamp(REF_DB_MIN, REF_DB_MAX);
        }

        let floor_db = (self.ref_db - DYNAMIC_RANGE_DB).max(NOISE_FLOOR_DB);
        let inv_span = 1.0 / (self.ref_db - floor_db).max(1.0);

        let mut targets = [0.0f32; INTERNAL_BANDS];
        for (t, &db) in targets.iter_mut().zip(band_db.iter()) {
            if db > NOISE_FLOOR_DB {
                *t = ((db - floor_db) * inv_span).clamp(0.0, 1.0);
            }
        }
        self.smooth_toward(&targets, dt);
    }

    fn process_silence(&mut self, dt: f32) {
        self.idle_secs += dt;
        // Wait past brief WASAPI packet jitter before decaying to zero.
        if self.idle_secs < SILENCE_GRACE_SECS {
            return;
        }
        self.clear_ring();
        let zeros = [0.0f32; INTERNAL_BANDS];
        self.smooth_toward(&zeros, dt);
    }

    fn smooth_toward(&mut self, targets: &[f32; INTERNAL_BANDS], dt: f32) {
        let alpha_attack = 1.0 - (-dt / TAU_ATTACK_SECS).exp();
        let alpha_release = 1.0 - (-dt / TAU_RELEASE_SECS).exp();
        for (cur, &target) in self.smoothed.iter_mut().zip(targets.iter()) {
            let alpha = if target > *cur {
                alpha_attack
            } else {
                alpha_release
            };
            let next = *cur + alpha * (target - *cur);
            *cur = if next < ZERO_SNAP_EPS {
                0.0
            } else {
                next.min(1.0)
            };
        }
    }

    fn levels(&self) -> &[f32; INTERNAL_BANDS] {
        &self.smoothed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn _assert_send_sync<T: Send + Sync>() {}

    #[test]
    fn spectrum_is_send_and_sync() {
        _assert_send_sync::<Spectrum>();
    }

    #[test]
    fn parked_spectrum_returns_false_and_drops_cleanly() {
        let spectrum = Spectrum::new();
        let mut out = [1.0f32; 16];
        assert!(!spectrum.read(&mut out));
        assert!(out.iter().all(|&v| v == 0.0));
        spectrum.set_active(false);
        assert!(!spectrum.read(&mut out));
        drop(spectrum);
    }

    #[test]
    fn fft_finds_sine_bin() {
        let mut fft = Fft::new();
        let target_bin = 42usize; // ~984 Hz at 48 kHz
        let mut ring = [0.0f32; FFT_SIZE];
        for (i, s) in ring.iter_mut().enumerate() {
            *s = (TAU * target_bin as f32 * i as f32 / FFT_SIZE as f32).sin();
        }
        let mut power = [0.0f32; NUM_BINS];
        fft.power_spectrum_ring(&ring, 0, &mut power);

        let (peak_bin, &peak_power) = power
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.total_cmp(b.1))
            .unwrap();
        assert_eq!(peak_bin, target_bin);
        assert!(
            (peak_power - 1.0).abs() < 0.05,
            "expected ~1.0 power for full-scale sine, got {peak_power}"
        );
        assert!(power[target_bin + 10] < 1e-4);

        // Also check non-zero ring wraparound produces the same peak bin.
        let mut power_wrapped = [0.0f32; NUM_BINS];
        fft.power_spectrum_ring(&ring, 777, &mut power_wrapped);
        let (wrapped_bin, _) = power_wrapped
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.total_cmp(b.1))
            .unwrap();
        assert_eq!(wrapped_bin, target_bin);
    }

    #[test]
    fn band_mapping_covers_range() {
        let sample_rate = 48_000u32;
        let mut fft = Fft::new();
        let mut peak_band_for_freq = |freq: f32| -> usize {
            let mut ring = [0.0f32; FFT_SIZE];
            for (i, s) in ring.iter_mut().enumerate() {
                *s = (TAU * freq * i as f32 / sample_rate as f32).sin();
            }
            let mut power = [0.0f32; NUM_BINS];
            fft.power_spectrum_ring(&ring, 0, &mut power);
            let mut bands = [0.0f32; 32];
            map_bins_to_bands(&power, sample_rate, &mut bands);
            let (idx, &val) = bands
                .iter()
                .enumerate()
                .max_by(|a, b| a.1.total_cmp(b.1))
                .unwrap();
            assert!(val > 0.2, "expected clear peak at {freq} Hz, got {val}");
            idx
        };

        let low = peak_band_for_freq(50.0);
        let mid = peak_band_for_freq(1_000.0);
        let high = peak_band_for_freq(12_000.0);

        assert!(low <= 3, "50 Hz should land in lowest bands, got {low}");
        assert!(
            (14..=20).contains(&mid),
            "1 kHz should land near middle, got {mid}"
        );
        assert!(high >= 28, "12 kHz should land in highest bands, got {high}");
        assert!(low < mid && mid < high);

        // Edge cases: empty slice & low sample rate must not panic.
        let zeros = [0.0f32; NUM_BINS];
        map_bins_to_bands(&zeros, sample_rate, &mut []);
        let mut small = [1.0f32; 8];
        map_bins_to_bands(&zeros, 8_000, &mut small);
        assert!(small.iter().all(|&v| v == 0.0));
    }

    #[test]
    fn smoothing_attacks_fast_and_decays_to_zero() {
        let mut proc = SpectrumProcessor::new();
        let sample_rate = 48_000u32;

        // Feed a 1 kHz tone for 5 ticks (50 ms).
        let mut phase = 0usize;
        for _ in 0..5 {
            for _ in 0..480 {
                let s = 0.5 * (TAU * 1_000.0 * phase as f32 / sample_rate as f32).sin();
                proc.push_sample(s);
                phase += 1;
            }
            proc.process_audio(sample_rate, 0.01);
        }
        let peak_after_attack = proc.levels().iter().copied().fold(0.0f32, f32::max);
        assert!(
            peak_after_attack > 0.7,
            "fast attack should reach >0.7 in 50 ms, got {peak_after_attack}"
        );

        // Simulate WASAPI loopback silence (no packets delivered): must decay monotonically to 0.
        let mut prev = peak_after_attack;
        for step in 0..200 {
            proc.process_silence(0.01);
            let cur = proc.levels().iter().copied().fold(0.0f32, f32::max);
            assert!(
                cur <= prev + 1e-6,
                "levels must not rise during silence at step {step}: {cur} > {prev}"
            );
            prev = cur;
        }
        assert_eq!(prev, 0.0, "levels must decay completely to 0.0");
    }

    #[test]
    fn agc_normalizes_quiet_and_loud_without_noise_flicker() {
        let sample_rate = 48_000u32;

        let run_tone = |amp: f32, ticks: usize| -> f32 {
            let mut proc = SpectrumProcessor::new();
            let mut phase = 0usize;
            for _ in 0..ticks {
                for _ in 0..480 {
                    let s = amp * (TAU * 1_000.0 * phase as f32 / sample_rate as f32).sin();
                    proc.push_sample(s);
                    phase += 1;
                }
                proc.process_audio(sample_rate, 0.01);
            }
            proc.levels().iter().copied().fold(0.0f32, f32::max)
        };

        let loud = run_tone(0.5, 100); // ~ -6 dBFS
        let quiet = run_tone(0.025, 350); // ~ -32 dBFS, after AGC settles
        let noise_floor = run_tone(1e-4, 200); // ~ -80 dBFS

        assert!(loud > 0.8, "loud signal should be high, got {loud}");
        assert!(quiet > 0.65, "quiet signal should adapt up nicely, got {quiet}");
        assert_eq!(
            noise_floor, 0.0,
            "sub-noise-floor signal must stay 0.0 without flicker"
        );
    }

    #[test]
    fn decode_formats_and_bad_format_safety() {
        // Stereo f32 with NaN sanitization
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&0.5f32.to_le_bytes());
        bytes.extend_from_slice(&(-0.25f32).to_le_bytes());
        bytes.extend_from_slice(&f32::NAN.to_le_bytes());
        bytes.extend_from_slice(&0.4f32.to_le_bytes());
        let fmt_f32 = MixFormat {
            sample_rate: 48_000,
            channels: 2,
            block_align: 8,
            kind: SampleKind::F32,
        };
        let mut out = Vec::new();
        decode_frames(&bytes, fmt_f32, |s| out.push(s));
        assert_eq!(out.len(), 2);
        assert!((out[0] - 0.125).abs() < 1e-6);
        assert!((out[1] - 0.2).abs() < 1e-6);

        // 24-bit PCM mono: +0.5 and -1.0
        let i24_bytes = [0x00, 0x00, 0x40, 0x00, 0x00, 0x80];
        let fmt_i24 = MixFormat {
            sample_rate: 48_000,
            channels: 1,
            block_align: 3,
            kind: SampleKind::I24,
        };
        out.clear();
        decode_frames(&i24_bytes, fmt_i24, |s| out.push(s));
        assert_eq!(out.len(), 2);
        assert!((out[0] - 0.5).abs() < 1e-5);
        assert!((out[1] + 1.0).abs() < 1e-5);

        // 16-bit PCM 4-channel downmix
        let mut i16_bytes = Vec::new();
        for v in [16_384i16, 16_384, -16_384, 16_384] {
            i16_bytes.extend_from_slice(&v.to_le_bytes());
        }
        let fmt_i16 = MixFormat {
            sample_rate: 44_100,
            channels: 4,
            block_align: 8,
            kind: SampleKind::I16,
        };
        out.clear();
        decode_frames(&i16_bytes, fmt_i16, |s| out.push(s));
        assert_eq!(out.len(), 1);
        assert!((out[0] - 0.25).abs() < 1e-4);

        // Bad WAVEFORMATEX inputs must return None, never panic.
        assert!(unsafe { parse_mix_format(ptr::null()) }.is_none());
        let bad_zero_ch = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_PCM as u16,
            nChannels: 0,
            nSamplesPerSec: 48_000,
            nAvgBytesPerSec: 0,
            nBlockAlign: 4,
            wBitsPerSample: 16,
            cbSize: 0,
        };
        assert!(unsafe { parse_mix_format(&bad_zero_ch) }.is_none());

        let bad_truncated_ext = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_EXTENSIBLE,
            nChannels: 2,
            nSamplesPerSec: 48_000,
            nAvgBytesPerSec: 384_000,
            nBlockAlign: 8,
            wBitsPerSample: 32,
            cbSize: 4, // too small for WAVEFORMATEXTENSIBLE
        };
        assert!(unsafe { parse_mix_format(&bad_truncated_ext) }.is_none());

        let valid_ext = WAVEFORMATEXTENSIBLE {
            Format: WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_EXTENSIBLE,
                nChannels: 6,
                nSamplesPerSec: 48_000,
                nAvgBytesPerSec: 48_000 * 24,
                nBlockAlign: 24,
                wBitsPerSample: 32,
                cbSize: 22,
            },
            Samples: unsafe { std::mem::zeroed() },
            dwChannelMask: 0x3F,
            SubFormat: KSDATAFORMAT_SUBTYPE_IEEE_FLOAT,
        };
        let parsed = unsafe { parse_mix_format(&valid_ext.Format) }.unwrap();
        assert_eq!(parsed.channels, 6);
        assert_eq!(parsed.sample_rate, 48_000);
        assert_eq!(parsed.kind, SampleKind::F32);
    }

    #[test]
    fn resample_preserves_constants_and_bounds() {
        let src = [0.6f32; INTERNAL_BANDS];
        for len in [0, 1, 16, 24, 32, 64, 96] {
            let mut dst = vec![0.0f32; len];
            resample_bands(&src, &mut dst);
            for &v in &dst {
                assert!((v - 0.6).abs() < 1e-5, "len={len}: expected 0.6, got {v}");
            }
        }
    }

    #[test]
    #[ignore]
    fn live_loopback_capture() {
        let spectrum = Spectrum::new();
        let mut bands = [0.0f32; 32];
        assert!(!spectrum.read(&mut bands), "inactive spectrum must return false");

        spectrum.set_active(true);
        let start = Instant::now();
        let mut device_opened = false;
        let mut max_level = 0.0f32;

        while start.elapsed() < Duration::from_secs(2) {
            if spectrum.read(&mut bands) {
                device_opened = true;
                for &b in &bands {
                    assert!(b.is_finite() && (0.0..=1.0).contains(&b), "out-of-range level {b}");
                    if b > max_level {
                        max_level = b;
                    }
                }
            }
            thread::sleep(Duration::from_millis(20));
        }

        println!("live_loopback_capture: device_opened={device_opened}, max_level={max_level:.4}");

        spectrum.set_active(false);
        assert!(
            !spectrum.read(&mut bands),
            "deactivated spectrum must return false"
        );
    }
}
