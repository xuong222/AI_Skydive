//! The capture backend: Windows.Graphics.Capture, read back through Direct3D
//! 11, encoded as JPEG by the Windows Imaging Component. No crate beyond
//! Microsoft's `windows` bindings.
//!
//! - Full screen: one capture item for the display's monitor. A monitor
//!   Windows.Graphics.Capture will not open (the GDI handle is real, and the
//!   call returns "could not capture the given monitor") is not filled with a
//!   GDI copy. The frame is that display's windows, composed where they sit.
//! - Private mode: one capture item per top-level window of the bound target
//!   (pid plus creation time), composed on black at their screen positions.
//!   A window's item holds that window's own pixels as the compositor draws
//!   them, whatever covers it on screen, so another app's window lying on top
//!   is never in a frame, and neither is the desktop.
//! - Fails closed: a window is captured only while the listing says it is the
//!   target's, the target must still be the same process after its pixels are
//!   read, and when nothing of it could be captured there is no frame.
//! - What is sent is what is on screen now: the newest frame Windows
//!   delivered, however long ago the last one was read.
//!
//! Windows 10 2004 and later draw a yellow border around a capture unless
//! `IsBorderRequired` is cleared. It is cleared when the system allows it.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use freefall_client_core::backend::{Capture, FoundApp, Frame};
use freefall_client_core::privacy::{CapturePlan, ProcessProbe, TargetBinding, WindowInfo};
use freefall_client_core::protocol::DisplayInfo;
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Foundation::{HGLOBAL, HMODULE, HWND, LPARAM, RECT};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread,
    ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::{EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_ContainerFormatJpeg, GUID_WICPixelFormat24bppBGR, IWICImagingFactory, WICBitmapEncoderNoCache,
};
use windows::Win32::System::Com::StructuredStorage::{CreateStreamOnHGlobal, PROPBAG2};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, STATFLAG_NONAME, STATSTG, STREAM_SEEK_SET};
use windows::Win32::System::Variant::{VARIANT, VT_R4};
use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
use windows::Win32::UI::WindowsAndMessaging::MONITORINFOF_PRIMARY;
use windows::core::{BOOL, IInspectable, Interface, PWSTR, factory};

use crate::capture::{self, Canvas, Monitor, Picture, Rect};
use crate::proc::{self, WinProbe};
use crate::wnd;

/// How long a capture that just started gets to deliver its first frame.
const FIRST_FRAME: Duration = Duration::from_secs(1);
/// Three buffers: the frame being read, the newest one waiting, and one for
/// the frame that replaces it. With fewer, Windows drops frames while the
/// buffers are in use, and what is sent could be older than what is on screen.
const BUFFERS: i32 = 3;
const JPEG_QUALITY: f32 = 0.7;

fn err(context: &str) -> impl Fn(windows::core::Error) -> String + '_ {
    move |e| format!("capture: {context}: {} ({:#010X})", e.message(), e.code().0)
}

/// The Direct3D device every capture shares, and the factory for capture items.
struct Gpu {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    winrt: IDirect3DDevice,
    items: IGraphicsCaptureItemInterop,
}

impl Gpu {
    fn new() -> Result<Gpu, String> {
        unsafe {
            // Multithreaded, like the UI Automation backend. Already
            // initialized by someone else is fine.
            let _ = RoInitialize(RO_INIT_MULTITHREADED);
            let (mut device, mut context) = (None, None);
            let mut last = String::new();
            // WARP is the software device: a machine with no GPU (a VM, some remote sessions).
            for driver in [D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP] {
                let made = D3D11CreateDevice(
                    None,
                    driver,
                    HMODULE::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    None,
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                );
                match made {
                    Ok(()) if device.is_some() && context.is_some() => break,
                    Ok(()) => last = "no device".into(),
                    Err(e) => last = err("create the Direct3D device")(e),
                }
            }
            let (Some(device), Some(context)) = (device, context) else { return Err(last) };
            // Capture hands frames over from its own threads.
            if let Ok(lock) = context.cast::<ID3D11Multithread>() {
                let _ = lock.SetMultithreadProtected(true);
            }
            let dxgi: IDXGIDevice = device.cast().map_err(err("the DXGI device"))?;
            let winrt: IDirect3DDevice = CreateDirect3D11DeviceFromDXGIDevice(&dxgi)
                .and_then(|d| d.cast())
                .map_err(err("the WinRT Direct3D device"))?;
            let items = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
                .map_err(|e| format!("capture: Windows.Graphics.Capture needs Windows 10 version 1903 or later ({:#010X})", e.code().0))?;
            Ok(Gpu { device, context, winrt, items })
        }
    }
}

/// What one capture item shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Source {
    Window(isize),
    Monitor(isize),
}

/// The newest frame Windows delivered that has not been read yet.
type Newest = Arc<Mutex<Option<Direct3D11CaptureFrame>>>;

/// A capture that is running.
struct Live {
    /// Held so that `closed` keeps being told.
    _item: GraphicsCaptureItem,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    newest: Newest,
    /// Set when Windows closes the item: its window or display is gone.
    closed: Arc<AtomicBool>,
}

impl Live {
    fn start(gpu: &Gpu, source: Source) -> Result<Live, String> {
        let item: GraphicsCaptureItem = unsafe {
            match source {
                Source::Window(hwnd) => gpu.items.CreateForWindow(HWND(hwnd as *mut c_void)),
                Source::Monitor(monitor) => gpu.items.CreateForMonitor(HMONITOR(monitor as *mut c_void)),
            }
        }
        .map_err(err("create the capture item"))?;
        let size = item.Size().map_err(err("the item's size"))?;
        if !(1..=capture::MAX_SIDE).contains(&size.Width) || !(1..=capture::MAX_SIDE).contains(&size.Height) {
            return Err("capture: the item has no size to capture".into());
        }
        let closed = Arc::new(AtomicBool::new(false));
        let flag = closed.clone();
        item.Closed(&TypedEventHandler::<GraphicsCaptureItem, IInspectable>::new(move |_, _| {
            flag.store(true, Ordering::SeqCst);
            Ok(())
        }))
        .map_err(err("watch the item"))?;
        // Free threaded: Windows calls back on its own thread, no message loop needed.
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&gpu.winrt, DirectXPixelFormat::B8G8R8A8UIntNormalized, BUFFERS, size)
            .map_err(err("create the frame pool"))?;
        // Windows only sends a frame when the content changes, and sends none
        // while every buffer is in use. So each frame is taken as it arrives
        // and the one before it handed back: what waits here is always the
        // newest, however long ago the last one was read.
        let newest = Newest::default();
        let slot = newest.clone();
        pool.FrameArrived(&TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(move |pool, _| {
            if let Some(pool) = pool.as_ref() {
                while let Ok(frame) = pool.TryGetNextFrame() {
                    if let Some(older) = slot.lock().unwrap_or_else(PoisonError::into_inner).replace(frame) {
                        let _ = older.Close();
                    }
                }
            }
            Ok(())
        }))
        .map_err(err("watch for frames"))?;
        let session = pool.CreateCaptureSession(&item).map_err(err("create the capture session"))?;
        // Best effort: older systems do not have this property. Capture still starts.
        let _ = session.SetIsBorderRequired(false);
        session.StartCapture().map_err(err("start the capture"))?;
        Ok(Live { _item: item, pool, session, newest, closed })
    }

    fn take(&self) -> Option<Direct3D11CaptureFrame> {
        self.newest.lock().unwrap_or_else(PoisonError::into_inner).take()
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        // Closing ends the capture, and its border, at once.
        let _ = self.session.Close();
        let _ = self.pool.Close();
        if let Some(frame) = self.take() {
            let _ = frame.Close();
        }
    }
}

/// One window's or one display's capture, with its newest picture.
struct Stream {
    source: Source,
    live: Live,
    staging: Option<(ID3D11Texture2D, u32, u32)>,
    picture: Option<Picture>,
    /// No frame from the running capture yet.
    pending: bool,
    /// The content size the capture was last restarted for.
    restarted_for: Option<(i32, i32)>,
}

impl Stream {
    fn start(gpu: &Gpu, source: Source) -> Result<Stream, String> {
        Ok(Stream { source, live: Live::start(gpu, source)?, staging: None, picture: None, pending: true, restarted_for: None })
    }

    fn closed(&self) -> bool {
        self.live.closed.load(Ordering::SeqCst)
    }

    /// Take a frame if one is already waiting. `Ok(true)` means the first
    /// frame has not arrived yet. Nothing is waited for here.
    fn poll(&mut self, gpu: &Gpu) -> Result<bool, String> {
        let failed = match self.latest(gpu, Duration::ZERO) {
            Ok(_) => None,
            Err(why) => Some(why),
        };
        match failed {
            Some(why) => Err(why),
            None => Ok(self.pending),
        }
    }

    /// The newest picture (the last one again when nothing changed), or None
    /// before the first frame. `wait` gives a capture that just started time
    /// to deliver that first frame.
    fn latest(&mut self, gpu: &Gpu, wait: Duration) -> Result<Option<&Picture>, String> {
        let mut deadline = Instant::now() + wait;
        loop {
            if let Some(frame) = self.live.take() {
                let read = self.read(gpu, &frame);
                let _ = frame.Close(); // hands the buffer back to the pool
                let (content, clipped) = read?;
                self.pending = false;
                if clipped && self.restarted_for != Some(content) {
                    // The window outgrew the buffers this capture started
                    // with, so its frames are cut off, and the next frame only
                    // comes when the window redraws. Start over at the new
                    // size: a new capture always delivers a first frame. Once
                    // per size, so this cannot loop.
                    self.restarted_for = Some(content);
                    self.live = Live::start(gpu, self.source)?;
                    self.pending = true;
                    deadline = deadline.max(Instant::now() + FIRST_FRAME);
                }
            }
            if !self.pending || Instant::now() >= deadline {
                return Ok(self.picture.as_ref());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Copy a frame's pixels out of the GPU. Returns the content size when
    /// the frame was taken, and whether the picture is cut off because the
    /// buffers are smaller than that.
    fn read(&mut self, gpu: &Gpu, frame: &Direct3D11CaptureFrame) -> Result<((i32, i32), bool), String> {
        unsafe {
            let surface = frame.Surface().map_err(err("the frame's surface"))?;
            let access: IDirect3DDxgiInterfaceAccess = surface.cast().map_err(err("the frame's surface"))?;
            let texture: ID3D11Texture2D = access.GetInterface().map_err(err("the frame's texture"))?;
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            texture.GetDesc(&mut desc);
            if !matches!(&self.staging, Some((_, w, h)) if (*w, *h) == (desc.Width, desc.Height)) {
                // A texture the CPU can read, the size of the frame.
                let want = D3D11_TEXTURE2D_DESC {
                    Width: desc.Width,
                    Height: desc.Height,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    MiscFlags: 0,
                };
                let mut staging = None;
                gpu.device.CreateTexture2D(&want, None, Some(&mut staging)).map_err(err("the readback texture"))?;
                self.staging = Some((staging.ok_or("capture: no readback texture")?, desc.Width, desc.Height));
            }
            let staging = &self.staging.as_ref().expect("just made").0;
            gpu.context.CopyResource(staging, &texture);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            gpu.context.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)).map_err(err("read the frame"))?;
            let (stride, row, rows) = (mapped.RowPitch as usize, desc.Width as usize * 4, desc.Height as usize);
            // The last picture's memory is used again: a display is tens of megabytes.
            let mut bgra = self.picture.take().map(|p| p.bgra).unwrap_or_default();
            bgra.clear();
            if !mapped.pData.is_null() && rows > 0 && row > 0 && stride >= row {
                // Every row but the last is `stride` long; the last ends with its pixels.
                bgra.extend_from_slice(std::slice::from_raw_parts(mapped.pData as *const u8, stride * (rows - 1) + row));
            }
            gpu.context.Unmap(staging, 0);
            if bgra.is_empty() {
                return Err("capture: the frame could not be read".into());
            }
            // The window may have been resized since the buffers were sized.
            // Smaller: the picture is the content part. Larger: it is cut off.
            let content = frame.ContentSize().map_err(err("the frame's size"))?;
            let known = content.Width > 0 && content.Height > 0;
            let (width, height) = if known {
                ((content.Width as u32).min(desc.Width), (content.Height as u32).min(desc.Height))
            } else {
                (desc.Width, desc.Height)
            };
            let clipped = known && (content.Width as u32 > desc.Width || content.Height as u32 > desc.Height);
            self.picture = Some(Picture { width, height, stride, bgra });
            Ok(((content.Width, content.Height), clipped))
        }
    }
}

/// JPEG through the Windows Imaging Component.
struct Jpeg {
    factory: IWICImagingFactory,
}

impl Jpeg {
    fn new() -> Result<Jpeg, String> {
        unsafe {
            let _ = RoInitialize(RO_INIT_MULTITHREADED);
            let factory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).map_err(err("the imaging factory"))?;
            Ok(Jpeg { factory })
        }
    }

    fn encode(&self, c: &Canvas, quality: f32) -> Result<Vec<u8>, String> {
        if c.width == 0 || c.height == 0 || c.bgr.len() != c.width as usize * c.height as usize * 3 {
            return Err("capture: nothing to encode".into());
        }
        let e = err("encode the frame");
        unsafe {
            let stream = CreateStreamOnHGlobal(HGLOBAL::default(), true).map_err(&e)?;
            let encoder = self.factory.CreateEncoder(&GUID_ContainerFormatJpeg, std::ptr::null()).map_err(&e)?;
            encoder.Initialize(&stream, WICBitmapEncoderNoCache).map_err(&e)?;
            let (mut frame, mut options) = (None, None);
            encoder.CreateNewFrame(&mut frame, &mut options).map_err(&e)?;
            let (Some(frame), Some(options)) = (frame, options) else { return Err("capture: no JPEG frame".into()) };
            let mut name: Vec<u16> = "ImageQuality\0".encode_utf16().collect();
            let option = PROPBAG2 { pstrName: PWSTR(name.as_mut_ptr()), ..Default::default() };
            let mut value = VARIANT::default();
            (*value.Anonymous.Anonymous).vt = VT_R4;
            (*value.Anonymous.Anonymous).Anonymous.fltVal = quality;
            options.Write(1, &option, &value).map_err(&e)?;
            frame.Initialize(&options).map_err(&e)?;
            frame.SetSize(c.width, c.height).map_err(&e)?;
            let mut format = GUID_WICPixelFormat24bppBGR;
            frame.SetPixelFormat(&mut format).map_err(&e)?;
            if format != GUID_WICPixelFormat24bppBGR {
                return Err("capture: the JPEG encoder does not take BGR pixels".into());
            }
            frame.WritePixels(c.height, c.width * 3, &c.bgr).map_err(&e)?;
            frame.Commit().map_err(&e)?;
            encoder.Commit().map_err(&e)?;
            let mut stat = STATSTG::default();
            stream.Stat(&mut stat, STATFLAG_NONAME).map_err(&e)?;
            let len = usize::try_from(stat.cbSize).ok().filter(|n| *n > 0 && *n <= u32::MAX as usize).ok_or("capture: empty JPEG")?;
            stream.Seek(0, STREAM_SEEK_SET, None).map_err(&e)?;
            let mut jpeg = vec![0u8; len];
            let mut read = 0u32;
            stream.Read(jpeg.as_mut_ptr() as *mut c_void, len as u32, Some(&mut read)).ok().map_err(&e)?;
            if read as usize != len {
                return Err("capture: short JPEG".into());
            }
            Ok(jpeg)
        }
    }
}

/// The displays Windows lists, in physical pixels of the virtual screen.
fn monitors() -> Vec<Monitor> {
    unsafe extern "system" fn each(handle: HMONITOR, _: HDC, _: *mut RECT, out: LPARAM) -> BOOL {
        let found = unsafe { &mut *(out.0 as *mut Vec<Monitor>) };
        let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        if unsafe { GetMonitorInfoW(handle, &mut info) }.as_bool() {
            let r = info.rcMonitor;
            found.push(Monitor {
                handle: handle.0 as isize,
                rect: [r.left, r.top, r.right - r.left, r.bottom - r.top],
                primary: info.dwFlags & MONITORINFOF_PRIMARY != 0,
            });
        }
        true.into()
    }
    let mut found: Vec<Monitor> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(each), LPARAM(&mut found as *mut Vec<Monitor> as isize));
    }
    found
}

fn bounds(rect: Rect) -> [f64; 4] {
    rect.map(f64::from)
}

/// The capture backend for Windows.
pub struct WinCapture {
    gpu: Gpu,
    jpeg: Jpeg,
    /// The listing `windows` last answered with: the one the plan is made from.
    listing: RefCell<Vec<wnd::Window>>,
    streams: HashMap<Source, Stream>,
    /// Windows that could not be captured, with their owner; forgotten when
    /// they close. They are left out of the listing, so out of the plan.
    refused: RefCell<Vec<(isize, TargetBinding)>>,
}

impl WinCapture {
    pub fn new() -> Result<WinCapture, String> {
        wnd::dpi_aware(); // window rects, display bounds and captured pixels in one space
        Ok(WinCapture { gpu: Gpu::new()?, jpeg: Jpeg::new()?, listing: RefCell::default(), streams: HashMap::new(), refused: RefCell::default() })
    }

    /// The running capture of `source`, started if need be. The bool says it
    /// was started just now.
    fn stream<'a>(streams: &'a mut HashMap<Source, Stream>, gpu: &Gpu, source: Source) -> Result<(&'a mut Stream, bool), String> {
        if streams.get(&source).is_some_and(Stream::closed) {
            streams.remove(&source); // what it showed is gone; this handle may be something else now
        }
        let fresh = !streams.contains_key(&source);
        if fresh {
            streams.insert(source, Stream::start(gpu, source)?);
        }
        Ok((streams.get_mut(&source).expect("present"), fresh))
    }

    /// The display, as a frame.
    ///
    /// The monitor item is tried first. On this machine the only GDI monitor
    /// can be a real `HMONITOR` (often `0x10001`) that `CreateForMonitor`
    /// still rejects, because it has no DXGI output. The windows on that
    /// display are then composed instead. Their pixels come from the same
    /// window items private mode uses, never from a GDI screen copy.
    fn full_screen(&mut self, display: u32, region: Rect) -> Result<Canvas, String> {
        let displays = capture::number(monitors());
        let (_, monitor) = displays.iter().find(|(id, _)| *id == display).ok_or("capture: unknown display")?;
        let source = Source::Monitor(monitor.handle);
        let monitor_rect = monitor.rect;
        match self.monitor_canvas(source, monitor_rect, region) {
            Ok(canvas) => Ok(canvas),
            Err(monitor_why) => self.compose_display(monitor_rect, region).map_err(|why| format!("{why} ({monitor_why})")),
        }
    }

    /// One capture item for the monitor. Window streams are left running until
    /// this succeeds, so a rejected monitor does not tear them down.
    fn monitor_canvas(&mut self, source: Source, monitor_rect: Rect, region: Rect) -> Result<Canvas, String> {
        let built = self.read_monitor(source, monitor_rect, region);
        match &built {
            Ok(_) => self.streams.retain(|s, _| *s == source),
            Err(_) => {
                self.streams.remove(&source);
            }
        }
        built
    }

    fn read_monitor(&mut self, source: Source, monitor_rect: Rect, region: Rect) -> Result<Canvas, String> {
        let (stream, _) = Self::stream(&mut self.streams, &self.gpu, source)?;
        let picture = match stream.latest(&self.gpu, FIRST_FRAME) {
            Ok(Some(picture)) => picture,
            failed => {
                return Err(failed.err().unwrap_or_else(|| "capture: the display delivered no frame".into()));
            }
        };
        if monitor_rect == region && (picture.width, picture.height) == (region[2] as u32, region[3] as u32) {
            // The usual case: the picture is the frame. Scaled in one pass.
            return picture.scaled(capture::MAX_EDGE).ok_or_else(|| "capture: the frame could not be read".into());
        }
        // The display changed size under the plan: only what is inside both.
        let mut canvas = Canvas::black(region[2] as u32, region[3] as u32);
        if !canvas.draw(region, monitor_rect, picture) {
            return Err("capture: the display is outside the captured area".into());
        }
        Ok(capture::downscale(canvas, capture::MAX_EDGE))
    }

    /// Every on-screen window that meets this display, back to front.
    /// A window Windows will not capture is left out. No window, or a canvas
    /// that is still black, is not a frame.
    fn compose_display(&mut self, display_rect: Rect, region: Rect) -> Result<Canvas, String> {
        let listing = wnd::list();
        let usable = capture::capturable(&listing, &self.refused.borrow());
        // This process's own windows stay out. The session thread was waiting
        // on a frame from the window thread, and the tool window is not the
        // picture. Everything else on the display is.
        let me = std::process::id();
        let wanted: Vec<(isize, TargetBinding, Rect)> = usable
            .iter()
            .filter(|w| w.info.on_screen && w.info.owner.pid != me)
            .filter_map(|w| {
                let rect = capture::to_px(w.info.rect)?;
                capture::intersect(rect, display_rect)?;
                capture::intersect(rect, region)?;
                Some((w.hwnd, w.info.owner, rect))
            })
            .collect();
        if wanted.is_empty() {
            return Err("capture: the display has no window to capture".into());
        }
        self.streams.retain(|s, _| matches!(s, Source::Window(h) if wanted.iter().any(|(k, _, _)| k == h)));
        let mut failed: Option<String> = None;
        for &(hwnd, owner, _) in &wanted {
            if let Err(why) = Self::stream(&mut self.streams, &self.gpu, Source::Window(hwnd)) {
                self.streams.remove(&Source::Window(hwnd));
                self.refused.borrow_mut().push((hwnd, owner));
                failed = Some(why);
            }
        }
        let deadline = Instant::now() + FIRST_FRAME;
        let mut broken: Vec<(isize, TargetBinding, String)> = Vec::new();
        loop {
            let mut waiting = false;
            for &(hwnd, owner, _) in &wanted {
                if broken.iter().any(|(h, _, _)| *h == hwnd) || !self.streams.contains_key(&Source::Window(hwnd)) {
                    continue;
                }
                let polled = {
                    let gpu = &self.gpu;
                    let stream = self.streams.get_mut(&Source::Window(hwnd)).expect("present");
                    if stream.pending { stream.poll(gpu) } else { Ok(false) }
                };
                match polled {
                    Ok(true) => waiting = true,
                    Ok(false) => {}
                    Err(why) => broken.push((hwnd, owner, why)),
                }
            }
            if !waiting || Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        for (hwnd, owner, why) in broken {
            self.streams.remove(&Source::Window(hwnd));
            self.refused.borrow_mut().push((hwnd, owner));
            failed = Some(why);
        }
        let mut canvas = Canvas::black(region[2] as u32, region[3] as u32);
        let mut drawn = 0;
        for &(hwnd, _, rect) in wanted.iter().rev() {
            let Some(picture) = self.streams.get(&Source::Window(hwnd)).and_then(|stream| stream.picture.as_ref()) else { continue };
            drawn += usize::from(canvas.draw_over(region, rect, picture));
        }
        if drawn == 0 || canvas.bgr.iter().all(|&b| b == 0) {
            return Err(failed.unwrap_or_else(|| "capture: the display's windows delivered no frame".into()));
        }
        Ok(capture::downscale(canvas, capture::MAX_EDGE))
    }

    /// The target's windows, and only those, drawn back to front on black.
    fn private(&mut self, display: u32, region: Rect, keep: &[[f64; 4]], target: TargetBinding) -> Result<Canvas, String> {
        let display_bounds = self.display_bounds(display).ok_or("capture: unknown display")?;
        let kept = capture::kept_windows(&self.listing.borrow(), target, display_bounds, keep)
            .ok_or("capture: the windows changed since this frame was planned")?;
        // Stop capturing whatever is no longer one of the target's windows:
        // closed, minimized, or a handle that changed hands.
        self.streams.retain(|s, _| matches!(s, Source::Window(h) if kept.iter().any(|(k, _)| k == h)));
        let mut canvas = Canvas::black(region[2] as u32, region[3] as u32);
        let (mut drawn, mut failed) = (0, None);
        let mut now: Option<Vec<wnd::Window>> = None;
        for &(hwnd, rect) in kept.iter().rev() {
            let source = Source::Window(hwnd);
            let picture = Self::stream(&mut self.streams, &self.gpu, source).and_then(|(stream, fresh)| {
                // The listing said this window is the target's. Ask again now
                // that the capture exists, in case the handle changed hands in
                // between.
                let still = |w: &wnd::Window| w.hwnd == hwnd && w.info.owner == target && w.info.on_screen;
                if fresh && !now.get_or_insert_with(wnd::list).iter().any(still) {
                    return Err("capture: the window is no longer the target's".into());
                }
                stream.latest(&self.gpu, FIRST_FRAME)
            });
            match picture {
                Ok(Some(picture)) => drawn += usize::from(canvas.draw(region, rect, picture)),
                Ok(None) => {} // no frame yet: black for now
                Err(why) => {
                    // This window cannot be captured: black now, and left out
                    // of the next plan. The rest of the target is kept.
                    self.streams.remove(&source);
                    self.refused.borrow_mut().push((hwnd, target));
                    failed = Some(why);
                }
            }
        }
        if drawn == 0 {
            return Err(failed.unwrap_or_else(|| "capture: the target's windows delivered no frame".into()));
        }
        // The pixels are read. They only count if the target is still that process.
        if WinProbe.start_time(target.pid) != Some(target.start_time) {
            self.streams.clear();
            return Err("capture: the target exited".into());
        }
        Ok(capture::downscale(canvas, capture::MAX_EDGE))
    }

}

impl Capture for WinCapture {
    /// The on-screen app a pid or an executable name refers to.
    fn find_app(&self, name: &str) -> Option<FoundApp> {
        let windows = capture::capturable(&wnd::list(), &self.refused.borrow());
        let (binding, exe) = wnd::resolve(&windows, name, &proc::image_path)?;
        let front = windows.iter().find(|w| w.info.owner == binding && w.info.on_screen)?;
        let display = capture::display_of(capture::to_px(front.info.rect)?, &capture::number(monitors()))?;
        // The brain is told the executable's name, also when a pid was typed.
        Some(FoundApp { binding, display, name: if exe.is_empty() { name.to_string() } else { exe } })
    }

    fn displays(&self) -> Vec<DisplayInfo> {
        capture::number(monitors())
            .into_iter()
            .map(|(id, m)| DisplayInfo {
                id,
                width_pt: f64::from(m.rect[2]),
                height_pt: f64::from(m.rect[3]),
                scale: 1.0, // a point is a physical pixel here
                origin: [f64::from(m.rect[0]), f64::from(m.rect[1])],
            })
            .collect()
    }

    fn display_bounds(&self, display: u32) -> Option<[f64; 4]> {
        capture::number(monitors()).into_iter().find(|(id, _)| *id == display).map(|(_, m)| bounds(m.rect))
    }

    fn windows(&self) -> Vec<WindowInfo> {
        let all = wnd::list();
        // A refused window is forgotten once it is gone, or no longer its owner's.
        self.refused.borrow_mut().retain(|(hwnd, owner)| all.iter().any(|w| w.hwnd == *hwnd && w.info.owner == *owner));
        let listing = capture::capturable(&all, &self.refused.borrow());
        let infos = listing.iter().map(|w| w.info.clone()).collect();
        *self.listing.borrow_mut() = listing;
        infos
    }

    fn grab(&mut self, display: u32, plan: &CapturePlan) -> Result<Frame, String> {
        let region = capture::to_px(plan.region).ok_or("capture: nothing to capture in that area")?;
        let (frame, owner) = if let Some(keep) = &plan.keep {
            // Private mode names the process. Rectangles alone cannot tell two
            // maximized windows apart, so a plan that carries `target` is not
            // guessed again. A plan without one still has to match one owner.
            let target = match plan.target {
                Some(target) => target,
                None => {
                    let bounds = self.display_bounds(display).ok_or("capture: unknown display")?;
                    capture::owner_of_keep(&self.listing.borrow(), bounds, keep)?
                }
            };
            (self.private(display, region, keep, target)?, Some(target))
        } else {
            (self.full_screen(display, region)?, None)
        };
        let jpeg = self.jpeg.encode(&frame, JPEG_QUALITY)?;
        Ok(Frame { jpeg, width: frame.width, height: frame.height, owner })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Width and height from a JPEG's start-of-frame segment.
    fn jpeg_size(jpeg: &[u8]) -> Option<(u32, u32)> {
        let mut i = 2;
        while i + 9 < jpeg.len() {
            if jpeg[i] != 0xFF {
                return None;
            }
            let (marker, len) = (jpeg[i + 1], usize::from(jpeg[i + 2]) << 8 | usize::from(jpeg[i + 3]));
            if (0xC0..=0xC2).contains(&marker) {
                return Some((u32::from(jpeg[i + 7]) << 8 | u32::from(jpeg[i + 8]), u32::from(jpeg[i + 5]) << 8 | u32::from(jpeg[i + 6])));
            }
            i += 2 + len;
        }
        None
    }

    // No screen, window or GPU is involved: this only runs the system's JPEG encoder.
    #[test]
    fn a_frame_is_encoded_as_a_jpeg_of_its_own_size() {
        let jpeg = Jpeg::new().unwrap();
        let mut c = Canvas::black(321, 123);
        c.bgr.chunks_exact_mut(3).enumerate().for_each(|(i, px)| px.copy_from_slice(&[(i % 251) as u8, (i % 13 * 19) as u8, 200]));
        let out = jpeg.encode(&c, JPEG_QUALITY).unwrap();
        assert_eq!(&out[..2], &[0xFF, 0xD8], "starts as a JPEG");
        assert_eq!(&out[out.len() - 2..], &[0xFF, 0xD9], "and is complete");
        assert_eq!(jpeg_size(&out), Some((321, 123)));
        let small = jpeg.encode(&c, 0.2).unwrap();
        assert!(small.len() < out.len(), "the quality setting is applied");
        assert!(jpeg.encode(&Canvas { width: 4, height: 4, bgr: vec![0; 5] }, JPEG_QUALITY).is_err());
    }

    // Reads the display layout only; nothing is captured.
    #[test]
    fn display_one_is_the_primary_monitor() {
        let displays = capture::number(monitors());
        if let Some((id, first)) = displays.first() {
            assert!(*id == 1 && first.primary);
            assert!(displays.iter().all(|(_, m)| m.rect[2] > 0 && m.rect[3] > 0));
        }
    }
}
