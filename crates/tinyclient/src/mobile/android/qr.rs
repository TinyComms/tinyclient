//! The transfer sheet's QR scanner (`protocol::qr_scan`): `QrScanActivity`, a Camera2 preview
//! with no Play Services, hands each camera frame's luma plane to
//! `TinyPlatform.nativeDecodeQr`, which reads it with the shell's own decoder
//! (`gui::signin::qr::read`). Like the device approval, Rust starts the activity by number and
//! waits on its own thread, asking its status, never on Android's UI thread.

use super::jvm;
use jni::objects::{JByteArray, JClass, JValue};
use jni::sys::{jint, jstring};
use jni::JNIEnv;
use protocol::qr_scan::QrScanner;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::time::{Duration, Instant};

const CLASS: &str = "dev.tinyclient.app.QrScanActivity";
const PLATFORM: &str = "dev.tinyclient.app.TinyPlatform";
/// How long the camera stays up with nothing read.
const LONGEST: Duration = Duration::from_secs(300);

pub(super) struct AndroidQrScanner;

impl QrScanner for AndroidQrScanner {
    fn scan_qr(&self) -> Result<Option<String>, String> {
        // Blocks until the person answers the system's dialog.
        let allowed = jvm::call("ask for the camera", |env| jvm::call_static(env, PLATFORM, "requestPermission", "(I)I", &[JValue::Int(1)])?.i())?;
        match allowed {
            0 => {}
            2 => return Err("tinyclient isn't allowed to use the camera. Allow it in Settings, or paste the code instead.".to_owned()),
            3 => return Err("The camera has no window to open over.".to_owned()),
            _ => return Err("The camera wasn't allowed. Paste the code instead.".to_owned()),
        }
        let id = super::natives::next_id();
        jvm::call("open the QR scanner", |env| jvm::call_static(env, CLASS, "start", "(J)V", &[JValue::Long(id)]).map(|_| ()))?;
        let deadline = Instant::now() + LONGEST;
        let answer = (|| loop {
            if Instant::now() >= deadline {
                return Ok(None);
            }
            let status = jvm::call("read the QR scanner", |env| jvm::call_static(env, CLASS, "status", "(J)I", &[JValue::Long(id)])?.i())?;
            match status {
                0 => std::thread::sleep(Duration::from_millis(100)),
                1 => {
                    return jvm::call("read the scanned code", |env| {
                        let text = jvm::call_static(env, CLASS, "result", "(J)Ljava/lang/String;", &[JValue::Long(id)])?.l()?;
                        jvm::string(env, text)
                    })
                }
                2 => return Ok(None),
                3 => return Err("This device has no camera. Paste the code instead.".to_owned()),
                _ => return Err("The camera could not be opened. Paste the code instead.".to_owned()),
            }
        })();
        let _ = jvm::call("close the QR scanner", |env| jvm::call_static(env, CLASS, "cancel", "(J)V", &[JValue::Long(id)]).map(|_| ()));
        answer
    }
}

/// One camera frame's luma plane (`stride` bytes a row) from `QrScanActivity`: the text of the
/// QR code in it, or null. Quick enough for a few frames a second on the camera's thread.
#[no_mangle]
pub extern "system" fn Java_dev_tinyclient_app_TinyPlatform_nativeDecodeQr(
    env: JNIEnv,
    _class: JClass,
    luma: JByteArray,
    width: jint,
    height: jint,
    stride: jint,
) -> jstring {
    catch_unwind(AssertUnwindSafe(|| {
        let (width, height, stride) = (usize::try_from(width).ok()?, usize::try_from(height).ok()?, usize::try_from(stride).ok()?);
        let pixels = env.convert_byte_array(&luma).ok()?;
        let text = String::from_utf8(crate::gui::read_qr_luma(&pixels, width, height, stride)?).ok()?;
        env.new_string(text).ok().map(|text| text.into_raw())
    }))
    .ok()
    .flatten()
    .unwrap_or(std::ptr::null_mut())
}
