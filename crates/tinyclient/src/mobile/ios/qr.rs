//! The transfer sheet's QR scanner (`protocol::qr_scan`): an `AVCaptureSession` on the back
//! camera with an `AVCaptureMetadataOutput` for `AVMetadataObjectTypeQRCode`, its preview layer
//! in a sheet presented over the GPUI window, Close in the navigation bar.
//!
//! chatd (or the shell's background executor) calls [`IosQrScanner::scan_qr`] off the main
//! thread and blocks there; everything UIKit and AVFoundation is done on the main thread through
//! `on_main`, and the metadata delegate runs on the main queue. The first QR code read ends the
//! scan; Close, a swipe down or five minutes end it with nothing.

use super::Shared;
use dispatch2::DispatchQueue;
use mediad::platform::Permission;
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{define_class, msg_send, sel, DefinedClass, MainThreadMarker, MainThreadOnly};
use objc2_av_foundation::{
    AVCaptureConnection, AVCaptureDevice, AVCaptureDeviceInput, AVCaptureMetadataOutput, AVCaptureMetadataOutputObjectsDelegate,
    AVCaptureSession, AVMediaTypeVideo, AVMetadataMachineReadableCodeObject, AVMetadataObject, AVMetadataObjectTypeQRCode,
};
use objc2_foundation::{NSArray, NSString};
use objc2_ui_kit::{
    UIAdaptivePresentationControllerDelegate, UIBarButtonItem, UIBarButtonSystemItem, UINavigationController,
    UIPresentationController, UIViewController,
};
use protocol::qr_scan::QrScanner;
use std::cell::RefCell;
use std::sync::mpsc;
use std::time::Duration;

/// How long the camera stays up with nothing read.
const LONGEST: Duration = Duration::from_secs(300);

type Answer = Result<Option<String>, String>;

struct Ivars {
    answer: RefCell<Option<mpsc::Sender<Answer>>>,
}

/// What is showing, kept on the main thread.
struct Showing {
    session: Retained<AVCaptureSession>,
    sheet: Retained<UINavigationController>,
    _delegate: Retained<ScanDelegate>,
    _output: Retained<AVCaptureMetadataOutput>,
    _preview: Retained<AnyObject>,
}

thread_local! {
    /// At most one scan at a time (main thread only).
    static SHOWING: RefCell<Option<Showing>> = const { RefCell::new(None) };
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements. Main-thread only: the metadata output
    // delivers on the main queue, and UIKit calls the presentation delegate and the bar button
    // there.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "TinyQrScanDelegate"]
    #[ivars = Ivars]
    struct ScanDelegate;

    unsafe impl NSObjectProtocol for ScanDelegate {}

    unsafe impl AVCaptureMetadataOutputObjectsDelegate for ScanDelegate {
        #[unsafe(method(captureOutput:didOutputMetadataObjects:fromConnection:))]
        fn did_output(&self, _output: &AVCaptureMetadataOutput, objects: &NSArray<AVMetadataObject>, _connection: &AVCaptureConnection) {
            for object in objects.iter() {
                let Ok(code) = object.downcast::<AVMetadataMachineReadableCodeObject>() else {
                    continue;
                };
                // SAFETY: a machine-readable code's decoded text, on the main queue.
                let text = unsafe { code.stringValue() };
                if let Some(text) = text {
                    self.finish(Ok(Some(text.to_string())));
                    return;
                }
            }
        }
    }

    unsafe impl UIAdaptivePresentationControllerDelegate for ScanDelegate {
        #[unsafe(method(presentationControllerDidDismiss:))]
        fn swiped_away(&self, _controller: &UIPresentationController) {
            self.finish(Ok(None));
        }
    }

    impl ScanDelegate {
        #[unsafe(method(closeTapped:))]
        fn close_tapped(&self, _sender: Option<&AnyObject>) {
            self.finish(Ok(None));
        }
    }
);

impl ScanDelegate {
    fn new(mtm: MainThreadMarker, answer: mpsc::Sender<Answer>) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(Ivars { answer: RefCell::new(Some(answer)) });
        // SAFETY: NSObject's init.
        unsafe { msg_send![super(this), init] }
    }

    /// Answers the waiting scan once, and takes the sheet away.
    fn finish(&self, answer: Answer) {
        if let Some(sender) = self.ivars().answer.borrow_mut().take() {
            let _ = sender.send(answer);
        }
        dismiss();
    }
}

/// Stops the camera and takes the sheet away (main thread). Nothing when nothing shows.
fn dismiss() {
    if let Some(showing) = SHOWING.with(|showing| showing.borrow_mut().take()) {
        // SAFETY: an AVCaptureSession stopped and a presented controller dismissed, on the main
        // thread.
        unsafe { showing.session.stopRunning() };
        showing.sheet.dismissViewControllerAnimated_completion(true, None);
        log::info!("tinyclient: QR scanner closed");
    }
}

/// Builds the capture and presents it (main thread).
fn present(mtm: MainThreadMarker, answer: mpsc::Sender<Answer>) -> Result<(), String> {
    dismiss();
    let top = super::web::top_controller(mtm).ok_or_else(|| "The camera has no window to open over.".to_owned())?;
    // SAFETY: AVFoundation's documented capture setup and UIKit presentation, on the main thread;
    // the preview layer is built by name so this needs no Core Animation bindings.
    unsafe {
        let device = AVCaptureDevice::defaultDeviceWithMediaType(AVMediaTypeVideo.expect("video"))
            .ok_or_else(|| "This device has no camera. Paste the code instead.".to_owned())?;
        let input = AVCaptureDeviceInput::deviceInputWithDevice_error(&device)
            .map_err(|error| format!("The camera could not be opened ({}).", error.localizedDescription()))?;
        let session = AVCaptureSession::new();
        session.beginConfiguration();
        if !session.canAddInput(&input) {
            return Err("The camera is in use by something else.".to_owned());
        }
        session.addInput(&input);
        let output = AVCaptureMetadataOutput::new();
        if !session.canAddOutput(&output) {
            return Err("The camera's pictures could not be read.".to_owned());
        }
        session.addOutput(&output);
        let delegate = ScanDelegate::new(mtm, answer);
        output.setMetadataObjectsDelegate_queue(Some(ProtocolObject::from_ref(&*delegate)), Some(&DispatchQueue::main()));
        // Only after the output is in the session does it list QR codes as available.
        let types = NSArray::from_slice(&[AVMetadataObjectTypeQRCode]);
        output.setMetadataObjectTypes(Some(&types));
        session.commitConfiguration();

        let controller = UIViewController::new(mtm);
        controller.setTitle(Some(&NSString::from_str("Scan the transfer code")));
        let view = controller.view().ok_or_else(|| "The camera has no view to draw in.".to_owned())?;
        let class = AnyClass::get(c"AVCaptureVideoPreviewLayer").ok_or_else(|| "The camera preview isn't available.".to_owned())?;
        let preview: Retained<AnyObject> = msg_send![class, layerWithSession: &*session];
        let gravity = NSString::from_str("AVLayerVideoGravityResizeAspectFill");
        let _: () = msg_send![&*preview, setVideoGravity: &*gravity];
        let _: () = msg_send![&*preview, setFrame: top.view().map(|view| view.bounds()).unwrap_or_default()];
        let layer: Retained<AnyObject> = msg_send![&*view, layer];
        let _: () = msg_send![&*layer, addSublayer: &*preview];

        let close = UIBarButtonItem::initWithBarButtonSystemItem_target_action(
            UIBarButtonItem::alloc(mtm),
            UIBarButtonSystemItem::Close,
            Some(&delegate),
            Some(sel!(closeTapped:)),
        );
        controller.navigationItem().setLeftBarButtonItem(Some(&close));
        let sheet = UINavigationController::initWithRootViewController(UINavigationController::alloc(mtm), &controller);
        if let Some(presentation) = sheet.presentationController() {
            presentation.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
        }
        top.presentViewController_animated_completion(&sheet, true, None);
        SHOWING.with(|showing| {
            *showing.borrow_mut() = Some(Showing { session: session.clone(), sheet, _delegate: delegate, _output: output, _preview: preview })
        });
        // A session starts slowly: off the main thread, as Apple recommends.
        let running = Shared(session);
        // SAFETY: starting a configured session from a background thread.
        std::thread::spawn(move || unsafe { running.get().startRunning() });
    }
    log::info!("tinyclient: QR scanner shown");
    Ok(())
}

pub(super) struct IosQrScanner;

impl QrScanner for IosQrScanner {
    fn scan_qr(&self) -> Result<Option<String>, String> {
        super::audio::request_permission(Permission::Camera)
            .map_err(|_| "tinyclient isn't allowed to use the camera. Allow it in Settings, or paste the code instead.".to_owned())?;
        let (send, receive) = mpsc::channel();
        super::on_main(move |mtm| present(mtm, send))?;
        let answer = match receive.recv_timeout(LONGEST) {
            Ok(answer) => answer,
            Err(_) => Ok(None),
        };
        super::on_main(|_| dismiss());
        answer
    }
}
