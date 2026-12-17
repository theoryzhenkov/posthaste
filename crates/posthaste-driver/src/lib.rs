//! The mail driver: one sequential loop per account wiring `posthaste-kernel`,
//! `posthaste-kernel-store`, and a [`posthaste_port::Port`] adapter.
//!
//! The driver decides nothing about mail itself. It runs startup recovery once,
//! then loops over pull, claim, execute, settle, and level-triggered wait.
//! User transactions run through [`DriverHandle::submit_user`] directly against
//! the store and wake the loop without touching the adapter.
//!
//! @spec docs/kernel/L2-driver

#![forbid(unsafe_code)]
#![warn(clippy::cognitive_complexity)]

mod clock;
mod config;
mod connector;
mod driver;
mod handle;

pub use clock::{Clock, SystemClock};
pub use config::{DriverConfig, DriverError, DriverSnapshot, DriverState};
pub use connector::Connector;
pub use driver::{Driver, DriverTask};
pub use handle::DriverHandle;
