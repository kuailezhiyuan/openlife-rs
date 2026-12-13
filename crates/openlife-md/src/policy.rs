//! Session limits supplied by the application. Each update is a full snapshot.
use openlife_proto::{Track, MAX_ARTWORK};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::borrow::Cow;

/// A patch field can inherit, remove a limit, or set a new one (including zero).
/// Serialize the enclosing [`PolicyPatch`] so inherited fields can be omitted.
/// A standalone inherited value has no JSON representation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Override<T> {
    #[default]
    Inherit,
    Disabled,
    Set(T),
}

impl<T> Override<T> {
    fn inherited(&self) -> bool {
        matches!(self, Self::Inherit)
    }

    fn overlay(self, top: Self) -> Self {
        if top.inherited() {
            self
        } else {
            top
        }
    }

    fn limit(self) -> Option<T> {
        match self {
            Self::Inherit | Self::Disabled => None,
            Self::Set(value) => Some(value),
        }
    }
}

impl<T: Serialize> Serialize for Override<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Inherit => Err(serde::ser::Error::custom(
                "omit inherited fields from the patch",
            )),
            Self::Disabled => serializer.serialize_none(),
            Self::Set(value) => serializer.serialize_some(value),
        }
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Override<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(Option::<T>::deserialize(deserializer)?.map_or(Self::Disabled, Self::Set))
    }
}

/// Effective limits for a single mobile-device session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "PolicyPatch")]
#[non_exhaustive]
pub struct Policy {
    /// Maximum cover size in bytes. Zero disables nonempty artwork.
    pub max_artwork_bytes: usize,
    /// None leaves the original title intact.
    pub max_title_bytes: Option<usize>,
    /// None leaves the original artist intact.
    pub max_artist_bytes: Option<usize>,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            max_artwork_bytes: MAX_ARTWORK,
            max_title_bytes: None,
            max_artist_bytes: None,
        }
    }
}

/// Missing fields inherit. A JSON null inherits for artwork and disables a text limit.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
#[non_exhaustive]
pub struct PolicyPatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_artwork_bytes: Option<usize>,
    #[serde(skip_serializing_if = "Override::inherited")]
    pub max_title_bytes: Override<usize>,
    #[serde(skip_serializing_if = "Override::inherited")]
    pub max_artist_bytes: Override<usize>,
}

impl PolicyPatch {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_max_artwork_bytes(mut self, bytes: usize) -> Self {
        self.max_artwork_bytes = Some(bytes);
        self
    }

    pub fn with_max_title_bytes(mut self, value: Override<usize>) -> Self {
        self.max_title_bytes = value;
        self
    }

    pub fn with_max_artist_bytes(mut self, value: Override<usize>) -> Self {
        self.max_artist_bytes = value;
        self
    }

    /// Compose two layers without resolving inherited fields to defaults.
    pub fn overlay(self, top: Self) -> Self {
        Self {
            max_artwork_bytes: top.max_artwork_bytes.or(self.max_artwork_bytes),
            max_title_bytes: self.max_title_bytes.overlay(top.max_title_bytes),
            max_artist_bytes: self.max_artist_bytes.overlay(top.max_artist_bytes),
        }
    }
}

impl Policy {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_max_artwork_bytes(mut self, bytes: usize) -> Self {
        self.max_artwork_bytes = bytes.min(MAX_ARTWORK);
        self
    }

    pub fn with_max_title_bytes(mut self, bytes: Option<usize>) -> Self {
        self.max_title_bytes = bytes;
        self
    }

    pub fn with_max_artist_bytes(mut self, bytes: Option<usize>) -> Self {
        self.max_artist_bytes = bytes;
        self
    }

    /// Resolve both layers afresh so removing an override restores its default.
    pub fn resolve(host: PolicyPatch, runtime: PolicyPatch) -> Self {
        host.overlay(runtime).into()
    }

    /// Compare the exact UTF-8 prefixes, even when two limits fall within
    /// the same character.
    pub(crate) fn media_text(self, track: &Track) -> (&str, &str) {
        fn prefix(text: &str, limit: Option<usize>) -> &str {
            &text[..text.floor_char_boundary(limit.unwrap_or(text.len()))]
        }
        (
            prefix(
                track.song.as_deref().unwrap_or_default(),
                self.max_title_bytes,
            ),
            prefix(
                track.artist.as_deref().unwrap_or_default(),
                self.max_artist_bytes,
            ),
        )
    }

    /// Avoid allocating on the default path. Only the encoder sees this view.
    pub(crate) fn wire_track(self, track: &Track) -> Cow<'_, Track> {
        let (song, artist) = self.media_text(track);
        if song == track.song.as_deref().unwrap_or_default()
            && artist == track.artist.as_deref().unwrap_or_default()
        {
            return Cow::Borrowed(track);
        }
        Cow::Owned(Track {
            song: Some(song.to_owned()),
            artist: Some(artist.to_owned()),
            album: track.album.clone(),
            duration_s: track.duration_s,
            source: None, // MEDIA_INFO receives its source stamp separately.
        })
    }
}

impl From<PolicyPatch> for Policy {
    fn from(patch: PolicyPatch) -> Self {
        Self::new()
            .with_max_artwork_bytes(patch.max_artwork_bytes.unwrap_or(MAX_ARTWORK))
            .with_max_title_bytes(patch.max_title_bytes.limit())
            .with_max_artist_bytes(patch.max_artist_bytes.limit())
    }
}
