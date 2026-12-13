use crate::{Hud, Profile, VideoRecovery};
use std::time::Duration;

pub(crate) const CHANNEL_20772104: &str = "20772104";

pub const fn base() -> Profile {
    Profile::generic()
}

pub const fn hu_20772104() -> Profile {
    let mut profile = base();
    profile.channel = Some(CHANNEL_20772104);
    profile.siri_half_duplex = true;
    // Field captures show DOWN, DOWN, UP. Headswap h725 bounds the duplicate.
    profile.duplicate_down_window = Some(Duration::from_millis(150));
    // Headswap h137: an UPDATE alone cannot wake a dormant cluster.
    profile.hud = Some(Hud {
        update_interval: Duration::from_secs(1),
        rearm_after: Duration::from_secs(10),
        resubscribe_timeout: Duration::from_millis(1500),
    });
    // Confirmed on this unit. See P2L and Headswap ADRs 0005 and 0069.
    profile.video.max_frame_bytes = Some(580_000);
    profile.video.recovery = Some(VideoRecovery {
        refresh_after: Duration::from_secs(2),
        retry_interval: Duration::from_millis(1500),
    });
    profile
}

// Headswap HondaClusterRoad: the cluster measures UTF-8 bytes as UTF-16
// length. Short labels need trailing spaces, while a NUL ends the label.
pub(crate) fn cluster_road(name: &str, turn: i32) -> String {
    let mut road = String::with_capacity(31);
    let (mut cells, mut chars) = (0, 0);
    let mut space = false;
    for ch in name.chars() {
        if ch.is_whitespace() {
            space = !road.is_empty();
            continue;
        }
        if ch.is_control()
            || matches!(ch, '\u{ad}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}')
        {
            continue;
        }
        let gap = usize::from(space);
        cells += gap + if ch.is_ascii() { 1 } else { 2 };
        if cells > 24 || chars + gap + 1 > 14 || road.len() + gap + ch.len_utf8() > 31 {
            break;
        }
        if space {
            road.push(' ');
            space = false;
        }
        road.push(ch);
        chars += gap + 1;
    }
    if road.is_empty() {
        return match turn {
            1 | 17 => "直行",
            2..=4 => "右转",
            5 => "掉头",
            6..=8 => "左转",
            9 => "进入环岛",
            10 => "驶出环岛",
            11 | 13 | 14 | 18 | 20 => "靠左",
            12 | 15 | 16 | 19 | 21 => "靠右",
            24 => "目的地",
            _ => "无名路",
        }
        .into();
    }
    let padding = (2 * chars + 2).saturating_sub(road.len());
    road.extend(std::iter::repeat_n(' ', padding));
    road
}
