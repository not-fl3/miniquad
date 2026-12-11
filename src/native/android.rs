use crate::{
    event::{EventHandler, KeyCode, KeyMods, TouchPhase},
    native::{
        egl::{self, LibEgl},
        NativeDisplayData,
    },
};

use std::{
    cell::RefCell,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

pub use crate::native::gl::{self, *};

mod keycodes;

pub use ndk_sys;

pub mod ndk_utils;

#[no_mangle]
pub unsafe extern "C" fn JNI_OnLoad(
    vm: *mut ndk_sys::JavaVM,
    _: std::ffi::c_void,
) -> ndk_sys::jint {
    VM = vm as *mut _ as _;

    ndk_sys::JNI_VERSION_1_6 as _
}

extern "C" {
    fn quad_main();
}

#[derive(Debug)]
struct OwnedNativeWindow(*mut ndk_sys::ANativeWindow);

unsafe impl Send for OwnedNativeWindow {}

impl OwnedNativeWindow {
    fn as_ptr(&self) -> *mut ndk_sys::ANativeWindow {
        self.0
    }

    fn into_raw(mut self) -> *mut ndk_sys::ANativeWindow {
        let raw = self.0;
        self.0 = std::ptr::null_mut();
        raw
    }
}

impl Drop for OwnedNativeWindow {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { ndk_sys::ANativeWindow_release(self.0) };
        }
    }
}

#[derive(Debug)]
struct OwnedGlobalRef(ndk_sys::jobject);

unsafe impl Send for OwnedGlobalRef {}

impl OwnedGlobalRef {
    fn into_raw(mut self) -> ndk_sys::jobject {
        let raw = self.0;
        self.0 = std::ptr::null_mut();
        raw
    }
}

impl Drop for OwnedGlobalRef {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                if !VM.is_null() {
                    let env = attach_jni_env();
                    (**env).DeleteGlobalRef.unwrap()(env, self.0);
                }
            }
        }
    }
}

/// Short recap on how miniquad on Android works
/// There is a MainActivity, a normal Java activity
/// It creates a View and pass a reference to a view to rust.
/// Rust spawn a thread that render things into this view as often as
/// possible.
/// Also MainActivty collects user input events and calls native rust functions.
///
/// This long explanation was to illustrate how we ended up with evets callback
/// and drawing in the different threads.
/// Message enum is used to send data from the callbacks to the drawing thread.
#[derive(Debug)]
enum Message {
    SurfaceChanged {
        width: i32,
        height: i32,
    },
    SurfaceCreated {
        window: OwnedNativeWindow,
    },
    SurfaceDestroyed {
        window: OwnedNativeWindow,
    },
    Touch {
        phase: TouchPhase,
        touch_id: u64,
        x: f32,
        y: f32,
    },
    Character {
        character: u32,
    },
    KeyDown {
        keycode: KeyCode,
    },
    KeyUp {
        keycode: KeyCode,
    },
    Pause,
    Resume,
    ActivityCreated {
        activity: OwnedGlobalRef,
    },
    Destroy {
        finishing: Option<bool>,
    },
    Request(crate::native::Request),
}
unsafe impl Send for Message {}

thread_local! {
    static MESSAGES_TX: RefCell<Option<mpsc::Sender<Message>>> = RefCell::new(None);
}

fn try_send<T>(slot: &mut Option<mpsc::Sender<T>>, message: T) -> Result<(), T> {
    match slot.as_ref() {
        Some(sender) => match sender.send(message) {
            Ok(()) => Ok(()),
            Err(mpsc::SendError(message)) => {
                *slot = None;
                Err(message)
            }
        },
        None => Err(message),
    }
}

fn send_message(message: Message) -> bool {
    MESSAGES_TX.with(|tx| try_send(&mut tx.borrow_mut(), message).is_ok())
}

fn should_destroy_surface(
    current_window: *mut ndk_sys::ANativeWindow,
    destroyed_window: *mut ndk_sys::ANativeWindow,
) -> bool {
    !current_window.is_null() && (destroyed_window.is_null() || destroyed_window == current_window)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ActivityLifecycle {
    live_activities: usize,
    parked: bool,
}

impl ActivityLifecycle {
    fn new() -> Self {
        Self {
            live_activities: 1,
            parked: false,
        }
    }

    fn on_activity_created(&mut self) {
        self.live_activities += 1;
        self.parked = false;
    }

    fn on_activity_destroyed(&mut self, finishing: bool) -> bool {
        self.live_activities = self.live_activities.saturating_sub(1);
        if finishing {
            if self.live_activities == 0 {
                self.parked = true;
            }
            true
        } else {
            false
        }
    }

    fn is_parked(&self) -> bool {
        self.parked
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoopWait {
    Park,
    BlockForUpdate,
    PollAndRun,
}

fn loop_wait_mode(
    parked: bool,
    surface_present: bool,
    sleep_without_surface: bool,
    blocking_event_loop: bool,
    update_requested: bool,
) -> LoopWait {
    if parked || (!surface_present && sleep_without_surface) {
        LoopWait::Park
    } else if blocking_event_loop && !update_requested {
        LoopWait::BlockForUpdate
    } else {
        LoopWait::PollAndRun
    }
}

fn should_run_frame(
    parked: bool,
    surface_present: bool,
    sleep_without_surface: bool,
    blocking_event_loop: bool,
    update_requested: bool,
) -> bool {
    !parked
        && (surface_present || !sleep_without_surface)
        && (!blocking_event_loop || update_requested)
}

fn handle_destroy(
    lifecycle: &mut ActivityLifecycle,
    event_handler: &mut dyn EventHandler,
    finishing: Option<bool>,
    current_activity_is_finishing: impl FnOnce() -> bool,
) {
    let finishing = finishing.unwrap_or_else(current_activity_is_finishing);
    if lifecycle.on_activity_destroyed(finishing) {
        event_handler.quit_requested_event();
    }
}

trait LoopDriver {
    fn is_parked(&self) -> bool;
    fn has_surface(&self) -> bool;
    fn update_requested(&self) -> bool;
    fn request_update(&mut self);
    fn process_message(&mut self, message: Message);
    fn frame(&mut self);
}

fn run_event_loop<D: LoopDriver>(
    driver: &mut D,
    rx: &mpsc::Receiver<Message>,
    sleep_without_surface: bool,
    blocking_event_loop: bool,
    rx_timeout: Option<Duration>,
) {
    loop {
        match loop_wait_mode(
            driver.is_parked(),
            driver.has_surface(),
            sleep_without_surface,
            blocking_event_loop,
            driver.update_requested(),
        ) {
            LoopWait::Park => {
                match rx.recv() {
                    Ok(msg) => driver.process_message(msg),
                    Err(_) => break,
                }
                continue;
            }
            LoopWait::BlockForUpdate => {
                // We don't need to loop here because PollAndRun consumes all
                // available messages. Instead we are going to block until receiving here.
                match rx_recv(rx, rx_timeout) {
                    Ok(msg) => driver.process_message(msg),
                    // Timeout so time to do periodic update()
                    Err(mpsc::RecvTimeoutError::Timeout) => driver.request_update(),
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
            LoopWait::PollAndRun => {
                // process all the messages from the main thread
                while let Ok(msg) = rx.try_recv() {
                    driver.process_message(msg);
                }
            }
        }

        if should_run_frame(
            driver.is_parked(),
            driver.has_surface(),
            sleep_without_surface,
            blocking_event_loop,
            driver.update_requested(),
        ) {
            driver.frame();
        }

        thread::yield_now();
    }
}

unsafe fn current_activity_is_finishing() -> bool {
    !ACTIVITY.is_null() && {
        let env = attach_jni_env();
        ndk_utils::call_bool_method!(env, ACTIVITY, "isFinishing", "()Z") != 0
    }
}

unsafe fn replace_activity(activity: OwnedGlobalRef) {
    let env = attach_jni_env();
    if !ACTIVITY.is_null() {
        (**env).DeleteGlobalRef.unwrap()(env, ACTIVITY);
    }
    ACTIVITY = activity.into_raw();
}

/// A global reference to the activity the app runs in. Replaced on the
/// render thread when Android recreates the activity.
pub static mut ACTIVITY: ndk_sys::jobject = std::ptr::null_mut();
static mut VM: *mut ndk_sys::JavaVM = std::ptr::null_mut();
/// Whether the app is fullscreen, which a recreated activity reads on the UI
/// thread when it takes over.
static FULLSCREEN: AtomicBool = AtomicBool::new(false);

pub unsafe fn console_debug(msg: *const ::core::ffi::c_char) {
    ndk_sys::__android_log_write(
        ndk_sys::android_LogPriority_ANDROID_LOG_DEBUG as _,
        b"SAPP\0".as_ptr() as _,
        msg,
    );
}

pub unsafe fn console_info(msg: *const ::core::ffi::c_char) {
    ndk_sys::__android_log_write(
        ndk_sys::android_LogPriority_ANDROID_LOG_INFO as _,
        b"SAPP\0".as_ptr() as _,
        msg,
    );
}

pub unsafe fn console_warn(msg: *const ::core::ffi::c_char) {
    ndk_sys::__android_log_write(
        ndk_sys::android_LogPriority_ANDROID_LOG_WARN as _,
        b"SAPP\0".as_ptr() as _,
        msg,
    );
}

pub unsafe fn console_error(msg: *const ::core::ffi::c_char) {
    ndk_sys::__android_log_write(
        ndk_sys::android_LogPriority_ANDROID_LOG_ERROR as _,
        b"SAPP\0".as_ptr() as _,
        msg,
    );
}

// fn log_info(message: &str) {
//     use std::ffi::CString;

//     let msg = CString::new(message).unwrap_or_else(|_| panic!());

//     unsafe { console_info(msg.as_ptr()) };
// }

struct MainThreadState {
    libegl: LibEgl,
    egl_display: egl::EGLDisplay,
    egl_config: egl::EGLConfig,
    egl_context: egl::EGLContext,
    surface: egl::EGLSurface,
    window: *mut ndk_sys::ANativeWindow,
    event_handler: Box<dyn EventHandler>,
    lifecycle: ActivityLifecycle,
    update_requested: bool,
    keymods: KeyMods,
}

impl MainThreadState {
    unsafe fn destroy_surface(&mut self) {
        if !self.surface.is_null() {
            (self.libegl.eglMakeCurrent)(
                self.egl_display,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            );
            (self.libegl.eglDestroySurface)(self.egl_display, self.surface);
            self.surface = std::ptr::null_mut();
        }
        if !self.window.is_null() {
            ndk_sys::ANativeWindow_release(self.window);
            self.window = std::ptr::null_mut();
        }
    }

    unsafe fn update_surface(&mut self, window: OwnedNativeWindow) {
        self.destroy_surface();
        let raw_window = window.into_raw();

        let surface = (self.libegl.eglCreateWindowSurface)(
            self.egl_display,
            self.egl_config,
            raw_window as _,
            std::ptr::null_mut(),
        );
        if surface.is_null() {
            ndk_sys::ANativeWindow_release(raw_window);
            console_error(b"eglCreateWindowSurface failed\0".as_ptr() as _);
            return;
        }

        if (self.libegl.eglMakeCurrent)(self.egl_display, surface, surface, self.egl_context) == 0 {
            (self.libegl.eglDestroySurface)(self.egl_display, surface);
            ndk_sys::ANativeWindow_release(raw_window);
            console_error(b"eglMakeCurrent failed\0".as_ptr() as _);
            return;
        }

        self.window = raw_window;
        self.surface = surface;
        self.update_requested = true;
    }

    fn process_message(&mut self, msg: Message) {
        match msg {
            Message::SurfaceCreated { window } => unsafe {
                self.update_surface(window);
            },
            Message::SurfaceDestroyed { window } => unsafe {
                // Ignore a stale destroy from an earlier activity's surface
                // arriving after the new activity's surface was created.
                if should_destroy_surface(self.window, window.as_ptr()) {
                    self.destroy_surface();
                }
            },
            Message::SurfaceChanged { width, height } => {
                {
                    let density = unsafe { query_display_density() };
                    let mut d = crate::native_display().lock().unwrap();
                    d.screen_width = width as _;
                    d.screen_height = height as _;
                    d.dpi_scale = density;
                }
                self.event_handler.resize_event(width as _, height as _);
            }
            Message::Touch {
                phase,
                touch_id,
                x,
                y,
            } => {
                self.event_handler.touch_event(phase, touch_id, x, y);
            }
            Message::Character { character } => {
                if let Some(character) = char::from_u32(character) {
                    self.event_handler
                        .char_event(character, Default::default(), false);
                }
            }
            Message::KeyDown { keycode } => {
                match keycode {
                    KeyCode::LeftShift | KeyCode::RightShift => self.keymods.shift = true,
                    KeyCode::LeftControl | KeyCode::RightControl => self.keymods.ctrl = true,
                    KeyCode::LeftAlt | KeyCode::RightAlt => self.keymods.alt = true,
                    KeyCode::LeftSuper | KeyCode::RightSuper => self.keymods.logo = true,
                    _ => {}
                }
                self.event_handler
                    .key_down_event(keycode, self.keymods, false);
            }
            Message::KeyUp { keycode } => {
                match keycode {
                    KeyCode::LeftShift | KeyCode::RightShift => self.keymods.shift = false,
                    KeyCode::LeftControl | KeyCode::RightControl => self.keymods.ctrl = false,
                    KeyCode::LeftAlt | KeyCode::RightAlt => self.keymods.alt = false,
                    KeyCode::LeftSuper | KeyCode::RightSuper => self.keymods.logo = false,
                    _ => {}
                }
                self.event_handler.key_up_event(keycode, self.keymods);
            }
            Message::Pause => self.event_handler.window_minimized_event(),
            Message::Resume => {
                if FULLSCREEN.load(Ordering::Relaxed) && !unsafe { ACTIVITY.is_null() } {
                    unsafe {
                        let env = attach_jni_env();
                        set_full_screen(env, ACTIVITY, true);
                    }
                }

                self.event_handler.window_restored_event()
            }
            Message::ActivityCreated { activity } => {
                unsafe { replace_activity(activity) };
                self.lifecycle.on_activity_created();
            }
            Message::Destroy { finishing } => {
                // Keep the render thread alive even when the activity finishes.
                // Android can reuse the cached process for a later activity, or
                // launch one right away on CLEAR_TOP or CLEAR_TASK. Exiting here
                // races with `activityOnCreate` and forces a second `quad_main`
                // next to process-wide globals.
                handle_destroy(
                    &mut self.lifecycle,
                    &mut *self.event_handler,
                    finishing,
                    || unsafe { current_activity_is_finishing() },
                );
            }
            Message::Request(req) => self.process_request(req),
        }
    }

    fn frame(&mut self) {
        self.update_requested = false;
        self.event_handler.update();

        if self.surface.is_null() == false {
            self.event_handler.draw();

            unsafe {
                (self.libegl.eglSwapBuffers)(self.egl_display, self.surface);
            }
        }
    }

    fn process_request(&mut self, request: crate::native::Request) {
        use crate::native::Request::*;

        match request {
            ScheduleUpdate => {
                self.update_requested = true;
            }
            SetFullscreen(fullscreen) => {
                unsafe {
                    if !ACTIVITY.is_null() {
                        let env = attach_jni_env();
                        set_full_screen(env, ACTIVITY, fullscreen);
                    }
                }
                FULLSCREEN.store(fullscreen, Ordering::Relaxed);
            }
            ShowKeyboard(show) => unsafe {
                if !ACTIVITY.is_null() {
                    let env = attach_jni_env();
                    ndk_utils::call_void_method!(env, ACTIVITY, "showKeyboard", "(Z)V", show as i32);
                }
            },
            SetImePosition { .. } => {
                // IME position control not applicable on Android
            }
            SetImeEnabled(..) => {
                // IME enable/disable not applicable on Android
            }
            _ => {}
        }
    }
}

impl LoopDriver for MainThreadState {
    fn is_parked(&self) -> bool {
        self.lifecycle.is_parked()
    }

    fn has_surface(&self) -> bool {
        !self.surface.is_null()
    }

    fn update_requested(&self) -> bool {
        self.update_requested
    }

    fn request_update(&mut self) {
        self.update_requested = true;
    }

    fn process_message(&mut self, message: Message) {
        MainThreadState::process_message(self, message);
    }

    fn frame(&mut self) {
        MainThreadState::frame(self);
    }
}

/// Get the JNI Env by calling ndk's AttachCurrentThread
///
/// Safety note: This function is not exactly correct now, it should be fixed!
///
/// AttachCurrentThread should be called at least once for any given thread that
/// wants to use the JNI and DetachCurrentThread should be called only once, when
/// the thread stack is empty and the thread is about to stop
///
/// calling AttachCurrentThread from the same thread multiple time is very cheap
///
/// BUT! there is no DetachCurrentThread call right now, this code:
/// `thread::spawn(|| attach_jni_env());` will lead to internal jni crash :/
/// thread::spawn(|| { attach_jni_env(); loop {} }); is basically what miniquad
/// is doing. this is not correct, but works
/// TODO: the problem here -
/// TODO:   thread::spawn(|| { Attach(); .. Detach() }); will not work as well.
/// TODO: JNI will check that thread's stack is still alive and will crash.
///
/// TODO: Figure how to get into the thread destructor to correctly call Detach
/// TODO: (this should be a GH issue)
/// TODO: for reference - grep for "pthread_setspecific" in SDL2 sources, SDL fixed it!
pub unsafe fn attach_jni_env() -> *mut ndk_sys::JNIEnv {
    let mut env: *mut ndk_sys::JNIEnv = std::ptr::null_mut();
    let attach_current_thread = (**VM).AttachCurrentThread.unwrap();

    let res = attach_current_thread(VM, &mut env, std::ptr::null_mut());
    assert!(res == 0);

    env
}

unsafe fn detach_jni_env() {
    if VM.is_null() {
        return;
    }
    let mut env: *mut std::ffi::c_void = std::ptr::null_mut();
    let get_env = (**VM).GetEnv.unwrap();
    if get_env(VM, &mut env, ndk_sys::JNI_VERSION_1_6 as _) == 0 {
        (**VM).DetachCurrentThread.unwrap()(VM);
    }
}

unsafe fn wait_for_surface(
    rx: &mpsc::Receiver<Message>,
    lifecycle: &mut ActivityLifecycle,
) -> Option<(OwnedNativeWindow, f32, f32)> {
    let mut window: Option<OwnedNativeWindow> = None;
    loop {
        match rx.recv() {
            Ok(Message::SurfaceCreated { window: new_window }) => {
                window = Some(new_window);
            }
            Ok(Message::SurfaceDestroyed { window: destroyed }) => {
                if window
                    .as_ref()
                    .is_some_and(|current| should_destroy_surface(current.as_ptr(), destroyed.as_ptr()))
                {
                    window = None;
                }
            }
            Ok(Message::SurfaceChanged { width, height }) => {
                if let Some(window) = window.take() {
                    return Some((window, width as f32, height as f32));
                }
            }
            Ok(Message::ActivityCreated { activity }) => {
                replace_activity(activity);
                lifecycle.on_activity_created();
            }
            Ok(Message::Destroy { finishing }) => {
                let finishing = finishing.unwrap_or_else(|| current_activity_is_finishing());
                lifecycle.on_activity_destroyed(finishing);
            }
            Ok(_) => {}
            Err(_) => return None,
        }
    }
}

/// `Resources.getDisplayMetrics().density` — 1.0 = mdpi, 2.0 = xhdpi,
/// etc. Returns 1.0 on any JNI hiccup.
unsafe fn query_display_density() -> f32 {
    if VM.is_null() || ACTIVITY.is_null() {
        return 1.0;
    }
    let env = attach_jni_env();
    if env.is_null() {
        return 1.0;
    }

    let resources = ndk_utils::call_object_method!(
        env,
        ACTIVITY,
        "getResources",
        "()Landroid/content/res/Resources;"
    );
    if resources.is_null() {
        return 1.0;
    }

    let metrics = ndk_utils::call_object_method!(
        env,
        resources,
        "getDisplayMetrics",
        "()Landroid/util/DisplayMetrics;"
    );
    if metrics.is_null() {
        return 1.0;
    }

    let get_object_class = (**env).GetObjectClass.unwrap();
    let get_field_id = (**env).GetFieldID.unwrap();
    let get_float_field = (**env).GetFloatField.unwrap();

    let metrics_class = get_object_class(env, metrics);
    let density_field = get_field_id(
        env,
        metrics_class,
        b"density\0".as_ptr() as _,
        b"F\0".as_ptr() as _,
    );
    if density_field.is_null() {
        return 1.0;
    }

    let density = get_float_field(env, metrics, density_field);
    if density > 0.0 { density } else { 1.0 }
}

pub struct AndroidClipboard {}
impl AndroidClipboard {
    pub fn new() -> AndroidClipboard {
        AndroidClipboard {}
    }
}
impl crate::native::Clipboard for AndroidClipboard {
    fn get(&mut self) -> Option<String> {
        unsafe {
            if VM.is_null() || ACTIVITY.is_null() {
                return None;
            }
            let env = attach_jni_env();

            let text = ndk_utils::call_object_method!(
                env,
                ACTIVITY,
                "getClipboardText",
                "()Ljava/lang/String;"
            );
            if text.is_null() {
                return None;
            }

            let text = ndk_utils::get_utf_str!(env, text);
            Some(text)
        }
    }

    fn set(&mut self, data: &str) {
        let data = std::ffi::CString::new(data).unwrap();
        unsafe {
            if VM.is_null() || ACTIVITY.is_null() {
                return;
            }
            let env = attach_jni_env();

            let new_string_utf = (**env).NewStringUTF.unwrap();
            let jtext = new_string_utf(env, data.as_ptr());

            ndk_utils::call_void_method!(
                env,
                ACTIVITY,
                "setClipboardText",
                "(Ljava/lang/String;)V",
                jtext
            );
        }
    }
}

pub unsafe fn run<F>(conf: crate::conf::Conf, f: F)
where
    F: 'static + FnOnce() -> Box<dyn EventHandler>,
{
    if conf.platform.android_panic_hook {
        use std::ffi::CString;
        use std::panic;

        panic::set_hook(Box::new(|info| {
            let msg = CString::new(format!("{info}")).unwrap_or_else(|_| {
                CString::new(format!("MALFORMED ERROR MESSAGE {:?}", info.location())).unwrap()
            });
            console_error(msg.as_ptr());
        }));
    }

    FULLSCREEN.store(conf.fullscreen, Ordering::Relaxed);
    if conf.fullscreen {
        let env = attach_jni_env();
        set_full_screen(env, ACTIVITY, true);
    }

    // yeah, just adding Send to outer F will do it, but it will brake the API
    // in other backends
    struct SendHack<F>(F);
    unsafe impl<F> Send for SendHack<F> {}

    let f = SendHack(f);

    let (tx, rx) = mpsc::channel();

    let tx2 = tx.clone();
    MESSAGES_TX.with(move |messages_tx| *messages_tx.borrow_mut() = Some(tx2));

    thread::spawn(move || {
        let mut libegl = LibEgl::try_load().expect("Cant load LibEGL");
        let mut lifecycle = ActivityLifecycle::new();

        // Wait until Android opens a live surface. Before launching an app,
        // Android may show a permission dialog or recreate the activity, so
        // create the GL context only after SurfaceCreated and SurfaceChanged.
        let Some((mut window, mut screen_width, mut screen_height)) =
            wait_for_surface(&rx, &mut lifecycle)
        else {
            detach_jni_env();
            return;
        };

        let (egl_context, egl_config, egl_display) = crate::native::egl::create_egl_context(
            &mut libegl,
            std::ptr::null_mut(), /* EGL_DEFAULT_DISPLAY */
            conf.platform.framebuffer_alpha,
            conf.sample_count,
        )
        .expect("Cant create EGL context");

        assert!(!egl_display.is_null());
        assert!(!egl_config.is_null());

        crate::native::gl::load_gl_funcs(|proc| {
            let name = std::ffi::CString::new(proc).unwrap();
            (libegl.eglGetProcAddress)(name.as_ptr() as _)
        });

        let (window, surface) = loop {
            let surface = (libegl.eglCreateWindowSurface)(
                egl_display,
                egl_config,
                window.as_ptr() as _,
                std::ptr::null_mut(),
            );
            if !surface.is_null()
                && (libegl.eglMakeCurrent)(egl_display, surface, surface, egl_context) != 0
            {
                break (window.into_raw(), surface);
            }
            if !surface.is_null() {
                (libegl.eglDestroySurface)(egl_display, surface);
            }
            console_error(
                b"Failed to bind initial EGL surface; waiting for next surface\0".as_ptr() as _,
            );
            drop(window);
            match wait_for_surface(&rx, &mut lifecycle) {
                Some((next_window, next_width, next_height)) => {
                    window = next_window;
                    screen_width = next_width;
                    screen_height = next_height;
                }
                None => {
                    (libegl.eglDestroyContext)(egl_display, egl_context);
                    (libegl.eglTerminate)(egl_display);
                    detach_jni_env();
                    return;
                }
            }
        };

        let clipboard = Box::new(AndroidClipboard::new());
        let tx_fn = Box::new(move |req| {
            let _ = tx.send(Message::Request(req));
        });
        let density = query_display_density();
        crate::set_or_replace_display(NativeDisplayData {
            high_dpi: conf.high_dpi,
            blocking_event_loop: conf.platform.blocking_event_loop,
            dpi_scale: density,
            ..NativeDisplayData::new(screen_width as _, screen_height as _, tx_fn, clipboard)
        });

        let event_handler = f.0();
        let mut s = MainThreadState {
            libegl,
            egl_display,
            egl_config,
            egl_context,
            surface,
            window,
            event_handler,
            lifecycle,
            update_requested: true,
            keymods: KeyMods {
                shift: false,
                ctrl: false,
                alt: false,
                logo: false,
            },
        };

        let rx_timeout = conf
            .platform
            .sleep_interval_ms
            .map(|sleep| Duration::from_millis(sleep as u64));

        run_event_loop(
            &mut s,
            &rx,
            conf.platform.android_sleep_without_surface,
            conf.platform.blocking_event_loop,
            rx_timeout,
        );

        s.destroy_surface();
        (s.libegl.eglDestroyContext)(s.egl_display, s.egl_context);
        (s.libegl.eglTerminate)(s.egl_display);
        detach_jni_env();
    });
}

/// Adds a call to Receiver as if there was a `.recv_timeout_opt(timeout)`
/// where the `timeout` arg is optional.
fn rx_recv<T>(
    rx: &mpsc::Receiver<T>,
    timeout: Option<Duration>,
) -> Result<T, mpsc::RecvTimeoutError> {
    match timeout {
        Some(timeout) => rx.recv_timeout(timeout),
        // No timeout specified so just do a normal blocking recv()
        None => rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected),
    }
}

#[no_mangle]
extern "C" fn jni_on_load(vm: *mut std::ffi::c_void) {
    unsafe {
        VM = vm as _;
    }
}

unsafe fn create_native_window(surface: ndk_sys::jobject) -> *mut ndk_sys::ANativeWindow {
    let env = attach_jni_env();

    ndk_sys::ANativeWindow_fromSurface(env, surface)
}

#[no_mangle]
pub unsafe extern "C" fn Java_quad_1native_QuadNative_activityOnCreate(
    _: *mut ndk_sys::JNIEnv,
    _: ndk_sys::jobject,
    activity: ndk_sys::jobject,
) {
    let env = attach_jni_env();
    let activity_ref = OwnedGlobalRef((**env).NewGlobalRef.unwrap()(env, activity));
    // A recreated or newly launched activity in the same process takes over
    // the running app. Only a first activity, or one that follows a render
    // thread that exited, starts a new one.
    let result = MESSAGES_TX.with(|tx| {
        try_send(
            &mut tx.borrow_mut(),
            Message::ActivityCreated {
                activity: activity_ref,
            },
        )
    });
    match result {
        Ok(()) => {
            if FULLSCREEN.load(Ordering::Relaxed) {
                // Before its window opens, as `run` does for the first activity. Made
                // fullscreen on resume instead, it kept an opaque 3-button navigation
                // bar on Android 15.
                set_full_screen(env, activity, true);
            }
        }
        Err(Message::ActivityCreated {
            activity: activity_ref,
        }) => {
            if !ACTIVITY.is_null() {
                (**env).DeleteGlobalRef.unwrap()(env, ACTIVITY);
            }
            ACTIVITY = activity_ref.into_raw();
            quad_main();
        }
        Err(_) => unreachable!(),
    }
}

#[no_mangle]
unsafe extern "C" fn Java_quad_1native_QuadNative_activityOnResume(
    _: *mut ndk_sys::JNIEnv,
    _: ndk_sys::jobject,
) {
    send_message(Message::Resume);
}

#[no_mangle]
unsafe extern "C" fn Java_quad_1native_QuadNative_activityOnPause(
    _: *mut ndk_sys::JNIEnv,
    _: ndk_sys::jobject,
) {
    send_message(Message::Pause);
}

#[no_mangle]
unsafe extern "C" fn Java_quad_1native_QuadNative_activityOnDestroy__(
    _: *mut ndk_sys::JNIEnv,
    _: ndk_sys::jobject,
) {
    send_message(Message::Destroy { finishing: None });
}

#[no_mangle]
unsafe extern "C" fn Java_quad_1native_QuadNative_activityOnDestroy__Z(
    _: *mut ndk_sys::JNIEnv,
    _: ndk_sys::jobject,
    finishing: ndk_sys::jboolean,
) {
    send_message(Message::Destroy {
        finishing: Some(finishing != 0),
    });
}

#[no_mangle]
extern "C" fn Java_quad_1native_QuadNative_surfaceOnSurfaceCreated(
    _: *mut ndk_sys::JNIEnv,
    _: ndk_sys::jobject,
    surface: ndk_sys::jobject,
) {
    if surface.is_null() {
        return;
    }
    let window = unsafe { create_native_window(surface) };
    if window.is_null() {
        return;
    }
    send_message(Message::SurfaceCreated {
        window: OwnedNativeWindow(window),
    });
}

#[no_mangle]
extern "C" fn Java_quad_1native_QuadNative_surfaceOnSurfaceDestroyed(
    _: *mut ndk_sys::JNIEnv,
    _: ndk_sys::jobject,
    surface: ndk_sys::jobject,
) {
    let window = if surface.is_null() {
        std::ptr::null_mut()
    } else {
        unsafe { create_native_window(surface) }
    };
    send_message(Message::SurfaceDestroyed {
        window: OwnedNativeWindow(window),
    });
}

#[no_mangle]
extern "C" fn Java_quad_1native_QuadNative_surfaceOnSurfaceChanged(
    _: *mut ndk_sys::JNIEnv,
    _: ndk_sys::jobject,
    _: ndk_sys::jobject,
    width: ndk_sys::jint,
    height: ndk_sys::jint,
) {
    send_message(Message::SurfaceChanged {
        width: width as _,
        height: height as _,
    });
}

#[no_mangle]
extern "C" fn Java_quad_1native_QuadNative_surfaceOnTouch(
    _: *mut ndk_sys::JNIEnv,
    _: ndk_sys::jobject,
    touch_id: ndk_sys::jint,
    action: ndk_sys::jint,
    x: ndk_sys::jfloat,
    y: ndk_sys::jfloat,
) {
    let phase = match action {
        0 => TouchPhase::Moved,
        1 => TouchPhase::Ended,
        2 => TouchPhase::Started,
        3 => TouchPhase::Cancelled,
        x => panic!("Unsupported touch phase: {}", x),
    };

    send_message(Message::Touch {
        phase,
        touch_id: touch_id as _,
        x: x as f32,
        y: y as f32,
    });
}

#[no_mangle]
extern "C" fn Java_quad_1native_QuadNative_surfaceOnKeyDown(
    _: *mut ndk_sys::JNIEnv,
    _: ndk_sys::jobject,
    keycode: ndk_sys::jint,
) {
    let keycode = keycodes::translate_keycode(keycode as _);

    send_message(Message::KeyDown { keycode });
}

#[no_mangle]
extern "C" fn Java_quad_1native_QuadNative_surfaceOnKeyUp(
    _: *mut ndk_sys::JNIEnv,
    _: ndk_sys::jobject,
    keycode: ndk_sys::jint,
) {
    let keycode = keycodes::translate_keycode(keycode as _);

    send_message(Message::KeyUp { keycode });
}

#[no_mangle]
extern "C" fn Java_quad_1native_QuadNative_surfaceOnCharacter(
    _: *mut ndk_sys::JNIEnv,
    _: ndk_sys::jobject,
    character: ndk_sys::jint,
) {
    send_message(Message::Character {
        character: character as u32,
    });
}

unsafe fn set_full_screen(env: *mut ndk_sys::JNIEnv, activity: ndk_sys::jobject, fullscreen: bool) {
    ndk_utils::call_void_method!(env, activity, "setFullScreen", "(Z)V", fullscreen as i32);
}

#[repr(C)]
#[derive(Debug, Copy, Clone)]
pub struct android_asset {
    pub content: *mut ::core::ffi::c_char,
    pub content_length: ::core::ffi::c_int,
}

// According to documentation, AAssetManager_fromJava is as available as an
// AAssetManager_open, which was used before
// For some reason it is missing fron ndk_sys binding
extern "C" {
    pub fn AAssetManager_fromJava(
        env: *mut ndk_sys::JNIEnv,
        assetManager: ndk_sys::jobject,
    ) -> *mut ndk_sys::AAssetManager;
}

pub(crate) unsafe fn load_asset(filepath: *const ::core::ffi::c_char, out: *mut android_asset) {
    if VM.is_null() || ACTIVITY.is_null() {
        return;
    }
    let env = attach_jni_env();

    let get_method_id = (**env).GetMethodID.unwrap();
    let get_object_class = (**env).GetObjectClass.unwrap();
    let call_object_method = (**env).CallObjectMethod.unwrap();

    let mid = (get_method_id)(
        env,
        get_object_class(env, ACTIVITY),
        b"getAssets\0".as_ptr() as _,
        b"()Landroid/content/res/AssetManager;\0".as_ptr() as _,
    );
    let asset_manager = (call_object_method)(env, ACTIVITY, mid);
    let mgr = AAssetManager_fromJava(env, asset_manager);
    let asset = ndk_sys::AAssetManager_open(mgr, filepath, ndk_sys::AASSET_MODE_BUFFER as _);
    if asset.is_null() {
        return;
    }
    let length = ndk_sys::AAsset_getLength64(asset);
    // TODO: memory leak right here! this buffer would never freed
    let buffer = libc::malloc(length as _);
    if ndk_sys::AAsset_read(asset, buffer, length as _) > 0 {
        ndk_sys::AAsset_close(asset);

        (*out).content_length = length as _;
        (*out).content = buffer as _;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn try_send_handles_missing_and_disconnected_receiver() {
        let mut slot: Option<mpsc::Sender<u32>> = None;
        assert_eq!(try_send(&mut slot, 1), Err(1));
        assert!(slot.is_none());

        let (tx, rx) = mpsc::channel();
        slot = Some(tx);
        assert_eq!(try_send(&mut slot, 2), Ok(()));
        assert_eq!(rx.recv(), Ok(2));

        drop(rx);
        assert_eq!(try_send(&mut slot, 3), Err(3));
        assert!(slot.is_none());
        assert_eq!(try_send(&mut slot, 4), Err(4));

        let (tx2, rx2) = mpsc::channel();
        slot = Some(tx2);
        assert_eq!(try_send(&mut slot, 5), Ok(()));
        assert_eq!(rx2.recv(), Ok(5));
    }

    #[test]
    fn send_message_does_not_panic_when_channel_is_missing_or_closed() {
        MESSAGES_TX.with(|tx| *tx.borrow_mut() = None);
        assert!(!send_message(Message::Resume));

        let (tx, rx) = mpsc::channel();
        MESSAGES_TX.with(|slot| *slot.borrow_mut() = Some(tx));
        assert!(send_message(Message::Resume));
        assert!(matches!(rx.recv(), Ok(Message::Resume)));

        drop(rx);
        assert!(!send_message(Message::Resume));
        assert!(MESSAGES_TX.with(|slot| slot.borrow().is_none()));
    }

    #[test]
    fn should_destroy_surface_ignores_stale_windows() {
        let null = std::ptr::null_mut();
        let first = 0x1000 as *mut ndk_sys::ANativeWindow;
        let second = 0x2000 as *mut ndk_sys::ANativeWindow;

        assert!(!should_destroy_surface(null, null));
        assert!(!should_destroy_surface(null, first));
        assert!(should_destroy_surface(first, first));
        assert!(should_destroy_surface(first, null));
        assert!(!should_destroy_surface(second, first));
    }

    struct QuitCounter {
        quit_requested: usize,
    }

    impl EventHandler for QuitCounter {
        fn update(&mut self) {}
        fn draw(&mut self) {}
        fn quit_requested_event(&mut self) {
            self.quit_requested += 1;
        }
    }

    #[test]
    fn destroy_preserves_captured_finishing_flag_across_relaunch_and_recreation() {
        let (tx, rx) = mpsc::channel();
        MESSAGES_TX.with(|slot| *slot.borrow_mut() = Some(tx));
        let mut handler = QuitCounter { quit_requested: 0 };
        let mut lifecycle = ActivityLifecycle::new();

        // Foreground relaunch: the replacement activity already took over
        // ACTIVITY (so current_activity_is_finishing() is false) before the
        // finishing activity's onDestroy arrives.
        lifecycle.on_activity_created();
        unsafe {
            Java_quad_1native_QuadNative_activityOnDestroy__Z(
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                1,
            );
        }
        match rx.recv() {
            Ok(Message::Destroy { finishing }) => {
                assert_eq!(finishing, Some(true));
                handle_destroy(&mut lifecycle, &mut handler, finishing, || false);
            }
            other => panic!("unexpected message: {:?}", other),
        }
        assert_eq!(handler.quit_requested, 1);
        assert!(
            !lifecycle.is_parked(),
            "late destroy from replaced activity must not park its replacement"
        );

        // Configuration or "Don't keep activities" recreation: the destroyed
        // activity is not finishing, so quit_requested_event must not fire and
        // the loop must not park.
        unsafe {
            Java_quad_1native_QuadNative_activityOnDestroy__Z(
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                0,
            );
        }
        match rx.recv() {
            Ok(Message::Destroy { finishing }) => {
                assert_eq!(finishing, Some(false));
                handle_destroy(&mut lifecycle, &mut handler, finishing, || true);
            }
            other => panic!("unexpected message: {:?}", other),
        }
        assert_eq!(handler.quit_requested, 1);
        assert!(!lifecycle.is_parked());

        // Legacy 0-arg JNI entry point falls back to the current activity's
        // isFinishing() state.
        lifecycle.on_activity_created();
        unsafe {
            Java_quad_1native_QuadNative_activityOnDestroy__(
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            );
        }
        match rx.recv() {
            Ok(Message::Destroy { finishing }) => {
                assert_eq!(finishing, None);
                handle_destroy(&mut lifecycle, &mut handler, finishing, || false);
                assert_eq!(handler.quit_requested, 1);
                assert!(!lifecycle.is_parked());

                lifecycle.on_activity_created();
                handle_destroy(&mut lifecycle, &mut handler, finishing, || true);
                assert_eq!(handler.quit_requested, 2);
                assert!(lifecycle.is_parked());
            }
            other => panic!("unexpected message: {:?}", other),
        }

        MESSAGES_TX.with(|slot| *slot.borrow_mut() = None);
    }

    #[test]
    fn loop_policy_preserves_background_updates_by_default_and_sleeps_when_opted_in() {
        assert!(!crate::conf::Platform::default().android_sleep_without_surface);

        // Default (sleep_without_surface = false, not parked) keeps background
        // update() running, including blocking_event_loop wakeups from
        // schedule_update() or sleep_interval_ms.
        assert_eq!(
            loop_wait_mode(false, false, false, false, false),
            LoopWait::PollAndRun
        );
        assert!(should_run_frame(false, false, false, false, false));

        assert_eq!(
            loop_wait_mode(false, false, false, true, false),
            LoopWait::BlockForUpdate
        );
        assert!(!should_run_frame(false, false, false, true, false));

        assert_eq!(
            loop_wait_mode(false, false, false, true, true),
            LoopWait::PollAndRun
        );
        assert!(should_run_frame(false, false, false, true, true));

        // Parked after the last activity finishes: stops update() even with
        // default settings and an explicit update request.
        assert_eq!(
            loop_wait_mode(true, false, false, false, true),
            LoopWait::Park
        );
        assert!(!should_run_frame(true, false, false, false, true));
        assert_eq!(loop_wait_mode(true, true, false, false, true), LoopWait::Park);
        assert!(!should_run_frame(true, true, false, false, true));

        // Opting in (sleep_without_surface = true) parks until a surface
        // returns and skips update() even if an update was scheduled.
        assert_eq!(
            loop_wait_mode(false, false, true, false, false),
            LoopWait::Park
        );
        assert!(!should_run_frame(false, false, true, false, false));

        assert_eq!(
            loop_wait_mode(false, false, true, true, true),
            LoopWait::Park
        );
        assert!(!should_run_frame(false, false, true, true, true));

        // Once a surface is present and not parked, both modes follow
        // blocking_event_loop.
        assert_eq!(
            loop_wait_mode(false, true, true, false, false),
            LoopWait::PollAndRun
        );
        assert!(should_run_frame(false, true, true, false, false));
        assert_eq!(
            loop_wait_mode(false, true, true, true, false),
            LoopWait::BlockForUpdate
        );
        assert!(!should_run_frame(false, true, true, true, false));
        assert_eq!(
            loop_wait_mode(false, true, true, true, true),
            LoopWait::PollAndRun
        );
        assert!(should_run_frame(false, true, true, true, true));
    }

    #[test]
    fn default_loop_parks_after_last_activity_finishes_while_preserving_background_and_relaunch() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };

        struct FakeDriver {
            lifecycle: ActivityLifecycle,
            surface_present: bool,
            update_requested: bool,
            updates: Arc<AtomicUsize>,
            draws: Arc<AtomicUsize>,
            quits: Arc<AtomicUsize>,
        }

        impl LoopDriver for FakeDriver {
            fn is_parked(&self) -> bool {
                self.lifecycle.is_parked()
            }

            fn has_surface(&self) -> bool {
                self.surface_present
            }

            fn update_requested(&self) -> bool {
                self.update_requested
            }

            fn request_update(&mut self) {
                self.update_requested = true;
            }

            fn process_message(&mut self, message: Message) {
                match message {
                    Message::SurfaceCreated { .. } => {
                        self.surface_present = true;
                        self.update_requested = true;
                    }
                    Message::SurfaceDestroyed { .. } => {
                        self.surface_present = false;
                    }
                    Message::ActivityCreated { .. } => {
                        self.lifecycle.on_activity_created();
                    }
                    Message::Destroy { finishing } => {
                        if self
                            .lifecycle
                            .on_activity_destroyed(finishing.unwrap_or(false))
                        {
                            self.quits.fetch_add(1, Ordering::SeqCst);
                        }
                    }
                    Message::Request(crate::native::Request::ScheduleUpdate) => {
                        self.update_requested = true;
                    }
                    _ => {}
                }
            }

            fn frame(&mut self) {
                self.update_requested = false;
                self.updates.fetch_add(1, Ordering::SeqCst);
                if self.surface_present {
                    self.draws.fetch_add(1, Ordering::SeqCst);
                }
                thread::sleep(Duration::from_millis(1));
            }
        }

        fn wait_until(mut predicate: impl FnMut() -> bool) -> bool {
            let start = std::time::Instant::now();
            while start.elapsed() < Duration::from_secs(2) {
                if predicate() {
                    return true;
                }
                thread::sleep(Duration::from_millis(2));
            }
            false
        }

        let updates = Arc::new(AtomicUsize::new(0));
        let draws = Arc::new(AtomicUsize::new(0));
        let quits = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = mpsc::channel();

        let driver_updates = Arc::clone(&updates);
        let driver_draws = Arc::clone(&draws);
        let driver_quits = Arc::clone(&quits);
        let handle = thread::spawn(move || {
            let mut driver = FakeDriver {
                lifecycle: ActivityLifecycle::new(),
                surface_present: true,
                update_requested: true,
                updates: driver_updates,
                draws: driver_draws,
                quits: driver_quits,
            };
            run_event_loop(&mut driver, &rx, false, false, None);
        });

        // 1. Ordinary backgrounding (surface gone, activity not finishing):
        // update() keeps running while draw() stops.
        tx.send(Message::SurfaceDestroyed {
            window: OwnedNativeWindow(std::ptr::null_mut()),
        })
        .unwrap();
        let before_bg = updates.load(Ordering::SeqCst);
        assert!(
            wait_until(|| updates.load(Ordering::SeqCst) >= before_bg + 5),
            "background update() should keep running under default settings"
        );

        // 2. Last activity finishes: quit_requested_event fires, loop parks
        // with zero further update() calls, and the receiver stays open.
        tx.send(Message::Destroy {
            finishing: Some(true),
        })
        .unwrap();
        assert!(wait_until(|| quits.load(Ordering::SeqCst) == 1));
        let parked_updates = updates.load(Ordering::SeqCst);
        tx.send(Message::Request(crate::native::Request::ScheduleUpdate))
            .unwrap();
        thread::sleep(Duration::from_millis(80));
        assert_eq!(
            updates.load(Ordering::SeqCst),
            parked_updates,
            "finished activity must park the default loop with zero updates"
        );

        // 3. Relaunch in the cached process wakes the parked loop, and a late
        // finishing destroy from an earlier activity lets the replacement keep
        // rendering.
        tx.send(Message::ActivityCreated {
            activity: OwnedGlobalRef(std::ptr::null_mut()),
        })
        .unwrap();
        tx.send(Message::SurfaceCreated {
            window: OwnedNativeWindow(std::ptr::null_mut()),
        })
        .unwrap();
        let before_relaunch = draws.load(Ordering::SeqCst);
        assert!(wait_until(|| draws.load(Ordering::SeqCst) >= before_relaunch + 3));

        // Foreground replacement arrives before the previous activity destroys.
        tx.send(Message::ActivityCreated {
            activity: OwnedGlobalRef(std::ptr::null_mut()),
        })
        .unwrap();
        tx.send(Message::Destroy {
            finishing: Some(true),
        })
        .unwrap();
        assert!(wait_until(|| quits.load(Ordering::SeqCst) == 2));
        let draws_after_late_destroy = draws.load(Ordering::SeqCst);
        assert!(
            wait_until(|| draws.load(Ordering::SeqCst) >= draws_after_late_destroy + 5),
            "late destroy from replaced activity must let its replacement keep rendering"
        );

        // Finishing the replacement activity itself parks the loop again.
        tx.send(Message::SurfaceDestroyed {
            window: OwnedNativeWindow(std::ptr::null_mut()),
        })
        .unwrap();
        tx.send(Message::Destroy {
            finishing: Some(true),
        })
        .unwrap();
        assert!(wait_until(|| quits.load(Ordering::SeqCst) == 3));
        thread::sleep(Duration::from_millis(15));
        let parked_again = updates.load(Ordering::SeqCst);
        thread::sleep(Duration::from_millis(80));
        assert_eq!(updates.load(Ordering::SeqCst), parked_again);

        drop(tx);
        handle.join().unwrap();
    }
}
