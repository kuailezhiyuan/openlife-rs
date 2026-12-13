//! What the channel table says about the screen behind a head unit's number.
//!
//! The table itself belongs to the binary — it is a JSON file built in, and the
//! CarPlay half reads the same entries for `/info`. The host looks an entry up
//! and hands the result here.
//!
//! The panel's physical size is not in it: that is one machine-wide setting,
//! from `config.json` — see `machine::Physical` — and the same for every head
//! unit. Nothing here is measured; an entry only says what a make is served at.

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
    fn a_panel_with_no_entry_is_served_what_the_car_asked_for() {
        assert!(ChannelEntry::default().preset.is_none());
    }
}
