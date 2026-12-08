//! Direct2D plumbing (1.4, 2026-12-05; Kurt: "rewrite this using the latest and greatest
//! tech"). Replaces 1.3's GDI back buffer + GDI+.
//!
//! One Direct3D 11 device, a Direct2D device with two drawing contexts (one draws the
//! windows, one draws off-screen pictures such as the clock face and the graphs), and
//! one DXGI flip-model swap chain per window (the strip and the hover pop-up).
//!
//! A frame: the panels that changed are drawn onto that window's `canvas` (a lasting
//! picture of the whole window, so unchanged panels are never redrawn), the canvas is
//! copied into the swap chain's back buffer, and Present1 tells Windows which
//! rectangles changed.
//!
//! The device can be lost (driver update, GPU reset, some Remote Desktop changes).
//! Then everything made from it is dropped and the next paint builds it again with a
//! new `epoch` number; pictures kept by the gadgets compare `epoch` and redraw themselves.
//!
//! Drawing runs on WARP, Microsoft's software renderer that every Windows has, on our own
//! thread. Measured on the HP (2026-12-05, all panels): the GPU route loaded the AMD
//! driver into the strip (51 MB) and took 46-58 MB private memory and 27 threads; WARP
//! took 15.8 MB, at the same CPU (about 0.06% of the machine). The strip draws a few
//! small panels once a second, so the GPU buys nothing here. Dev switch `--render=hw`
//! uses the GPU instead (falling back to WARP).

use std::cell::Cell;
use std::mem::ManuallyDrop;

use windows::Win32::Foundation::{HMODULE, HWND, RECT};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D_RECT_F, D2D_SIZE_U, D2D1_ALPHA_MODE_IGNORE, D2D1_COLOR_F, D2D1_PIXEL_FORMAT,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1_BITMAP_OPTIONS, D2D1_BITMAP_OPTIONS_CANNOT_DRAW, D2D1_BITMAP_OPTIONS_TARGET,
    D2D1_BITMAP_PROPERTIES1, D2D1_CAP_STYLE_ROUND, D2D1_DASH_STYLE_SOLID,
    D2D1_DEVICE_CONTEXT_OPTIONS_NONE, D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_LINE_JOIN_ROUND,
    D2D1_STROKE_STYLE_PROPERTIES1, D2D1_STROKE_TRANSFORM_TYPE_NORMAL, D2D1CreateFactory, ID2D1Bitmap1,
    ID2D1DeviceContext, ID2D1Factory1, ID2D1Image, ID2D1SolidColorBrush, ID2D1StrokeStyle1,
};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_9_1,
    D3D_FEATURE_LEVEL_9_2, D3D_FEATURE_LEVEL_9_3, D3D_FEATURE_LEVEL_10_0, D3D_FEATURE_LEVEL_10_1,
    D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_PREVENT_INTERNAL_THREADING_OPTIMIZATIONS,
    D3D11_CREATE_DEVICE_SINGLETHREADED, D3D11_SDK_VERSION, D3D11CreateDevice, ID3D11Device,
};
use windows::Win32::Graphics::DirectWrite::{DWRITE_FACTORY_TYPE_SHARED, DWriteCreateFactory, IDWriteFactory};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET, DXGI_MWA_NO_ALT_ENTER, DXGI_PRESENT,
    DXGI_PRESENT_PARAMETERS, DXGI_SCALING_NONE, DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG,
    DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL, DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIDevice1, IDXGIFactory2,
    IDXGISurface, IDXGISwapChain1,
};
use windows::core::{HRESULT, Interface};

use crate::util::log;

/// D2DERR_RECREATE_TARGET: the device behind a drawing context is gone.
const D2DERR_RECREATE_TARGET: HRESULT = HRESULT(0x8899000C_u32 as i32);

/// A colour as Direct2D wants it, from 0xRRGGBB and an opacity (0-1).
pub fn color(c: u32, a: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F {
        r: ((c >> 16) & 0xFF) as f32 / 255.0,
        g: ((c >> 8) & 0xFF) as f32 / 255.0,
        b: (c & 0xFF) as f32 / 255.0,
        a,
    }
}

pub fn rectf(r: RECT) -> D2D_RECT_F {
    D2D_RECT_F { left: r.left as f32, top: r.top as f32, right: r.right as f32, bottom: r.bottom as f32 }
}

/// Things that never depend on the device, made once.
pub struct Factories {
    pub d2d: ID2D1Factory1,
    pub dwrite: IDWriteFactory,
    /// Round line ends and corners, for every line and graph.
    pub round: ID2D1StrokeStyle1,
}

/// The device and everything made from it. Rebuilt whole after a device loss.
pub struct Device {
    /// Goes up every time a device is made; pictures made on an older device are stale.
    pub epoch: u64,
    d3d: ID3D11Device,
    dxgi_factory: IDXGIFactory2,
    /// Draws the windows.
    pub ctx: ID2D1DeviceContext,
    pub brush: ID2D1SolidColorBrush,
    /// Draws off-screen pictures (Layer), possibly while `ctx` is mid-frame.
    pub layer_ctx: ID2D1DeviceContext,
    pub layer_brush: ID2D1SolidColorBrush,
    /// Set by anything that saw the device go away mid-frame (e.g. a layer's EndDraw).
    pub lost: Cell<bool>,
}

impl Device {
    /// An opaque 32-bit picture that can be drawn on (and drawn with), 1 pixel = 1 unit.
    pub fn new_bitmap(&self, w: i32, h: i32) -> Option<ID2D1Bitmap1> {
        if w <= 0 || h <= 0 {
            return None;
        }
        unsafe {
            self.ctx
                .CreateBitmap(D2D_SIZE_U { width: w as u32, height: h as u32 }, None, 0, &bitmap_props(D2D1_BITMAP_OPTIONS_TARGET))
                .ok()
        }
    }
}

fn bitmap_props(options: D2D1_BITMAP_OPTIONS) -> D2D1_BITMAP_PROPERTIES1 {
    D2D1_BITMAP_PROPERTIES1 {
        pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_IGNORE },
        dpiX: 96.0,
        dpiY: 96.0,
        bitmapOptions: options,
        colorContext: ManuallyDrop::new(None),
    }
}

/// One window's swap chain and canvas.
struct Surface {
    hwnd: HWND,
    swap: IDXGISwapChain1,
    /// The swap chain's back buffer, seen as a Direct2D bitmap.
    target: Option<ID2D1Bitmap1>,
    canvas: ID2D1Bitmap1,
    w: i32,
    h: i32,
}

/// The drawing tools handed to a frame's painter.
#[derive(Clone, Copy)]
pub struct Ctx<'a> {
    pub fx: &'a Factories,
    pub dev: &'a Device,
    pub dc: &'a ID2D1DeviceContext,
    pub brush: &'a ID2D1SolidColorBrush,
    /// True while drawing an off-screen picture (no nested pictures then).
    pub in_layer: bool,
}

impl Ctx<'_> {
    /// The brush, set to colour `c` at opacity `a`.
    pub fn paint(&self, c: u32, a: f32) -> &ID2D1SolidColorBrush {
        unsafe { self.brush.SetColor(&color(c, a)) };
        self.brush
    }

    /// Crisp solid rectangle.
    pub fn fill(&self, r: RECT, c: u32) {
        if r.right > r.left && r.bottom > r.top {
            unsafe { self.dc.FillRectangle(&rectf(r), self.paint(c, 1.0)) };
        }
    }
}

pub enum Frame {
    Shown,
    /// The device went away: everything must be painted again.
    Lost,
    Failed,
}

pub struct Renderer {
    pub fx: Factories,
    dev: Option<Device>,
    next_epoch: u64,
    surfaces: Vec<Surface>,
    /// `--render=hw` dev switch: draw on the GPU instead of WARP.
    gpu: bool,
    /// What the log last said about failures, so a broken setup doesn't flood it.
    last_error: String,
}

impl Renderer {
    pub fn new(gpu: bool) -> Option<Renderer> {
        let made = (|| -> windows::core::Result<Factories> { unsafe {
            let d2d: ID2D1Factory1 = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
            let dwrite: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            let round = d2d.CreateStrokeStyle(
                &D2D1_STROKE_STYLE_PROPERTIES1 {
                    startCap: D2D1_CAP_STYLE_ROUND,
                    endCap: D2D1_CAP_STYLE_ROUND,
                    dashCap: D2D1_CAP_STYLE_ROUND,
                    lineJoin: D2D1_LINE_JOIN_ROUND,
                    miterLimit: 10.0,
                    dashStyle: D2D1_DASH_STYLE_SOLID,
                    dashOffset: 0.0,
                    transformType: D2D1_STROKE_TRANSFORM_TYPE_NORMAL,
                },
                None,
            )?;
            Ok(Factories { d2d, dwrite, round })
        } })();
        match made {
            Ok(fx) => Some(Renderer { fx, dev: None, next_epoch: 1, surfaces: Vec::new(), gpu, last_error: String::new() }),
            Err(e) => {
                log(&format!("Direct2D/DirectWrite not available: {e}"));
                None
            }
        }
    }

    fn fail(&mut self, what: &str, e: &windows::core::Error) {
        let msg = format!("{what}: {e}");
        if msg != self.last_error {
            log(&msg);
            self.last_error = msg;
        }
    }

    fn create_device(&mut self) -> windows::core::Result<Device> {
        let levels = [
            D3D_FEATURE_LEVEL_11_1,
            D3D_FEATURE_LEVEL_11_0,
            D3D_FEATURE_LEVEL_10_1,
            D3D_FEATURE_LEVEL_10_0,
            D3D_FEATURE_LEVEL_9_3,
            D3D_FEATURE_LEVEL_9_2,
            D3D_FEATURE_LEVEL_9_1,
        ];
        let make = |kind: D3D_DRIVER_TYPE| -> windows::core::Result<ID3D11Device> {
            let mut d3d = None;
            unsafe {
                D3D11CreateDevice(
                    None,
                    kind,
                    HMODULE::default(),
                    // BGRA: needed by Direct2D. SINGLETHREADED: only the UI thread draws, so no
                    // locking. PREVENT_INTERNAL_THREADING_OPTIMIZATIONS: WARP rasterizes on our
                    // thread instead of starting a worker thread per core.
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT
                        | D3D11_CREATE_DEVICE_SINGLETHREADED
                        | D3D11_CREATE_DEVICE_PREVENT_INTERNAL_THREADING_OPTIMIZATIONS,
                    Some(&levels),
                    D3D11_SDK_VERSION,
                    Some(&mut d3d),
                    None,
                    None,
                )?;
            }
            d3d.ok_or_else(|| windows::core::Error::from_hresult(HRESULT(0x80004005_u32 as i32)))
        };
        let (d3d, warp) = if self.gpu {
            match make(D3D_DRIVER_TYPE_HARDWARE) {
                Ok(d) => (d, false),
                Err(e) => {
                    log(&format!("no GPU drawing ({e}); using WARP"));
                    (make(D3D_DRIVER_TYPE_WARP)?, true)
                }
            }
        } else {
            (make(D3D_DRIVER_TYPE_WARP)?, true)
        };
        unsafe {
            let dxgi_dev: IDXGIDevice1 = d3d.cast()?;
            let _ = dxgi_dev.SetMaximumFrameLatency(1);
            let adapter = dxgi_dev.GetAdapter()?;
            let dxgi_factory: IDXGIFactory2 = adapter.GetParent()?;
            let name = adapter
                .GetDesc()
                .map(|d| {
                    let n = d.Description.iter().position(|&c| c == 0).unwrap_or(d.Description.len());
                    String::from_utf16_lossy(&d.Description[..n])
                })
                .unwrap_or_default();
            let d2d_dev = self.fx.d2d.CreateDevice(&dxgi_dev)?;
            let ctx = d2d_dev.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?;
            let layer_ctx = d2d_dev.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?;
            for c in [&ctx, &layer_ctx] {
                c.SetDpi(96.0, 96.0); // 1 unit = 1 real pixel; we scale ourselves
            }
            let brush = ctx.CreateSolidColorBrush(&color(0xFFFFFF, 1.0), None)?;
            let layer_brush = layer_ctx.CreateSolidColorBrush(&color(0xFFFFFF, 1.0), None)?;
            let epoch = self.next_epoch;
            self.next_epoch += 1;
            log(&format!("drawing: Direct2D on {} ({name}), device {epoch}", if warp { "WARP software" } else { "the GPU" }));
            Ok(Device { epoch, d3d, dxgi_factory, ctx, brush, layer_ctx, layer_brush, lost: Cell::new(false) })
        }
    }

    /// Throw the device away as if Windows had taken it (posted test command; see main.rs).
    pub fn test_lose(&mut self) {
        self.lose("test command");
    }

    /// Drop the device and everything made from it; the next frame rebuilds them.
    fn lose(&mut self, why: &str) {
        log(&format!("drawing device lost ({why}): rebuilding"));
        self.surfaces.clear();
        self.dev = None;
    }

    fn make_surface(dev: &Device, hwnd: HWND, w: i32, h: i32) -> windows::core::Result<Surface> {
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: w as u32,
            Height: h as u32,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            Stereo: false.into(),
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            Scaling: DXGI_SCALING_NONE,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
            AlphaMode: DXGI_ALPHA_MODE_IGNORE,
            Flags: 0,
        };
        unsafe {
            let swap = dev.dxgi_factory.CreateSwapChainForHwnd(&dev.d3d, hwnd, &desc, None, None)?;
            let _ = dev.dxgi_factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER);
            let target = Some(Self::back_buffer(dev, &swap)?);
            let canvas = dev.new_bitmap(w, h).ok_or_else(|| windows::core::Error::from_hresult(HRESULT(0x8007000E_u32 as i32)))?;
            Ok(Surface { hwnd, swap, target, canvas, w, h })
        }
    }

    fn back_buffer(dev: &Device, swap: &IDXGISwapChain1) -> windows::core::Result<ID2D1Bitmap1> {
        unsafe {
            let surf: IDXGISurface = swap.GetBuffer(0)?;
            dev.ctx.CreateBitmapFromDxgiSurface(
                &surf,
                Some(&bitmap_props(D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW)),
            )
        }
    }

    fn resize(dev: &Device, s: &mut Surface, w: i32, h: i32) -> windows::core::Result<()> {
        unsafe {
            dev.ctx.SetTarget(None::<&ID2D1Image>);
            s.target = None; // every reference to the buffers must go before ResizeBuffers
            s.swap.ResizeBuffers(0, w as u32, h as u32, DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG(0))?;
            s.target = Some(Self::back_buffer(dev, &s.swap)?);
        }
        s.canvas = dev.new_bitmap(w, h).ok_or_else(|| windows::core::Error::from_hresult(HRESULT(0x8007000E_u32 as i32)))?;
        s.w = w;
        s.h = h;
        Ok(())
    }

    /// Paint one frame of `hwnd` (`w` x `h` pixels). `draw` paints onto the window's
    /// canvas and returns the rectangles it changed (empty = all of it); its second
    /// argument is true when the canvas is new, so everything must be drawn.
    pub fn frame(&mut self, hwnd: HWND, w: i32, h: i32, draw: impl FnOnce(&Ctx, bool) -> Vec<RECT>) -> Frame {
        if w <= 0 || h <= 0 {
            return Frame::Failed;
        }
        if self.dev.is_none() {
            match self.create_device() {
                Ok(d) => self.dev = Some(d),
                Err(e) => {
                    self.fail("could not make a drawing device", &e);
                    return Frame::Failed;
                }
            }
        }
        let Some(dev) = self.dev.as_ref() else { return Frame::Failed };
        // The window's surface: make it, or fit it to a new size.
        let mut fresh = false;
        let idx = match self.surfaces.iter().position(|s| s.hwnd == hwnd) {
            Some(i) => {
                if (self.surfaces[i].w, self.surfaces[i].h) != (w, h) {
                    if let Err(e) = Self::resize(dev, &mut self.surfaces[i], w, h) {
                        let gone = e.code() == DXGI_ERROR_DEVICE_REMOVED || e.code() == DXGI_ERROR_DEVICE_RESET;
                        self.surfaces.remove(i);
                        if gone {
                            self.lose("resize");
                            return Frame::Lost;
                        }
                        self.fail("could not resize the window's drawing surface", &e);
                        return Frame::Failed;
                    }
                    fresh = true;
                }
                i
            }
            None => match Self::make_surface(dev, hwnd, w, h) {
                Ok(s) => {
                    self.surfaces.push(s);
                    fresh = true;
                    self.surfaces.len() - 1
                }
                Err(e) => {
                    self.fail("could not make the window's drawing surface", &e);
                    return Frame::Failed;
                }
            },
        };
        let s = &self.surfaces[idx];
        let dirty;
        let drawn = unsafe {
            dev.ctx.SetTarget(&s.canvas);
            dev.ctx.BeginDraw();
            let c = Ctx { fx: &self.fx, dev, dc: &dev.ctx, brush: &dev.brush, in_layer: false };
            dirty = draw(&c, fresh);
            let r = dev.ctx.EndDraw(None, None);
            dev.ctx.SetTarget(None::<&ID2D1Image>);
            r
        };
        if let Err(e) = drawn {
            if e.code() == D2DERR_RECREATE_TARGET {
                self.lose("draw");
                return Frame::Lost;
            }
            self.fail("drawing failed", &e);
            return Frame::Failed;
        }
        if dev.lost.get() {
            self.lose("off-screen picture");
            return Frame::Lost;
        }
        // Show it: copy the canvas into the back buffer, then present the changed parts.
        let Some(target) = s.target.as_ref() else { return Frame::Failed };
        if let Err(e) = unsafe { target.CopyFromBitmap(None, &s.canvas, None) } {
            self.fail("could not copy the frame", &e);
            return Frame::Failed;
        }
        let mut rects: Vec<RECT> = if fresh {
            Vec::new()
        } else {
            dirty
                .iter()
                .map(|r| RECT { left: r.left.max(0), top: r.top.max(0), right: r.right.min(w), bottom: r.bottom.min(h) })
                .filter(|r| r.right > r.left && r.bottom > r.top)
                .collect()
        };
        let params = DXGI_PRESENT_PARAMETERS {
            DirtyRectsCount: rects.len() as u32,
            pDirtyRects: if rects.is_empty() { std::ptr::null_mut() } else { rects.as_mut_ptr() },
            pScrollRect: std::ptr::null_mut(),
            pScrollOffset: std::ptr::null_mut(),
        };
        let hr = unsafe { s.swap.Present1(0, DXGI_PRESENT(0), &params) };
        if hr == DXGI_ERROR_DEVICE_REMOVED || hr == DXGI_ERROR_DEVICE_RESET {
            self.lose("present");
            return Frame::Lost;
        }
        if hr.is_err() {
            self.fail("could not show the frame", &windows::core::Error::from_hresult(hr));
            return Frame::Failed;
        }
        Frame::Shown
    }
}
