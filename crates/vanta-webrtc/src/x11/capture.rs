use super::{Display, x11_error};
use crate::capture::{CaptureBackend, CapturedFrame, PixelFormat, Rect};
use rustix::fs::{MemfdFlags, memfd_create};
use std::fs::File;
use std::os::fd::OwnedFd;
use std::os::unix::fs::FileExt;
use std::sync::Arc;
use std::time::Instant;
use vanta_proto::{ErrorCode, VantaError};
use x11rb::connection::{Connection, RequestConnection};
use x11rb::errors::ReplyError;
use x11rb::protocol::Event;
use x11rb::protocol::damage::{ConnectionExt as _, Damage, ReportLevel};
use x11rb::protocol::randr::{self, ConnectionExt as _, NotifyMask};
use x11rb::protocol::shm::{self, ConnectionExt as _};
use x11rb::protocol::xfixes::{ConnectionExt as _, Region};
use x11rb::protocol::xproto::{ConnectionExt as _, ImageFormat, ImageOrder, Rectangle};

const MAX_RECTS: usize = 16;

pub struct X11Capture {
    display: Display,
    has_randr: bool,
    active: Option<Active>,
}

struct Active {
    damage: Damage,
    region: Region,
    screen: Screen,

    stale: bool,

    refresh: bool,
}

struct Screen {
    width: u16,
    height: u16,
    pixels: Arc<Vec<u8>>,
    scratch: Vec<u8>,
    shm: Option<Segment>,
}

struct Segment {
    id: shm::Seg,
    file: File,
}

impl X11Capture {
    pub fn connect(display: Option<&str>) -> Result<Self, VantaError> {
        let display = Display::connect(display)?;
        let conn = &display.conn;
        conn.xfixes_query_version(5, 0)
            .map_err(x11_error)?
            .reply()
            .map_err(x11_error)?;
        conn.damage_query_version(1, 1)
            .map_err(x11_error)?
            .reply()
            .map_err(x11_error)?;
        let has_randr = conn
            .extension_information(randr::X11_EXTENSION_NAME)
            .map_err(x11_error)?
            .is_some();
        let setup = conn.setup();
        let depth = setup
            .roots
            .iter()
            .find(|screen| screen.root == display.root)
            .map_or(0, |screen| screen.root_depth);
        let is_bgrx = matches!(depth, 24 | 32)
            && setup.image_byte_order == ImageOrder::LSB_FIRST
            && setup
                .pixmap_formats
                .iter()
                .any(|format| format.depth == depth && format.bits_per_pixel == 32);
        if !is_bgrx {
            return Err(VantaError::new(
                ErrorCode::NotReady,
                format!("the X display must use 32-bit BGRX pixels, not depth {depth}"),
            ));
        }
        Ok(Self {
            display,
            has_randr,
            active: None,
        })
    }

    pub fn uses_shared_memory(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|active| active.screen.shm.is_some())
    }

    fn select_screen_changes(&self, mask: NotifyMask) -> Result<(), VantaError> {
        if self.has_randr {
            self.display
                .conn
                .randr_select_input(self.display.root, mask)
                .map_err(x11_error)?
                .ignore_error();
        }
        Ok(())
    }

    fn try_resume(&mut self) -> Result<Active, VantaError> {
        let conn = &self.display.conn;
        let damage = conn.generate_id().map_err(x11_error)?;
        let region = conn.generate_id().map_err(x11_error)?;
        self.select_screen_changes(NotifyMask::SCREEN_CHANGE)?;
        let screen = Screen::new(&self.display)?;
        conn.xfixes_create_region(region, &[])
            .map_err(x11_error)?
            .check()
            .map_err(x11_error)?;
        conn.damage_create(damage, self.display.root, ReportLevel::NON_EMPTY)
            .map_err(x11_error)?
            .check()
            .map_err(x11_error)?;
        Ok(Active {
            damage,
            region,
            screen,
            stale: true,
            refresh: false,
        })
    }
}

impl CaptureBackend for X11Capture {
    fn poll_dirty_frame(&mut self) -> Result<Option<CapturedFrame>, VantaError> {
        let display = &self.display;
        let conn = &display.conn;
        let mut damaged = false;
        let mut resized = false;
        while let Some(event) = conn.poll_for_event().map_err(x11_error)? {
            match event {
                Event::DamageNotify(_) => damaged = true,
                Event::RandrScreenChangeNotify(_) => resized = true,
                _ => {}
            }
        }
        let Some(active) = &mut self.active else {
            return Err(VantaError::new(
                ErrorCode::NotReady,
                "screen capture is suspended",
            ));
        };
        if resized {
            active.screen.detach(display);
            active.screen = Screen::new(display)?;
            active.stale = true;
        }
        let mut dirty = Vec::new();
        if damaged || active.stale {
            conn.damage_subtract(active.damage, x11rb::NONE, active.region)
                .map_err(x11_error)?
                .ignore_error();
            let changed = conn
                .xfixes_fetch_region(active.region)
                .map_err(x11_error)?
                .reply()
                .map_err(x11_error)?;
            dirty = if active.stale {
                vec![active.screen.bounds()]
            } else {
                active.screen.rects_to_read(&changed.rectangles)
            };

            active.stale = true;
            for rect in &dirty {
                active.screen.read(display, *rect)?;
            }
            active.stale = false;
        }
        if dirty.is_empty() && !active.refresh {
            return Ok(None);
        }
        active.refresh = false;
        Ok(Some(CapturedFrame {
            width: active.screen.width.into(),
            height: active.screen.height.into(),
            format: PixelFormat::Bgra,
            data: Arc::clone(&active.screen.pixels),
            dirty,
            captured_at: Instant::now(),
        }))
    }

    fn resume(&mut self) -> Result<(), VantaError> {
        self.suspend();
        self.active = Some(self.try_resume()?);
        Ok(())
    }

    fn suspend(&mut self) {
        let Some(mut active) = self.active.take() else {
            return;
        };

        active.screen.detach(&self.display);
        let conn = &self.display.conn;
        let _ = conn
            .damage_destroy(active.damage)
            .map(|cookie| cookie.ignore_error());
        let _ = conn
            .xfixes_destroy_region(active.region)
            .map(|cookie| cookie.ignore_error());
        let _ = self.select_screen_changes(NotifyMask::default());
        let _ = conn.flush();
    }

    fn refresh(&mut self) {
        if let Some(active) = &mut self.active {
            active.refresh = true;
        }
    }
}

impl Screen {
    fn new(display: &Display) -> Result<Self, VantaError> {
        let geometry = display
            .conn
            .get_geometry(display.root)
            .map_err(x11_error)?
            .reply()
            .map_err(x11_error)?;
        let bytes = usize::from(geometry.width) * usize::from(geometry.height) * 4;
        Ok(Self {
            width: geometry.width,
            height: geometry.height,
            pixels: Arc::new(vec![0; bytes]),
            scratch: Vec::new(),

            shm: Segment::attach(display, bytes).ok(),
        })
    }

    fn detach(&mut self, display: &Display) {
        if let Some(segment) = self.shm.take() {
            let _ = display
                .conn
                .shm_detach(segment.id)
                .map(|cookie| cookie.ignore_error());
        }
    }

    fn bounds(&self) -> Rect {
        Rect {
            x: 0,
            y: 0,
            width: self.width.into(),
            height: self.height.into(),
        }
    }

    fn rects_to_read(&self, damage: &[Rectangle]) -> Vec<Rect> {
        let clip = |start: i16, length: u16, limit: u16| {
            let from = i32::from(start).clamp(0, limit.into());
            let to = (i32::from(start) + i32::from(length)).clamp(from, limit.into());
            (from as u32, (to - from) as u32)
        };
        let rects: Vec<Rect> = damage
            .iter()
            .map(|rect| {
                let (x, width) = clip(rect.x, rect.width, self.width);
                let (y, height) = clip(rect.y, rect.height, self.height);
                Rect {
                    x,
                    y,
                    width,
                    height,
                }
            })
            .filter(|rect| rect.width > 0 && rect.height > 0)
            .collect();
        if rects.len() <= MAX_RECTS {
            return rects;
        }
        rects
            .into_iter()
            .reduce(|a, b| {
                let (x, y) = (a.x.min(b.x), a.y.min(b.y));
                Rect {
                    x,
                    y,
                    width: (a.x + a.width).max(b.x + b.width) - x,
                    height: (a.y + a.height).max(b.y + b.height) - y,
                }
            })
            .into_iter()
            .collect()
    }

    fn read(&mut self, display: &Display, rect: Rect) -> Result<(), VantaError> {
        let (x, y) = (rect.x as i16, rect.y as i16);
        let (width, height) = (rect.width as u16, rect.height as u16);
        let row = rect.width as usize * 4;
        let length = row * rect.height as usize;
        let conn = &display.conn;
        let format = ImageFormat::Z_PIXMAP;
        let stride = usize::from(self.width) * 4;
        let start = rect.y as usize * stride + rect.x as usize * 4;
        if let Some(segment) = &self.shm {
            conn.shm_get_image(
                display.root,
                x,
                y,
                width,
                height,
                !0,
                format.into(),
                segment.id,
                0,
            )
            .map_err(x11_error)?
            .reply()
            .map_err(read_error)?;

            if rect.x == 0 && rect.width == u32::from(self.width) {
                let pixels = Arc::make_mut(&mut self.pixels);
                segment
                    .file
                    .read_exact_at(&mut pixels[start..start + length], 0)
                    .map_err(x11_error)?;
                return Ok(());
            }
            self.scratch.resize(length, 0);
            segment
                .file
                .read_exact_at(&mut self.scratch, 0)
                .map_err(x11_error)?;
        } else {
            self.scratch = conn
                .get_image(format, display.root, x, y, width, height, !0)
                .map_err(x11_error)?
                .reply()
                .map_err(read_error)?
                .data;
        }
        if self.scratch.len() < length {
            return Err(x11_error("the X server returned a short image"));
        }

        let pixels = Arc::make_mut(&mut self.pixels);
        for (target, source) in pixels[start..]
            .chunks_mut(stride)
            .zip(self.scratch[..length].chunks_exact(row))
        {
            target[..row].copy_from_slice(source);
        }
        Ok(())
    }
}

fn read_error(error: ReplyError) -> VantaError {
    match error {
        ReplyError::X11Error(error) => VantaError::with_detail(
            ErrorCode::NotReady,
            "the screen could not be read, it may be resizing",
            format!("{error:?}"),
        ),
        error => x11_error(error),
    }
}

impl Segment {
    fn attach(display: &Display, bytes: usize) -> Result<Self, VantaError> {
        let conn = &display.conn;
        let version = conn
            .shm_query_version()
            .map_err(x11_error)?
            .reply()
            .map_err(x11_error)?;
        if (version.major_version, version.minor_version) < (1, 2) {
            return Err(x11_error("MIT-SHM is too old to pass file descriptors"));
        }
        let file =
            File::from(memfd_create("vanta-capture", MemfdFlags::CLOEXEC).map_err(x11_error)?);
        file.set_len(bytes as u64).map_err(x11_error)?;
        let id = conn.generate_id().map_err(x11_error)?;
        let shared: OwnedFd = file.try_clone().map_err(x11_error)?.into();
        conn.shm_attach_fd(id, shared, false)
            .map_err(x11_error)?
            .check()
            .map_err(x11_error)?;
        Ok(Self { id, file })
    }
}
