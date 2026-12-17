//! Microphone capture and brain-voice playback for the Windows shell.
//! Both sides are 24 kHz mono PCM16, the layout the brain already uses.
//!
//! The conversion and the bounded mic queue are pure. The device read and
//! the speaker write are WASAPI and only run on Windows.

use std::collections::VecDeque;

/// About two seconds of the 10 ms packets the capture loop queues. While the
/// session thread is inside a command, older chunks are dropped.
pub const MIC_CHUNKS: usize = 200;

/// 40 ms of PCM16 mono at 24 kHz. Longer captures are split on this boundary.
/// A shorter tail is still one chunk: the brain only transcribes after
/// `input.audio.end`, and that end is sent only once a chunk was queued.
pub const PCM_CHUNK: usize = 1920;

/// Push `chunk`. When `queue` already holds `cap` chunks, the oldest is
/// dropped. Returns whether a chunk was dropped.
pub fn push_bounded<T>(queue: &mut VecDeque<T>, cap: usize, chunk: T) -> bool {
    if cap == 0 {
        return true;
    }
    let dropped = queue.len() >= cap;
    if dropped {
        queue.pop_front();
    }
    queue.push_back(chunk);
    dropped
}

/// One microphone chunk and the sequence it was queued under. Sequences
/// increase by one for each chunk the capture loop pushes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MicChunk {
    pub seq: u64,
    pub pcm: Vec<u8>,
}

/// Chunks to send for one Talk-button tick, and whether the utterance ends
/// after them. This does not read a device or the queue. The caller drains
/// and sends.
///
/// `was_down` is the button before this tick and `down` is the button now.
/// A press drops `queued`, because that audio was captured before the button
/// went down. While the button stays down, the chunks are sent. Release sends
/// whatever is left and ends the utterance. While the button stays up, the
/// chunks are discarded so a later press does not send them.
///
/// `queued` is only audio captured before this change. Audio captured after
/// it is not included; [`talk_change`] leaves that in the queue.
pub fn talk_mic(was_down: bool, down: bool, queued: Vec<Vec<u8>>) -> (Vec<Vec<u8>>, bool) {
    match (was_down, down) {
        (true, true) => (queued, false),
        (true, false) => (queued, true),
        (false, _) => (Vec::new(), false),
    }
}

/// Chunks with `seq <= at`, oldest first. Later chunks stay in `queue`.
/// `at` is the last sequence queued when the Talk button changed, so a press
/// the session thread handles late drops only what was already queued then.
fn take_through(queue: &mut VecDeque<MicChunk>, at: u64) -> Vec<Vec<u8>> {
    let mut taken = Vec::new();
    let mut later = VecDeque::new();
    while let Some(chunk) = queue.pop_front() {
        if chunk.seq <= at {
            taken.push(chunk.pcm);
        } else {
            later.push_back(chunk);
        }
    }
    *queue = later;
    taken
}

/// [`talk_mic`] for one button change. `at` is the queue sequence sampled
/// when the button moved. Chunks queued after that stay in `queue`.
pub fn talk_change(was_down: bool, down: bool, at: u64, queue: &mut VecDeque<MicChunk>) -> (Vec<Vec<u8>>, bool) {
    let queued = take_through(queue, at);
    talk_mic(was_down, down, queued)
}

/// A release ends the utterance only after a chunk was actually sent.
/// The brain rejects `input.audio.end` when it has no audio.
pub fn end_if_voiced(end: bool, sent: bool) -> bool {
    end && sent
}

/// One captured mix format, enough to convert a packet to PCM16 mono 24 kHz.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MixFormat {
    pub channels: u16,
    pub rate: u32,
    pub bits: u16,
    pub float: bool,
}

/// `frames` is interleaved. The result is little-endian PCM16, mono, 24 kHz.
pub fn to_pcm16_24k(format: MixFormat, frames: &[u8]) -> Vec<u8> {
    if format.channels == 0 || format.rate == 0 || frames.is_empty() {
        return Vec::new();
    }
    if !format.float && format.bits == 16 && format.channels == 1 && format.rate == 24_000 {
        let usable = frames.len() - frames.len() % 2;
        return frames[..usable].to_vec();
    }
    let width = if format.float { 4 } else { (format.bits / 8) as usize };
    if width == 0 {
        return Vec::new();
    }
    let frame_bytes = width * format.channels as usize;
    if frame_bytes == 0 || frames.len() < frame_bytes {
        return Vec::new();
    }
    let count = frames.len() / frame_bytes;
    let mut mono = Vec::with_capacity(count);
    for i in 0..count {
        let mut sum = 0.0f32;
        for ch in 0..format.channels as usize {
            let at = i * frame_bytes + ch * width;
            sum += sample(&frames[at..at + width], format);
        }
        mono.push(sum / format.channels as f32);
    }
    resample(&mono, format.rate, 24_000)
}

fn sample(bytes: &[u8], format: MixFormat) -> f32 {
    if format.float && bytes.len() >= 4 {
        return f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]).clamp(-1.0, 1.0);
    }
    match format.bits {
        8 => (bytes[0] as f32 - 128.0) / 128.0,
        16 if bytes.len() >= 2 => i16::from_le_bytes([bytes[0], bytes[1]]) as f32 / 32768.0,
        32 if bytes.len() >= 4 => i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as f32 / 2147483648.0,
        _ => 0.0,
    }
}

fn resample(mono: &[f32], from: u32, to: u32) -> Vec<u8> {
    if from == 0 || mono.is_empty() {
        return Vec::new();
    }
    let out_len = ((mono.len() as u64 * u64::from(to)) / u64::from(from)).max(1) as usize;
    let mut out = Vec::with_capacity(out_len * 2);
    for i in 0..out_len {
        let src = ((i as u64 * u64::from(from)) / u64::from(to)) as usize;
        let s = mono[src.min(mono.len() - 1)].clamp(-1.0, 1.0);
        let pcm = (s * 32767.0) as i16;
        out.extend_from_slice(&pcm.to_le_bytes());
    }
    out
}

/// Append `incoming` and take the chunks that should be queued.
///
/// Full `PCM_CHUNK` pieces always leave. `flush` also takes a shorter even
/// tail, so a packet the device just delivered is in the queue before the
/// talk key comes up. Without that tail, a release sees an empty queue, does
/// not send `input.audio.end`, and the brain never transcribes.
pub fn pull_chunks(pending: &mut Vec<u8>, incoming: &[u8], flush: bool) -> Vec<Vec<u8>> {
    pending.extend_from_slice(incoming);
    let mut out = Vec::new();
    while pending.len() >= PCM_CHUNK {
        out.push(pending.drain(..PCM_CHUNK).collect());
    }
    if flush {
        let even = pending.len() & !1;
        if even >= 2 {
            out.push(pending.drain(..even).collect());
        }
    }
    out
}

/// `bytes` is a `WAVEFORMATEX`, plus the extension when `cbSize` says so.
/// `None` when the layout is not PCM or IEEE float we can turn into PCM16.
pub fn mix_format_from_bytes(bytes: &[u8]) -> Option<MixFormat> {
    if bytes.len() < 18 {
        return None;
    }
    let tag = u16::from_le_bytes([bytes[0], bytes[1]]);
    let channels = u16::from_le_bytes([bytes[2], bytes[3]]);
    let rate = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    let bits = u16::from_le_bytes([bytes[14], bytes[15]]);
    let extra = u16::from_le_bytes([bytes[16], bytes[17]]);
    if channels == 0 || rate == 0 || bits == 0 || bits % 8 != 0 {
        return None;
    }
    let float = match tag {
        1 => false,
        3 => true,
        0xFFFE => {
            // WAVEFORMATEXTENSIBLE: SubFormat GUID starts at byte 24. data1
            // is 1 for PCM and 3 for IEEE float.
            if extra < 22 || bytes.len() < 28 {
                return None;
            }
            match u32::from_le_bytes([bytes[24], bytes[25], bytes[26], bytes[27]]) {
                1 => false,
                3 => true,
                _ => return None,
            }
        }
        _ => return None,
    };
    let width = if float { 4 } else { (bits / 8) as usize };
    if width == 0 {
        return None;
    }
    Some(MixFormat { channels, rate, bits, float })
}

/// Read the default microphone until `run` is false. The capture client
/// signals an event when a packet is ready. Each packet is converted to
/// PCM16 mono 24 kHz and queued immediately, including a short tail. A
/// missing device is an error; the shell keeps working.
#[cfg(windows)]
pub fn capture_loop(
    run: std::sync::Arc<std::sync::atomic::AtomicBool>,
    queue: std::sync::Arc<std::sync::Mutex<VecDeque<MicChunk>>>,
) -> Result<(), String> {
    use std::sync::atomic::Ordering;
    use windows::Win32::Media::Audio::{IAudioCaptureClient, IMMDeviceEnumerator, MMDeviceEnumerator, eCapture, eConsole};
    use windows::Win32::System::Com::{CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx};

    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(|e| e.message().to_string())?;
        let device = enumerator.GetDefaultAudioEndpoint(eCapture, eConsole).map_err(|e| e.message().to_string())?;
        // Declared before the client so drop releases the client first. WASAPI
        // still holds this handle until the client is released.
        let event = CaptureEvent::new()?;
        let opened = open_microphone(&device)?;
        opened.client.SetEventHandle(event.handle()).map_err(|e| format!("microphone: {}", e.message()))?;
        let capture: IAudioCaptureClient = opened.client.GetService().map_err(|e| e.message().to_string())?;
        opened.client.Start().map_err(|e| e.message().to_string())?;
        let mut pending = Vec::new();
        let mut next_seq = 0u64;
        let mut failed: Option<String> = None;
        while run.load(Ordering::Relaxed) {
            let packet = match capture.GetNextPacketSize() {
                Ok(packet) => packet,
                Err(e) => {
                    failed = Some(format!("microphone: {}", e.message()));
                    break;
                }
            };
            if packet == 0 {
                // Signaled when a packet is ready. The wait is finite so a
                // cleared `run` flag unblocks the thread, and it is not a poll.
                if !event.wait() {
                    failed = Some("microphone: the capture wait failed".into());
                    break;
                }
                continue;
            }
            let mut data = std::ptr::null_mut();
            let mut frames = 0u32;
            let mut flags = 0u32;
            if capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None).is_err() {
                failed = Some("microphone: could not read a packet".into());
                break;
            }
            // Convert before ReleaseBuffer. The device pointer is only valid until then.
            let pcm = packet_pcm(opened.format, data, frames, flags);
            let _ = capture.ReleaseBuffer(frames);
            // `flush`: a packet shorter than 40 ms is still queued, so releasing
            // Talk can see it and send `input.audio.end`.
            for chunk in pull_chunks(&mut pending, &pcm, true) {
                next_seq = next_seq.saturating_add(1);
                let mut queued = queue.lock().unwrap_or_else(|p| p.into_inner());
                push_bounded(&mut queued, MIC_CHUNKS, MicChunk { seq: next_seq, pcm: chunk });
            }
        }
        let _ = opened.client.Stop();
        if let Some(err) = failed {
            return Err(err);
        }
    }
    Ok(())
}

/// One opened capture stream and the format `GetBuffer` actually returns.
#[cfg(windows)]
struct OpenedMic {
    client: windows::Win32::Media::Audio::IAudioClient,
    format: MixFormat,
}

/// Prefer the device mix format and convert here. Automatic conversion plus
/// the capture event can come back as silence on some endpoints; the mix
/// format is the buffer the engine fills. If that open fails, ask for PCM16
/// mono 24 kHz and let the engine convert.
#[cfg(windows)]
fn open_microphone(device: &windows::Win32::Media::Audio::IMMDevice) -> Result<OpenedMic, String> {
    if let Some(opened) = open_mix(device) {
        return Ok(opened);
    }
    use windows::Win32::Media::Audio::{
        AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, WAVEFORMATEX,
    };
    let wave = WAVEFORMATEX {
        wFormatTag: 1,
        nChannels: 1,
        nSamplesPerSec: 24_000,
        nAvgBytesPerSec: 48_000,
        nBlockAlign: 2,
        wBitsPerSample: 16,
        cbSize: 0,
    };
    let flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY | AUDCLNT_STREAMFLAGS_EVENTCALLBACK;
    let client = open_capture_client(device, &wave, flags, 24_000)?;
    Ok(OpenedMic {
        client,
        format: MixFormat { channels: 1, rate: 24_000, bits: 16, float: false },
    })
}

/// Shared-mode event capture in the endpoint's own mix format.
#[cfg(windows)]
fn open_mix(device: &windows::Win32::Media::Audio::IMMDevice) -> Option<OpenedMic> {
    use windows::Win32::Media::Audio::{AUDCLNT_STREAMFLAGS_EVENTCALLBACK, IAudioClient};
    use windows::Win32::System::Com::{CLSCTX_ALL, CoTaskMemFree};

    unsafe {
        let probe: IAudioClient = device.Activate(CLSCTX_ALL, None).ok()?;
        let ptr = probe.GetMixFormat().ok()?;
        drop(probe);
        if ptr.is_null() {
            return None;
        }
        // Packed WAVEFORMATEX: read the bytes. cbSize is at offset 16.
        let head = std::slice::from_raw_parts(ptr.cast::<u8>(), 18);
        let extra = u16::from_le_bytes([head[16], head[17]]);
        if extra > 256 {
            CoTaskMemFree(Some(ptr.cast()));
            return None;
        }
        let nbytes = 18 + extra as usize;
        let bytes = std::slice::from_raw_parts(ptr.cast::<u8>(), nbytes);
        let format = mix_format_from_bytes(bytes);
        let Some(format) = format else {
            CoTaskMemFree(Some(ptr.cast()));
            return None;
        };
        let opened = open_capture_client(device, ptr, AUDCLNT_STREAMFLAGS_EVENTCALLBACK, format.rate);
        CoTaskMemFree(Some(ptr.cast()));
        Some(OpenedMic { client: opened.ok()?, format })
    }
}

/// PCM16 mono 24 kHz for one captured packet. A silent packet's buffer is
/// undefined, so it becomes zeros of the same duration.
#[cfg(windows)]
fn packet_pcm(format: MixFormat, data: *const u8, frames: u32, flags: u32) -> Vec<u8> {
    use windows::Win32::Media::Audio::AUDCLNT_BUFFERFLAGS_SILENT;

    if frames == 0 || format.rate == 0 || format.channels == 0 {
        return Vec::new();
    }
    if (flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data.is_null() {
        let samples = ((u64::from(frames) * 24_000) / u64::from(format.rate)).max(1) as usize;
        return vec![0u8; samples * 2];
    }
    let width = if format.float { 4 } else { (format.bits / 8) as usize };
    if width == 0 {
        return Vec::new();
    }
    let bytes = frames as usize * width * format.channels as usize;
    if bytes == 0 {
        return Vec::new();
    }
    let slice = unsafe { std::slice::from_raw_parts(data, bytes) };
    to_pcm16_24k(format, slice)
}

/// Auto-reset event passed to `IAudioClient::SetEventHandle`.
#[cfg(windows)]
struct CaptureEvent(windows::Win32::Foundation::HANDLE);

#[cfg(windows)]
impl CaptureEvent {
    /// Upper bound on blocking before `capture_loop` looks at `run` again.
    const WAIT_MS: u32 = 100;

    fn new() -> Result<Self, String> {
        use windows::Win32::Foundation::HANDLE;
        use windows::core::{Error, PCWSTR};

        // The windows crate exports CreateEventW only with Win32_Security.
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn CreateEventW(
                attrs: *const core::ffi::c_void,
                manual_reset: windows::core::BOOL,
                initial_state: windows::core::BOOL,
                name: PCWSTR,
            ) -> HANDLE;
        }

        unsafe {
            // Auto-reset, initially nonsignaled, unnamed. WASAPI requires that.
            let handle = CreateEventW(std::ptr::null(), false.into(), false.into(), PCWSTR::null());
            if handle.is_invalid() {
                return Err(format!("microphone: {}", Error::from_thread().message()));
            }
            Ok(Self(handle))
        }
    }

    fn handle(&self) -> windows::Win32::Foundation::HANDLE {
        self.0
    }

    /// `true` when the event is signaled or the wait times out. `false` when
    /// the wait fails, so the capture loop exits instead of spinning.
    fn wait(&self) -> bool {
        use windows::Win32::Foundation::WAIT_FAILED;
        use windows::Win32::System::Threading::WaitForSingleObject;
        unsafe { WaitForSingleObject(self.0, Self::WAIT_MS) != WAIT_FAILED }
    }
}

#[cfg(windows)]
impl Drop for CaptureEvent {
    fn drop(&mut self) {
        unsafe {
            let _ = windows::Win32::Foundation::CloseHandle(self.0);
        }
    }
}

/// Shared-mode capture client in event mode. `wave` must stay valid until this
/// returns. `rate` is that format's sample rate, used only to align the buffer.
#[cfg(windows)]
fn open_capture_client(
    device: &windows::Win32::Media::Audio::IMMDevice,
    wave: *const windows::Win32::Media::Audio::WAVEFORMATEX,
    flags: u32,
    rate: u32,
) -> Result<windows::Win32::Media::Audio::IAudioClient, String> {
    use windows::Win32::Media::Audio::{AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED, AUDCLNT_SHAREMODE_SHARED, IAudioClient};
    use windows::Win32::System::Com::CLSCTX_ALL;

    // One second, in 100-nanosecond units.
    const BUFFER_100NS: i64 = 10_000_000;

    unsafe {
        let client: IAudioClient = device.Activate(CLSCTX_ALL, None).map_err(|e| e.message().to_string())?;
        match client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, BUFFER_100NS, 0, wave, None) {
            Ok(()) => Ok(client),
            Err(err) if err.code() == AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED => {
                // Event mode only accepts a whole number of device periods.
                // One retry at the aligned length; still the capture event, not a poll.
                let frames = client.GetBufferSize().map_err(|e| format!("microphone: {}", e.message()))?;
                let duration = aligned_buffer_100ns(frames, rate)?;
                drop(client);
                let client: IAudioClient = device.Activate(CLSCTX_ALL, None).map_err(|e| e.message().to_string())?;
                client
                    .Initialize(AUDCLNT_SHAREMODE_SHARED, flags, duration, 0, wave, None)
                    .map_err(|e| format!("microphone: {}", e.message()))?;
                Ok(client)
            }
            Err(err) => Err(format!("microphone: {}", err.message())),
        }
    }
}

/// `frames` at `rate`, in 100-nanosecond units, rounded to the nearest sample.
#[cfg(windows)]
fn aligned_buffer_100ns(frames: u32, rate: u32) -> Result<i64, String> {
    if frames == 0 || rate == 0 {
        return Err("microphone: the capture buffer is not aligned".into());
    }
    let frames = i64::from(frames);
    let rate = i64::from(rate);
    Ok((frames * 10_000_000 + rate / 2) / rate)
}

/// Plays brain voice (PCM16, 24 kHz, mono) on the default output device.
/// `stop` drops queued audio and clears what the device has not played yet.
#[cfg(windows)]
pub struct PcmPlayer {
    tx: std::sync::mpsc::Sender<PlayCmd>,
}

#[cfg(windows)]
enum PlayCmd {
    Pcm(Vec<u8>),
    Stop,
}

#[cfg(windows)]
impl PcmPlayer {
    pub fn spawn(on_error: impl Fn(String) + Send + 'static) -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            if let Err(err) = play_loop(rx) {
                on_error(format!("voice: {err}"));
            }
        });
        PcmPlayer { tx }
    }

    pub fn play(&self, pcm: Vec<u8>) {
        if pcm.len() >= 2 {
            let _ = self.tx.send(PlayCmd::Pcm(pcm));
        }
    }

    pub fn stop(&self) {
        let _ = self.tx.send(PlayCmd::Stop);
    }
}

#[cfg(windows)]
enum Incoming {
    Cmd(PlayCmd),
    Idle,
    Gone,
}

#[cfg(windows)]
fn next_cmd(rx: &std::sync::mpsc::Receiver<PlayCmd>, block: bool) -> Incoming {
    use std::sync::mpsc::TryRecvError;
    if block {
        match rx.recv() {
            Ok(cmd) => Incoming::Cmd(cmd),
            Err(_) => Incoming::Gone,
        }
    } else {
        match rx.try_recv() {
            Ok(cmd) => Incoming::Cmd(cmd),
            Err(TryRecvError::Empty) => Incoming::Idle,
            Err(TryRecvError::Disconnected) => Incoming::Gone,
        }
    }
}

#[cfg(windows)]
fn play_loop(rx: std::sync::mpsc::Receiver<PlayCmd>) -> Result<(), String> {
    let output = open_output()?;
    let mut pending: Vec<u8> = Vec::new();
    loop {
        let mut saw = false;
        loop {
            let block = !saw && pending.len() < 2;
            match next_cmd(&rx, block) {
                Incoming::Gone => return Ok(()),
                Incoming::Idle => break,
                Incoming::Cmd(cmd) => {
                    saw = true;
                    apply_cmd(&output, &mut pending, cmd)?;
                }
            }
        }
        if pending.len() < 2 {
            continue;
        }
        if write_some(&output, &mut pending)? == 0 {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
}

#[cfg(windows)]
fn apply_cmd(output: &Output, pending: &mut Vec<u8>, cmd: PlayCmd) -> Result<(), String> {
    match cmd {
        PlayCmd::Stop => {
            pending.clear();
            flush_output(output)
        }
        PlayCmd::Pcm(pcm) => {
            let even = pcm.len() - pcm.len() % 2;
            pending.extend_from_slice(&pcm[..even]);
            Ok(())
        }
    }
}

#[cfg(windows)]
struct Output {
    client: windows::Win32::Media::Audio::IAudioClient,
    render: windows::Win32::Media::Audio::IAudioRenderClient,
}

#[cfg(windows)]
fn open_output() -> Result<Output, String> {
    use windows::Win32::Media::Audio::{
        AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, IAudioClient,
        IAudioRenderClient, IMMDeviceEnumerator, MMDeviceEnumerator, WAVEFORMATEX, eConsole, eRender,
    };
    use windows::Win32::System::Com::{CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx};

    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(|e| e.message().to_string())?;
        let device = enumerator.GetDefaultAudioEndpoint(eRender, eConsole).map_err(|e| e.message().to_string())?;
        let client: IAudioClient = device.Activate(CLSCTX_ALL, None).map_err(|e| e.message().to_string())?;
        let wave = WAVEFORMATEX {
            wFormatTag: 1, // PCM
            nChannels: 1,
            nSamplesPerSec: 24_000,
            nAvgBytesPerSec: 48_000,
            nBlockAlign: 2,
            wBitsPerSample: 16,
            cbSize: 0,
        };
        let flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        // 200 ms, in 100-nanosecond units. The engine converts to the device mix.
        client
            .Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 2_000_000, 0, &wave, None)
            .map_err(|e| e.message().to_string())?;
        let render: IAudioRenderClient = client.GetService().map_err(|e| e.message().to_string())?;
        client.Start().map_err(|e| e.message().to_string())?;
        Ok(Output { client, render })
    }
}

/// Drop what is already queued in the device so Stop cuts the voice off.
#[cfg(windows)]
fn flush_output(output: &Output) -> Result<(), String> {
    unsafe {
        let _ = output.client.Stop();
        output.client.Reset().map_err(|e| e.message().to_string())?;
        output.client.Start().map_err(|e| e.message().to_string())?;
    }
    Ok(())
}

/// Write as many whole frames as the device can take. Returns the byte count.
#[cfg(windows)]
fn write_some(output: &Output, pending: &mut Vec<u8>) -> Result<usize, String> {
    let have = (pending.len() / 2) as u32;
    if have == 0 {
        return Ok(0);
    }
    unsafe {
        let size = output.client.GetBufferSize().map_err(|e| e.message().to_string())?;
        let padding = output.client.GetCurrentPadding().map_err(|e| e.message().to_string())?;
        let frames = have.min(size.saturating_sub(padding));
        if frames == 0 {
            return Ok(0);
        }
        let dest = output.render.GetBuffer(frames).map_err(|e| e.message().to_string())?;
        if dest.is_null() {
            return Err("the output device returned no buffer".into());
        }
        let bytes = frames as usize * 2;
        std::ptr::copy_nonoverlapping(pending.as_ptr(), dest, bytes);
        output.render.ReleaseBuffer(frames, 0).map_err(|e| e.message().to_string())?;
        pending.drain(..bytes);
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;

    #[test]
    fn stereo_float_48k_becomes_mono_pcm16_24k() {
        let format = MixFormat { channels: 2, rate: 48_000, bits: 32, float: true };
        let mut frames = Vec::new();
        for i in 0..4 {
            let left = (i as f32 / 4.0).to_le_bytes();
            let right = left;
            frames.extend_from_slice(&left);
            frames.extend_from_slice(&right);
        }
        let pcm = to_pcm16_24k(format, &frames);
        assert_eq!(pcm.len(), 4, "four 48 kHz frames are two 24 kHz samples");
        assert_eq!(i16::from_le_bytes([pcm[0], pcm[1]]), 0);
        assert!(i16::from_le_bytes([pcm[2], pcm[3]]) > 0);
    }

    #[test]
    fn a_full_mic_queue_drops_the_oldest_chunk() {
        let mut queue = VecDeque::new();
        assert!(!push_bounded(&mut queue, 2, vec![1]));
        assert!(!push_bounded(&mut queue, 2, vec![2]));
        assert!(push_bounded(&mut queue, 2, vec![3]));
        assert_eq!(queue.pop_front().unwrap(), vec![2]);
        assert_eq!(queue.pop_front().unwrap(), vec![3]);
        assert!(queue.is_empty());
    }

    #[test]
    fn pcm16_mono_is_copied_at_the_same_rate() {
        let format = MixFormat { channels: 1, rate: 24_000, bits: 16, float: false };
        let pcm = to_pcm16_24k(format, &1000i16.to_le_bytes());
        assert_eq!(pcm, 1000i16.to_le_bytes());
    }

    #[test]
    fn talk_sends_audio_captured_while_the_button_is_held() {
        let queued = vec![vec![9, 8], vec![7, 6]];
        assert_eq!(talk_mic(false, false, queued.clone()), (Vec::new(), false));
        assert_eq!(talk_mic(false, true, queued.clone()), (Vec::new(), false));
        assert_eq!(talk_mic(true, true, queued.clone()), (queued.clone(), false));
        assert_eq!(talk_mic(true, false, queued), (vec![vec![9, 8], vec![7, 6]], true));
        assert_eq!(talk_mic(true, false, Vec::new()), (Vec::new(), true));
    }

    fn chunk(seq: u64, pcm: Vec<u8>) -> MicChunk {
        MicChunk { seq, pcm }
    }

    #[test]
    fn a_press_handled_late_drops_only_audio_queued_before_it() {
        // 1 and 2 were queued when the button went down. 3 and 4 were captured
        // while it was held. 5 arrived after the release. The session thread
        // sees both edges only after all five are queued.
        let mut queue = VecDeque::from([
            chunk(1, vec![1, 1]),
            chunk(2, vec![2, 2]),
            chunk(3, vec![3, 3]),
            chunk(4, vec![4, 4]),
            chunk(5, vec![5, 5]),
        ]);
        let (dropped, end) = talk_change(false, true, 2, &mut queue);
        assert!(dropped.is_empty() && !end, "a press drops what was already queued and does not end");
        let (sent, end) = talk_change(true, false, 4, &mut queue);
        assert_eq!(sent, vec![vec![3, 3], vec![4, 4]]);
        assert!(end, "release ends the utterance");
        assert!(!end_if_voiced(end, false), "nothing was sent, so the brain must not see audio.end");
        assert!(end_if_voiced(end, true));
        assert_eq!(queue.iter().map(|c| c.seq).collect::<Vec<_>>(), vec![5]);
        let idle: Vec<Vec<u8>> = queue.drain(..).map(|c| c.pcm).collect();
        assert_eq!(talk_mic(false, false, idle), (Vec::new(), false));
    }

    #[test]
    fn audio_queued_after_the_press_is_sent_on_the_next_hold_tick() {
        let mut queue = VecDeque::from([chunk(1, vec![1, 1]), chunk(2, vec![9, 9])]);
        let (dropped, end) = talk_change(false, true, 1, &mut queue);
        assert!(dropped.is_empty() && !end);
        let held: Vec<Vec<u8>> = queue.drain(..).map(|c| c.pcm).collect();
        assert_eq!(talk_mic(true, true, held), (vec![vec![9, 9]], false));
    }

    #[test]
    fn a_short_packet_is_queued_as_soon_as_the_device_delivers_it() {
        // One 10 ms packet is well under 40 ms. Holding it back left the queue
        // empty at release, so the brain never saw input.audio.end.
        let mut pending = Vec::new();
        let packet = vec![9u8, 8, 7, 6];
        assert!(pull_chunks(&mut pending, &packet, false).is_empty(), "without a flush the tail stays out of the queue");
        assert_eq!(pending, packet);
        pending.clear();
        assert_eq!(pull_chunks(&mut pending, &packet, true), vec![packet]);
        assert!(pending.is_empty());
    }

    #[test]
    fn a_long_capture_keeps_the_tail_with_the_full_chunks() {
        let mut pending = Vec::new();
        let mut audio = vec![0u8; PCM_CHUNK + 4];
        audio[PCM_CHUNK] = 1;
        audio[PCM_CHUNK + 1] = 2;
        let chunks = pull_chunks(&mut pending, &audio, true);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].len(), PCM_CHUNK);
        assert_eq!(chunks[1], vec![1, 2, audio[PCM_CHUNK + 2], audio[PCM_CHUNK + 3]]);
        assert!(pending.is_empty());
    }

    #[test]
    fn an_odd_trailing_byte_stays_behind() {
        let mut pending = Vec::new();
        let chunks = pull_chunks(&mut pending, &[1, 2, 3], true);
        assert_eq!(chunks, vec![vec![1, 2]]);
        assert_eq!(pending, vec![3]);
    }

    #[test]
    fn a_float_mix_format_is_pcm_we_can_convert() {
        let mut bytes = vec![0u8; 18];
        bytes[0] = 3; // IEEE float
        bytes[2] = 2; // stereo
        bytes[4..8].copy_from_slice(&48_000u32.to_le_bytes());
        bytes[14] = 32; // bits
        let format = mix_format_from_bytes(&bytes).unwrap();
        assert_eq!(format, MixFormat { channels: 2, rate: 48_000, bits: 32, float: true });
        let mut ext = vec![0u8; 40];
        ext[0] = 0xFE;
        ext[1] = 0xFF;
        ext[2] = 1;
        ext[4..8].copy_from_slice(&48_000u32.to_le_bytes());
        ext[14] = 32;
        ext[16] = 22; // cbSize
        ext[24] = 3; // SubFormat data1 = IEEE float
        assert!(mix_format_from_bytes(&ext).unwrap().float);
        ext[24] = 1;
        assert!(!mix_format_from_bytes(&ext).unwrap().float);
        assert!(mix_format_from_bytes(&[0u8; 18]).is_none());
    }

    /// The device is optional. A machine with a default microphone must queue
    /// PCM before a talk release; otherwise the brain never transcribes.
    #[test]
    #[cfg(windows)]
    fn the_default_microphone_queues_audio_before_a_release() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Mutex};
        use std::time::Duration;

        let run = Arc::new(AtomicBool::new(true));
        let queue = Arc::new(Mutex::new(VecDeque::new()));
        let stop = Arc::clone(&run);
        let captured = Arc::clone(&queue);
        let worker = std::thread::spawn(move || super::capture_loop(run, captured));
        std::thread::sleep(Duration::from_millis(500));
        stop.store(false, Ordering::Relaxed);
        match worker.join().expect("capture thread") {
            Err(err) if err.to_ascii_lowercase().contains("not found") => {}
            Err(err) => panic!("microphone capture failed: {err}"),
            Ok(()) => {
                let queued = queue.lock().unwrap_or_else(|p| p.into_inner());
                assert!(!queued.is_empty(), "talk release would have no audio to send");
                assert!(queued.iter().all(|chunk| chunk.pcm.len() >= 2 && chunk.pcm.len() % 2 == 0));
            }
        }
    }

    #[test]
    fn a_release_with_no_audio_sent_does_not_end() {
        let mut queue = VecDeque::new();
        let (sent, end) = talk_change(true, false, 0, &mut queue);
        assert!(sent.is_empty() && end);
        assert!(!end_if_voiced(end, false));
        assert!(!end_if_voiced(false, true), "holding does not end");
    }
}
