//! CarLife USB transports: cross-platform AOA host (`host`) and Linux device
//! backends (`accessory`, `functionfs`).

pub mod aoa;

#[cfg(feature = "host")]
pub mod host;

#[cfg(all(
    target_os = "linux",
    any(feature = "accessory", feature = "functionfs")
))]
mod arrivals;

#[cfg(all(target_os = "linux", feature = "accessory"))]
mod accessory;
#[cfg(all(not(target_os = "linux"), test))]
#[path = "functionfs/descriptors.rs"]
#[allow(dead_code)]
mod descriptors;
#[cfg(all(target_os = "linux", feature = "functionfs"))]
mod functionfs;

#[cfg(all(target_os = "linux", feature = "accessory"))]
pub use accessory::{Accessory, AccessoryRx, AccessoryTx};
#[cfg(all(target_os = "linux", feature = "functionfs"))]
pub use functionfs::{Bulk, FunctionFs, Identity, Observer};
