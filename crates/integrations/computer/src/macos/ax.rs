#![allow(unsafe_code, non_upper_case_globals)]

use crate::Button;
use nanocode_sys::core_foundation::{Object, Reference, TypeId};
use nanocode_sys::libc;
use std::{
    ffi::c_void,
    ptr,
    sync::atomic::{AtomicI64, Ordering},
    thread,
    time::Duration,
};

pub type AXError = i32;
pub const AX_SUCCESS: AXError = 0;
pub const AX_NO_VALUE: AXError = -25212;
const AX_POINT: u32 = 1;
const AX_SIZE: u32 = 2;
const MESSAGING_TIMEOUT: f32 = 1.0;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CGPoint {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CGSize {
    width: f64,
    height: f64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CGRect {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    static kAXTrustedCheckOptionPrompt: Reference;
    fn AXIsProcessTrusted() -> bool;
    fn AXIsProcessTrustedWithOptions(options: Reference) -> bool;
    fn AXValueGetValue(value: Reference, kind: u32, out: *mut c_void) -> bool;
    fn AXUIElementGetTypeID() -> TypeId;
    fn AXUIElementCreateApplication(pid: i32) -> Reference;
    fn AXUIElementCopyAttributeValue(
        element: Reference,
        attribute: Reference,
        value: *mut Reference,
    ) -> AXError;
    fn AXValueGetTypeID() -> TypeId;
    fn AXUIElementSetMessagingTimeout(element: Reference, seconds: f32) -> AXError;
    fn AXUIElementSetAttributeValue(
        element: Reference,
        attribute: Reference,
        value: Reference,
    ) -> AXError;
    fn AXUIElementCopyActionNames(element: Reference, names: *mut Reference) -> AXError;
    fn AXUIElementPerformAction(element: Reference, action: Reference) -> AXError;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFBooleanTrue: Reference;
    fn CFBundleGetValueForInfoDictionaryKey(bundle: Reference, key: Reference) -> Reference;
    fn CFBundleGetIdentifier(bundle: Reference) -> Reference;
    fn CFBundleCreate(allocator: Reference, url: Reference) -> Reference;
    fn CFURLCreateFromFileSystemRepresentation(
        allocator: Reference,
        path: *const u8,
        length: isize,
        directory: bool,
    ) -> Reference;
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGEventCreateKeyboardEvent(source: Reference, key: u16, down: bool) -> Reference;
    fn CGEventSetFlags(event: Reference, flags: u64);
    fn CGEventKeyboardSetUnicodeString(event: Reference, length: usize, text: *const u16);
    fn CGEventPostToPid(pid: i32, event: Reference);
    fn CGWindowListCopyWindowInfo(option: u32, relative_to: u32) -> Reference;
    fn CGWindowListCreateImage(
        bounds: CGRect,
        option: u32,
        window: u32,
        image_option: u32,
    ) -> Reference;
    fn CGPreflightScreenCaptureAccess() -> bool;
    fn CGRequestScreenCaptureAccess() -> bool;
    fn CGEventCreateMouseEvent(source: Reference, kind: u32, at: CGPoint, button: u32)
    -> Reference;
    fn CGEventCreateScrollWheelEvent(
        source: Reference,
        units: u32,
        count: u32,
        wheel: i32,
        ...
    ) -> Reference;
    fn CGEventSetLocation(event: Reference, at: CGPoint);
    fn CGEventSourceCreate(state: i32) -> Reference;
    fn CGEventSourceKeyState(state_id: i32, key: u16) -> bool;
    fn CGEventSetIntegerValueField(event: Reference, field: u32, value: i64);
    fn CGSessionCopyCurrentDictionary() -> Reference;
}

#[link(name = "ImageIO", kind = "framework")]
unsafe extern "C" {
    static kCGImageDestinationLossyCompressionQuality: Reference;
    fn CGImageDestinationCreateWithData(
        data: Reference,
        kind: Reference,
        count: usize,
        options: Reference,
    ) -> Reference;
    fn CGImageDestinationAddImage(destination: Reference, image: Reference, properties: Reference);
    fn CGImageDestinationFinalize(destination: Reference) -> bool;
    fn CGColorSpaceCreateDeviceRGB() -> Reference;
    fn CGDataProviderCreateWithData(
        info: *mut c_void,
        data: *const c_void,
        size: usize,
        release_data: Option<unsafe extern "C" fn(*mut c_void, *const c_void, usize)>,
    ) -> Reference;
    fn CGImageCreate(
        width: usize,
        height: usize,
        bits_per_component: usize,
        bits_per_pixel: usize,
        bytes_per_row: usize,
        space: Reference,
        bitmap_info: u32,
        provider: Reference,
        decode: *const f64,
        should_interpolate: bool,
        intent: u32,
    ) -> Reference;
}

pub fn trusted() -> bool {
    unsafe { AXIsProcessTrusted() }
}

pub fn request_trust() -> bool {
    let prompt = unsafe { Object::from_get_rule(kAXTrustedCheckOptionPrompt) }
        .expect("kAXTrustedCheckOptionPrompt is a constant string");
    let options = Object::dictionary(&[(&prompt, &Object::true_value())]);
    unsafe { AXIsProcessTrustedWithOptions(options.as_ptr()) }
}

pub fn screen_recording() -> bool {
    unsafe { CGPreflightScreenCaptureAccess() }
}

pub(crate) fn escape_pressed() -> bool {
    unsafe { CGEventSourceKeyState(1, 53) }
}

pub fn request_screen_recording() -> bool {
    unsafe { CGRequestScreenCaptureAccess() }
}

pub fn locked() -> bool {
    let Some(session) = (unsafe { Object::from_create_rule(CGSessionCopyCurrentDictionary()) })
    else {
        return false;
    };
    session
        .dictionary_find(&Object::static_string("CGSSessionScreenIsLocked"))
        .and_then(|l| l.boolean())
        .unwrap_or(false)
}

pub struct Element(Object);

unsafe impl Send for Element {}

impl Element {
    pub fn application(pid: i32) -> Option<Self> {
        unsafe { Object::from_create_rule(AXUIElementCreateApplication(pid)) }.map(Self::bounded)
    }

    fn bounded(object: Object) -> Self {
        unsafe { AXUIElementSetMessagingTimeout(object.as_ptr(), MESSAGING_TIMEOUT) };
        Self(object)
    }

    fn copy(&self, attribute: &str) -> Result<Object, AXError> {
        let name = Object::string(attribute);
        let mut value: Reference = ptr::null();
        let err =
            unsafe { AXUIElementCopyAttributeValue(self.0.as_ptr(), name.as_ptr(), &mut value) };
        if err != AX_SUCCESS {
            return Err(err);
        }
        unsafe { Object::from_create_rule(value) }.ok_or(AX_NO_VALUE)
    }

    pub fn text(&self, attribute: &str) -> Option<String> {
        self.copy(attribute).ok()?.text()
    }

    pub fn element(&self, attribute: &str) -> Option<Self> {
        let value = self.copy(attribute).ok()?;
        (value.type_id() == unsafe { AXUIElementGetTypeID() }).then(|| Self::bounded(value))
    }

    pub fn elements(&self, attribute: &str, max: usize) -> Vec<Self> {
        let Ok(value) = self.copy(attribute) else {
            return Vec::new();
        };
        let kind = unsafe { AXUIElementGetTypeID() };
        value
            .array_values(max)
            .into_iter()
            .filter(|i| i.type_id() == kind)
            .map(Self::bounded)
            .collect()
    }

    pub fn is_window(&self) -> bool {
        self.text("AXRole").as_deref() == Some("AXWindow")
    }

    pub fn set_string_attribute(&self, attribute: &str, value: &str) -> Result<(), AXError> {
        let (attr, val) = (Object::string(attribute), Object::string(value));
        let err =
            unsafe { AXUIElementSetAttributeValue(self.0.as_ptr(), attr.as_ptr(), val.as_ptr()) };
        (err == AX_SUCCESS).then_some(()).ok_or(err)
    }

    pub fn actions(&self) -> Vec<String> {
        let mut names: Reference = ptr::null();
        if unsafe { AXUIElementCopyActionNames(self.0.as_ptr(), &mut names) } != AX_SUCCESS {
            return Vec::new();
        }
        let Some(array) = (unsafe { Object::from_create_rule(names) }) else {
            return Vec::new();
        };
        array
            .array_values(32)
            .into_iter()
            .filter_map(|i| i.text())
            .collect()
    }

    pub fn perform_action(&self, action: &str) -> Result<(), AXError> {
        let name = Object::string(action);
        let err = unsafe { AXUIElementPerformAction(self.0.as_ptr(), name.as_ptr()) };
        (err == AX_SUCCESS).then_some(()).ok_or(err)
    }

    pub fn frame(&self) -> Option<(f64, f64, f64, f64)> {
        let (position, size) = (self.copy("AXPosition").ok()?, self.copy("AXSize").ok()?);
        let kind = unsafe { AXValueGetTypeID() };
        if position.type_id() != kind || size.type_id() != kind {
            return None;
        }
        let (mut at, mut dim) = (CGPoint::default(), CGSize::default());
        let ok = unsafe {
            AXValueGetValue(position.as_ptr(), AX_POINT, (&raw mut at).cast())
                && AXValueGetValue(size.as_ptr(), AX_SIZE, (&raw mut dim).cast())
        };
        ok.then_some((at.x, at.y, dim.width, dim.height))
    }
}

pub fn post_key(pid: i32, code: u16, flags: u64, down: bool, text: Option<&[u16]>) {
    let Some(event) =
        (unsafe { Object::from_create_rule(CGEventCreateKeyboardEvent(ptr::null(), code, down)) })
    else {
        return;
    };
    unsafe {
        CGEventSetFlags(event.as_ptr(), flags);
        if let Some(text) = text {
            CGEventKeyboardSetUnicodeString(event.as_ptr(), text.len(), text.as_ptr());
        }
        CGEventPostToPid(pid, event.as_ptr());
    }
}

const HID_SYSTEM_STATE: i32 = 1;
const MOUSE_MOVED: u32 = 5;
const LEFT_MOUSE_DRAGGED: u32 = 6;
const MOUSE_BUTTON_LEFT: u32 = 0;
const FIELD_CLICK_STATE: u32 = 1;
const FIELD_BUTTON_NUMBER: u32 = 3;
const FIELD_MOUSE_DELTA_X: u32 = 4;
const FIELD_MOUSE_DELTA_Y: u32 = 5;
const FIELD_SUBTYPE: u32 = 7;
const FIELD_TARGET_PID: u32 = 40;
const FIELD_WINDOW_NUMBER: u32 = 51;
const FIELD_CLICK_GROUP: u32 = 58;
const FIELD_WINDOW_UNDER_POINTER: u32 = 91;
const FIELD_WINDOW_THAT_CAN_HANDLE: u32 = 92;
const SUBTYPE_TOUCH: i64 = 3;
const PRIMER_SETTLE: Duration = Duration::from_millis(4);
const PRESS_HOLD: Duration = Duration::from_millis(8);
const CLICK_GAP: Duration = Duration::from_millis(80);
const DRAG_STEPS: usize = 12;
const DRAG_STEP_DELAY: Duration = Duration::from_millis(8);

static GESTURES: AtomicI64 = AtomicI64::new(0);

const fn mouse_kinds(button: Button) -> (u32, u32, u32) {
    match button {
        Button::Left => (1, 2, 0),
        Button::Right => (3, 4, 1),
        Button::Middle => (25, 26, 2),
    }
}

fn with_event_source<T>(f: impl FnOnce(Reference) -> T) -> T {
    let source = unsafe { Object::from_create_rule(CGEventSourceCreate(HID_SYSTEM_STATE)) };
    f(source.as_ref().map_or(ptr::null(), Object::as_ptr))
}

struct Gesture {
    pid: i32,
    window: Option<u32>,
    group: i64,
}

impl Gesture {
    fn new(pid: i32, window: Option<u32>) -> Self {
        Self {
            pid,
            window,
            group: GESTURES.fetch_add(1, Ordering::Relaxed) + 1,
        }
    }

    fn post(&self, event: Option<Object>) {
        let Some(event) = event else {
            return;
        };
        unsafe {
            CGEventSetIntegerValueField(event.as_ptr(), FIELD_TARGET_PID, self.pid.into());
            if let Some(w) = self.window {
                CGEventSetIntegerValueField(event.as_ptr(), FIELD_WINDOW_NUMBER, w.into());
                CGEventSetIntegerValueField(event.as_ptr(), FIELD_CLICK_GROUP, self.group);
                CGEventSetIntegerValueField(event.as_ptr(), FIELD_WINDOW_UNDER_POINTER, w.into());
                CGEventSetIntegerValueField(event.as_ptr(), FIELD_WINDOW_THAT_CAN_HANDLE, w.into());
            }
            CGEventPostToPid(self.pid, event.as_ptr());
        }
    }

    fn mouse(
        &self,
        kind: u32,
        at: (f64, f64),
        button: u32,
        clicks: u32,
        flags: u64,
        delta: Option<(i64, i64)>,
    ) {
        let event = with_event_source(|src| unsafe {
            Object::from_create_rule(CGEventCreateMouseEvent(
                src,
                kind,
                CGPoint { x: at.0, y: at.1 },
                button,
            ))
        });
        if let Some(e) = &event {
            unsafe {
                if flags != 0 {
                    CGEventSetFlags(e.as_ptr(), flags);
                }
                CGEventSetIntegerValueField(e.as_ptr(), FIELD_CLICK_STATE, clicks.into());
                CGEventSetIntegerValueField(e.as_ptr(), FIELD_BUTTON_NUMBER, button.into());
                if let Some((dx, dy)) = delta {
                    CGEventSetIntegerValueField(e.as_ptr(), FIELD_MOUSE_DELTA_X, dx);
                    CGEventSetIntegerValueField(e.as_ptr(), FIELD_MOUSE_DELTA_Y, dy);
                }
                CGEventSetIntegerValueField(e.as_ptr(), FIELD_SUBTYPE, SUBTYPE_TOUCH);
            }
        }
        self.post(event);
    }

    fn prime(&self, at: (f64, f64), button: u32) {
        self.mouse(MOUSE_MOVED, at, button, 0, 0, None);
        thread::sleep(PRIMER_SETTLE);
    }
}

pub fn click_with(
    pid: i32,
    window: Option<u32>,
    at: (f64, f64),
    button: Button,
    count: u32,
    flags: u64,
    duration: Option<Duration>,
) {
    let (down, up, number) = mouse_kinds(button);
    let hold = duration.unwrap_or(PRESS_HOLD);
    let gesture = Gesture::new(pid, window);
    gesture.prime(at, number);
    for clicks in 1..=count.max(1) {
        gesture.mouse(down, at, number, clicks, flags, None);
        thread::sleep(hold);
        gesture.mouse(up, at, number, clicks, flags, None);
        if clicks < count {
            thread::sleep(CLICK_GAP);
        }
    }
}

pub fn press_key_for(pid: i32, code: u16, flags: u64, duration: Duration) {
    post_key(pid, code, flags, true, None);
    if !duration.is_zero() {
        thread::sleep(duration);
    }
    post_key(pid, code, flags, false, None);
}

pub fn drag(pid: i32, window: Option<u32>, from: (f64, f64), to: (f64, f64)) {
    let (down, up, number) = mouse_kinds(Button::Left);
    let gesture = Gesture::new(pid, window);
    gesture.prime(from, number);
    gesture.mouse(down, from, number, 1, 0, None);
    thread::sleep(PRESS_HOLD);
    let mut prev = from;
    for step in 1..=DRAG_STEPS {
        let t = step as f64 / DRAG_STEPS as f64;
        let next = (from.0 + (to.0 - from.0) * t, from.1 + (to.1 - from.1) * t);
        let delta = (
            (next.0 - prev.0).round() as i64,
            (next.1 - prev.1).round() as i64,
        );
        gesture.mouse(LEFT_MOUSE_DRAGGED, next, number, 1, 0, Some(delta));
        prev = next;
        thread::sleep(DRAG_STEP_DELAY);
    }
    gesture.mouse(up, to, number, 1, 0, None);
}

pub fn scroll(pid: i32, window: Option<u32>, at: (f64, f64), horizontal: i32, vertical: i32) {
    let gesture = Gesture::new(pid, window);
    gesture.prime(at, MOUSE_BUTTON_LEFT);
    let event = with_event_source(|src| unsafe {
        Object::from_create_rule(CGEventCreateScrollWheelEvent(
            src, 0, 2, vertical, horizontal,
        ))
    });
    if let Some(e) = &event {
        unsafe { CGEventSetLocation(e.as_ptr(), CGPoint { x: at.0, y: at.1 }) };
    }
    gesture.post(event);
}

pub fn screenshot_window_id(id: u32, max_b64: usize) -> Result<Option<Vec<u8>>, String> {
    if !unsafe { CGPreflightScreenCaptureAccess() } {
        return Err(
            "screenshots need Screen Recording permission; the state above stands without one"
                .into(),
        );
    }
    let null = CGRect {
        x: f64::INFINITY,
        y: f64::INFINITY,
        width: 0.0,
        height: 0.0,
    };
    let image = unsafe {
        Object::from_create_rule(CGWindowListCreateImage(
            null,
            1 << 3,
            id,
            (1 << 0) | (1 << 4),
        ))
    }
    .ok_or("the window could not be captured")?;
    Ok(encode_jpeg_budget(&image, &[0.8, 0.5, 0.3], max_b64))
}

pub fn encode_bgra_jpeg(
    bgra: &[u8],
    width: usize,
    height: usize,
    bytes_per_row: usize,
    qualities: &[f64],
    max_b64: usize,
) -> Option<Vec<u8>> {
    let space = unsafe { Object::from_create_rule(CGColorSpaceCreateDeviceRGB()) }?;
    let provider = unsafe {
        Object::from_create_rule(CGDataProviderCreateWithData(
            ptr::null_mut(),
            bgra.as_ptr().cast(),
            bgra.len(),
            None,
        ))
    }?;
    let image = unsafe {
        Object::from_create_rule(CGImageCreate(
            width,
            height,
            8,
            32,
            bytes_per_row,
            space.as_ptr(),
            (2 << 12) | 2,
            provider.as_ptr(),
            ptr::null(),
            false,
            0,
        ))
    }?;
    encode_jpeg_budget(&image, qualities, max_b64)
}

fn encode_jpeg_budget(image: &Object, qualities: &[f64], max_b64: usize) -> Option<Vec<u8>> {
    let max_raw = (max_b64 / 4) * 3;
    qualities
        .iter()
        .filter_map(|&q| jpeg(image, q))
        .find(|bytes| bytes.len() <= max_raw)
}

fn jpeg(image: &Object, quality: f64) -> Option<Vec<u8>> {
    let data = Object::mutable_data()?;
    let kind = Object::string("public.jpeg");
    let dest = unsafe {
        Object::from_create_rule(CGImageDestinationCreateWithData(
            data.as_ptr(),
            kind.as_ptr(),
            1,
            ptr::null(),
        ))
    }?;
    let key = unsafe { Object::from_get_rule(kCGImageDestinationLossyCompressionQuality) }
        .expect("kCGImageDestinationLossyCompressionQuality is a constant string");
    let options = Object::dictionary(&[(&key, &Object::number(quality))]);
    unsafe { CGImageDestinationAddImage(dest.as_ptr(), image.as_ptr(), options.as_ptr()) };
    unsafe { CGImageDestinationFinalize(dest.as_ptr()) }.then(|| data.data_bytes())
}

pub fn processes() -> Vec<(i32, String)> {
    let mut pids = vec![0i32; 8192];
    let count =
        unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), (pids.len() * 4) as i32) };
    pids.truncate(count.max(0) as usize);
    pids.into_iter()
        .filter(|&pid| pid > 0)
        .filter_map(|pid| {
            let mut buf = vec![0u8; 4096];
            let len = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
            (len > 0).then(|| {
                (
                    pid,
                    String::from_utf8_lossy(&buf[..len as usize]).into_owned(),
                )
            })
        })
        .collect()
}

pub fn bundle_info(path: &str) -> (String, String, bool) {
    let stem = path
        .rsplit('/')
        .next()
        .unwrap_or(path)
        .trim_end_matches(".app")
        .to_owned();
    let Some(url) = (unsafe {
        Object::from_create_rule(CFURLCreateFromFileSystemRepresentation(
            ptr::null(),
            path.as_ptr(),
            path.len() as isize,
            true,
        ))
    }) else {
        return (String::new(), stem, false);
    };
    let Some(bundle) =
        (unsafe { Object::from_create_rule(CFBundleCreate(ptr::null(), url.as_ptr())) })
    else {
        return (String::new(), stem, false);
    };
    let value = |o: Reference| unsafe { Object::from_get_rule(o) };
    let string = |o: Reference| value(o).and_then(|v| v.text());
    let key = |name: &str| {
        let name = Object::string(name);
        unsafe { CFBundleGetValueForInfoDictionaryKey(bundle.as_ptr(), name.as_ptr()) }
    };
    let truthy = |o: Reference| {
        value(o).is_some_and(|v| {
            v.boolean()
                .or_else(|| v.is_string().then(|| v.text_equals("1")))
                .or_else(|| v.integer().map(|n| n != 0))
                .unwrap_or(false)
        })
    };
    let id = string(unsafe { CFBundleGetIdentifier(bundle.as_ptr()) }).unwrap_or_default();
    let name = string(key("CFBundleDisplayName"))
        .or_else(|| string(key("CFBundleName")))
        .unwrap_or(stem);
    (
        id,
        name,
        truthy(key("LSUIElement")) || truthy(key("LSBackgroundOnly")),
    )
}

fn copy_window_list() -> Option<Object> {
    unsafe { Object::from_create_rule(CGWindowListCopyWindowInfo((1 << 0) | (1 << 4), 0)) }
}

pub fn on_screen() -> Vec<i32> {
    let Some(windows) = copy_window_list() else {
        return Vec::new();
    };
    let (k_layer, k_pid) = (
        Object::static_string("kCGWindowLayer"),
        Object::static_string("kCGWindowOwnerPID"),
    );
    windows
        .array_values(4096)
        .into_iter()
        .filter(|w| w.dictionary_value(&k_layer).and_then(|v| v.integer()) == Some(0))
        .filter_map(|w| {
            w.dictionary_value(&k_pid)
                .and_then(|v| v.integer())
                .map(|p| p as i32)
        })
        .collect()
}

pub fn pid_alive(pid: i64) -> bool {
    if pid <= 0 || unsafe { libc::kill(pid as i32, 0) != 0 } {
        return false;
    }
    let mut buf = [0u8; 4096];
    unsafe { libc::proc_pidpath(pid as i32, buf.as_mut_ptr().cast(), buf.len() as u32) > 0 }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct WindowSnapshot {
    pub frontmost: Option<(i64, u32)>,
    pub target: Option<(u32, (f64, f64, f64, f64))>,
}

pub fn focus_app(pid: i64) {
    if let Some(app) = Element::application(pid as i32) {
        let attr = Object::static_string("AXFrontmost");
        unsafe {
            let _ = AXUIElementSetAttributeValue(app.0.as_ptr(), attr.as_ptr(), kCFBooleanTrue);
        }
    }
}

struct WindowKeys {
    layer: Object,
    pid: Object,
    num: Object,
    bounds: Object,
    x: Object,
    y: Object,
    w: Object,
    h: Object,
}

impl WindowKeys {
    fn new() -> Self {
        Self {
            layer: Object::static_string("kCGWindowLayer"),
            pid: Object::static_string("kCGWindowOwnerPID"),
            num: Object::static_string("kCGWindowNumber"),
            bounds: Object::static_string("kCGWindowBounds"),
            x: Object::static_string("X"),
            y: Object::static_string("Y"),
            w: Object::static_string("Width"),
            h: Object::static_string("Height"),
        }
    }

    fn parse(&self, entry: &Object) -> Option<(i64, u32, (f64, f64, f64, f64))> {
        if entry
            .dictionary_value(&self.layer)
            .and_then(|v| v.integer())
            != Some(0)
        {
            return None;
        }
        let pid = entry
            .dictionary_value(&self.pid)
            .and_then(|v| v.integer())?;
        let win_num = entry
            .dictionary_value(&self.num)
            .and_then(|v| v.integer())
            .and_then(|n| u32::try_from(n).ok())
            .filter(|&n| n != 0)?;
        let b = entry.dictionary_value(&self.bounds)?;
        let (x, y, w, h) = (
            b.dictionary_value(&self.x).and_then(|v| v.float())?,
            b.dictionary_value(&self.y).and_then(|v| v.float())?,
            b.dictionary_value(&self.w).and_then(|v| v.float())?,
            b.dictionary_value(&self.h).and_then(|v| v.float())?,
        );
        (w >= 1.0 && h >= 1.0).then_some((pid, win_num, (x, y, w, h)))
    }
}

pub fn window_snapshot(target_pid: i64) -> WindowSnapshot {
    let Some(windows) = copy_window_list() else {
        return WindowSnapshot::default();
    };
    let keys = WindowKeys::new();
    let (mut frontmost, mut fb_frontmost, mut target, mut fb_target) = (None, None, None, None);
    for entry in windows.array_values(512) {
        let Some((pid, win_num, frame)) = keys.parse(&entry) else {
            continue;
        };
        if frame.2 <= 160.0 && frame.3 <= 36.0 {
            fb_frontmost.get_or_insert((pid, win_num));
            if pid == target_pid {
                fb_target.get_or_insert((win_num, frame));
            }
            continue;
        }
        frontmost.get_or_insert((pid, win_num));
        if pid == target_pid {
            target.get_or_insert((win_num, frame));
        }
        if frontmost.is_some() && target.is_some() {
            break;
        }
    }
    WindowSnapshot {
        frontmost: frontmost.or(fb_frontmost),
        target: target.or(fb_target),
    }
}

#[derive(Clone, Debug)]
pub struct WindowInfo {
    pub window_id: u32,
    pub pid: i64,
    pub owner_name: String,
    pub title: String,
    pub frame: (f64, f64, f64, f64),
}

pub fn list_windows_cg(wanted_pid: Option<i64>) -> Vec<WindowInfo> {
    let Some(windows) = copy_window_list() else {
        return Vec::new();
    };
    let keys = WindowKeys::new();
    let (k_owner, k_name) = (
        Object::static_string("kCGWindowOwnerName"),
        Object::static_string("kCGWindowName"),
    );
    windows
        .array_values(512)
        .into_iter()
        .filter_map(|entry| {
            let (pid, window_id, frame) = keys.parse(&entry)?;
            if wanted_pid.is_some_and(|w| w != pid) || (frame.2 <= 160.0 && frame.3 <= 36.0) {
                return None;
            }
            Some(WindowInfo {
                window_id,
                pid,
                owner_name: entry
                    .dictionary_value(&k_owner)
                    .and_then(|v| v.text())
                    .unwrap_or_default(),
                title: entry
                    .dictionary_value(&k_name)
                    .and_then(|v| v.text())
                    .unwrap_or_default(),
                frame,
            })
        })
        .collect()
}
