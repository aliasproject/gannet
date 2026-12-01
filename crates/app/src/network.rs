//! Disconnecting network shares (see `gannet_core::gvfs`). Which shares there are is followed
//! with the session bus's other watches, in `session`.

use gannet_core::bus::Bus;
use gannet_core::gvfs::{self, Share, ShareError};

use crate::app::{Hub, Msg};

/// Disconnects `share` on a thread of its own, as a backend can take a while to close its
/// connection, then sends `Msg::ShareDone`.
pub fn disconnect(hub: Hub, address: String, share: Share) {
    let _ = std::thread::Builder::new().name("gannet-share".into()).spawn(move || {
        let result = Bus::connect(&address).map_err(|_| ShareError::NoService).and_then(|bus| gvfs::disconnect(&bus, &share));
        hub.send(Msg::ShareDone { share, result });
    });
}
