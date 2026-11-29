//! Scanning a QR code with the camera, for a phone's transfer sheet (`tiny-transfer-1.` codes).
//! A phone registers its native scanner before the core starts (iOS: `AVCaptureSession` with
//! `AVCaptureMetadataOutput`; Android: a CameraX preview and a decoder on the luma plane). A
//! desktop registers none: the person pastes the code instead.
//!
//! Threading: chatd calls [`scan`] from its own request thread, never the platform's UI thread,
//! and blocks while the sheet is up. The platform hops to its UI thread itself.

use std::sync::{Arc, RwLock};

/// What the platform scans QR codes with.
pub trait QrScanner: Send + Sync {
    /// Shows the camera and returns the text of the first QR code it reads. `Ok(None)` when the
    /// person closed the sheet; `Err` with words when no camera can be shown (no permission, no
    /// camera).
    fn scan_qr(&self) -> Result<Option<String>, String>;
}

impl<F> QrScanner for F
where
    F: Fn() -> Result<Option<String>, String> + Send + Sync,
{
    fn scan_qr(&self) -> Result<Option<String>, String> {
        self()
    }
}

static SCANNER: RwLock<Option<Arc<dyn QrScanner>>> = RwLock::new(None);

pub fn register(scanner: Arc<dyn QrScanner>) {
    *SCANNER.write().unwrap_or_else(|p| p.into_inner()) = Some(scanner);
}

/// Whether this platform has a scanner, so the shell offers "Scan QR".
pub fn available() -> bool {
    SCANNER.read().unwrap_or_else(|p| p.into_inner()).is_some()
}

/// Scans one code. `Err` when no scanner is registered.
pub fn scan() -> Result<Option<String>, String> {
    let scanner = SCANNER.read().unwrap_or_else(|p| p.into_inner()).clone();
    match scanner {
        Some(scanner) => scanner.scan_qr(),
        None => Err("This device cannot scan a QR code. Paste the code instead.".to_owned()),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_registered_scanner_is_used() {
        // The only test that touches the global scanner.
        super::register(std::sync::Arc::new(|| Ok(Some("tiny-transfer-1.AQ".to_owned()))));
        assert!(super::available());
        assert_eq!(super::scan().unwrap().as_deref(), Some("tiny-transfer-1.AQ"));
    }
}
