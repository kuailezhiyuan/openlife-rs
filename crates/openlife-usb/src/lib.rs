//! Linux USB transports. Only FunctionFS configures a gadget.
#![cfg(target_os = "linux")]

mod accessory;
mod aio;
mod arrivals;
mod desc;
mod gadget;
mod usb;
mod worker;

pub use accessory::{Accessory, AccessoryRx, AccessoryTx};
pub use desc::Identity;
pub use gadget::{Bulk, FunctionFs, Observer};
