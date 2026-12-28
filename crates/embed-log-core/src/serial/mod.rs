//! Serial switch: physical ports, virtual ports and the routes between them.
//!
//! Design: `docs/design/serial-switch.md` section 3. embed-log owns the physical ports for its
//! whole run and publishes virtual ports (ptys behind stable symlinks) for everything else on the
//! bench; routes decide at runtime which endpoint talks to which.
//!
//! The endpoints and the switchboard are Unix-only: a pseudo-terminal has no Windows equivalent,
//! so a config with a non-empty `serial:` section is rejected there. [`sniff`] is the portable
//! part — which sources a config asks for is read out of the config and needs no port.

#[cfg(unix)]
mod endpoint;
#[cfg(unix)]
mod switchboard;

pub mod sniff;

#[cfg(unix)]
pub(crate) use endpoint::{default_opener, PortOpener};
#[cfg(unix)]
pub use endpoint::{ClientState, Endpoint, EndpointKind, EndpointState, EndpointStatus};
#[cfg(unix)]
pub use switchboard::{
    RouteStatus, SerialError, SerialStatus, SerialSwitch, Tap, TapDirection, BAD_REQUEST,
    ENDPOINT_BUSY, UNKNOWN_ROUTE,
};
