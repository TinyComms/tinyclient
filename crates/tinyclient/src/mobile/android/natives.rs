//! What Java calls back into Rust (`TinyPlatform.native*`): camera and screen frames, a sign-in
//! page's navigation decisions, the Tiny sign-in's redirect. Java holds only numbers; the Rust
//! side of each (a sink, a navigation policy, a redirect) waits in a table here under that number.
//!
//! Each native is quick and never calls back into Java synchronously (docs/mobile-platform.md).
//! A panic is caught here: unwinding across the JNI boundary would abort the app.

use jni::objects::{JByteArray, JClass, JString};
use jni::sys::{jint, jlong, jstring};
use jni::JNIEnv;
use mediad::platform::{FrameSink, PixelFormat, VideoFrame};
use protocol::web_sign_in::Navigation;
use std::collections::HashMap;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

static NEXT: AtomicI64 = AtomicI64::new(1);

// Android delivers system Back on the Activity thread. Wake the owning GPUI window
// immediately, including when no frames are being drawn. Rebind on Activity restart.
static BACK: Mutex<Option<futures_channel::mpsc::UnboundedSender<()>>> = Mutex::new(None);

pub(crate) fn back_events() -> futures_channel::mpsc::UnboundedReceiver<()> {
    let (sender, events) = futures_channel::mpsc::unbounded();
    *BACK.lock().unwrap_or_else(|err| err.into_inner()) = Some(sender);
    events
}

#[no_mangle]
pub extern "system" fn Java_dev_tinyclient_app_TinyPlatform_nativeBack(_env: JNIEnv, _class: JClass) -> jni::sys::jboolean {
    catch_unwind(|| {
        let sender = BACK.lock().unwrap_or_else(|err| err.into_inner());
        u8::from(sender.as_ref().is_some_and(|tx| tx.unbounded_send(()).is_ok()))
    }).unwrap_or(0)
}

/// A fresh number for something Java will name back.
pub fn next_id() -> i64 {
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// A table of Rust callbacks Java names by number.
pub struct Table<T: Clone>(Mutex<Option<HashMap<i64, T>>>);

impl<T: Clone> Table<T> {
    pub const fn new() -> Self {
        Table(Mutex::new(None))
    }

    pub fn put(&self, id: i64, value: T) {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).get_or_insert_with(HashMap::new).insert(id, value);
    }

    pub fn get(&self, id: i64) -> Option<T> {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).as_ref().and_then(|all| all.get(&id).cloned())
    }

    pub fn take(&self, id: i64) {
        if let Some(all) = self.0.lock().unwrap_or_else(|p| p.into_inner()).as_mut() {
            all.remove(&id);
        }
    }
}

pub type Navigate = Arc<dyn Fn(&str) -> Navigation + Send + Sync>;
pub type Redirected = Arc<dyn Fn(String) + Send + Sync>;

pub static SINKS: Table<FrameSink> = Table::new();
pub static PAGES: Table<Navigate> = Table::new();
pub static AUTHS: Table<Redirected> = Table::new();

#[no_mangle]
pub extern "system" fn Java_dev_tinyclient_app_TinyPlatform_nativeFrame(env: JNIEnv, _class: JClass, sink: jlong, width: jint, height: jint, format: jint, data: JByteArray, timestamp_us: jlong) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let Some(sink) = SINKS.get(sink) else {
            return;
        };
        let Ok(bytes) = env.convert_byte_array(&data) else {
            return;
        };
        let format = match format {
            1 => PixelFormat::Nv12,
            2 => PixelFormat::Rgba,
            3 => PixelFormat::I420,
            _ => PixelFormat::Bgra,
        };
        let frame = VideoFrame { width: width.max(0) as u32, height: height.max(0) as u32, format, data: bytes, timestamp_us: timestamp_us.max(0) as u64 };
        if frame.is_whole() {
            sink(frame);
        } else {
            log::warn!("tinyclient: a {format:?} frame {width}x{height} arrived with the wrong length");
        }
    }));
}

#[no_mangle]
pub extern "system" fn Java_dev_tinyclient_app_TinyPlatform_nativeNavigate(mut env: JNIEnv, _class: JClass, page: jlong, url: JString) -> jstring {
    let answer = catch_unwind(AssertUnwindSafe(|| {
        let url: String = match env.get_string(&url) {
            Ok(text) => text.into(),
            Err(_) => return "A".to_owned(),
        };
        let Some(navigate) = PAGES.get(page) else {
            return "A".to_owned();
        };
        super::wire::navigation_word(navigate(&url))
    }))
    .unwrap_or_else(|_| "A".to_owned());
    env.new_string(answer).map(|s| s.into_raw()).unwrap_or(std::ptr::null_mut())
}

#[no_mangle]
pub extern "system" fn Java_dev_tinyclient_app_TinyPlatform_nativeSelfTest(mut env: JNIEnv, _class: JClass, what: JString) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let Ok(text) = env.get_string(&what) else {
            return;
        };
        let what: String = text.into();
        std::thread::spawn(move || super::selftest::run(&what));
    }));
}

/// A debug launch's `tiny.join` extra (`<server>|<room>`), with `tiny.camera` and `tiny.speaker`:
/// open that room and join its call once signed in (`gui::debug_launch`). Debug builds only; Java
/// calls it only when the app is debuggable.
#[cfg(debug_assertions)]
#[no_mangle]
pub extern "system" fn Java_dev_tinyclient_app_TinyPlatform_nativeDebugJoin(mut env: JNIEnv, _class: JClass, join: JString, camera: jni::sys::jboolean, speaker: jni::sys::jboolean) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let Ok(text) = env.get_string(&join) else {
            return;
        };
        let text: String = text.into();
        // `<server>|<room>|...|audio=tone:660|sink=<path>`: mediad's test source and sink
        // (TINYCLIENT_MEDIAD_AUDIO, TINYCLIENT_MEDIAD_SINK) instead of the microphone and
        // speaker, so a test hears a known tone and keeps what the far end sent.
        for part in text.split('|') {
            if let Some(kind) = part.strip_prefix("audio=") {
                std::env::set_var("TINYCLIENT_MEDIAD_AUDIO", kind);
            } else if let Some(path) = part.strip_prefix("sink=") {
                std::env::set_var("TINYCLIENT_MEDIAD_SINK", path);
            }
        }
        match crate::gui::debug_launch::Launch::parse(&text) {
            Some(mut launch) => {
                launch.camera |= camera != 0;
                launch.speaker |= speaker != 0;
                crate::gui::debug_launch::request(launch);
            }
            None => log::warn!("tinyclient: debug launch: tiny.join {text:?} is not <server>|<room>"),
        }
    }));
}

/// `WindowManager.LayoutParams.FLAG_SECURE` while the screen lock is armed.
#[no_mangle]
pub extern "system" fn Java_dev_tinyclient_app_TinyPlatform_nativeHidesSwitcher(_env: JNIEnv, _class: JClass) -> jni::sys::jboolean {
    u8::from(crate::gui::lock::hides_switcher())
}

#[no_mangle]
pub extern "system" fn Java_dev_tinyclient_app_TinyPlatform_nativeRedirected(mut env: JNIEnv, _class: JClass, auth: jlong, url: JString) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let Ok(text) = env.get_string(&url) else {
            return;
        };
        let url: String = text.into();
        if let Some(redirected) = AUTHS.get(auth) {
            redirected(url);
        }
    }));
}
