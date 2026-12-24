// Linux stylus / touchscreen input bridge.
//
// raylib's GLFW backend has no touch or tablet protocol support: a stylus tap
// never reaches `IsMouseButtonPressed`, so every click-driven surface in the
// app (graph nodes, editor caret, buttons, dialogs) is inert on a tablet.
//
// On X11/Xwayland we listen for XInput2 events from pen devices. Xwayland
// exposes the compositor's tablet as an XInput2 stylus slave even though GLFW
// never consumes it, and this needs no access to `/dev/input/event*`. On a
// bare framebuffer (or if XInput2 is unavailable) we fall back to reading the
// kernel evdev stream directly.
//
// Injected events are held for at least one frame: a press and release arriving
// in the same poll batch would otherwise cancel out before raylib's
// `IsMouseButtonPressed` check runs.

use libc::{
    POLLIN, c_char, c_int, c_uint, c_ulong, c_void, input_absinfo, input_event, nfds_t, poll,
    pollfd,
};
use raylib::ffi::{self, AutomationEvent};
use raylib::prelude::*;
use std::collections::{HashMap, VecDeque};
use std::ffi::{CStr, CString};
use std::os::fd::RawFd;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------
// Shared event format

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Event {
    Move(i32, i32),
    Press(u8),
    Release(u8),
}

const LEFT: u8 = 0;
const RIGHT: u8 = 1;
const MIDDLE: u8 = 2;
const BUTTONS: usize = 3;

static QUEUE: OnceLock<Mutex<VecDeque<Event>>> = OnceLock::new();
static OUTPUT: OnceLock<Mutex<OutputState>> = OnceLock::new();
static X11: OnceLock<Mutex<Option<XConnection>>> = OnceLock::new();
static EVDEV_WATCHER: OnceLock<()> = OnceLock::new();
static PRESSURE: AtomicU32 = AtomicU32::new(1.0_f32.to_bits());
static PRESSURE_SENSITIVITY: AtomicU32 = AtomicU32::new(1.0_f32.to_bits());
static TOUCHING: AtomicBool = AtomicBool::new(false);
static ERASER_LAST: AtomicBool = AtomicBool::new(false);
static PEN_PRESENT: AtomicBool = AtomicBool::new(false);

// Whether a pen/eraser device has been detected. The board only shows its
// pressure control when this is true, so mouse-only users keep a short rail.
pub fn pen_present() -> bool {
    PEN_PRESENT.load(Ordering::Relaxed)
}

// 0.0 ignores pressure (full width), 1.0 applies the full response curve.
pub fn pressure_sensitivity() -> f32 {
    f32::from_bits(PRESSURE_SENSITIVITY.load(Ordering::Relaxed))
}

pub fn set_pressure_sensitivity(value: f32) {
    PRESSURE_SENSITIVITY.store(value.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
}

// Mouse-only input has no pressure sensor, so it draws at full width. Stylus
// pressure is only meaningful while the nib is down.
pub fn pressure() -> f32 {
    if TOUCHING.load(Ordering::Relaxed) {
        f32::from_bits(PRESSURE.load(Ordering::Relaxed)).max(0.05)
    } else {
        1.0
    }
}

// True only while the eraser end is actually drawing. Hover alone must not
// turn a mouse click into an erase.
pub fn eraser_active() -> bool {
    ERASER_LAST.load(Ordering::Relaxed) && TOUCHING.load(Ordering::Relaxed)
}

// Last pen end seen, including hover. Used for the visible size cursor.
pub fn eraser_selected() -> bool {
    ERASER_LAST.load(Ordering::Relaxed)
}

// Tablets usually report only a fraction of their 16-bit pressure range
// during normal writing. A gamma curve plus a floor keeps light strokes
// visible and hard presses reach full width; the sensitivity setting blends
// that curve toward a flat full-width stroke.
fn pressure_curve(raw: f32) -> f32 {
    0.2 + 0.8 * raw.clamp(0.0, 1.0).powf(0.4)
}

fn pressure_scaled(raw: f32) -> f32 {
    1.0 - pressure_sensitivity() * (1.0 - pressure_curve(raw))
}

fn set_pressure(value: f32) {
    PRESSURE.store(pressure_scaled(value).to_bits(), Ordering::Relaxed);
}

#[derive(Default)]
struct OutputState {
    active: [bool; BUTTONS],
    pending_press: [bool; BUTTONS],
    pending_release: [bool; BUTTONS],
}

fn queue() -> &'static Mutex<VecDeque<Event>> {
    QUEUE.get_or_init(|| Mutex::new(VecDeque::new()))
}

fn output() -> &'static Mutex<OutputState> {
    OUTPUT.get_or_init(|| Mutex::new(OutputState::default()))
}

fn trace_log(message: impl std::fmt::Display) {
    if std::env::var_os("RUST_GRAPH_STYLUS_DEBUG").is_some() {
        eprintln!("[stylus] {message}");
    }
}

// ---------------------------------------------------------------------------
// XInput2 (X11 / Xwayland) source. No special device permissions needed.

const GENERIC_EVENT: c_int = 35; // from Xlib.h
const XI_ALL_DEVICES: c_int = 0;
const XI_BUTTON_PRESS: c_int = 4;
const XI_BUTTON_RELEASE: c_int = 5;
const XI_MOTION: c_int = 6;
const XI_LAST_EVENT: c_int = 32;
const XI_MASK_LEN: usize = (XI_LAST_EVENT as usize >> 3) + 1;

type XDisplay = c_void;
type XErrorHandler = Option<unsafe extern "C" fn(*mut XDisplay, *mut c_void) -> c_int>;

#[repr(C)]
struct XIEventMask {
    deviceid: c_int,
    mask_len: c_int,
    mask: *mut u8,
}

#[repr(C)]
struct XIDeviceInfo {
    deviceid: c_int,
    name: *mut c_char,
    use_: c_int,
    attachment: c_int,
    enabled: c_int,
    num_classes: c_int,
    classes: *mut *mut c_void,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct XIModifierState {
    base: c_int,
    latched: c_int,
    locked: c_int,
    effective: c_int,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct XIButtonState {
    mask_len: c_int,
    mask: *mut u8,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct XIValuatorState {
    mask_len: c_int,
    mask: *mut u8,
    values: *mut f64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct XGenericEventCookie {
    type_: c_int,
    serial: c_ulong,
    send_event: c_int,
    display: *mut XDisplay,
    extension: c_int,
    evtype: c_int,
    cookie: c_uint,
    data: *mut c_void,
}

#[repr(C)]
struct XIDeviceEvent {
    type_: c_int,
    serial: c_ulong,
    send_event: c_int,
    display: *mut XDisplay,
    extension: c_int,
    evtype: c_int,
    time: c_ulong,
    deviceid: c_int,
    sourceid: c_int,
    detail: c_int,
    root: c_ulong,
    event: c_ulong,
    child: c_ulong,
    root_x: f64,
    root_y: f64,
    event_x: f64,
    event_y: f64,
    flags: c_int,
    buttons: XIButtonState,
    valuators: XIValuatorState,
    mods: XIModifierState,
    group: XIModifierState,
}

#[derive(Clone, Copy)]
#[repr(C)]
union XEvent {
    cookie: XGenericEventCookie,
    pad: [u64; 24],
}

#[link(name = "X11")]
unsafe extern "C" {
    fn XOpenDisplay(name: *const c_char) -> *mut XDisplay;
    fn XCloseDisplay(display: *mut XDisplay) -> c_int;
    fn XDefaultScreen(display: *mut XDisplay) -> c_int;
    fn XRootWindow(display: *mut XDisplay, screen: c_int) -> c_ulong;
    fn XGetGeometry(
        display: *mut XDisplay,
        window: c_ulong,
        root: *mut c_ulong,
        x: *mut c_int,
        y: *mut c_int,
        width: *mut c_uint,
        height: *mut c_uint,
        border: *mut c_uint,
        depth: *mut c_uint,
    ) -> c_int;
    fn XPending(display: *mut XDisplay) -> c_int;
    fn XNextEvent(display: *mut XDisplay, event: *mut XEvent);
    fn XGetEventData(display: *mut XDisplay, event: *mut XEvent) -> c_int;
    fn XFreeEventData(display: *mut XDisplay, event: *mut XEvent);
    fn XSetErrorHandler(handler: XErrorHandler) -> XErrorHandler;
    fn XFlush(display: *mut XDisplay) -> c_int;
}

#[link(name = "Xi")]
unsafe extern "C" {
    fn XIQueryVersion(display: *mut XDisplay, major: *mut c_int, minor: *mut c_int) -> c_int;
    fn XIQueryDevice(
        display: *mut XDisplay,
        deviceid: c_int,
        ndevices: *mut c_int,
    ) -> *mut XIDeviceInfo;
    fn XIFreeDeviceInfo(info: *mut XIDeviceInfo);
    fn XISelectEvents(
        display: *mut XDisplay,
        window: c_ulong,
        masks: *mut XIEventMask,
        num_masks: c_int,
    ) -> c_int;
}

unsafe extern "C" fn ignore_x_error(_: *mut XDisplay, _: *mut c_void) -> c_int {
    0
}

fn is_pen_name(name: &str) -> bool {
    name.contains("stylus") || name.contains("pen") || name.contains("eraser")
}

// Xwayland tablet valuator 2 is pressure, range 0..65535.
const XI_PRESSURE_VALUATOR: usize = 2;
const XI_PRESSURE_SCALE: f64 = 65535.0;

fn valuator_value(event: &XIDeviceEvent, number: usize) -> Option<f64> {
    let state = &event.valuators;
    if state.mask.is_null() || state.values.is_null() || state.mask_len <= 0 {
        return None;
    }
    let (mask, values) = (state.mask, state.values);
    let mut index = 0usize;
    for byte in 0..state.mask_len as usize {
        let bits = unsafe { *mask.add(byte) };
        for bit in 0..8 {
            if bits & (1 << bit) == 0 {
                continue;
            }
            if byte * 8 + bit == number {
                let value = unsafe { values.add(index).read() };
                return value.is_finite().then_some(value);
            }
            index += 1;
        }
    }
    None
}

fn x_button(button: c_int) -> Option<u8> {
    match button {
        1 => Some(LEFT),
        2 => Some(MIDDLE),
        3 => Some(RIGHT),
        _ => None,
    }
}

// The X display is opened and used only on the main (GL) thread.
unsafe impl Send for XConnection {}

struct XConnection {
    display: *mut XDisplay,
    xi: c_int,
    target: c_ulong,
    target_width: c_uint,
    target_height: c_uint,
    root: c_ulong,
    root_width: c_uint,
    root_height: c_uint,
    stylus: Vec<c_int>,
    erasers: Vec<c_int>,
    last_change: Instant,
}

impl Drop for XConnection {
    fn drop(&mut self) {
        unsafe {
            XCloseDisplay(self.display);
        }
    }
}

impl XConnection {
    fn open() -> Option<Self> {
        let display = unsafe { XOpenDisplay(std::ptr::null()) };
        if display.is_null() {
            trace_log("no X display; XInput2 source disabled");
            return None;
        }

        // XIQueryVersion returns 0 (Xlib Success) on success, not 1.
        let (mut major, mut minor) = (2, 0);
        if unsafe { XIQueryVersion(display, &mut major, &mut minor) } != 0 {
            trace_log("XInput2 unavailable; source disabled");
            unsafe { XCloseDisplay(display) };
            return None;
        }

        let screen = unsafe { XDefaultScreen(display) };
        let root = unsafe { XRootWindow(display, screen) };
        let (root_width, root_height) = Self::geometry(display, root).unwrap_or((0, 0));
        let mut connection = Self {
            display,
            xi: 0,
            target: root,
            target_width: root_width,
            target_height: root_height,
            root,
            root_width,
            root_height,
            stylus: Vec::new(),
            erasers: Vec::new(),
            last_change: Instant::now() - Duration::from_secs(1),
        };

        // The XI opcode is the generic-event `extension` value. Ask for it via
        // XQueryExtension; hard-coding an opcode would break on other servers.
        let mut event_base = 0;
        let mut error_base = 0;
        let mut major_opcode = 0;
        let name = CString::new("XInputExtension").unwrap();
        let ok = unsafe {
            XQueryExtension(
                display,
                name.as_ptr(),
                &mut major_opcode,
                &mut event_base,
                &mut error_base,
            )
        };
        if ok == 0 {
            unsafe { XCloseDisplay(display) };
            return None;
        }
        connection.xi = major_opcode;
        connection.query_devices();
        connection.select(root);
        connection.refresh();
        trace_log(format!(
            "XInput {major}.{minor}, opcode {major_opcode}, root {root:#x}"
        ));
        Some(connection)
    }

    fn geometry(display: *mut XDisplay, window: c_ulong) -> Option<(c_uint, c_uint)> {
        let (mut root, mut x, mut y) = (0, 0, 0);
        let (mut width, mut height) = (0, 0);
        let (mut border, mut depth) = (0, 0);
        let previous = unsafe { XSetErrorHandler(Some(ignore_x_error)) };
        let ok = unsafe {
            XGetGeometry(
                display,
                window,
                &mut root,
                &mut x,
                &mut y,
                &mut width,
                &mut height,
                &mut border,
                &mut depth,
            )
        };
        unsafe { XSetErrorHandler(previous) };
        (ok != 0 && width > 0 && height > 0).then_some((width, height))
    }

    fn select(&self, window: c_ulong) {
        // Subscribe only to pen slaves. Selecting XI_ALL_DEVICES also claims
        // events from the regular mouse, which leaves GLFW without clicks.
        let mut devices = self.stylus.clone();
        devices.sort_unstable();
        devices.dedup();
        if devices.is_empty() {
            return;
        }
        let mut bits = [0u8; 8];
        for event in [XI_BUTTON_PRESS, XI_BUTTON_RELEASE, XI_MOTION] {
            bits[event as usize >> 3] |= 1 << (event & 7);
        }
        let mut masks: Vec<XIEventMask> = devices
            .iter()
            .map(|&deviceid| XIEventMask {
                deviceid,
                mask_len: XI_MASK_LEN as c_int,
                mask: bits.as_mut_ptr(),
            })
            .collect();
        let status = unsafe {
            XISelectEvents(
                self.display,
                window,
                masks.as_mut_ptr(),
                masks.len() as c_int,
            )
        };
        unsafe { XFlush(self.display) };
        trace_log(format!(
            "XI select on {window:#x} for {} pen devices: status {status}",
            masks.len()
        ));
    }

    fn query_devices(&mut self) -> bool {
        let mut count = 0;
        let info = unsafe { XIQueryDevice(self.display, XI_ALL_DEVICES, &mut count) };
        if info.is_null() {
            return false;
        }
        let mut ids = Vec::new();
        let mut erasers = Vec::new();
        for i in 0..count as usize {
            let device = unsafe { &*info.add(i) };
            if device.name.is_null() {
                continue;
            }
            let name = unsafe { CStr::from_ptr(device.name) }
                .to_string_lossy()
                .to_lowercase();
            if is_pen_name(&name) {
                ids.push(device.deviceid);
                if name.contains("eraser") {
                    erasers.push(device.deviceid);
                }
            }
        }
        unsafe { XIFreeDeviceInfo(info) };
        if !ids.is_empty() {
            PEN_PRESENT.store(true, Ordering::Relaxed);
        }
        if ids != self.stylus || erasers != self.erasers {
            for id in &ids {
                trace_log(format!("pen device {id}"));
            }
            for id in &erasers {
                trace_log(format!("eraser device {id}"));
            }
            self.stylus = ids;
            self.erasers = erasers;
            return true;
        }
        false
    }

    // Attach selection to the app's X11 window when possible: XI event
    // coordinates are then already window-relative. On a Wayland window the
    // handle is not an X window, so stay on the root window and subtract the
    // raylib window position instead.
    fn refresh(&mut self) {
        let now = Instant::now();
        if now.duration_since(self.last_change) < Duration::from_millis(500) {
            return;
        }
        self.last_change = now;
        let devices_changed = self.query_devices();

        if let Some((root_width, root_height)) = Self::geometry(self.display, self.root) {
            self.root_width = root_width;
            self.root_height = root_height;
        }

        // raylib returns a pointer to the XID, not the XID itself.
        let handle_ptr = unsafe { ffi::GetWindowHandle() } as *const c_ulong;
        let handle = if handle_ptr.is_null() {
            0
        } else {
            unsafe { std::ptr::read_unaligned(handle_ptr) }
        };
        if handle != 0 && handle <= u32::MAX as c_ulong {
            if let Some((width, height)) = Self::geometry(self.display, handle) {
                if self.target != handle {
                    trace_log(format!(
                        "window handle {handle:#x}, root {root:#x}",
                        root = self.root
                    ));
                    self.select(handle);
                    self.target = handle;
                } else if devices_changed {
                    self.select(handle);
                }
                if (width, height) != (self.target_width, self.target_height) {
                    trace_log(format!("app window geometry {width}x{height}"));
                }
                self.target_width = width;
                self.target_height = height;
                return;
            }
        }

        if self.target != self.root {
            self.select(self.root);
            self.target = self.root;
        } else if devices_changed {
            self.select(self.root);
        }
        self.target_width = self.root_width;
        self.target_height = self.root_height;
    }

    fn coordinates(&self, event: &XIDeviceEvent) -> (i32, i32) {
        let win = unsafe { ffi::GetWindowPosition() };
        let (x, y) = if self.target == self.root {
            (event.root_x - win.x as f64, event.root_y - win.y as f64)
        } else {
            (event.event_x, event.event_y)
        };
        let sx = crate::config::width() as f64 / self.target_width as f64;
        let sy = crate::config::height() as f64 / self.target_height as f64;
        let last_x = (crate::config::width() - 1).max(0) as f64;
        let last_y = (crate::config::height() - 1).max(0) as f64;
        (
            (x * sx).round().clamp(0.0, last_x) as i32,
            (y * sy).round().clamp(0.0, last_y) as i32,
        )
    }

    fn poll(&mut self, out: &mut VecDeque<Event>) {
        while unsafe { XPending(self.display) } > 0 {
            let mut event: XEvent = unsafe { std::mem::zeroed() };
            unsafe { XNextEvent(self.display, &mut event) };
            let header = unsafe { event.cookie };
            if header.type_ != GENERIC_EVENT || header.extension != self.xi {
                continue;
            }
            if unsafe { XGetEventData(self.display, &mut event) } == 0 {
                continue;
            }
            // XGetEventData fills in `cookie.data` in place; the copy above
            // still has the original null pointer.
            let cookie = unsafe { event.cookie };
            if cookie.data.is_null() {
                unsafe { XFreeEventData(self.display, &mut event) };
                continue;
            }
            let device = unsafe { &*(cookie.data as *const XIDeviceEvent) };
            let from_pen =
                self.stylus.contains(&device.sourceid) || self.stylus.contains(&device.deviceid);
            if from_pen {
                let from_eraser = self.erasers.contains(&device.sourceid)
                    || self.erasers.contains(&device.deviceid);
                ERASER_LAST.store(from_eraser, Ordering::Relaxed);
                let raw_pressure = valuator_value(device, XI_PRESSURE_VALUATOR)
                    .unwrap_or(XI_PRESSURE_SCALE)
                    / XI_PRESSURE_SCALE;
                set_pressure(raw_pressure as f32);
                // Motion events arrive hundreds of times a second; logging each
                // one makes the pointer visibly lag when debug is enabled.
                if matches!(device.evtype, XI_BUTTON_PRESS | XI_BUTTON_RELEASE) {
                    trace_log(format!(
                        "XI event {} source {} detail {} raw pressure {:.2} -> width {:.2}",
                        device.evtype,
                        device.sourceid,
                        device.detail,
                        raw_pressure,
                        pressure_scaled(raw_pressure as f32)
                    ));
                }
                match device.evtype {
                    XI_MOTION => {
                        let (x, y) = self.coordinates(device);
                        out.push_back(Event::Move(x, y));
                    }
                    XI_BUTTON_PRESS => {
                        if valuator_value(device, XI_PRESSURE_VALUATOR).is_none() {
                            set_pressure(1.0);
                        }
                        TOUCHING.store(true, Ordering::Relaxed);
                        if let Some(button) = x_button(device.detail) {
                            out.push_back(Event::Press(button));
                        }
                    }
                    XI_BUTTON_RELEASE => {
                        if let Some(button) = x_button(device.detail) {
                            out.push_back(Event::Release(button));
                        }
                        TOUCHING.store(false, Ordering::Relaxed);
                        set_pressure(0.0);
                    }
                    _ => {}
                }
            }
            unsafe { XFreeEventData(self.display, &mut event) };
        }
    }
}

// Declared separately: XQueryExtension lives in libX11 and takes an Atom name.
#[link(name = "X11")]
unsafe extern "C" {
    fn XQueryExtension(
        display: *mut XDisplay,
        name: *const c_char,
        major_opcode: *mut c_int,
        first_event: *mut c_int,
        first_error: *mut c_int,
    ) -> c_int;
}

const GLFW_PLATFORM: c_int = 0x0005_0003;
const GLFW_PLATFORM_X11: c_int = 0x0006_0004;

// Symbols come from the raylib-sys static library, which already links GLFW.
unsafe extern "C" {
    fn glfwPlatformSupported(platform: c_int) -> c_int;
    fn glfwInitHint(hint: c_int, value: c_int);
}

// GLFW picks Wayland first in a Wayland session, but Wayland gives clients no
// way to read their own window's global position. XInput2 tablet coordinates
// are root-relative, so the stylus path needs an X11 window to map taps into
// client pixels. Force the X11 backend only when a pen is actually plugged in.
pub fn pre_init() {
    let display = unsafe { XOpenDisplay(std::ptr::null()) };
    if display.is_null() {
        return;
    }
    let mut count = 0;
    let info = unsafe { XIQueryDevice(display, XI_ALL_DEVICES, &mut count) };
    let mut has_pen = false;
    if !info.is_null() {
        for i in 0..count as usize {
            let device = unsafe { &*info.add(i) };
            if device.name.is_null() {
                continue;
            }
            let name = unsafe { CStr::from_ptr(device.name) }
                .to_string_lossy()
                .to_lowercase();
            if is_pen_name(&name) {
                has_pen = true;
                trace_log(format!("pre-init pen device {}: {}", device.deviceid, name));
            }
        }
        unsafe { XIFreeDeviceInfo(info) };
    }
    unsafe { XCloseDisplay(display) };

    if has_pen {
        PEN_PRESENT.store(true, Ordering::Relaxed);
    }
    if has_pen && unsafe { glfwPlatformSupported(GLFW_PLATFORM_X11) } != 0 {
        unsafe { glfwInitHint(GLFW_PLATFORM, GLFW_PLATFORM_X11) };
        trace_log("forcing GLFW X11 backend for stylus coordinates");
    }
}

// ---------------------------------------------------------------------------
// evdev fallback (framebuffer / no X server). /dev/input needs read access.

const EV_KEY: u16 = 0x01;
const EV_ABS: u16 = 0x03;
const ABS_X: u16 = 0x00;
const ABS_Y: u16 = 0x01;
const ABS_MT_SLOT: u16 = 0x2f;
const ABS_MT_POSITION_X: u16 = 0x35;
const ABS_MT_POSITION_Y: u16 = 0x36;
const ABS_MT_TRACKING_ID: u16 = 0x39;
const BTN_TOOL_PEN: u16 = 0x140;
const BTN_TOUCH: u16 = 0x14a;
const BTN_STYLUS: u16 = 0x14b;
const BTN_STYLUS2: u16 = 0x14c;

const INPUT_PROP_POINTER: u8 = 0x00;
const INPUT_PROP_DIRECT: u8 = 0x01;

const EVIOC_READ: c_ulong = 2;
const EVIOCGPROP_REQ: c_ulong = ioc(EVIOC_READ, b'E' as c_ulong, 0x09, 1);
const EVIOCGBIT_KEY_REQ: c_ulong = ioc(EVIOC_READ, b'E' as c_ulong, 0x20 + EV_KEY as c_ulong, 96);
const EVIOCGBIT_ABS_REQ: c_ulong = ioc(EVIOC_READ, b'E' as c_ulong, 0x20 + EV_ABS as c_ulong, 8);

const fn ioc(dir: c_ulong, ty: c_ulong, nr: c_ulong, size: c_ulong) -> c_ulong {
    (dir << 30) | (size << 16) | (ty << 8) | nr
}

fn eviocgabs(code: u16) -> c_ulong {
    ioc(
        EVIOC_READ,
        b'E' as c_ulong,
        0x40 + code as c_ulong,
        std::mem::size_of::<input_absinfo>() as c_ulong,
    )
}

fn has_bit(bits: &[u8], code: u16) -> bool {
    bits.get((code / 8) as usize)
        .is_some_and(|byte| byte & (1 << (code % 8)) != 0)
}

fn ioctl_bits(fd: RawFd, request: c_ulong, len: usize) -> Option<Vec<u8>> {
    let mut bits = vec![0u8; len];
    let rc = unsafe { libc::ioctl(fd, request, bits.as_mut_ptr() as *mut c_void) };
    (rc >= 0).then_some(bits)
}

fn has_prop(fd: RawFd, property: u8) -> bool {
    let mut byte = 0u8;
    let rc = unsafe { libc::ioctl(fd, EVIOCGPROP_REQ, &mut byte as *mut u8 as *mut c_void) };
    rc >= 0 && byte & (1 << property) != 0
}

fn abs_range(fd: RawFd, code: u16) -> Option<(i32, i32)> {
    let mut info: input_absinfo = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::ioctl(fd, eviocgabs(code), &mut info as *mut _ as *mut c_void) };
    (rc >= 0 && info.maximum > info.minimum).then_some((info.minimum, info.maximum))
}

fn axis_to_pixel(value: i32, min: i32, max: i32, screen: i32) -> i32 {
    let last = (screen - 1).max(0);
    if max <= min {
        return value.clamp(0, last);
    }
    let ratio = (value - min) as f64 / (max - min) as f64;
    (ratio * last as f64).round().clamp(0.0, last as f64) as i32
}

struct EvdevDevice {
    fd: RawFd,
    x_code: u16,
    y_code: u16,
    x_range: (i32, i32),
    y_range: (i32, i32),
    contact_code: Option<u16>,
    multitouch: bool,
    slot: i32,
    down: bool,
    x: i32,
    y: i32,
}

impl Drop for EvdevDevice {
    fn drop(&mut self) {
        unsafe { libc::close(self.fd) };
    }
}

impl EvdevDevice {
    fn open(path: &std::path::Path) -> Option<Self> {
        let cpath = CString::new(path.as_os_str().as_bytes()).ok()?;
        let fd = unsafe { libc::open(cpath.as_ptr(), libc::O_RDONLY | libc::O_NONBLOCK) };
        if fd < 0 {
            return None;
        }

        let (Some(key_bits), Some(abs_bits)) = (
            ioctl_bits(fd, EVIOCGBIT_KEY_REQ, 96),
            ioctl_bits(fd, EVIOCGBIT_ABS_REQ, 8),
        ) else {
            unsafe { libc::close(fd) };
            return None;
        };

        let direct = has_prop(fd, INPUT_PROP_DIRECT);
        let pen = has_bit(&key_bits, BTN_TOOL_PEN) || has_bit(&key_bits, BTN_STYLUS);
        if (!direct && !pen) || (!direct && has_prop(fd, INPUT_PROP_POINTER)) {
            unsafe { libc::close(fd) };
            return None;
        }

        let multitouch =
            has_bit(&abs_bits, ABS_MT_POSITION_X) && has_bit(&abs_bits, ABS_MT_POSITION_Y);
        let (x_code, y_code) = if multitouch {
            (ABS_MT_POSITION_X, ABS_MT_POSITION_Y)
        } else if has_bit(&abs_bits, ABS_X) && has_bit(&abs_bits, ABS_Y) {
            (ABS_X, ABS_Y)
        } else {
            unsafe { libc::close(fd) };
            return None;
        };
        let (Some(x_range), Some(y_range)) = (abs_range(fd, x_code), abs_range(fd, y_code)) else {
            unsafe { libc::close(fd) };
            return None;
        };
        let contact_code = if multitouch {
            None
        } else if has_bit(&key_bits, BTN_TOUCH) {
            Some(BTN_TOUCH)
        } else if pen {
            Some(BTN_TOOL_PEN)
        } else {
            unsafe { libc::close(fd) };
            return None;
        };

        PEN_PRESENT.store(true, Ordering::Relaxed);
        trace_log(format!("evdev pen: {}", path.display()));
        Some(Self {
            fd,
            x_code,
            y_code,
            x_range,
            y_range,
            contact_code,
            multitouch,
            slot: 0,
            down: false,
            x: x_range.0,
            y: y_range.0,
        })
    }

    fn position(&self) -> Event {
        Event::Move(
            axis_to_pixel(
                self.x,
                self.x_range.0,
                self.x_range.1,
                crate::config::width(),
            ),
            axis_to_pixel(
                self.y,
                self.y_range.0,
                self.y_range.1,
                crate::config::height(),
            ),
        )
    }

    fn set_down(&mut self, down: bool, out: &mut VecDeque<Event>) {
        if down == self.down {
            return;
        }
        self.down = down;
        if down {
            out.push_back(self.position());
            out.push_back(Event::Press(LEFT));
        } else {
            out.push_back(Event::Release(LEFT));
        }
    }

    fn consume(&mut self, event: &input_event, out: &mut VecDeque<Event>) {
        match event.type_ {
            EV_ABS => {
                if event.code == self.x_code || event.code == self.y_code {
                    if self.multitouch && event.code == self.x_code && self.slot != 0 {
                        return;
                    }
                    if event.code == self.x_code {
                        self.x = event.value;
                    } else {
                        self.y = event.value;
                    }
                    if self.down {
                        out.push_back(self.position());
                    }
                } else if event.code == ABS_MT_SLOT {
                    self.slot = event.value;
                } else if event.code == ABS_MT_TRACKING_ID && self.multitouch && self.slot == 0 {
                    self.set_down(event.value >= 0, out);
                }
            }
            EV_KEY => {
                if Some(event.code) == self.contact_code {
                    self.set_down(event.value != 0, out);
                } else if event.code == BTN_STYLUS && self.down {
                    out.push_back(if event.value != 0 {
                        Event::Press(RIGHT)
                    } else {
                        Event::Release(RIGHT)
                    });
                } else if event.code == BTN_STYLUS2 && self.down {
                    out.push_back(if event.value != 0 {
                        Event::Press(MIDDLE)
                    } else {
                        Event::Release(MIDDLE)
                    });
                }
            }
            _ => {}
        }
    }
}

fn watch_evdev() {
    let mut devices: HashMap<PathBuf, EvdevDevice> = HashMap::new();
    let mut next_scan = Instant::now();

    loop {
        if Instant::now() >= next_scan {
            next_scan += Duration::from_secs(2);
            if let Ok(entries) = std::fs::read_dir("/dev/input") {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if !path
                        .file_name()
                        .is_some_and(|name| name.as_bytes().starts_with(b"event"))
                        || devices.contains_key(&path)
                    {
                        continue;
                    }
                    if let Some(device) = EvdevDevice::open(&path) {
                        devices.insert(path, device);
                    }
                }
            }
        }

        let mut fds: Vec<pollfd> = devices
            .values()
            .map(|device| pollfd {
                fd: device.fd,
                events: POLLIN,
                revents: 0,
            })
            .collect();
        let timeout = if fds.is_empty() { 250 } else { 500 };
        let ready = unsafe { poll(fds.as_mut_ptr(), fds.len() as nfds_t, timeout) };
        if ready <= 0 {
            continue;
        }

        let mut events = queue().lock().unwrap();
        for (pfd, device) in fds.iter().zip(devices.values_mut()) {
            if pfd.revents & POLLIN == 0 {
                continue;
            }
            loop {
                let mut raw: input_event = unsafe { std::mem::zeroed() };
                let n = unsafe {
                    libc::read(
                        device.fd,
                        &mut raw as *mut input_event as *mut c_void,
                        std::mem::size_of::<input_event>(),
                    )
                };
                if n != std::mem::size_of::<input_event>() as isize {
                    break;
                }
                device.consume(&raw, &mut events);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Injection into raylib

// raylib AutomationEventType values (internal enum in rcore.c).
const INPUT_MOUSE_BUTTON_UP: u32 = 5;
const INPUT_MOUSE_BUTTON_DOWN: u32 = 6;
const INPUT_MOUSE_POSITION: u32 = 7;

fn play(event: Event) {
    let raw = match event {
        Event::Move(x, y) => AutomationEvent {
            frame: 0,
            type_: INPUT_MOUSE_POSITION,
            params: [x, y, 0, 0],
        },
        Event::Press(button) => AutomationEvent {
            frame: 0,
            type_: INPUT_MOUSE_BUTTON_DOWN,
            params: [button as c_int, 0, 0, 0],
        },
        Event::Release(button) => AutomationEvent {
            frame: 0,
            type_: INPUT_MOUSE_BUTTON_UP,
            params: [button as c_int, 0, 0, 0],
        },
    };
    unsafe { ffi::PlayAutomationEvent(raw) };
}

// Drain queued stylus events into raylib. Call once per frame, after the
// screen size is known and before any input handler reads mouse state.
pub fn apply(_rl: &mut RaylibHandle) {
    let slot = X11.get_or_init(|| Mutex::new(XConnection::open()));
    {
        let mut guard = slot.lock().unwrap();
        if let Some(connection) = guard.as_mut() {
            connection.refresh();
            connection.poll(&mut queue().lock().unwrap());
        } else {
            // XInput2 unavailable: try raw kernel devices instead. This needs
            // read access to /dev/input/event* (usually the `input` group).
            EVDEV_WATCHER.get_or_init(|| {
                std::thread::Builder::new()
                    .name("stylus-evdev".into())
                    .spawn(watch_evdev)
                    .expect("spawn stylus watcher");
            });
        }
    }

    let mut out = output().lock().unwrap();
    // Apply deferred state at frame boundaries. A press and release arriving
    // in the same batch must span two frames or raylib sees neither.
    let mut deferred_this_frame = [false; BUTTONS];
    for button in 0..BUTTONS {
        if out.pending_press[button] {
            out.pending_press[button] = false;
            out.active[button] = true;
            play(Event::Press(button as u8));
        } else if out.pending_release[button] {
            out.pending_release[button] = false;
            out.active[button] = false;
            play(Event::Release(button as u8));
            deferred_this_frame[button] = true;
        }
    }

    let mut events = queue().lock().unwrap();
    while let Some(event) = events.pop_front() {
        match event {
            Event::Move(x, y) => play(Event::Move(x, y)),
            Event::Press(button) => {
                let index = button as usize;
                if deferred_this_frame[index] {
                    // A release was just applied; the next press must wait for
                    // raylib's previous/current state to advance again.
                    out.pending_press[index] = true;
                } else {
                    out.active[index] = true;
                    play(Event::Press(button));
                }
            }
            Event::Release(button) => {
                let index = button as usize;
                if out.active[index] {
                    out.pending_release[index] = true;
                    out.active[index] = false;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digitizer_range_maps_to_window_pixels() {
        assert_eq!(axis_to_pixel(0, 0, 32767, 800), 0);
        assert_eq!(axis_to_pixel(32767, 0, 32767, 800), 799);
        assert_eq!(axis_to_pixel(16384, 0, 32767, 800), 400);
        assert_eq!(axis_to_pixel(-50, 0, 1000, 100), 0);
        assert_eq!(axis_to_pixel(1100, 0, 1000, 100), 99);
    }

    #[test]
    fn capability_bits_are_indexed_per_code() {
        let bits = [0b0000_0001, 0b0000_0010];
        assert!(has_bit(&bits, 0));
        assert!(has_bit(&bits, 9));
        assert!(!has_bit(&bits, 1));
        assert!(!has_bit(&bits, 24));
    }

    #[test]
    fn light_pressure_is_amplified_without_losing_range() {
        assert!((pressure_curve(0.0) - 0.2).abs() < 0.001);
        assert!((pressure_curve(0.1) - 0.519).abs() < 0.01);
        assert!((pressure_curve(1.0) - 1.0).abs() < 0.001);

        set_pressure_sensitivity(1.0);
        TOUCHING.store(true, Ordering::Relaxed);
        set_pressure(0.1);
        assert!((pressure() - 0.519).abs() < 0.01);

        // Zero sensitivity means pressure no longer narrows the stroke.
        set_pressure_sensitivity(0.0);
        set_pressure(0.1);
        assert!((pressure() - 1.0).abs() < 0.001);

        // Half sensitivity lands halfway between flat and the curve.
        set_pressure_sensitivity(0.5);
        set_pressure(0.0);
        assert!((pressure() - 0.6).abs() < 0.001);

        set_pressure_sensitivity(1.0);
        TOUCHING.store(false, Ordering::Relaxed);
    }

    #[test]
    fn ffi_layout_matches_xinput2_abi() {
        assert_eq!(std::mem::size_of::<XIDeviceEvent>(), 200);
        assert_eq!(std::mem::size_of::<XGenericEventCookie>(), 56);
        assert_eq!(std::mem::size_of::<XIDeviceInfo>(), 40);
        assert_eq!(std::mem::size_of::<XEvent>(), 192);
        assert_eq!(XI_MASK_LEN, 5);
    }
}
