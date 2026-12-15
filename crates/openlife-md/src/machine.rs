//! What the CarLife half knows about the machine it runs on.
//!
//! Nothing here is read from `/etc` or from the device tree: the program that
//! owns the board reads those and hands the values over.

use std::path::{Path, PathBuf};

/// A size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Size {
    pub width: u32,
    pub height: u32,
}

/// The screen the settings page picked, every field optional: `None` is the
/// car's own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ScreenOverride {
    /// Both halves or neither.
    pub size: Option<Size>,
    pub fps: Option<u32>,
}

impl ScreenOverride {
    /// Whether anything at all is set.
    pub fn is_empty(&self) -> bool {
        self.size.is_none() && self.fps.is_none()
    }
}

/// `1920x720@60`, the shape the channel table writes a size in.
impl std::fmt::Display for ScreenOverride {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.size {
            Some(r) => write!(f, "{}x{}", r.width, r.height)?,
            None => f.write_str("default")?,
        }
        match self.fps {
            Some(fps) => write!(f, "@{fps}"),
            None => f.write_str("@default"),
        }
    }
}

/// A screen of a panel whose diagonal no one has said: 12.3 inches, which is
/// what the wide panels these head units carry work out to. The same default the
/// CarPlay half uses — both are handed the value from one settings file.
pub const DEFAULT_PHYSICAL_INCH: f32 = 12.3;

/// The percent the physical size is scaled by when the settings file does not
/// pick one. 100% is the panel's own size.
pub const DEFAULT_SCREEN_SCALE: u32 = 100;

/// The panel behind the head unit: its diagonal, and the percent the size
/// worked out over it is scaled by.
///
/// The same two numbers the CarPlay half reports to the phone, and worked out
/// the same way, because the page shows the number the phone was told — and the
/// two have to agree or the page is describing a picture nobody is looking at.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Physical {
    pub diagonal_inch: f32,
    pub scale: u32,
}

impl Default for Physical {
    fn default() -> Self {
        Self {
            diagonal_inch: DEFAULT_PHYSICAL_INCH,
            scale: DEFAULT_SCREEN_SCALE,
        }
    }
}

impl Physical {
    /// A canvas of `width`×`height` pixels on this panel, in millimetres.
    ///
    /// The diagonal is split by the aspect ratio rather than taken per axis:
    /// nothing in the protocol carries a size, so this is the only place the two
    /// numbers meet. A diagonal that is not a size answers nothing rather than
    /// dividing by it.
    ///
    /// The scale is divided out, not multiplied in: a percent larger is a panel
    /// that much smaller at the same pixel count, which is a finer panel and the
    /// same UI drawn larger — a desktop's dpi setting, in this protocol's terms.
    pub fn millimetres(&self, width: u32, height: u32) -> (u32, u32) {
        if width == 0 || height == 0 {
            return (0, 0);
        }
        let diagonal_inch = match self.diagonal_inch {
            inch if inch.is_finite() && inch > 0.0 => f64::from(inch),
            _ => f64::from(DEFAULT_PHYSICAL_INCH),
        };
        let scale = self.scale.clamp(1, 1000) as f64 / 100.0;
        let diagonal_px = (f64::from(width).powi(2) + f64::from(height).powi(2)).sqrt();
        let per_pixel = diagonal_inch * 25.4 / diagonal_px / scale;
        let millimetres = |pixels: u32| (f64::from(pixels) * per_pixel).round() as u32;
        (millimetres(width), millimetres(height))
    }
}

/// Everything the CarLife half is told about the machine.
#[derive(Debug, Clone, PartialEq)]
pub struct Machine {
    /// The screen the operator picked. `main` reads it at startup and the gadget
    /// again for each session, through `Delegate::screen_chosen`.
    pub screen: ScreenOverride,
    /// The panel the page's physical size is worked out over. Read again for
    /// each session, like the screen above, through `Delegate::physical`.
    pub physical: Physical,
    /// The name the device goes by: the machine's hostname.
    pub name: String,
    /// The board's maker, from the device tree.
    pub vendor: String,
    /// The Bluetooth controller's own address.
    pub bt_address: String,
    /// Where the firmware installs this half's credentials.
    pub data_dir: PathBuf,
}

impl Default for Machine {
    /// What a machine that cannot say anything about itself reports.
    fn default() -> Self {
        Self {
            screen: ScreenOverride::default(),
            physical: Physical::default(),
            name: "cp2cl".to_string(),
            vendor: "Unknown".to_string(),
            bt_address: "00:11:22:33:44:55".to_string(),
            data_dir: PathBuf::new(),
        }
    }
}

impl Machine {
    /// One of the files that live in `data_dir`, by its bare name.
    pub fn data_file(&self, name: &str) -> PathBuf {
        Path::new(&self.data_dir).join(name)
    }
}

/// A size and rate a head unit's make is served at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Preset {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
}

/// One entry of the table, as the CarLife half uses it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ChannelEntry {
    /// The size and rate the phone is asked for, when the entry names one.
    pub preset: Option<Preset>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_screen_is_written_the_way_the_table_writes_one() {
        let full = ScreenOverride {
            size: Some(Size {
                width: 1920,
                height: 720,
            }),
            fps: Some(60),
        };
        assert_eq!(full.to_string(), "1920x720@60");
        assert_eq!(ScreenOverride::default().to_string(), "default@default");
        assert!(ScreenOverride::default().is_empty());
        assert!(!full.is_empty());
    }

    /// A 12.3-inch 16:9 panel is 272 × 153 mm, measured along the diagonal; the
    /// percent divides the panel, so a larger percent is a smaller size to the
    /// phone and a larger picture on the screen.
    #[test]
    fn millimetres_split_the_diagonal_by_the_shape_and_scale() {
        let panel = Physical {
            diagonal_inch: 12.3,
            scale: 100,
        };
        assert_eq!(panel.millimetres(1920, 1080), (272, 153));
        assert_eq!(panel.millimetres(1920, 720), (293, 110));

        // 150% is a panel two-thirds as large told to the phone, which is the
        // same UI drawn half again as big on the screen.
        let enlarged = Physical {
            scale: 150,
            ..panel
        };
        assert_eq!(enlarged.millimetres(1920, 720), (195, 73));
        assert_eq!(
            Physical { scale: 50, ..panel }.millimetres(1920, 720),
            (585, 219),
            "and twice the size the other way, so a smaller picture"
        );

        assert_eq!(panel.millimetres(0, 720), (0, 0), "no width is no size");
        assert_eq!(
            Physical {
                diagonal_inch: 0.0,
                ..panel
            }
            .millimetres(1920, 720),
            (293, 110),
            "a diagonal that is not a size is the default one"
        );
    }

    #[test]
    fn a_file_is_named_beside_the_others() {
        let machine = Machine {
            data_dir: PathBuf::from("/etc/cp2cl"),
            ..Machine::default()
        };
        assert_eq!(
            machine.data_file("carlife_md_rsa_private.pem"),
            PathBuf::from("/etc/cp2cl/carlife_md_rsa_private.pem")
        );
    }

    #[test]
    fn a_panel_with_no_entry_is_served_what_the_car_asked_for() {
        assert!(ChannelEntry::default().preset.is_none());
    }
}
