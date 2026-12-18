//! The names behind the numbers a line carries.
//!
//! A line says what was on the wire the way the protocol names it: a service
//! type as `0x00018007(MSG_CMD_VIDEO_ENCODER_INIT)`, an enumerated field as
//! `3(music)`. A number with no name in the guide reads `UNKNOWN`, which says
//! the log has run past what this side knows rather than inventing a name for
//! it.
//!
//! The numbers and the names are CarLifeVehicleLib's: `CTranRecvPackageProcess.h`
//! for the service types and `CCarLifeLibWrapper.h` for the field enums, which
//! are what the guide's §10–13 describe. Only what this side sends, receives or
//! may be handed is listed; the rest of the protocol's tables — the Bluetooth
//! phone family, the microphone — are left out rather than guessed at.

use crate::service::*;
use std::fmt;

/// A service type as a line writes it: the number and the protocol's name.
///
/// One value rather than two format arguments, so the number and the name
/// cannot drift apart at a call site.
pub struct ServiceType(pub u32);

impl fmt::Display for ServiceType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:#010x}({})", self.0, name(self.0))
    }
}

/// The protocol's name for a service type, `UNKNOWN` for one not listed above.
fn name(service_type: u32) -> &'static str {
    match service_type {
        // The command channel, car to phone.
        HU_PROTOCOL_VERSION => "MSG_CMD_HU_PROTOCOL_VERSION",
        HU_INFO => "MSG_CMD_HU_INFO",
        HU_BT_PAIR_INFO => "MSG_CMD_HU_BT_PAIR_INFO",
        HU_VIDEO_ENCODER_INIT => "MSG_CMD_VIDEO_ENCODER_INIT",
        HU_VIDEO_ENCODER_START => "MSG_CMD_VIDEO_ENCODER_START",
        HU_VIDEO_ENCODER_PAUSE => "MSG_CMD_VIDEO_ENCODER_PAUSE",
        HU_VIDEO_ENCODER_RESET => "MSG_CMD_VIDEO_ENCODER_RESET",
        HU_VIDEO_ENCODER_FRAME_RATE_CHANGE => "MSG_CMD_VIDEO_ENCODER_FRAME_RATE_CHANGE",
        HU_PAUSE_MEDIA => "MSG_CMD_PAUSE_MEDIA",
        HU_CAR_VELOCITY => "MSG_CMD_CAR_VELOCITY",
        HU_CAR_GPS => "MSG_CMD_CAR_GPS",
        HU_CAR_GYROSCOPE => "MSG_CMD_CAR_GYROSCOPE",
        HU_CAR_ACCELERATION => "MSG_CMD_CAR_ACCELERATION",
        HU_CAR_OIL => "MSG_CMD_CAR_OIL",
        HU_LAUNCH_MODE_NORMAL => "MSG_CMD_LAUNCH_MODE_NORMAL",
        HU_LAUNCH_MODE_PHONE => "MSG_CMD_LAUNCH_MODE_PHONE",
        HU_LAUNCH_MODE_MAP => "MSG_CMD_LAUNCH_MODE_MAP",
        HU_LAUNCH_MODE_MUSIC => "MSG_CMD_LAUNCH_MODE_MUSIC",
        HU_GO_TO_FOREGROUND => "MSG_CMD_GO_TO_FOREGROUND",
        HU_STATISTIC_INFO => "MSG_CMD_STATISTIC_INFO",
        HU_MODULE_CONTROL => "MSG_CMD_MODULE_CONTROL",
        HU_GEAR_INFO | HU_CAR_DATA_GEAR => "MSG_CMD_GEAR_INFO",
        HU_CAR_DATA_SUBSCRIBE_DONE => "MSG_CMD_CAR_DATA_SUBSCRIBE_DONE",
        HU_DATA_SUBSCRIBE => "MSG_CMD_CARLIFE_DATA_SUBSCRIBE",
        HU_DATA_SUBSCRIBE_START => "MSG_CMD_CARLIFE_DATA_SUBSCRIBE_START",
        HU_DATA_SUBSCRIBE_STOP => "MSG_CMD_CARLIFE_DATA_SUBSCRIBE_STOP",
        HU_AUTHEN_REQUEST => "MSG_CMD_HU_AUTHEN_REQUEST",
        HU_AUTHEN_RESULT => "MSG_CMD_HU_AUTHEN_RESULT",
        HU_MD_AUTH_RESULT_ACK => "MSG_CMD_HU_MD_AUTH_RESULT_ACK",
        HU_FEATURE_CONFIG_RESPONSE => "MSG_CMD_HU_FEATURE_CONFIG_RESPONSE",
        HU_ERROR_CODE => "MSG_CMD_ERROR_CODE",
        HU_VIDEO_ENCODER_JPEG => "MSG_CMD_VIDEO_ENCODER_JPEG",
        HU_CONNECT_STATISTIC => "MSG_CMD_HU_CONNECT_STATISTIC",
        HU_RSA_PUBLIC_KEY => "MSG_CMD_HU_RSA_PUBLIC_KEY",
        HU_AES_ACK => "MSG_CMD_HU_AES_ACK",
        HU_MIC_RECORD_PREPARE_DONE => "MSG_CMD_MIC_RECORD_PREPARE_DONE",
        HU_MIC_SOUND_EFFECT_DONE => "MSG_CMD_MIC_SOUND_EFFECT_DONE",
        HU_STATE_CHANGE_DONE => "MSG_CMD_HU_STATE_CHANGE_DONE",
        HU_THEME_CHANGE => "MSG_CMD_HU_THEME_CHANGE",
        HU_VEHICLE_FOREGROUND => "MSG_CMD_VEHICLE_FOREGROUND",
        // The command channel, phone to car.
        MATCH_STATUS => "MSG_CMD_PROTOCOL_VERSION_MATCH_STATUS",
        MD_INFO => "MSG_CMD_MD_INFO",
        MD_BT_OOB_INFO => "MSG_CMD_MD_BT_OOB_INFO",
        VIDEO_ENCODER_INIT_DONE => "MSG_CMD_VIDEO_ENCODER_INIT_DONE",
        VIDEO_ENCODER_FRAME_RATE_CHANGE_DONE => "MSG_CMD_VIDEO_ENCODER_FRAME_RATE_CHANGE_DONE",
        TELE_STATE_CHANGE_INCOMING => "MSG_CMD_TELE_STATE_CHANGE_INCOMING",
        TELE_STATE_CHANGE_OUTGOING => "MSG_CMD_TELE_STATE_CHANGE_OUTGOING",
        TELE_STATE_CHANGE_IDLE => "MSG_CMD_TELE_STATE_CHANGE_IDLE",
        TELE_STATE_CHANGE_INCALLING => "MSG_CMD_TELE_STATE_CHANGE_INCALLING",
        SCREEN_ON => "MSG_CMD_SCREEN_ON",
        SCREEN_OFF => "MSG_CMD_SCREEN_OFF",
        SCREEN_USERPRESENT => "MSG_CMD_SCREEN_USERPRESENT",
        FOREGROUND => "MSG_CMD_FOREGROUND",
        BACKGROUND => "MSG_CMD_BACKGROUND",
        GO_TO_DESKTOP => "MSG_CMD_GO_TO_DESKTOP",
        MIC_RECORD_WAKEUP_START => "MSG_CMD_MIC_RECORD_WAKEUP_START",
        MIC_RECORD_END => "MSG_CMD_MIC_RECORD_END",
        MIC_RECOG_START => "MSG_CMD_MIC_RECORD_RECOG_START",
        MODULE_STATUS => "MSG_CMD_MODULE_STATUS",
        ASSISTANT_GUIDE => "MSG_CMD_NAVI_ASSISTANT_GUIDE_INFO",
        NEXT_TURN => "MSG_CMD_NAVI_NEXT_TURN_INFO",
        CAR_DATA_SUBSCRIBE => "MSG_CMD_CAR_DATA_SUBSCRIBE",
        CAR_DATA_SUBSCRIBE_START => "MSG_CMD_CAR_DATA_SUBSCRIBE_START",
        CAR_DATA_SUBSCRIBE_STOP => "MSG_CMD_CAR_DATA_SUBSCRIBE_STOP",
        MEDIA_INFO => "MSG_CMD_MEDIA_INFO",
        MEDIA_PROGRESS_BAR => "MSG_CMD_MEDIA_PROGRESS_BAR",
        CONNECT_EXCEPTION => "MSG_CMD_CONNECT_EXCEPTION",
        REQUEST_GO_TO_FOREGROUND => "MSG_CMD_REQUEST_GO_TO_FOREGROUND",
        UI_ACTION_SOUND => "MSG_CMD_UI_ACTION_SOUND",
        NAVI_INFO => "MSG_CMD_NAVI_INFO",
        DATA_SUBSCRIBE_DONE => "MSG_CMD_CARLIFE_DATA_SUBSCRIBE_DONE",
        MD_AUTHEN_RESPONSE => "MSG_CMD_MD_AUTHEN_RESPONSE",
        MD_AUTHEN_RESULT => "MSG_CMD_MD_AUTHEN_RESULT",
        GO_TO_FOREGROUND_RESPONSE => "MSG_CMD_GO_TO_FOREGROUND_RESPONSE",
        FEATURE_CONFIG_REQUEST => "MSG_CMD_MD_FEATURE_CONFIG_REQUEST",
        VIDEO_ENCODER_JPEG_ACK => "MSG_CMD_VIDEO_ENCODER_JPEG_ACK",
        MD_EXIT => "MSG_CMD_MD_EXIT",
        TOUCH_PAD_DOWN => "MSG_TOUCH_PAD_DOWN",
        TOUCH_PAD_MOVE => "MSG_TOUCH_PAD_MOVE",
        TOUCH_PAD_UP => "MSG_TOUCH_PAD_UP",
        TOUCH_PAD_PINCH => "MSG_TOUCH_PAD_PINCH",
        FOCUS_CHANGE => "MSG_CMD_FOCUS_CHANGE",
        TIME_SYNC => "MSG_CMD_TIME_SYNC",
        HU_VOICE_CONTROL => "MSG_CMD_HU_VOICE_CONTROL",
        DEVICE_VERSION_INFO => "MSG_CMD_DEVICE_VERSION_INFO",
        MD_RSA_KEY_REQUEST => "MSG_CMD_MD_RSA_KEY_REQUEST",
        MD_AES_SEED => "MSG_CMD_MD_AES_SEED",
        MD_ENCRYPT_READY => "MSG_CMD_MD_ENCRYPT_READY",
        MD_VEHICLE_CONTROL => "MSG_CMD_MD_VEHICLE_CONTROL",
        FOCUS_AREA_STATUS => "MSG_CMD_FOCUS_AREA_STATUS",
        MIC_RECORD_PREPARE_START => "MSG_CMD_MIC_RECORD_PREPARE_START",
        MIC_SOUND_EFFECT_START => "MSG_CMD_MIC_SOUND_EFFECT_START",
        MD_STATE_CHANGE_INFO => "MSG_CMD_MD_STATE_CHANGE_INFO",
        // The video channel.
        VIDEO_DATA => "MSG_VIDEO_DATA",
        VIDEO_HEARTBEAT => "MSG_VIDEO_HEARTBEAT",
        // The media channel.
        MEDIA_INIT => "MSG_MEDIA_INIT",
        MEDIA_STOP => "MSG_MEDIA_STOP",
        MEDIA_PAUSE => "MSG_MEDIA_PAUSE",
        MEDIA_RESUME_PLAY => "MSG_MEDIA_RESUME_PLAY",
        MEDIA_SEEK_TO => "MSG_MEDIA_SEEK_TO",
        MEDIA_DATA => "MSG_MEDIA_DATA",
        MEDIA_DATA_ENCODE => "MSG_MEDIA_DATA_ENCODE",
        // The navigation prompt channel.
        NAVI_TTS_INIT => "MSG_NAVI_TTS_INIT",
        NAVI_TTS_END => "MSG_NAVI_TTS_END",
        NAVI_TTS_DATA => "MSG_NAVI_TTS_DATA",
        NAVI_TTS_INTERRUPT => "MSG_NAV_TTS_INTERRUPT",
        NAVI_TTS_FEED_END => "MSG_NAV_TTS_FEED_END",
        NAVI_TTS_DONE => "MSG_NAV_TTS_DONE",
        // The voice channel: speech down, the microphone back up. The names are
        // the phone app's own, which is what a head unit's log prints for them.
        VR_INIT => "MSG_VR_AUDIO_INIT",
        VR_DATA => "MSG_VR_AUDIO_DATA",
        VR_STOP => "MSG_VR_AUDIO_STOP",
        VR_MODULE_STATUS => "MSG_VR_MODULE_STATUS",
        VR_AUDIO_INTERRUPT => "MSG_VR_AUDIO_INTERRUPT",
        VR_AUDIO_FEED_END => "MSG_VR_AUDIO_FEED_END",
        VR_MIC_DATA => "MSG_VR_MIC_DATA",
        VR_AUDIO_DONE => "MSG_VR_AUDIO_DONE",
        // The input channel.
        TOUCH_ACTION => "MSG_TOUCH_ACTION",
        TOUCH_ACTION_DOWN => "MSG_TOUCH_ACTION_DOWN",
        TOUCH_ACTION_UP => "MSG_TOUCH_ACTION_UP",
        TOUCH_ACTION_MOVE => "MSG_TOUCH_ACTION_MOVE",
        TOUCH_SINGLE_CLICK => "MSG_TOUCH_SINGLE_CLICK",
        TOUCH_DOUBLE_CLICK => "MSG_TOUCH_DOUBLE_CLICK",
        TOUCH_LONG_PRESS => "MSG_TOUCH_LONG_PRESS",
        TOUCH_ACTION_BEGIN => "MSG_TOUCH_ACTION_BEGIN",
        TOUCH_POINTER_DOWN => "MSG_TOUCH_POINTER_DOWN",
        TOUCH_POINTER_UP => "MSG_TOUCH_POINTER_UP",
        TOUCH_OTHER_POINTER_UP => "MSG_TOUCH_OTHER_POINTER_UP",
        TOUCH_MULTI => "MSG_TOUCH_MULTI",
        TOUCH_HARD_KEY => "MSG_TOUCH_CAR_HARD_KEY_CODE",
        TOUCH_UI_ACTION_SOUND => "MSG_TOUCH_UI_ACTION_SOUND",
        _ => "UNKNOWN",
    }
}

/// The module a `moduleID` names, in the protocol's own vocabulary.
pub fn module(module: i32) -> &'static str {
    match module {
        1 => "phone",
        2 => "navigation",
        3 => "music",
        4 => "vr",
        5 => "connect",
        6 => "mic",
        _ => "UNKNOWN",
    }
}

/// The state a `statusID` names. The field reads against an enum of its own per
/// module — idle and running for the song, idle and in a call for the phone,
/// where the voice is taken from for the microphone — so the module is part of
/// the lookup.
pub fn module_state(module: i32, state: i32) -> &'static str {
    match (module, state) {
        (1, 0) => "idle",
        (1, 1) => "incoming",
        (1, 2) => "outing",
        (2, 0) => "idle",
        (2, 1) => "running",
        (3, 0) => "idle",
        (3, 1) => "running",
        (4, 0) => "idle",
        (4, 1) => "running",
        (4, 2) => "not_supported",
        (6, 0) => "vehicle_mic",
        (6, 1) => "mobile_mic",
        (6, 2) => "not_supported",
        _ => "UNKNOWN",
    }
}

/// The panel key a `keycode` names.
pub fn keycode(key: i32) -> &'static str {
    match key {
        0x01 => "KEYCODE_HOME",
        0x02 => "KEYCODE_PHONE_CALL",
        0x03 => "KEYCODE_PHONE_END",
        0x06 => "KEYCODE_SELECTOR_NEXT",
        0x07 => "KEYCODE_SELECTOR_PREVIOUS",
        0x0E => "KEYCODE_BACK",
        0x0F => "KEYCODE_SEEK_SUB",
        0x10 => "KEYCODE_SEEK_ADD",
        0x13 => "KEYCODE_MUTE",
        0x14 => "KEYCODE_OK",
        0x15 => "KEYCODE_MOVE_LEFT",
        0x16 => "KEYCODE_MOVE_RIGHT",
        0x17 => "KEYCODE_MOVE_UP",
        0x18 => "KEYCODE_MOVE_DOWN",
        0x1E => "KEYCODE_MAIN",
        0x1F => "KEYCODE_MEDIA_START",
        0x20 => "KEYCODE_MEDIA_STOP",
        0x21 => "KEYCODE_VR_START",
        0x22 => "KEYCODE_VR_STOP",
        _ => "UNKNOWN",
    }
}

/// The coordinate system a GPS module's `flag` names. The speed module's flag is
/// not one of these, and is only ever handed back as it was given.
pub fn coordinate_system(flag: i32) -> &'static str {
    match flag {
        1 => "WGS84",
        2 => "GCJ02",
        _ => "UNKNOWN",
    }
}

/// The CarLife data a `MSG_CMD_CARLIFE_DATA_SUBSCRIBE` names a module of.
pub fn carlife_data(module: i32) -> &'static str {
    match module {
        0 => "turn_by_turn",
        1 => "assistant_guide",
        2 => "media",
        _ => "UNKNOWN",
    }
}

/// The module of the car's own body data that a `moduleID` names.
pub fn car_data(module: i32) -> &'static str {
    match module {
        0 => "gps",
        1 => "velocity",
        2 => "gyroscope",
        3 => "acceleration",
        4 => "gear",
        5 => "oil",
        _ => "UNKNOWN",
    }
}

#[cfg(test)]
mod tests {
    use super::{
        car_data, carlife_data, coordinate_system, keycode, module, module_state, ServiceType,
    };
    use crate::service::*;

    #[test]
    fn a_service_type_is_the_number_and_the_name_the_protocol_gives_it() {
        assert_eq!(
            ServiceType(0x0001_8007).to_string(),
            "0x00018007(MSG_CMD_VIDEO_ENCODER_INIT)"
        );
        assert_eq!(
            ServiceType(0x0001_8097).to_string(),
            "0x00018097(MSG_CMD_VEHICLE_FOREGROUND)"
        );
        assert_eq!(
            ServiceType(0x0003_0001).to_string(),
            "0x00030001(MSG_MEDIA_INIT)"
        );
        assert_eq!(
            ServiceType(CAR_DATA_SUBSCRIBE_STOP).to_string(),
            "0x00010034(MSG_CMD_CAR_DATA_SUBSCRIBE_STOP)"
        );
        assert_eq!(
            ServiceType(NAVI_ASSISTANT_INFO).to_string(),
            "0x00010047(MSG_CMD_NAVI_ASSISTANT_GUIDE_INFO)"
        );
        assert_eq!(
            ServiceType(MD_EXIT).to_string(),
            "0x00010059(MSG_CMD_MD_EXIT)"
        );
        assert_eq!(
            ServiceType(MD_RSA_KEY_REQUEST).to_string(),
            "0x0001006a(MSG_CMD_MD_RSA_KEY_REQUEST)"
        );
        assert_eq!(
            ServiceType(HU_RSA_PUBLIC_KEY).to_string(),
            "0x0001806b(MSG_CMD_HU_RSA_PUBLIC_KEY)"
        );
        assert_eq!(
            ServiceType(MD_AES_SEED).to_string(),
            "0x0001006c(MSG_CMD_MD_AES_SEED)"
        );
        assert_eq!(
            ServiceType(HU_AES_ACK).to_string(),
            "0x0001806d(MSG_CMD_HU_AES_ACK)"
        );
        assert_eq!(
            ServiceType(MD_ENCRYPT_READY).to_string(),
            "0x0001006e(MSG_CMD_MD_ENCRYPT_READY)"
        );
        assert_eq!(
            ServiceType(HU_MD_AUTH_RESULT_ACK).to_string(),
            "0x0001804c(MSG_CMD_HU_MD_AUTH_RESULT_ACK)"
        );
        assert_eq!(
            ServiceType(HU_THEME_CHANGE).to_string(),
            "0x00018078(MSG_CMD_HU_THEME_CHANGE)"
        );
        assert_eq!(
            ServiceType(HU_BT_PAIR_INFO).to_string(),
            "0x00018005(MSG_CMD_HU_BT_PAIR_INFO)"
        );
        assert_eq!(
            ServiceType(HU_PAUSE_MEDIA).to_string(),
            "0x0001800e(MSG_CMD_PAUSE_MEDIA)"
        );
        assert_eq!(
            ServiceType(HU_LAUNCH_MODE_NORMAL).to_string(),
            "0x0001801d(MSG_CMD_LAUNCH_MODE_NORMAL)"
        );
        assert_eq!(
            ServiceType(HU_LAUNCH_MODE_PHONE).to_string(),
            "0x0001801e(MSG_CMD_LAUNCH_MODE_PHONE)"
        );
        assert_eq!(
            ServiceType(HU_LAUNCH_MODE_MAP).to_string(),
            "0x0001801f(MSG_CMD_LAUNCH_MODE_MAP)"
        );
        assert_eq!(
            ServiceType(HU_LAUNCH_MODE_MUSIC).to_string(),
            "0x00018020(MSG_CMD_LAUNCH_MODE_MUSIC)"
        );
        assert_eq!(
            ServiceType(HU_GEAR_INFO).to_string(),
            "0x00010029(MSG_CMD_GEAR_INFO)"
        );
        assert_eq!(
            ServiceType(HU_CAR_DATA_GEAR).to_string(),
            "0x00018029(MSG_CMD_GEAR_INFO)"
        );
        assert_eq!(
            ServiceType(HU_VIDEO_ENCODER_JPEG).to_string(),
            "0x00018056(MSG_CMD_VIDEO_ENCODER_JPEG)"
        );
        assert_eq!(
            ServiceType(SCREEN_OFF).to_string(),
            "0x00010019(MSG_CMD_SCREEN_OFF)"
        );
        assert_eq!(
            ServiceType(BACKGROUND).to_string(),
            "0x0001001c(MSG_CMD_BACKGROUND)"
        );
        assert_eq!(
            ServiceType(MEDIA_SEEK_TO).to_string(),
            "0x00030005(MSG_MEDIA_SEEK_TO)"
        );
    }

    #[test]
    fn a_number_with_no_name_is_said_to_be_unknown_rather_than_named() {
        assert_eq!(ServiceType(0x0001_9999).to_string(), "0x00019999(UNKNOWN)");
        // The direction bit is not a name: the same keyword in the other
        // direction is another message, and one this side does not have.
        assert_eq!(ServiceType(0x0001_0007).to_string(), "0x00010007(UNKNOWN)");
    }

    #[test]
    fn a_module_and_its_state_are_read_together() {
        assert_eq!(module(3), "music");
        assert_eq!(module(0xff), "UNKNOWN");
        assert_eq!(module_state(3, 1), "running");
        assert_eq!(module_state(2, 1), "running");
        assert_eq!(module_state(1, 1), "incoming");
        assert_eq!(module_state(6, 1), "mobile_mic");
        assert_eq!(module_state(4, 9), "UNKNOWN");
    }

    #[test]
    fn the_enumerated_fields_are_named_or_unknown() {
        assert_eq!(keycode(0x1E), "KEYCODE_MAIN");
        assert_eq!(keycode(0x99), "UNKNOWN");
        assert_eq!(coordinate_system(2), "GCJ02");
        assert_eq!(coordinate_system(0), "UNKNOWN");
        assert_eq!(carlife_data(0), "turn_by_turn");
        assert_eq!(carlife_data(7), "UNKNOWN");
        assert_eq!(car_data(1), "velocity");
        assert_eq!(car_data(9), "UNKNOWN");
    }
}
