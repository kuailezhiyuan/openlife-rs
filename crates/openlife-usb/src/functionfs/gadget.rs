//! ConfigFS gadget registration and board-specific UDC preparation via `usb-gadget`.

use std::{ffi::OsStr, fs, path::Path, time::Duration};

use anyhow::{anyhow, Context, Result};
use tokio::sync::Mutex;
use usb_gadget::{
    function::Handle, Class, Config as GadgetConfig, Gadget, Id, RegGadget, Strings, Udc,
};

use crate::aoa::Identity;

const GADGET_NAME: &str = "cp2cl";
/// Power requested from host; some boards are externally powered and ask for 250mA.
const MAX_POWER_MA: u16 = 250;
/// Legacy kernel module loaded by some vendor images that occupies the sole UDC.
const SQUATTER: &str = "g_mass_storage";
const CONTROLLER_DIR: &str = "/sys/class/udc";
/// Disconnect gap before rebinding so the host observes the pull-up drop.
const REATTACH: Duration = Duration::from_millis(500);
const CLEAR_ATTEMPTS: usize = 4;
const CLEAR_RETRY: Duration = Duration::from_millis(100);

/// Bound `usb-gadget` handle paired with its target UDC and serialized replug state.
pub struct GadgetHost {
    reg: Mutex<RegGadget>,
    udc: Udc,
    controller: String,
}

impl GadgetHost {
    pub fn open(identity: &Identity, function: Handle) -> Result<Self> {
        clear_previous()
            .context("configfs has to be mounted and removable for a USB device to be composed")?;
        evict_squatter()?;

        let udc =
            usb_gadget::default_udc().context("this board presents no USB device controller")?;
        let controller = udc.name().to_string_lossy().into_owned();
        force_peripheral(udc.name())?;

        let mut config = GadgetConfig::new(&identity.serial);
        config.max_power = MAX_POWER_MA;
        config.functions.push(function);

        let mut gadget = Gadget::new(
            Class::INTERFACE_SPECIFIC,
            Id::new(identity.vid, identity.pid),
            Strings::new(&identity.manufacturer, &identity.product, &identity.serial),
        );
        gadget.name = Some(GADGET_NAME.to_string());
        gadget.configs.push(config);

        let reg = gadget
            .bind(&udc)
            .map_err(|err| format_bind_error(err, &controller))?;

        tracing::info!(
            "usb.device controller={} identity={:?}",
            controller,
            identity.describe()
        );
        Ok(Self {
            reg: Mutex::new(reg),
            udc,
            controller,
        })
    }

    pub fn controller(&self) -> &str {
        &self.controller
    }

    /// Reads current negotiated USB speed and UDC state for logs.
    pub fn link(&self) -> String {
        let speed = self
            .udc
            .current_speed()
            .map(|s| s.to_string())
            .unwrap_or_else(|e| {
                tracing::debug!("usb.link_field_unavailable field=current_speed err={e}");
                "unknown".to_string()
            });
        let state = self.udc.state().map(|s| s.to_string()).unwrap_or_else(|e| {
            tracing::debug!("usb.link_field_unavailable field=state err={e}");
            "unknown".to_string()
        });
        format!("speed={speed} state={state}")
    }

    /// Takes the gadget off the controller and rebinds after `REATTACH` so the host
    /// sees a physical disconnect/reconnect edge.
    pub async fn replug(&self) -> Result<()> {
        let reg = self.reg.lock().await;
        reg.bind(None)
            .with_context(|| format!("unbinding {}", reg.path().display()))?;
        tokio::time::sleep(REATTACH).await;
        reg.bind(Some(&self.udc))
            .map_err(|err| format_bind_error(err, &self.controller))
    }
}

fn clear_previous() -> Result<()> {
    for attempt in 0..CLEAR_ATTEMPTS {
        let Some(existing) = usb_gadget::registered()?
            .into_iter()
            .find(|g| g.name() == OsStr::new(GADGET_NAME))
        else {
            if attempt > 0 {
                tracing::debug!("usb.cleanup result=ok source=previous_run");
            }
            return Ok(());
        };
        let path = existing.path().to_path_buf();
        match existing.remove() {
            Ok(()) => {
                tracing::debug!("usb.cleanup result=ok source=previous_run");
                return Ok(());
            }
            Err(e) if attempt + 1 < CLEAR_ATTEMPTS => {
                tracing::debug!(
                    "usb.cleanup_retry path={} attempt={attempt} err={e}",
                    path.display()
                );
                std::thread::sleep(CLEAR_RETRY);
            }
            Err(e) => {
                return Err(e).with_context(|| format!("removing stale gadget {}", path.display()));
            }
        }
    }
    Ok(())
}

pub(super) fn has_squatter_module(proc_modules: &str) -> bool {
    proc_modules
        .lines()
        .any(|line| line.split_whitespace().next() == Some(SQUATTER))
}

/// Unloads `g_mass_storage` when a vendor boot script left it occupying the UDC.
fn evict_squatter() -> Result<()> {
    let modules = fs::read_to_string("/proc/modules")
        .inspect_err(|e| tracing::debug!("usb.read_modules_failed err={e}"))
        .unwrap_or_default();
    if !has_squatter_module(&modules) {
        return Ok(());
    }
    tracing::warn!("usb.squatter_unload module={SQUATTER}");
    match std::process::Command::new("modprobe")
        .args(["-r", SQUATTER])
        .status()
    {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => Err(anyhow!("modprobe -r {SQUATTER} failed: {status}")),
        Err(e) => Err(anyhow!("modprobe -r {SQUATTER} could not be run: {e}")),
    }
}

/// Forces `musb-hdrc` OTG controllers (e.g. Allwinner/sunxi) into peripheral mode
/// when no hardware ID pin pulls them into device mode.
fn force_peripheral(controller: &OsStr) -> Result<()> {
    force_peripheral_in(Path::new(CONTROLLER_DIR), controller)
}

pub(super) fn force_peripheral_in(controller_dir: &Path, controller: &OsStr) -> Result<()> {
    let link = controller_dir.join(controller);
    let mode = fs::canonicalize(&link)
        .inspect_err(|e| {
            tracing::debug!("usb.mode_path_unavailable path={} err={e}", link.display())
        })
        .ok()
        .and_then(|dir| {
            dir.ancestors()
                .take(4)
                .map(|dir| dir.join("mode"))
                .find(|path| path.is_file())
        });
    let Some(mode) = mode else {
        tracing::debug!("usb.mode_forced result=no_attribute");
        return Ok(());
    };
    fs::write(&mode, "peripheral\n")
        .with_context(|| format!("writing peripheral into {}", mode.display()))?;
    tracing::info!("usb.mode_forced mode=peripheral path={}", mode.display());
    Ok(())
}

fn format_bind_error(err: std::io::Error, controller: &str) -> anyhow::Error {
    // EBUSY (16) -> io::ErrorKind::ResourceBusy on Unix.
    if err.kind() == std::io::ErrorKind::ResourceBusy {
        let holder = usb_gadget::registered()
            .ok()
            .into_iter()
            .flatten()
            .find_map(|g| {
                let bound = g.udc().ok().flatten()?;
                if !bound.is_empty() {
                    Some(g.name().to_string_lossy().into_owned())
                } else {
                    None
                }
            });
        let who = match holder {
            Some(name) => format!(" by {name}"),
            None => ", and no gadget in configfs claims it".to_string(),
        };
        return anyhow::Error::new(err).context(format!("{controller} is already held{who}"));
    }
    anyhow::Error::new(err).context(format!(
        "binding the gadget to {controller} (dmesg has what the controller said)"
    ))
}
