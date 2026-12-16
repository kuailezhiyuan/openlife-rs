use crate::{Hud, Profile, VideoQueueLimits, VideoRecovery};
use openlife_md::machine::Size;
use std::time::Duration;

// HeadSwap = YegorkaPomidorka/headswap@8297ac0. Box = SadykovIV/Carlife_on_box@d9397d90.
// HeadSwap AaBridge.kt identifies this Civic by HONDA_20772104_CHANNEL. We scope
// the whole profile to this ID, including HUD rules upstream applies to more Hondas.
pub(crate) const CHANNEL_20772104: &str = "20772104";

pub const fn base() -> Profile {
    Profile::generic()
}

pub const fn hu_20772104() -> Profile {
    let mut profile = base();
    profile.channel = Some(CHANNEL_20772104);
    // HeadSwap StreamTransport.kt STALE_MEDIA_MS and P2L@5b79a9d queue.rs::purge_stale
    // expire music PCM after 300 ms. Enabling this option only for 20772104 is local.
    profile.media_max_age = Some(Duration::from_millis(300));
    // Box NativeServiceState.applicationMicrophone raises VR before MIC_START.
    // docs/CARLIFE_SERVICES_STATUS.md records VR PCM disabling the Honda mic.
    // The Siri handoff from capture to Ch5 playback is a local adaptation.
    profile.audio.close_mic_before_direct_reply = true;
    profile.audio.restart_vr_before_listen = true;
    // CarWith reports idle before VR_AUDIO_STOP on completed replies.
    profile.audio.idle_before_vr_stop = true;
    profile.vr_start_as_voice_key = true;
    // HeadSwap DupDownFilter.kt AUTO_WINDOW_MS covers same-point DOWN, DOWN, UP (h725/h864).
    profile.duplicate_down_window = Some(Duration::from_millis(150));
    // HondaCarlifeToCarplay@667481a ProbeModel.forwardNavigationNow updates
    // once per second and repeats unchanged guidance after two seconds.
    profile.hud = Some(Hud {
        update_interval: Duration::from_secs(1),
        keepalive_interval: Duration::ZERO,
    });
    // Box MdMain.nativeVideoMode and VideoMode.requested provide the 720p preset.
    // Pinning it over this HU's 1024x768 request is local. FPS stays negotiated.
    profile.video.fixed_size = Some(Size {
        width: 1280,
        height: 720,
    });
    // Box tools/boot_native MdMain.maybeSendNativePauseHeartbeat sends empty VIDEO_DATA.
    profile.video.pause_keepalive = Some(Duration::from_secs(2));
    // OneAboveAll1964/ft-app@fc88f0c8 (#13) CarLifeSession.kt resumes on 0x18025
    // and 0x18097. Only 0x18025 gets the ACK from 0x5e/cp2cl@c7a26e2 carlife/session.rs.
    // Locally both signals must wait for the first START.
    profile.video.recover_on_foreground = true;
    // HeadSwap AaBridge.kt HONDA_20772122_IDR_HARD_LIMIT (ADR 0056) targets XR-V IDRs.
    // We apply it to every AU including SPS/PPS. No measured 20772104 threshold.
    profile.video.max_frame_bytes = Some(580_000);
    // Box android-md VideoQueue.java MAX_FRAMES / MAX_BYTES / MAX_AGE_MS.
    // Its native writer counts packet headers. Our eight-frame queue counts payload only.
    profile.video.queue = Some(VideoQueueLimits {
        max_bytes: 256 * 1024,
        max_age: Duration::from_millis(250),
    });
    profile.video.recovery = Some(VideoRecovery {
        // HeadSwap ADR 0005, BridgeService.kt IDR_SPLICE_MS. On an empty queue
        // we ask the phone for an IDR instead of encoding one locally.
        refresh_after: Duration::from_secs(2),
        // Box VideoQueue.SYNC_INTERVAL_MS throttles sync requests after loss.
        // We also use it to retry until an IDR is written.
        retry_interval: Duration::from_millis(1500),
    });
    profile
}

// HeadSwap HondaClusterRoad.kt fit limits cells, characters and UTF-8 bytes,
// then pads for the cluster's UTF-16 length calculation. The empty-road labels
// adapt AaMeta.noRoadName to Chinese.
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
