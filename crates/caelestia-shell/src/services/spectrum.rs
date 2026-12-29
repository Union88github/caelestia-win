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
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::core::GUID;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK,
    IAudioCaptureClient, IAudioClient, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator,
    WAVE_FORMAT_PCM, WAVEFORMATEX, WAVEFORMATEXTENSIBLE, eConsole, eRender,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize,
};
use windows::Win32::System::Threading::{
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateEventW, CreateWaitableTimerExW, INFINITE,
    SetEvent, SetWaitableTimer, WaitForMultipleObjects, WaitForSingleObject,
};

const FFT_SIZE: usize = 2048;
const NUM_BINS: usize = FFT_SIZE / 2 + 1;
const INTERNAL_BANDS: usize = 64;

const MIN_FREQ_HZ: f32 = 40.0;
const MAX_FREQ_HZ: f32 = 14_000.0;

const NOISE_FLOOR_DB: f32 = -70.0;
const DYNAMIC_RANGE_DB: f32 = 36.0;
const HEADROOM_DB: f32 = 2.0;
const REF_DB_INIT: f32 = -18.0;
const REF_DB_MIN: f32 = -38.0;
const REF_DB_MAX: f32 = 0.0;

const TAU_ATTACK_SECS: f32 = 0.012;
const TAU_RELEASE_SECS: f32 = 0.085;
const TAU_AGC_UP_SECS: f32 = 0.20;
const TAU_AGC_DOWN_SECS: f32 = 2.2;
const SILENCE_GRACE_SECS: f32 = 0.035;
const ZERO_SNAP_EPS: f32 = 1e-4;

const TICK_INTERVAL: Duration = Duration::from_millis(10);
const SILENCE_TICK_INTERVAL: Duration = Duration::from_millis(25);
const DEVICE_CHECK_INTERVAL: Duration = Duration::from_secs(1);
const RETRY_INTERVAL: Duration = Duration::from_millis(500);
const LOOPBACK_BUFFER_HNS: i64 = 1_000_000; // 100 ms in 100-ns units
const MAX_PACKETS_PER_TICK: usize = 32;
const TIMER_ALL_ACCESS: u32 = 0x001F_0003;

const WAVE_FORMAT_IEEE_FLOAT: u16 = 0x0003;
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
const KSDATAFORMAT_SUBTYPE_PCM: GUID = GUID::from_u128(0x00000001_0000_0010_8000_00aa00389b71);
const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: GUID =
    GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);

struct OwnedHandle(isize);

impl OwnedHandle {
    #[inline]
    fn raw(&self) -> HANDLE {
        HANDLE(self.0 as *mut c_void)
    }

    #[inline]
    fn is_valid(&self) -> bool {
        self.0 != 0
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if self.0 != 0 {
            unsafe {
                let _ = CloseHandle(self.raw());
            }
        }
    }
}

struct PublishedBands {
    current: [f32; INTERNAL_BANDS],
    peak_since_read: [f32; INTERNAL_BANDS],
    has_peak: bool,
}

impl PublishedBands {
    fn zero() -> Self {
        Self {
            current: [0.0; INTERNAL_BANDS],
            peak_since_read: [0.0; INTERNAL_BANDS],
            has_peak: false,
        }
    }

    fn publish(&mut self, levels: &[f32; INTERNAL_BANDS]) {
        self.current = *levels;
        if self.has_peak {
            for (p, &v) in self.peak_since_read.iter_mut().zip(levels.iter()) {
                if v > *p {
                    *p = v;
                }
            }
        } else {
            self.peak_since_read = *levels;
            self.has_peak = true;
        }
    }

    fn take(&mut self) -> [f32; INTERNAL_BANDS] {
        let out = if self.has_peak {
            self.peak_since_read
        } else {
            self.current
        };
        self.peak_since_read = self.current;
        self.has_peak = false;
        out
    }

    fn clear(&mut self) {
        self.current.fill(0.0);
        self.peak_since_read.fill(0.0);
        self.has_peak = false;
    }
}

struct Shared {
    active: AtomicBool,
    shutdown: AtomicBool,
    capturing: AtomicBool,
    wake_event: OwnedHandle,
    bands: Mutex<PublishedBands>,
}

impl Shared {
    #[inline]
    fn signal_wake(&self) {
        if self.wake_event.is_valid() {
            unsafe {
                let _ = SetEvent(self.wake_event.raw());
            }
        }
    }
}

pub struct Spectrum {
    shared: Arc<Shared>,
    worker: Option<JoinHandle<()>>,
}

impl Spectrum {
    /// Starts the worker thread parked (no audio client, no CPU) until activated.
    pub fn new() -> Self {
        let wake_raw = unsafe { CreateEventW(None, false, false, None) }
            .map(|h| h.0 as isize)
            .unwrap_or(0);
        let shared = Arc::new(Shared {
            active: AtomicBool::new(false),
            shutdown: AtomicBool::new(false),
            capturing: AtomicBool::new(false),
            wake_event: OwnedHandle(wake_raw),
            bands: Mutex::new(PublishedBands::zero()),
        });
        let worker_shared = Arc::clone(&shared);
        let worker = if shared.wake_event.is_valid() {
            thread::Builder::new()
                .name("spectrum".into())
                .spawn(move || worker_main(worker_shared))
                .ok()
        } else {
            None
        };
        Self { shared, worker }
    }

    /// Start or stop capturing. Called every UI frame, so it must be very cheap when unchanged.
    pub fn set_active(&self, active: bool) {
        if self.shared.active.swap(active, Ordering::AcqRel) != active {
            self.shared.signal_wake();
        }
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
        let snapshot = self
            .shared
            .bands
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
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
        self.shared.shutdown.store(true, Ordering::Release);
        self.shared.active.store(false, Ordering::Release);
        self.shared.signal_wake();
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
    device_id: Option<String>,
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
    fn open(enumerator: &IMMDeviceEnumerator, need_device_id: bool) -> Option<Self> {
        let device: IMMDevice =
            unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole).ok()? };
        let device_id = if need_device_id {
            Some(read_device_id(&device)?)
        } else {
            None
        };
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

fn read_device_id(device: &IMMDevice) -> Option<String> {
    unsafe { super::audio::take_co_task_pwstr(device.GetId().ok()?) }
}

fn default_device_id(enumerator: &IMMDeviceEnumerator) -> Option<String> {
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
    let (channels, sample_rate, bits, block_align) = (
        wfx.nChannels as usize,
        wfx.nSamplesPerSec,
        wfx.wBitsPerSample,
        wfx.nBlockAlign as usize,
    );
    if channels == 0
        || !(8_000..=768_000).contains(&sample_rate)
        || bits == 0
        || bits % 8 != 0
        || block_align < channels.checked_mul((bits / 8) as usize)?
    {
        return None;
    }
    let format_tag = wfx.wFormatTag;
    let is_float = match format_tag {
        t if t == WAVE_FORMAT_PCM as u16 => false,
        WAVE_FORMAT_IEEE_FLOAT => true,
        WAVE_FORMAT_EXTENSIBLE => {
            if (wfx.cbSize as usize) < size_of::<WAVEFORMATEXTENSIBLE>() - size_of::<WAVEFORMATEX>() {
                return None;
            }
            let sub = unsafe { ptr::read_unaligned(pwfx.cast::<WAVEFORMATEXTENSIBLE>()) }.SubFormat;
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
    Some(MixFormat { sample_rate, channels, block_align, kind })
}

fn decode_frames(bytes: &[u8], fmt: MixFormat, mut push: impl FnMut(f32)) {
    let bps = fmt.kind.bytes_per_sample();
    if fmt.channels == 0 || fmt.block_align < fmt.channels.saturating_mul(bps) {
        return;
    }
    let skip = (bytes.len() / fmt.block_align).saturating_sub(FFT_SIZE);
    let inv_ch = 1.0 / fmt.channels as f32;
    let sane = |v: f32| if v.is_finite() { v } else { 0.0 };
    for frame in bytes[skip * fmt.block_align..].chunks_exact(fmt.block_align) {
        let data = &frame[..fmt.channels * bps];
        let sum: f32 = match fmt.kind {
            SampleKind::F32 => data.as_chunks::<4>().0.iter().map(|&b| sane(f32::from_le_bytes(b))).sum(),
            SampleKind::F64 => data.as_chunks::<8>().0.iter().map(|&b| sane(f64::from_le_bytes(b) as f32)).sum(),
            SampleKind::U8 => data.iter().map(|&b| (b as f32 - 128.0) / 128.0).sum(),
            SampleKind::I16 => data.as_chunks::<2>().0.iter().map(|&b| i16::from_le_bytes(b) as f32 / 32_768.0).sum(),
            SampleKind::I24 => data
                .as_chunks::<3>()
                .0
                .iter()
                .map(|&[b0, b1, b2]| {
                    ((b0 as i32) | ((b1 as i32) << 8) | (((b2 as i8) as i32) << 16)) as f32 / 8_388_608.0
                })
                .sum(),
            SampleKind::I32 => data.as_chunks::<4>().0.iter().map(|&b| i32::from_le_bytes(b) as f32 / 2_147_483_648.0).sum(),
        };
        push(sum * inv_ch);
    }
}

/// Drains available WASAPI packets into `processor`.
/// Returns `Ok(true)` if any non-silent audio sample arrived, `Ok(false)` on pure silence
/// (no packets or only `AUDCLNT_BUFFERFLAGS_SILENT` / all-zero samples), or `Err(())`
/// if the capture stream failed / was invalidated and must be reopened.
fn drain_session(session: &CaptureSession, processor: &mut SpectrumProcessor) -> Result<bool, ()> {
    let mut has_signal = false;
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
                decode_frames(slice, session.format, |s| {
                    if s.abs() > 1e-6 {
                        has_signal = true;
                    }
                    processor.push_sample(s);
                });
            }
        }

        let release_res = unsafe { session.capture.ReleaseBuffer(frames) };
        if release_res.is_err() {
            return Err(());
        }
        if frames == 0 {
            break;
        }
    }

    Ok(has_signal)
}

fn wait_while_parked(shared: &Shared) -> bool {
    loop {
        if shared.shutdown.load(Ordering::Acquire) {
            return false;
        }
        if shared.active.load(Ordering::Acquire) {
            return true;
        }
        unsafe {
            let _ = WaitForSingleObject(shared.wake_event.raw(), INFINITE);
        }
    }
}

/// High-resolution waitable sleep (sub-ms precision without global `timeBeginPeriod(1)`),
/// waking immediately when deactivated or shutting down.
fn sleep_while_active(shared: &Shared, hi_res_timer: &OwnedHandle, dur: Duration) -> bool {
    if !shared.active.load(Ordering::Acquire) || shared.shutdown.load(Ordering::Acquire) {
        return false;
    }
    let due_100ns = -((dur.as_nanos() / 100).max(1) as i64);
    let waited = hi_res_timer.is_valid()
        && unsafe { SetWaitableTimer(hi_res_timer.raw(), &due_100ns, 0, None, None, false) }.is_ok();
    if waited {
        let handles = [shared.wake_event.raw(), hi_res_timer.raw()];
        unsafe {
            let _ = WaitForMultipleObjects(&handles, false, INFINITE);
        }
    } else {
        unsafe {
            let _ = WaitForSingleObject(shared.wake_event.raw(), dur.as_millis().max(1) as u32);
        }
    }
    shared.active.load(Ordering::Acquire) && !shared.shutdown.load(Ordering::Acquire)
}

fn clear_published(shared: &Shared) {
    shared.capturing.store(false, Ordering::Release);
    shared
        .bands
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
}

fn worker_main(shared: Arc<Shared>) {
    let _com = if unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok() {
        ComGuard
    } else {
        return;
    };

    let hi_res_timer = OwnedHandle(
        unsafe {
            CreateWaitableTimerExW(
                None,
                None,
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS,
            )
        }
        .map(|h| h.0 as isize)
        .unwrap_or(0),
    );

    while wait_while_parked(&shared) {
        // Allocate FFT/ring/power buffers (~44 KB) only while actively capturing.
        let mut processor = SpectrumProcessor::new();
        let mut enumerator: Option<IMMDeviceEnumerator> = None;
        let mut session: Option<CaptureSession> = None;
        let mut last_tick = Instant::now();
        let mut last_device_check = Instant::now();
        let mut last_device_gen = super::audio::output_device_generation();
        let mut consecutive_errors = 0u32;

        while shared.active.load(Ordering::Acquire) && !shared.shutdown.load(Ordering::Acquire) {
            if enumerator.is_none() {
                enumerator =
                    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok() };
            }

            if session.is_none() {
                let cur_gen = super::audio::output_device_generation();
                session = enumerator
                    .as_ref()
                    .and_then(|e| CaptureSession::open(e, cur_gen.is_none()));
                if session.is_some() {
                    shared.capturing.store(true, Ordering::Release);
                    last_tick = Instant::now();
                    last_device_check = Instant::now();
                    last_device_gen = cur_gen;
                } else {
                    clear_published(&shared);
                    processor.reset();
                    enumerator = None;
                    if !sleep_while_active(&shared, &hi_res_timer, RETRY_INTERVAL) {
                        break;
                    }
                    continue;
                }
            }

            // Reopen immediately when Core Audio reports a default render endpoint change.
            // Fall back to a 1 s ID check only if the Core Audio notification client is absent.
            let device_changed = if let Some(cur_gen) = super::audio::output_device_generation() {
                last_device_gen != Some(cur_gen)
            } else if last_device_check.elapsed() >= DEVICE_CHECK_INTERVAL {
                last_device_check = Instant::now();
                match (
                    enumerator.as_ref().and_then(default_device_id),
                    session.as_ref().and_then(|s| s.device_id.as_deref()),
                ) {
                    (Some(cur_id), Some(old_id)) => cur_id != old_id,
                    (None, Some(_)) => true,
                    _ => false,
                }
            } else {
                false
            };
            if device_changed {
                session = None;
                processor.clear_ring();
                consecutive_errors = 0;
                continue;
            }

            let drain_res = session
                .as_ref()
                .map(|s| drain_session(s, &mut processor))
                .unwrap_or(Err(()));

            let now = Instant::now();
            let dt = now.duration_since(last_tick).as_secs_f32().clamp(0.001, 0.1);
            last_tick = now;

            match drain_res {
                Ok(has_signal) => {
                    consecutive_errors = 0;
                    let sr = session.as_ref().map(|s| s.format.sample_rate).unwrap_or(48_000);
                    let was_silent = processor.is_idle_zero();
                    if has_signal {
                        processor.process_audio(sr, dt);
                    } else {
                        processor.process_silence(dt);
                    }
                    if has_signal || !was_silent || !processor.is_idle_zero() {
                        shared
                            .bands
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .publish(processor.levels());
                    }
                    let sleep_dur = if !has_signal && processor.is_idle_zero() {
                        SILENCE_TICK_INTERVAL
                    } else {
                        TICK_INTERVAL
                    };
                    if !sleep_while_active(&shared, &hi_res_timer, sleep_dur) {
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
                        if !sleep_while_active(&shared, &hi_res_timer, RETRY_INTERVAL) {
                            break;
                        }
                    }
                }
            }
        }

        // Release all COM audio objects and FFT buffers before parking.
        drop(session);
        drop(enumerator);
        clear_published(&shared);
        drop(processor);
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
        for (i, slot) in fft.window.iter_mut().enumerate() {
            *slot = 0.5 * (1.0 - (TAU * i as f32 / FFT_SIZE as f32).cos());
        }
        for i in 0..(FFT_SIZE / 2) {
            let (s, c) = (TAU * i as f32 / FFT_SIZE as f32).sin_cos();
            fft.twiddle_re[i] = c;
            fft.twiddle_im[i] = -s;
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
        for (dst, (&src, &w)) in self.re.iter_mut().zip(
            ring[ring_pos..].iter().chain(&ring[..ring_pos]).zip(&self.window),
        ) {
            *dst = src * w;
        }
        self.im.fill(0.0);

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

#[derive(Clone, Copy)]
enum BandSpec {
    Interp { k0: u16, k1: u16, frac: f32 },
    Span { k_start: u16, k_end: u16, b0: f32, b1: f32 },
}

impl BandSpec {
    fn build(i: usize, n: usize, f_min: f32, ratio: f32, hz_per_bin: f32) -> Self {
        let (max_idx, max_f) = (NUM_BINS - 1, (NUM_BINS - 1) as f32);
        let b0 = (f_min * ratio.powf(i as f32 / n as f32) / hz_per_bin).clamp(1.0, max_f);
        let b1 = (f_min * ratio.powf((i + 1) as f32 / n as f32) / hz_per_bin).clamp(b0, max_f);
        if b1 - b0 < 1.0 {
            let center = 0.5 * (b0 + b1);
            let k0 = (center.floor() as usize).min(max_idx);
            Self::Interp { k0: k0 as u16, k1: (k0 + 1).min(max_idx) as u16, frac: center - k0 as f32 }
        } else {
            Self::Span {
                k_start: ((b0 - 0.5).floor().max(1.0) as usize).min(max_idx) as u16,
                k_end: ((b1 + 0.5).ceil() as usize).min(max_idx) as u16,
                b0,
                b1,
            }
        }
    }

    #[inline]
    fn eval(self, power: &[f32; NUM_BINS]) -> f32 {
        match self {
            Self::Interp { k0, k1, frac } => power[k0 as usize] * (1.0 - frac) + power[k1 as usize] * frac,
            Self::Span { k_start, k_end, b0, b1 } => power[k_start as usize..=k_end as usize]
                .iter()
                .enumerate()
                .map(|(off, &p)| (b1.min((k_start as usize + off) as f32 + 0.5) - b0.max((k_start as usize + off) as f32 - 0.5)).max(0.0) * p)
                .sum(),
        }
    }
}

fn band_map_params(sample_rate: u32) -> Option<(f32, f32, f32)> {
    let f_max = MAX_FREQ_HZ.min(sample_rate as f32 * 0.49);
    let f_min = MIN_FREQ_HZ.min(f_max * 0.5);
    (sample_rate > 0 && f_min > 0.0 && f_max > f_min)
        .then_some((f_min, f_max / f_min, sample_rate as f32 / FFT_SIZE as f32))
}

#[cfg(test)]
fn map_bins_to_bands(power: &[f32; NUM_BINS], sample_rate: u32, out: &mut [f32]) {
    let Some((f_min, ratio, hz_per_bin)) = band_map_params(sample_rate) else {
        out.fill(0.0);
        return;
    };
    let n = out.len();
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = BandSpec::build(i, n, f_min, ratio, hz_per_bin).eval(power);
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
    band_cache_sr: u32,
    band_specs: Option<[BandSpec; INTERNAL_BANDS]>,
    raw_bands: [f32; INTERNAL_BANDS],
    smoothed: [f32; INTERNAL_BANDS],
    all_zero: bool,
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
            band_cache_sr: 0,
            band_specs: None,
            raw_bands: [0.0; INTERNAL_BANDS],
            smoothed: [0.0; INTERNAL_BANDS],
            all_zero: true,
            ref_db: REF_DB_INIT,
            idle_secs: 0.0,
        }
    }

    fn is_idle_zero(&self) -> bool {
        self.all_zero && self.idle_secs >= SILENCE_GRACE_SECS
    }

    fn ensure_band_specs(&mut self, sample_rate: u32) {
        if self.band_cache_sr == sample_rate {
            return;
        }
        self.band_cache_sr = sample_rate;
        self.band_specs = band_map_params(sample_rate).map(|(f_min, ratio, hz_per_bin)| {
            std::array::from_fn(|i| BandSpec::build(i, INTERNAL_BANDS, f_min, ratio, hz_per_bin))
        });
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
        self.all_zero = true;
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
        self.ensure_band_specs(sample_rate);
        if let Some(specs) = self.band_specs.as_ref() {
            for (slot, &spec) in self.raw_bands.iter_mut().zip(specs.iter()) {
                *slot = spec.eval(&self.power);
            }
        } else {
            self.raw_bands.fill(0.0);
        }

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

        let ceil_db = self.ref_db + HEADROOM_DB;
        let floor_db = (self.ref_db - DYNAMIC_RANGE_DB).max(NOISE_FLOOR_DB);
        let inv_span = 1.0 / (ceil_db - floor_db).max(1.0);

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
        if self.idle_secs < SILENCE_GRACE_SECS || self.all_zero {
            return;
        }
        self.clear_ring();
        self.smooth_toward(&[0.0; INTERNAL_BANDS], dt);
    }

    fn smooth_toward(&mut self, targets: &[f32; INTERNAL_BANDS], dt: f32) {
        let alpha_attack = 1.0 - (-dt / TAU_ATTACK_SECS).exp();
        let alpha_release = 1.0 - (-dt / TAU_RELEASE_SECS).exp();
        let mut any_nonzero = false;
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
                any_nonzero = true;
                next.min(1.0)
            };
        }
        self.all_zero = !any_nonzero;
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
        let ring: [f32; FFT_SIZE] = std::array::from_fn(|i| (TAU * target_bin as f32 * i as f32 / FFT_SIZE as f32).sin());
        let peak_bin = |fft: &mut Fft, pos| {
            let mut power = [0.0f32; NUM_BINS];
            fft.power_spectrum_ring(&ring, pos, &mut power);
            let (bin, &val) = power.iter().enumerate().max_by(|a, b| a.1.total_cmp(b.1)).unwrap();
            (bin, val, power[target_bin + 10])
        };
        let (bin, val, leakage) = peak_bin(&mut fft, 0);
        assert_eq!(bin, target_bin);
        assert!((val - 1.0).abs() < 0.05, "expected ~1.0 power for full-scale sine, got {val}");
        assert!(leakage < 1e-4);
        assert_eq!(peak_bin(&mut fft, 777).0, target_bin);
    }

    #[test]
    fn band_mapping_covers_range() {
        let sample_rate = 48_000u32;
        let mut fft = Fft::new();
        let mut peak_band_for_freq = |freq: f32| -> usize {
            let ring: [f32; FFT_SIZE] = std::array::from_fn(|i| (TAU * freq * i as f32 / sample_rate as f32).sin());
            let mut power = [0.0f32; NUM_BINS];
            fft.power_spectrum_ring(&ring, 0, &mut power);
            let mut bands = [0.0f32; 32];
            map_bins_to_bands(&power, sample_rate, &mut bands);
            let (idx, &val) = bands.iter().enumerate().max_by(|a, b| a.1.total_cmp(b.1)).unwrap();
            assert!(val > 0.2, "expected clear peak at {freq} Hz, got {val}");
            idx
        };
        let (low, mid, high) = (peak_band_for_freq(50.0), peak_band_for_freq(1_000.0), peak_band_for_freq(12_000.0));
        assert!(low <= 3 && (14..=20).contains(&mid) && high >= 28 && low < mid && mid < high, "low={low} mid={mid} high={high}");
        let zeros = [0.0f32; NUM_BINS];
        map_bins_to_bands(&zeros, sample_rate, &mut []);
        let mut small = [1.0f32; 8];
        map_bins_to_bands(&zeros, 8_000, &mut small);
        assert!(small.iter().all(|&v| v == 0.0));
    }

    #[test]
    fn smoothing_attacks_fast_and_decays_to_zero() {
        let (mut proc, sr, mut phase) = (SpectrumProcessor::new(), 48_000u32, 0usize);
        for _ in 0..5 {
            for _ in 0..480 {
                proc.push_sample(0.5 * (TAU * 1_000.0 * phase as f32 / sr as f32).sin());
                phase += 1;
            }
            proc.process_audio(sr, 0.01);
        }
        let mut prev = proc.levels().iter().copied().fold(0.0f32, f32::max);
        assert!(prev > 0.7, "fast attack should reach >0.7 in 50 ms, got {prev}");
        for step in 0..200 {
            proc.process_silence(0.01);
            let cur = proc.levels().iter().copied().fold(0.0f32, f32::max);
            assert!(cur <= prev + 1e-6, "levels must not rise during silence at step {step}: {cur} > {prev}");
            prev = cur;
        }
        assert_eq!(prev, 0.0, "levels must decay completely to 0.0");
    }

    #[test]
    fn agc_normalizes_quiet_and_loud_without_noise_flicker() {
        let run_tone = |amp: f32, ticks: usize| -> f32 {
            let (mut proc, mut phase) = (SpectrumProcessor::new(), 0usize);
            for _ in 0..ticks {
                for _ in 0..480 {
                    proc.push_sample(amp * (TAU * 1_000.0 * phase as f32 / 48_000.0).sin());
                    phase += 1;
                }
                proc.process_audio(48_000, 0.01);
            }
            proc.levels().iter().copied().fold(0.0f32, f32::max)
        };
        let (loud, quiet, noise_floor) = (run_tone(0.5, 100), run_tone(0.025, 350), run_tone(1e-4, 200));
        assert!(loud > 0.8 && quiet > 0.65 && noise_floor == 0.0, "loud={loud} quiet={quiet} noise={noise_floor}");
    }

    #[test]
    fn decode_formats_and_bad_format_safety() {
        let mut out = Vec::new();
        let fmt_f32 = MixFormat { sample_rate: 48_000, channels: 2, block_align: 8, kind: SampleKind::F32 };
        let bytes: Vec<u8> = [0.5f32, -0.25, f32::NAN, 0.4].into_iter().flat_map(f32::to_le_bytes).collect();
        decode_frames(&bytes, fmt_f32, |s| out.push(s));
        assert_eq!(out.len(), 2);
        assert!((out[0] - 0.125).abs() < 1e-6 && (out[1] - 0.2).abs() < 1e-6);

        // 24-bit PCM mono: +0.5, -1.0, +full-scale (non-zero low/mid bytes), -1 LSB, arbitrary sample
        let fmt_i24 = MixFormat { sample_rate: 48_000, channels: 1, block_align: 3, kind: SampleKind::I24 };
        out.clear();
        decode_frames(
            &[
                0x00, 0x00, 0x40,
                0x00, 0x00, 0x80,
                0xFF, 0xFF, 0x7F,
                0xFF, 0xFF, 0xFF,
                0x12, 0x34, 0x56,
            ],
            fmt_i24,
            |s| out.push(s),
        );
        assert_eq!(out.len(), 5);
        assert!((out[0] - 0.5).abs() < 1e-5 && (out[1] + 1.0).abs() < 1e-5);
        assert!((out[2] - (8_388_607.0 / 8_388_608.0)).abs() < 1e-6);
        assert!((out[3] - (-1.0 / 8_388_608.0)).abs() < 1e-6);
        assert!((out[4] - (0x56_3412 as f32 / 8_388_608.0)).abs() < 1e-6);

        // 16-bit PCM 4-channel downmix
        let fmt_i16 = MixFormat { sample_rate: 44_100, channels: 4, block_align: 8, kind: SampleKind::I16 };
        let i16_bytes: Vec<u8> = [16_384i16, 16_384, -16_384, 16_384].into_iter().flat_map(i16::to_le_bytes).collect();
        out.clear();
        decode_frames(&i16_bytes, fmt_i16, |s| out.push(s));
        assert_eq!(out.len(), 1);
        assert!((out[0] - 0.25).abs() < 1e-4);

        // Bad WAVEFORMATEX inputs must return None, never panic.
        assert!(unsafe { parse_mix_format(ptr::null()) }.is_none());
        let wfx = |tag, ch, align, bits, cb| WAVEFORMATEX {
            wFormatTag: tag, nChannels: ch, nSamplesPerSec: 48_000,
            nAvgBytesPerSec: 48_000 * align as u32, nBlockAlign: align, wBitsPerSample: bits, cbSize: cb,
        };
        assert!(unsafe { parse_mix_format(&wfx(WAVE_FORMAT_PCM as u16, 0, 4, 16, 0)) }.is_none());
        assert!(unsafe { parse_mix_format(&wfx(WAVE_FORMAT_EXTENSIBLE, 2, 8, 32, 4)) }.is_none());
        let valid_ext = WAVEFORMATEXTENSIBLE {
            Format: wfx(WAVE_FORMAT_EXTENSIBLE, 6, 24, 32, 22),
            Samples: unsafe { std::mem::zeroed() },
            dwChannelMask: 0x3F,
            SubFormat: KSDATAFORMAT_SUBTYPE_IEEE_FLOAT,
        };
        let parsed = unsafe { parse_mix_format(&valid_ext.Format) }.unwrap();
        assert_eq!((parsed.channels, parsed.sample_rate, parsed.kind), (6, 48_000, SampleKind::F32));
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
    fn peak_latch_preserves_transient_between_reads() {
        let mut pub_bands = PublishedBands::zero();
        let mut spike = [0.0f32; INTERNAL_BANDS];
        spike[4] = 0.92;
        pub_bands.publish(&spike);
        let mut settled = [0.0f32; INTERNAL_BANDS];
        settled[4] = 0.28;
        pub_bands.publish(&settled);

        let first = pub_bands.take();
        assert!((first[4] - 0.92).abs() < 1e-6, "transient peak must be latched");
        let second = pub_bands.take();
        assert!((second[4] - 0.28).abs() < 1e-6, "subsequent read should reflect current level");
    }

    #[test]
    fn hi_res_timer_wakes_near_tick_interval_and_on_deactivate() {
        let wake_raw = unsafe { CreateEventW(None, false, false, None) }
            .map(|h| h.0 as isize)
            .expect("CreateEventW");
        let timer = OwnedHandle(
            unsafe {
                CreateWaitableTimerExW(
                    None,
                    None,
                    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                    TIMER_ALL_ACCESS,
                )
            }
            .map(|h| h.0 as isize)
            .unwrap_or(0),
        );
        assert!(timer.is_valid(), "Windows 10 1803+/11 high-resolution waitable timer should succeed");
        let shared = Arc::new(Shared {
            active: AtomicBool::new(true),
            shutdown: AtomicBool::new(false),
            capturing: AtomicBool::new(false),
            wake_event: OwnedHandle(wake_raw),
            bands: Mutex::new(PublishedBands::zero()),
        });

        // 10 ticks at 10 ms should complete far faster than 10 × 15.6 ms coarse ticks (156 ms).
        let t0 = Instant::now();
        for _ in 0..10 {
            assert!(sleep_while_active(&shared, &timer, TICK_INTERVAL));
        }
        let elapsed = t0.elapsed();
        assert!(
            elapsed >= Duration::from_millis(85) && elapsed < Duration::from_millis(145),
            "expected ~100ms for 10x10ms hi-res ticks, got {elapsed:?}"
        );

        // Deactivating during a long sleep must wake immediately.
        let s2 = Arc::clone(&shared);
        let t1 = Instant::now();
        let waker = thread::spawn(move || {
            thread::sleep(Duration::from_millis(15));
            s2.active.store(false, Ordering::Release);
            s2.signal_wake();
        });
        assert!(!sleep_while_active(&shared, &timer, Duration::from_secs(5)));
        assert!(t1.elapsed() < Duration::from_millis(250));
        waker.join().unwrap();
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
