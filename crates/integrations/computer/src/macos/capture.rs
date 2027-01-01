#![allow(unsafe_code, non_upper_case_globals)]

use crate::{
    macos::ax,
    stream::{
        ActionFence, CaptureSource, ControlGate, FRAME_RING_DEPTH, Frame, FrameStats, Freshness,
        ObservationStep, WAIT_BUDGET_MAX_MS, WindowStream, evaluate_freshness, hash_bytes,
    },
};
use nanocode_sync::Atom;
use nanocode_sys::{core_foundation::Object, libc};
use std::{
    collections::HashMap,
    ffi::{CStr, c_char, c_void},
    mem,
    ptr::{self, NonNull},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

const SCK_PATH: &CStr = c"/System/Library/Frameworks/ScreenCaptureKit.framework/ScreenCaptureKit";
const CORE_MEDIA_PATH: &CStr = c"/System/Library/Frameworks/CoreMedia.framework/CoreMedia";
const CORE_VIDEO_PATH: &CStr = c"/System/Library/Frameworks/CoreVideo.framework/CoreVideo";
const OBJC_PATH: &CStr = c"/usr/lib/libobjc.A.dylib";
const SYSTEM_PATH: &CStr = c"/usr/lib/libSystem.B.dylib";
const PIXEL_FORMAT_BGRA: u32 = 0x4247_5241;
const SC_STREAM_OUTPUT_SCREEN: isize = 0;
const SC_FRAME_STATUS_COMPLETE: i64 = 0;
const CAPTURE_FPS: i32 = 60;
const SHAREABLE_TIMEOUT_MS: u64 = 1500;
const FIRST_FRAME_WAIT_MS: u64 = 250;
const IDLE_STREAM_TTL: Duration = Duration::from_secs(10);
const CAPTURE_START_BACKOFF: Duration = Duration::from_secs(15);
const POLL_STEP_MS: u64 = 1;
const BLOCK_HAS_COPY_DISPOSE: i32 = 0;
const CV_LOCK_READ_ONLY: u64 = 1;
const JPEG_QUALITIES: [f64; 3] = [0.8, 0.5, 0.3];

#[repr(C)]
#[derive(Clone, Copy)]
struct CMTime {
    value: i64,
    timescale: i32,
    flags: u32,
    epoch: i64,
}

impl CMTime {
    const fn make(value: i64, timescale: i32) -> Self {
        Self {
            value,
            timescale,
            flags: 1,
            epoch: 0,
        }
    }
}

#[repr(C)]
struct BlockDescriptor {
    reserved: usize,
    size: usize,
}

#[repr(C)]
struct ShareableBlock {
    isa: *const c_void,
    flags: i32,
    reserved: i32,
    invoke: unsafe extern "C" fn(*mut Self, *mut c_void, *mut c_void),
    descriptor: *const BlockDescriptor,
    context: *mut ShareableContext,
}

struct ShareableContext {
    window_id: u32,
    found_window: AtomicU64,
    done: AtomicBool,
}

#[repr(C)]
struct ErrorBlock {
    isa: *const c_void,
    flags: i32,
    reserved: i32,
    invoke: unsafe extern "C" fn(*mut Self, *mut c_void),
    descriptor: *const BlockDescriptor,
    context: *mut ErrorContext,
}

struct ErrorContext {
    ok: AtomicBool,
    done: AtomicBool,
}

static SHAREABLE_DESC: BlockDescriptor = BlockDescriptor {
    reserved: 0,
    size: mem::size_of::<ShareableBlock>(),
};
static ERROR_DESC: BlockDescriptor = BlockDescriptor {
    reserved: 0,
    size: mem::size_of::<ErrorBlock>(),
};

struct Runtime {
    objc_get_class: unsafe extern "C" fn(*const c_char) -> *mut c_void,
    object_get_instance_variable:
        unsafe extern "C" fn(*mut c_void, *const c_char, *mut *mut c_void) -> *mut c_void,
    object_set_instance_variable:
        unsafe extern "C" fn(*mut c_void, *const c_char, *mut c_void) -> *mut c_void,
    sel_register_name: unsafe extern "C" fn(*const c_char) -> *mut c_void,
    objc_msg_send: *mut c_void,
    objc_retain: unsafe extern "C" fn(*mut c_void) -> *mut c_void,
    objc_release: unsafe extern "C" fn(*mut c_void),
    stack_block_isa: *const c_void,
    dispatch_queue_create: unsafe extern "C" fn(*const c_char, *const c_void) -> *mut c_void,
    dispatch_release: unsafe extern "C" fn(*mut c_void),
    sample_image_buffer: unsafe extern "C" fn(*mut c_void) -> *mut c_void,
    sample_attachments: unsafe extern "C" fn(*mut c_void, u8) -> *const c_void,
    pixel_lock: unsafe extern "C" fn(*mut c_void, u64) -> i32,
    pixel_unlock: unsafe extern "C" fn(*mut c_void, u64) -> i32,
    pixel_base: unsafe extern "C" fn(*mut c_void) -> *const u8,
    pixel_width: unsafe extern "C" fn(*mut c_void) -> usize,
    pixel_height: unsafe extern "C" fn(*mut c_void) -> usize,
    pixel_bytes_per_row: unsafe extern "C" fn(*mut c_void) -> usize,
    delegate_class: *mut c_void,
}

unsafe impl Send for Runtime {}
unsafe impl Sync for Runtime {}

static RUNTIME: OnceLock<Result<Runtime, String>> = OnceLock::new();

fn open_lib(path: &CStr) -> Result<NonNull<c_void>, String> {
    let handle = unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL) };
    NonNull::new(handle).ok_or_else(|| format!("cannot open {}", path.to_string_lossy()))
}

fn sym(handle: NonNull<c_void>, name: &CStr) -> Result<*mut c_void, String> {
    let ptr = unsafe { libc::dlsym(handle.as_ptr(), name.as_ptr()) };
    (!ptr.is_null())
        .then_some(ptr)
        .ok_or_else(|| format!("missing symbol {}", name.to_string_lossy()))
}

fn wait_flag(done: &AtomicBool, timeout_ms: u64) -> bool {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    while !done.load(Ordering::SeqCst) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(POLL_STEP_MS));
    }
    done.load(Ordering::SeqCst)
}

struct OutputState {
    window_id: u32,
    stream: Arc<WindowStream>,
    origin: Instant,
    next_seq: AtomicU64,
    max_bytes: AtomicU64,
    last_hash: AtomicU64,
    last_jpeg: Atom<Option<Arc<[u8]>>>,
    waiter: Atom<Option<thread::Thread>>,
    stopped: AtomicBool,
}

impl Runtime {
    fn get() -> Result<&'static Self, String> {
        RUNTIME
            .get_or_init(Self::load)
            .as_ref()
            .map_err(Clone::clone)
    }

    fn load() -> Result<Self, String> {
        let _sck = open_lib(SCK_PATH)?;
        let (cm, cv, objc, sys) = (
            open_lib(CORE_MEDIA_PATH)?,
            open_lib(CORE_VIDEO_PATH)?,
            open_lib(OBJC_PATH)?,
            open_lib(SYSTEM_PATH)?,
        );
        let objc_get_class: unsafe extern "C" fn(*const c_char) -> *mut c_void =
            unsafe { mem::transmute(sym(objc, c"objc_getClass")?) };
        let sel_register_name: unsafe extern "C" fn(*const c_char) -> *mut c_void =
            unsafe { mem::transmute(sym(objc, c"sel_registerName")?) };
        let objc_allocate_class_pair: unsafe extern "C" fn(
            *mut c_void,
            *const c_char,
            usize,
        ) -> *mut c_void = unsafe { mem::transmute(sym(objc, c"objc_allocateClassPair")?) };
        let objc_register_class_pair: unsafe extern "C" fn(*mut c_void) =
            unsafe { mem::transmute(sym(objc, c"objc_registerClassPair")?) };
        let class_add_method: unsafe extern "C" fn(
            *mut c_void,
            *mut c_void,
            *const c_void,
            *const c_char,
        ) -> bool = unsafe { mem::transmute(sym(objc, c"class_addMethod")?) };
        let class_add_ivar: unsafe extern "C" fn(
            *mut c_void,
            *const c_char,
            usize,
            u8,
            *const c_char,
        ) -> bool = unsafe { mem::transmute(sym(objc, c"class_addIvar")?) };
        let delegate_class = unsafe {
            let existing = objc_get_class(c"NanocodeSCStreamOutput".as_ptr());
            if !existing.is_null() {
                existing
            } else {
                let ns_object = objc_get_class(c"NSObject".as_ptr());
                if ns_object.is_null() {
                    return Err("NSObject class missing".into());
                }
                let cls =
                    objc_allocate_class_pair(ns_object, c"NanocodeSCStreamOutput".as_ptr(), 0);
                if cls.is_null() {
                    return Err("cannot allocate SCStreamOutput class".into());
                }
                let _ = class_add_ivar(
                    cls,
                    c"statePtr".as_ptr(),
                    mem::size_of::<*mut c_void>(),
                    mem::align_of::<*mut c_void>().trailing_zeros() as u8,
                    c"^v".as_ptr(),
                );
                let _ = class_add_method(
                    cls,
                    sel_register_name(c"stream:didOutputSampleBuffer:ofType:".as_ptr()),
                    did_output_sample as *const c_void,
                    c"v@:@@q".as_ptr(),
                );
                let _ = class_add_method(
                    cls,
                    sel_register_name(c"stream:didStopWithError:".as_ptr()),
                    did_stop_stream as *const c_void,
                    c"v@:@@".as_ptr(),
                );
                objc_register_class_pair(cls);
                cls
            }
        };
        Ok(Self {
            objc_get_class,
            object_get_instance_variable: unsafe {
                mem::transmute(sym(objc, c"object_getInstanceVariable")?)
            },
            object_set_instance_variable: unsafe {
                mem::transmute(sym(objc, c"object_setInstanceVariable")?)
            },
            sel_register_name,
            objc_msg_send: sym(objc, c"objc_msgSend")?,
            objc_retain: unsafe { mem::transmute(sym(objc, c"objc_retain")?) },
            objc_release: unsafe { mem::transmute(sym(objc, c"objc_release")?) },
            stack_block_isa: sym(sys, c"_NSConcreteStackBlock")?.cast_const(),
            dispatch_queue_create: unsafe { mem::transmute(sym(sys, c"dispatch_queue_create")?) },
            dispatch_release: unsafe { mem::transmute(sym(sys, c"dispatch_release")?) },
            sample_image_buffer: unsafe {
                mem::transmute(sym(cm, c"CMSampleBufferGetImageBuffer")?)
            },
            sample_attachments: unsafe {
                mem::transmute(sym(cm, c"CMSampleBufferGetSampleAttachmentsArray")?)
            },
            pixel_lock: unsafe { mem::transmute(sym(cv, c"CVPixelBufferLockBaseAddress")?) },
            pixel_unlock: unsafe { mem::transmute(sym(cv, c"CVPixelBufferUnlockBaseAddress")?) },
            pixel_base: unsafe { mem::transmute(sym(cv, c"CVPixelBufferGetBaseAddress")?) },
            pixel_width: unsafe { mem::transmute(sym(cv, c"CVPixelBufferGetWidth")?) },
            pixel_height: unsafe { mem::transmute(sym(cv, c"CVPixelBufferGetHeight")?) },
            pixel_bytes_per_row: unsafe {
                mem::transmute(sym(cv, c"CVPixelBufferGetBytesPerRow")?)
            },
            delegate_class,
        })
    }

    unsafe fn sel(&self, name: &CStr) -> *mut c_void {
        unsafe { (self.sel_register_name)(name.as_ptr()) }
    }

    unsafe fn class(&self, name: &CStr) -> *mut c_void {
        unsafe { (self.objc_get_class)(name.as_ptr()) }
    }

    unsafe fn msg<R>(&self, target: *mut c_void, sel: *mut c_void) -> R {
        let f: unsafe extern "C" fn(*mut c_void, *mut c_void) -> R =
            unsafe { mem::transmute(self.objc_msg_send) };
        unsafe { f(target, sel) }
    }

    unsafe fn msg1<A, R>(&self, target: *mut c_void, sel: *mut c_void, a1: A) -> R {
        let f: unsafe extern "C" fn(*mut c_void, *mut c_void, A) -> R =
            unsafe { mem::transmute(self.objc_msg_send) };
        unsafe { f(target, sel, a1) }
    }

    unsafe fn run_error_block(&self, target: *mut c_void, sel: &CStr, timeout_ms: u64) -> bool {
        let mut ctx = ErrorContext {
            ok: AtomicBool::new(false),
            done: AtomicBool::new(false),
        };
        let mut block = ErrorBlock {
            isa: self.stack_block_isa,
            flags: BLOCK_HAS_COPY_DISPOSE,
            reserved: 0,
            invoke: error_callback,
            descriptor: &ERROR_DESC,
            context: &raw mut ctx,
        };
        unsafe { self.msg1::<*mut ErrorBlock, ()>(target, self.sel(sel), &raw mut block) };
        wait_flag(&ctx.done, timeout_ms) && ctx.ok.load(Ordering::SeqCst)
    }
}

unsafe extern "C" fn shareable_callback(
    block: *mut ShareableBlock,
    content: *mut c_void,
    _error: *mut c_void,
) {
    let context = unsafe { &*(*block).context };
    if let Ok(rt) = Runtime::get()
        && !content.is_null()
    {
        let windows = unsafe { rt.msg::<*mut c_void>(content, rt.sel(c"windows")) };
        if !windows.is_null() {
            let count = unsafe { rt.msg::<usize>(windows, rt.sel(c"count")) };
            let (at_sel, id_sel) = unsafe { (rt.sel(c"objectAtIndex:"), rt.sel(c"windowID")) };
            for i in 0..count {
                let win = unsafe { rt.msg1::<usize, *mut c_void>(windows, at_sel, i) };
                if !win.is_null() && unsafe { rt.msg::<u32>(win, id_sel) } == context.window_id {
                    let retained = unsafe { (rt.objc_retain)(win) };
                    context
                        .found_window
                        .store(retained as usize as u64, Ordering::SeqCst);
                    break;
                }
            }
        }
    }
    context.done.store(true, Ordering::SeqCst);
}

unsafe extern "C" fn error_callback(block: *mut ErrorBlock, error: *mut c_void) {
    let context = unsafe { &*(*block).context };
    context.ok.store(error.is_null(), Ordering::SeqCst);
    context.done.store(true, Ordering::SeqCst);
}

fn hash_content_bgra(bytes: &[u8], width: usize, height: usize, stride: usize) -> u64 {
    if width <= 16 || height <= 96 {
        return hash_bytes(bytes);
    }
    let (x0, x1) = (16, (width - 4) * 4);
    let mut hash = (0xcbf2_9ce4_8422_2325_u64 ^ ((width as u64).wrapping_shl(32) | height as u64))
        .wrapping_mul(0x0100_0000_01b3);
    for y in 32..(height - 4) {
        for &chunk in bytes[y * stride + x0..y * stride + x1].as_chunks::<8>().0 {
            hash = (hash ^ u64::from_ne_bytes(chunk)).wrapping_mul(0x0100_0000_01b3);
        }
    }
    hash
}

unsafe extern "C" fn did_output_sample(
    this: *mut c_void,
    _sel: *mut c_void,
    _stream: *mut c_void,
    sample_buffer: *mut c_void,
    output_type: isize,
) {
    if output_type != SC_STREAM_OUTPUT_SCREEN || sample_buffer.is_null() {
        return;
    }
    let Ok(rt) = Runtime::get() else {
        return;
    };
    let mut raw: *mut c_void = ptr::null_mut();
    unsafe { (rt.object_get_instance_variable)(this, c"statePtr".as_ptr(), &mut raw) };
    if raw.is_null() {
        return;
    }
    let state = unsafe { &*raw.cast::<OutputState>() };
    if state.stopped.load(Ordering::Relaxed) {
        return;
    }
    let attachments = unsafe { (rt.sample_attachments)(sample_buffer, 0) };
    if let Some(array) = unsafe { Object::from_get_rule(attachments) }
        && let Some(first) = array.array_values(1).into_iter().next()
        && let Some(status) = first
            .dictionary_value(&Object::static_string("SCStreamFrameInfoStatus"))
            .and_then(|v| v.integer())
        && status != SC_FRAME_STATUS_COMPLETE
    {
        return;
    }
    let pixel_buffer = unsafe { (rt.sample_image_buffer)(sample_buffer) };
    if pixel_buffer.is_null() || unsafe { (rt.pixel_lock)(pixel_buffer, CV_LOCK_READ_ONLY) } != 0 {
        state.stream.note_drop();
        return;
    }
    let (base, width, height, stride) = unsafe {
        (
            (rt.pixel_base)(pixel_buffer),
            (rt.pixel_width)(pixel_buffer),
            (rt.pixel_height)(pixel_buffer),
            (rt.pixel_bytes_per_row)(pixel_buffer),
        )
    };
    let frame = (!base.is_null() && width > 0 && height > 0 && stride >= width * 4)
        .then(|| {
            let bytes = unsafe { std::slice::from_raw_parts(base, height * stride) };
            let content_hash = hash_content_bgra(bytes, width, height, stride);
            let jpeg = (content_hash == state.last_hash.load(Ordering::Relaxed))
                .then(|| state.last_jpeg.read(Clone::clone))
                .flatten()
                .or_else(|| {
                    let max_bytes = state.max_bytes.load(Ordering::Relaxed) as usize;
                    let arc: Arc<[u8]> = Arc::from(ax::encode_bgra_jpeg(
                        bytes,
                        width,
                        height,
                        stride,
                        &JPEG_QUALITIES,
                        max_bytes,
                    )?);
                    state
                        .last_jpeg
                        .update(|slot| *slot = Some(Arc::clone(&arc)));
                    state.last_hash.store(content_hash, Ordering::Relaxed);
                    Some(arc)
                })?;
            Some(Frame {
                seq: state.next_seq.fetch_add(1, Ordering::Relaxed) + 1,
                window_id: state.window_id,
                captured_at_ms: state.origin.elapsed().as_millis() as u64,
                content_hash,
                width: width as u32,
                height: height as u32,
                jpeg,
                source: CaptureSource::ScreenCaptureKit,
            })
        })
        .flatten();
    unsafe { (rt.pixel_unlock)(pixel_buffer, CV_LOCK_READ_ONLY) };
    match frame {
        Some(frame) => {
            let _ = state.stream.push(frame);
            if let Some(waiter) = state.waiter.update(Option::take) {
                waiter.unpark();
            }
        }
        None => state.stream.note_drop(),
    }
}

unsafe extern "C" fn did_stop_stream(
    this: *mut c_void,
    _sel: *mut c_void,
    _stream: *mut c_void,
    _error: *mut c_void,
) {
    let Ok(rt) = Runtime::get() else {
        return;
    };
    let mut raw: *mut c_void = ptr::null_mut();
    unsafe { (rt.object_get_instance_variable)(this, c"statePtr".as_ptr(), &mut raw) };
    if !raw.is_null() {
        unsafe { &*raw.cast::<OutputState>() }
            .stopped
            .store(true, Ordering::SeqCst);
    }
}

struct LiveStream {
    sc_stream: *mut c_void,
    delegate: *mut c_void,
    queue: *mut c_void,
    state: *mut OutputState,
    size: Option<(usize, usize)>,
}

unsafe impl Send for LiveStream {}

impl LiveStream {
    unsafe fn release_parts(
        rt: &Runtime,
        sc_stream: *mut c_void,
        queue: *mut c_void,
        delegate: *mut c_void,
        state: *mut OutputState,
    ) {
        unsafe {
            (rt.object_set_instance_variable)(delegate, c"statePtr".as_ptr(), ptr::null_mut());
            if !sc_stream.is_null() {
                (rt.objc_release)(sc_stream);
            }
            if !queue.is_null() {
                (rt.dispatch_release)(queue);
            }
            (rt.objc_release)(delegate);
            drop(Box::from_raw(state));
        }
    }

    fn start(
        window_id: u32,
        size: Option<(usize, usize)>,
        stream: Arc<WindowStream>,
        origin: Instant,
        max_bytes: usize,
    ) -> Result<Self, String> {
        if !ax::screen_recording() {
            return Err(
                "ScreenCaptureKit requires Screen Recording permission, so nothing was captured."
                    .into(),
            );
        }
        let rt = Runtime::get()?;
        let sc_window = Self::find_window(rt, window_id)?;
        let filter = unsafe {
            let alloc = rt.msg::<*mut c_void>(rt.class(c"SCContentFilter"), rt.sel(c"alloc"));
            rt.msg1::<*mut c_void, *mut c_void>(
                alloc,
                rt.sel(c"initWithDesktopIndependentWindow:"),
                sc_window,
            )
        };
        unsafe { (rt.objc_release)(sc_window) };
        if filter.is_null() {
            return Err("SCContentFilter creation failed".into());
        }
        let config = unsafe {
            let alloc = rt.msg::<*mut c_void>(rt.class(c"SCStreamConfiguration"), rt.sel(c"alloc"));
            rt.msg::<*mut c_void>(alloc, rt.sel(c"init"))
        };
        if config.is_null() {
            unsafe { (rt.objc_release)(filter) };
            return Err("SCStreamConfiguration creation failed".into());
        }
        unsafe {
            if let Some((w, h)) = size {
                rt.msg1::<usize, ()>(config, rt.sel(c"setWidth:"), w.max(1));
                rt.msg1::<usize, ()>(config, rt.sel(c"setHeight:"), h.max(1));
            }
            rt.msg1::<CMTime, ()>(
                config,
                rt.sel(c"setMinimumFrameInterval:"),
                CMTime::make(1, CAPTURE_FPS),
            );
            rt.msg1::<isize, ()>(config, rt.sel(c"setQueueDepth:"), FRAME_RING_DEPTH as isize);
            rt.msg1::<u32, ()>(config, rt.sel(c"setPixelFormat:"), PIXEL_FORMAT_BGRA);
            rt.msg1::<u8, ()>(config, rt.sel(c"setShowsCursor:"), 0);
            rt.msg1::<u8, ()>(config, rt.sel(c"setCapturesAudio:"), 0);
        }
        let delegate = unsafe {
            let alloc = rt.msg::<*mut c_void>(rt.delegate_class, rt.sel(c"alloc"));
            rt.msg::<*mut c_void>(alloc, rt.sel(c"init"))
        };
        if delegate.is_null() {
            unsafe {
                (rt.objc_release)(config);
                (rt.objc_release)(filter);
            }
            return Err("SCStreamOutput delegate creation failed".into());
        }
        let start_seq = stream.latest().map_or(0, |f| f.seq);
        let state = Box::into_raw(Box::new(OutputState {
            window_id,
            stream,
            origin,
            next_seq: AtomicU64::new(start_seq),
            max_bytes: AtomicU64::new(max_bytes as u64),
            last_hash: AtomicU64::new(0),
            last_jpeg: Atom::new(None),
            waiter: Atom::new(None),
            stopped: AtomicBool::new(false),
        }));
        unsafe { (rt.object_set_instance_variable)(delegate, c"statePtr".as_ptr(), state.cast()) };
        let init_stream: unsafe extern "C" fn(
            *mut c_void,
            *mut c_void,
            *mut c_void,
            *mut c_void,
            *mut c_void,
        ) -> *mut c_void = unsafe { mem::transmute(rt.objc_msg_send) };
        let sc_stream = unsafe {
            let alloc = rt.msg::<*mut c_void>(rt.class(c"SCStream"), rt.sel(c"alloc"));
            init_stream(
                alloc,
                rt.sel(c"initWithFilter:configuration:delegate:"),
                filter,
                config,
                delegate,
            )
        };
        unsafe {
            (rt.objc_release)(config);
            (rt.objc_release)(filter);
        }
        if sc_stream.is_null() {
            unsafe { Self::release_parts(rt, ptr::null_mut(), ptr::null_mut(), delegate, state) };
            return Err("SCStream creation failed".into());
        }
        let queue =
            unsafe { (rt.dispatch_queue_create)(c"nanocode.computer.sck".as_ptr(), ptr::null()) };
        let add_output: unsafe extern "C" fn(
            *mut c_void,
            *mut c_void,
            *mut c_void,
            isize,
            *mut c_void,
            *mut *mut c_void,
        ) -> u8 = unsafe { mem::transmute(rt.objc_msg_send) };
        let mut err_ptr: *mut c_void = ptr::null_mut();
        let added = unsafe {
            add_output(
                sc_stream,
                rt.sel(c"addStreamOutput:type:sampleHandlerQueue:error:"),
                delegate,
                SC_STREAM_OUTPUT_SCREEN,
                queue,
                &mut err_ptr,
            )
        };
        if added == 0 {
            unsafe { Self::release_parts(rt, sc_stream, queue, delegate, state) };
            return Err("SCStream addStreamOutput failed".into());
        }
        if !unsafe {
            rt.run_error_block(
                sc_stream,
                c"startCaptureWithCompletionHandler:",
                SHAREABLE_TIMEOUT_MS,
            )
        } {
            unsafe { Self::release_parts(rt, sc_stream, queue, delegate, state) };
            return Err("SCStream startCapture failed".into());
        }
        Ok(Self {
            sc_stream,
            delegate,
            queue,
            state,
            size,
        })
    }

    fn find_window(rt: &Runtime, window_id: u32) -> Result<*mut c_void, String> {
        let cls = unsafe { rt.class(c"SCShareableContent") };
        if cls.is_null() {
            return Err("SCShareableContent class unavailable".into());
        }
        let mut ctx = ShareableContext {
            window_id,
            found_window: AtomicU64::new(0),
            done: AtomicBool::new(false),
        };
        let mut block = ShareableBlock {
            isa: rt.stack_block_isa,
            flags: BLOCK_HAS_COPY_DISPOSE,
            reserved: 0,
            invoke: shareable_callback,
            descriptor: &SHAREABLE_DESC,
            context: &raw mut ctx,
        };
        let query: unsafe extern "C" fn(*mut c_void, *mut c_void, u8, u8, *mut ShareableBlock) =
            unsafe { mem::transmute(rt.objc_msg_send) };
        unsafe {
            query(
                cls,
                rt.sel(c"getShareableContentExcludingDesktopWindows:onScreenWindowsOnly:completionHandler:"),
                1,
                1,
                &raw mut block,
            );
        }
        wait_flag(&ctx.done, SHAREABLE_TIMEOUT_MS);
        let found = ctx.found_window.load(Ordering::SeqCst) as usize as *mut c_void;
        (!found.is_null())
            .then_some(found)
            .ok_or_else(|| format!("window {window_id} was not found in SCShareableContent"))
    }

    fn set_max_bytes(&self, max_bytes: usize) {
        unsafe { &*self.state }
            .max_bytes
            .store(max_bytes as u64, Ordering::Relaxed);
    }

    fn alive(&self) -> bool {
        !unsafe { &*self.state }.stopped.load(Ordering::Relaxed)
    }

    fn register_waiter(&self, thread: thread::Thread) {
        unsafe { &*self.state }
            .waiter
            .update(|slot| *slot = Some(thread.clone()));
    }

    fn clear_waiter(&self) {
        unsafe { &*self.state }.waiter.update(|slot| *slot = None);
    }
}

impl Drop for LiveStream {
    fn drop(&mut self) {
        if let Ok(rt) = Runtime::get() {
            unsafe { &*self.state }
                .stopped
                .store(true, Ordering::SeqCst);
            unsafe {
                let _ =
                    rt.run_error_block(self.sc_stream, c"stopCaptureWithCompletionHandler:", 500);
                Self::release_parts(rt, self.sc_stream, self.queue, self.delegate, self.state);
            }
        }
    }
}

struct WindowEntry {
    stream: Arc<WindowStream>,
    live: Option<LiveStream>,
    next_fallback_seq: u64,
    last_used: Instant,
}

pub struct CaptureRequest {
    pub window_id: u32,
    pub size: Option<(usize, usize)>,
    pub fence: Option<ActionFence>,
    pub wait_ms: u64,
    pub max_bytes: usize,
}

pub struct CaptureHub {
    origin: Instant,
    windows: HashMap<u32, WindowEntry>,
    capture_blocked_until: Option<Instant>,
}

impl Default for CaptureHub {
    fn default() -> Self {
        Self::new()
    }
}

impl CaptureHub {
    #[must_use]
    pub fn new() -> Self {
        Self {
            origin: Instant::now(),
            windows: HashMap::new(),
            capture_blocked_until: None,
        }
    }

    #[must_use]
    pub fn now_ms(&self) -> u64 {
        self.origin.elapsed().as_millis() as u64
    }

    pub fn evict_idle(&mut self, max_idle: Duration) {
        let now = Instant::now();
        self.windows
            .retain(|_, e| now.saturating_duration_since(e.last_used) < max_idle);
    }

    pub fn evict_all(&mut self) {
        self.windows.clear();
    }

    pub fn evict(&mut self, window_id: u32) {
        self.windows.remove(&window_id);
    }

    fn live_ref(&self, window_id: u32) -> Option<&LiveStream> {
        self.windows.get(&window_id).and_then(|e| e.live.as_ref())
    }

    fn start_live(
        &mut self,
        window_id: u32,
        size: Option<(usize, usize)>,
        stream: Arc<WindowStream>,
        max_bytes: usize,
    ) -> Option<LiveStream> {
        let now = Instant::now();
        if self.capture_blocked_until.is_some_and(|until| now < until) {
            return None;
        }
        match LiveStream::start(window_id, size, stream, self.origin, max_bytes) {
            Ok(live) => {
                self.capture_blocked_until = None;
                Some(live)
            }
            Err(_) => {
                self.capture_blocked_until = Some(now + CAPTURE_START_BACKOFF);
                None
            }
        }
    }

    pub fn ensure(
        &mut self,
        window_id: u32,
        size: Option<(usize, usize)>,
        max_bytes: usize,
    ) -> Arc<WindowStream> {
        self.evict_idle(IDLE_STREAM_TTL);
        let now = Instant::now();
        if !self.windows.contains_key(&window_id) {
            let stream = Arc::new(WindowStream::new(window_id));
            let live = self.start_live(window_id, size, Arc::clone(&stream), max_bytes);
            self.windows.insert(
                window_id,
                WindowEntry {
                    stream,
                    live,
                    next_fallback_seq: 0,
                    last_used: now,
                },
            );
        }
        let needs_restart = {
            let entry = self
                .windows
                .get_mut(&window_id)
                .expect("window entry exists");
            entry.last_used = now;
            entry.live.as_ref().is_some_and(|live| {
                if !live.alive() || (size.is_some() && live.size != size) {
                    true
                } else {
                    live.set_max_bytes(max_bytes);
                    false
                }
            })
        };
        if needs_restart {
            let (stream_arc, prev_seq) = {
                let entry = self
                    .windows
                    .get_mut(&window_id)
                    .expect("window entry exists");
                entry.live = None;
                (
                    Arc::clone(&entry.stream),
                    entry.stream.latest().map_or(0, |f| f.seq),
                )
            };
            let restarted = self.start_live(window_id, size, stream_arc, max_bytes);
            let entry = self
                .windows
                .get_mut(&window_id)
                .expect("window entry exists");
            entry.live = restarted;
            let ready = |f: Frame| {
                f.seq > prev_seq
                    && size.is_none_or(|(w, h)| f.width as usize == w && f.height as usize == h)
            };
            if let Some(live) = &entry.live {
                let deadline = Instant::now() + Duration::from_millis(FIRST_FRAME_WAIT_MS);
                while Instant::now() < deadline {
                    if entry.stream.latest().is_some_and(ready) {
                        break;
                    }
                    live.register_waiter(thread::current());
                    if entry.stream.latest().is_some_and(ready) {
                        live.clear_waiter();
                        break;
                    }
                    let rem = deadline
                        .saturating_duration_since(Instant::now())
                        .min(Duration::from_millis(16));
                    if !rem.is_zero() {
                        thread::park_timeout(rem);
                    }
                    live.clear_waiter();
                }
            }
        }
        Arc::clone(
            &self
                .windows
                .get(&window_id)
                .expect("window entry exists")
                .stream,
        )
    }

    pub fn fence(
        &mut self,
        window_id: u32,
        size: Option<(usize, usize)>,
        fence_id: u64,
        max_bytes: usize,
    ) -> ActionFence {
        let now = self.now_ms();
        self.ensure(window_id, size, max_bytes).fence(fence_id, now)
    }

    pub fn capture_fresh(
        &mut self,
        request: CaptureRequest,
        gate: &ControlGate,
    ) -> Result<Freshness, String> {
        let CaptureRequest {
            window_id,
            size,
            fence,
            wait_ms,
            max_bytes,
        } = request;
        if !ax::screen_recording() {
            return Err(
                "screenshots need Screen Recording permission; the state above stands without one"
                    .into(),
            );
        }
        let stream = self.ensure(window_id, size, max_bytes);
        let using_live = self.live_ref(window_id).is_some_and(LiveStream::alive);
        let budget = if wait_ms == 0 && using_live && stream.latest().is_none() {
            FIRST_FRAME_WAIT_MS
        } else {
            wait_ms.min(WAIT_BUDGET_MAX_MS)
        };
        let effective_fence = fence.unwrap_or(ActionFence {
            id: 0,
            window_id,
            dispatched_at_ms: self.now_ms(),
            baseline_seq: 0,
            baseline_hash: 0,
            ax_epoch: 0,
        });
        loop {
            if !using_live {
                self.poll_window_image(window_id, size, max_bytes)?;
            } else if let Some(live) = self.live_ref(window_id) {
                live.register_waiter(thread::current());
            }
            let entry = self.windows.get(&window_id).expect("window entry exists");
            let (latest, ax_epoch, now) = (
                entry.stream.latest(),
                entry.stream.ax_epoch(),
                self.now_ms(),
            );
            match evaluate_freshness(
                &effective_fence,
                latest.as_ref(),
                ax_epoch,
                now,
                budget,
                gate.interrupted(),
            ) {
                ObservationStep::Ready(Freshness::StaleTimeout {
                    latest: None,
                    waited_ms,
                }) if using_live => {
                    if let Some(live) = self.live_ref(window_id) {
                        live.clear_waiter();
                    }
                    self.poll_window_image(window_id, size, max_bytes)?;
                    let fallback = self.windows.get(&window_id).and_then(|e| e.stream.latest());
                    return Ok(match fallback {
                        Some(frame) => Freshness::Changed {
                            frame,
                            via_ax: false,
                            latency_ms: waited_ms,
                        },
                        None => Freshness::StaleTimeout {
                            latest: None,
                            waited_ms,
                        },
                    });
                }
                ObservationStep::Ready(freshness) => {
                    if let Some(live) = self.live_ref(window_id) {
                        live.clear_waiter();
                    }
                    return Ok(freshness);
                }
                ObservationStep::Pending => {
                    let rem = budget
                        .saturating_sub(now.saturating_sub(effective_fence.dispatched_at_ms))
                        .clamp(1, 20);
                    if using_live {
                        thread::park_timeout(Duration::from_millis(rem));
                    } else {
                        thread::sleep(Duration::from_millis(POLL_STEP_MS));
                    }
                }
            }
        }
    }

    fn poll_window_image(
        &mut self,
        window_id: u32,
        size: Option<(usize, usize)>,
        max_bytes: usize,
    ) -> Result<(), String> {
        let Some(jpeg) = ax::screenshot_window_id(window_id, max_bytes)? else {
            return Ok(());
        };
        let now = self.now_ms();
        let content_hash = hash_bytes(&jpeg);
        let (width, height) = size.map_or((0, 0), |(w, h)| (w as u32, h as u32));
        let entry = self
            .windows
            .get_mut(&window_id)
            .expect("window entry exists");
        entry.next_fallback_seq = entry
            .next_fallback_seq
            .max(entry.stream.latest().map_or(0, |f| f.seq))
            + 1;
        let _ = entry.stream.push(Frame {
            seq: entry.next_fallback_seq,
            window_id,
            captured_at_ms: now,
            content_hash,
            width,
            height,
            jpeg: Arc::from(jpeg),
            source: CaptureSource::WindowImage,
        });
        Ok(())
    }

    #[must_use]
    pub fn status(&self, window_id: u32) -> Option<(CaptureSource, FrameStats, bool)> {
        let entry = self.windows.get(&window_id)?;
        let live = entry.live.as_ref().is_some_and(LiveStream::alive);
        let source = if live {
            CaptureSource::ScreenCaptureKit
        } else {
            CaptureSource::WindowImage
        };
        Some((source, entry.stream.stats(), live))
    }
}
