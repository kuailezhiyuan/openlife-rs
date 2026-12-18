//! Shared service numbers. CarLifeVehicleLib EPackageHeadType and Android
//! CommonParams.java (674809/carlife @ f9522db31a5244b89a2f3f555b2e0ad882b48674).

// What the car sends, by name — the numbers are CarLifeVehicleLib's
// `EPackageHeadType`.
pub const HU_PROTOCOL_VERSION: u32 = 0x0001_8001;
pub const HU_INFO: u32 = 0x0001_8003;
pub const HU_BT_PAIR_INFO: u32 = 0x0001_8005;
pub const HU_VIDEO_ENCODER_INIT: u32 = 0x0001_8007;
pub const HU_VIDEO_ENCODER_START: u32 = 0x0001_8009;
pub const HU_VIDEO_ENCODER_PAUSE: u32 = 0x0001_800A;
pub const HU_VIDEO_ENCODER_RESET: u32 = 0x0001_800B;
pub const HU_VIDEO_ENCODER_FRAME_RATE_CHANGE: u32 = 0x0001_800C;
pub const HU_PAUSE_MEDIA: u32 = 0x0001_800E;
pub const HU_CAR_VELOCITY: u32 = 0x0001_800F;
pub const HU_CAR_GPS: u32 = 0x0001_8010;
pub const HU_LAUNCH_MODE_NORMAL: u32 = 0x0001_801D;
pub const HU_LAUNCH_MODE_PHONE: u32 = 0x0001_801E;
pub const HU_LAUNCH_MODE_MAP: u32 = 0x0001_801F;
pub const HU_LAUNCH_MODE_MUSIC: u32 = 0x0001_8020;
pub const HU_GO_TO_FOREGROUND: u32 = 0x0001_8025;
pub const HU_STATISTIC_INFO: u32 = 0x0001_8027;
pub const HU_MODULE_CONTROL: u32 = 0x0001_8028;
pub const HU_CAR_DATA_SUBSCRIBE_DONE: u32 = 0x0001_8032;
pub const HU_DATA_SUBSCRIBE: u32 = 0x0001_8043;
pub const HU_DATA_SUBSCRIBE_START: u32 = 0x0001_8045;
pub const HU_DATA_SUBSCRIBE_STOP: u32 = 0x0001_8046;
pub const HU_AUTHEN_REQUEST: u32 = 0x0001_8048;
pub const HU_AUTHEN_RESULT: u32 = 0x0001_804A;
pub const HU_MD_AUTH_RESULT_ACK: u32 = 0x0001_804C;
pub const HU_FEATURE_CONFIG_RESPONSE: u32 = 0x0001_8052;
pub const HU_ERROR_CODE: u32 = 0x0001_8055;
pub const HU_VIDEO_ENCODER_JPEG: u32 = 0x0001_8056;
pub const HU_CONNECT_STATISTIC: u32 = 0x0001_8060;
pub const HU_RSA_PUBLIC_KEY: u32 = 0x0001_806B;
pub const HU_AES_ACK: u32 = 0x0001_806D;
pub const HU_MIC_RECORD_PREPARE_DONE: u32 = 0x0001_8072;
pub const HU_MIC_SOUND_EFFECT_DONE: u32 = 0x0001_8074;
pub const HU_STATE_CHANGE_DONE: u32 = 0x0001_8076;
pub const HU_THEME_CHANGE: u32 = 0x0001_8078;
pub const HU_VEHICLE_FOREGROUND: u32 = 0x0001_8097;

// What we send.
pub const GO_TO_DESKTOP: u32 = 0x0001_0021;
pub const MATCH_STATUS: u32 = 0x0001_0002;
pub const MD_INFO: u32 = 0x0001_0004;
pub const MD_BT_OOB_INFO: u32 = 0x0001_0006;
pub const VIDEO_ENCODER_INIT_DONE: u32 = 0x0001_0008;
pub const VIDEO_ENCODER_FRAME_RATE_CHANGE_DONE: u32 = 0x0001_000D;
pub const TELE_STATE_CHANGE_INCOMING: u32 = 0x0001_0014;
pub const TELE_STATE_CHANGE_OUTGOING: u32 = 0x0001_0015;
pub const TELE_STATE_CHANGE_IDLE: u32 = 0x0001_0016;
pub const TELE_STATE_CHANGE_INCALLING: u32 = 0x0001_0017;
pub const SCREEN_ON: u32 = 0x0001_0018;
pub const SCREEN_OFF: u32 = 0x0001_0019;
pub const SCREEN_USERPRESENT: u32 = 0x0001_001A;
pub const FOREGROUND: u32 = 0x0001_001B;
pub const BACKGROUND: u32 = 0x0001_001C;
pub const MIC_RECORD_WAKEUP_START: u32 = 0x0001_0022;
pub const MODULE_STATUS: u32 = 0x0001_0026;
pub const CAR_DATA_SUBSCRIBE: u32 = 0x0001_0031;
pub const CAR_DATA_SUBSCRIBE_START: u32 = 0x0001_0033;
pub const CAR_DATA_SUBSCRIBE_STOP: u32 = 0x0001_0034;
pub const MEDIA_INFO: u32 = 0x0001_0035;
pub const MEDIA_PROGRESS_BAR: u32 = 0x0001_0036;
pub const CONNECT_EXCEPTION: u32 = 0x0001_0037;
pub const REQUEST_GO_TO_FOREGROUND: u32 = 0x0001_0038;
pub const UI_ACTION_SOUND: u32 = 0x0001_0039;
pub const NAVI_INFO: u32 = 0x0001_003B;
pub const DATA_SUBSCRIBE_DONE: u32 = 0x0001_0044;
pub const NAVI_ASSISTANT_INFO: u32 = 0x0001_0047;
pub const MD_AUTHEN_RESPONSE: u32 = 0x0001_0049;
pub const MD_AUTHEN_RESULT: u32 = 0x0001_004B;
pub const GO_TO_FOREGROUND_RESPONSE: u32 = 0x0001_004C;
pub const FEATURE_CONFIG_REQUEST: u32 = 0x0001_0051;
pub const VIDEO_ENCODER_JPEG_ACK: u32 = 0x0001_0057;
pub const MD_EXIT: u32 = 0x0001_0059;
pub const TOUCH_PAD_DOWN: u32 = 0x0001_005A;
pub const TOUCH_PAD_MOVE: u32 = 0x0001_005B;
pub const TOUCH_PAD_UP: u32 = 0x0001_005C;
pub const TOUCH_PAD_PINCH: u32 = 0x0001_005D;
pub const FOCUS_CHANGE: u32 = 0x0001_005E;
pub const TIME_SYNC: u32 = 0x0001_0060;
pub const HU_VOICE_CONTROL: u32 = 0x0001_0066;
pub const DEVICE_VERSION_INFO: u32 = 0x0001_0068;
pub const MD_RSA_KEY_REQUEST: u32 = 0x0001_006A;
pub const MD_AES_SEED: u32 = 0x0001_006C;
pub const MD_ENCRYPT_READY: u32 = 0x0001_006E;
pub const MD_VEHICLE_CONTROL: u32 = 0x0001_006F;
pub const FOCUS_AREA_STATUS: u32 = 0x0001_0070;
pub const MIC_RECORD_PREPARE_START: u32 = 0x0001_0071;
pub const MIC_SOUND_EFFECT_START: u32 = 0x0001_0073;
pub const MD_STATE_CHANGE_INFO: u32 = 0x0001_0075;
pub const VIDEO_DATA: u32 = 0x0002_0001;
pub const VIDEO_HEARTBEAT: u32 = 0x0002_0002;
pub const MEDIA_INIT: u32 = 0x0003_0001;
pub const MEDIA_STOP: u32 = 0x0003_0002;
pub const MEDIA_PAUSE: u32 = 0x0003_0003;
pub const MEDIA_RESUME_PLAY: u32 = 0x0003_0004;
pub const MEDIA_SEEK_TO: u32 = 0x0003_0005;
pub const MEDIA_DATA: u32 = 0x0003_0006;
pub const MEDIA_DATA_ENCODE: u32 = 0x0003_0007;

// The navigation prompt has a channel of its own, with the same three messages
// in the same order. See the guide's §10.4 and CarLifeVehicleLib's
// `CommonParams.java`.
pub const NAVI_TTS_INIT: u32 = 0x0004_0001;
pub const NAVI_TTS_END: u32 = 0x0004_0002;
pub const NAVI_TTS_DATA: u32 = 0x0004_0003;
pub const NAVI_TTS_INTERRUPT: u32 = 0x0004_0005;
pub const NAVI_TTS_FEED_END: u32 = 0x0004_0006;
pub const NAVI_TTS_DONE: u32 = 0x0004_8007;

// The voice channel is the one the car keeps for speech, and the only audio
// channel that runs both ways: what the assistant says comes down it, and the
// microphone goes back up it. See the guide's §10.5 and CarLifeVehicleLib's
// `EPackageHeadType` — the naming there is not consistent, so the numbers below
// are the authority rather than the names.
pub const VR_INIT: u32 = 0x0005_0002;
pub const VR_DATA: u32 = 0x0005_0003;
pub const VR_STOP: u32 = 0x0005_0004;
/// The voice module's state again, carried on the voice channel instead of the
/// command one. The phone's own app sends this one as well as `MODULE_STATUS`.
pub const VR_MODULE_STATUS: u32 = 0x0005_0005;
pub const VR_AUDIO_INTERRUPT: u32 = 0x0005_0006;
pub const VR_AUDIO_FEED_END: u32 = 0x0005_0008;
pub const VR_MIC_DATA: u32 = 0x0005_8001;
pub const VR_AUDIO_DONE: u32 = 0x0005_8009;
/// The car starts recording when it is told to and not before: it has no other
/// way to know that the phone wants its microphone.
pub const MIC_RECORD_END: u32 = 0x0001_0023;
pub const MIC_RECOG_START: u32 = 0x0001_0024;

pub const TOUCH_ACTION: u32 = 0x0006_8001;
pub const TOUCH_HARD_KEY: u32 = 0x0006_8008;
pub const TOUCH_UI_ACTION_SOUND: u32 = 0x0006_0009;

pub const HU_CAR_GYROSCOPE: u32 = 0x0001_8011;
pub const HU_CAR_ACCELERATION: u32 = 0x0001_8012;
pub const HU_CAR_OIL: u32 = 0x0001_8013;
/// Vehicle Lib sends gear without the direction bit. PC Tool sets it.
pub const HU_GEAR_INFO: u32 = 0x0001_0029;
pub const HU_CAR_DATA_GEAR: u32 = 0x0001_8029;

pub const ASSISTANT_GUIDE: u32 = 0x0001_0047;
pub const NEXT_TURN: u32 = 0x0001_0030;
pub const TOUCH_ACTION_DOWN: u32 = 0x0006_8002;
pub const TOUCH_ACTION_UP: u32 = 0x0006_8003;
pub const TOUCH_ACTION_MOVE: u32 = 0x0006_8004;
pub const TOUCH_SINGLE_CLICK: u32 = 0x0006_8005;
pub const TOUCH_DOUBLE_CLICK: u32 = 0x0006_8006;
pub const TOUCH_LONG_PRESS: u32 = 0x0006_8007;
pub const TOUCH_ACTION_BEGIN: u32 = 0x0006_800A;

pub const TOUCH_POINTER_DOWN: u32 = 0x0006_800B;
pub const TOUCH_POINTER_UP: u32 = 0x0006_800C;
pub const TOUCH_OTHER_POINTER_UP: u32 = 0x0006_800D;
pub const TOUCH_MULTI: u32 = 0x0006_800E;

pub fn is_vehicle_data(service: u32) -> bool {
    matches!(
        service,
        HU_CAR_VELOCITY
            | HU_CAR_GPS
            | HU_CAR_GYROSCOPE
            | HU_CAR_ACCELERATION
            | HU_CAR_OIL
            | HU_GEAR_INFO
            | HU_CAR_DATA_GEAR
    )
}
