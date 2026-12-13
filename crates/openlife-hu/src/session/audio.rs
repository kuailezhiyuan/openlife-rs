use openlife_proto::service::*;

pub(super) fn is_audio(service: u32) -> bool {
    matches!(
        service,
        MEDIA_INIT
            | MEDIA_DATA
            | MEDIA_STOP
            | MEDIA_PAUSE
            | MEDIA_RESUME_PLAY
            | NAVI_TTS_INIT
            | NAVI_TTS_DATA
            | NAVI_TTS_END
            | VR_INIT
            | VR_DATA
            | VR_STOP
    )
}
