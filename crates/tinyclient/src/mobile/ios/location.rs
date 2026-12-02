//! iOS location provider. Not built yet: nothing here asks CoreLocation for a fix, so both
//! calls say so instead of reporting success. A place is sent by typing its coordinates, and a
//! live share started that way keeps the position it was started with (#452).

use protocol::location::{GeoPoint, LocationProvider};

pub(super) struct IosLocation;

const NOT_YET: &str = "This app cannot read the iPhone's location yet. Enter coordinates as lat, lon.";

impl LocationProvider for IosLocation {
    fn current_location(&self) -> Result<GeoPoint, String> {
        Err(NOT_YET.to_owned())
    }

    fn start_live_tracking(&self, _active_chats: usize, _summary: &str) -> Result<(), String> {
        Err(NOT_YET.to_owned())
    }

    fn stop_live_tracking(&self) {}
}
