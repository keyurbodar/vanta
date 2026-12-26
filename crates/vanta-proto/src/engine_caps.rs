use crate::errors::VantaError;
use crate::types::EngineKind;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct EngineCaps {
    pub has_cdp: bool,
    pub has_bidi: bool,
    pub has_webdriver: bool,
    pub has_axtree: bool,
    pub has_screencast: bool,
    pub has_webrtc_headful: bool,
    pub has_extensions: bool,
    pub has_media: bool,
    pub has_webmcp: bool,
    pub has_network_intercept: bool,
    pub has_pdf: bool,
    pub has_init_scripts: bool,
}

pub const fn engine_caps(kind: EngineKind) -> EngineCaps {
    match kind {
        EngineKind::Chrome => EngineCaps {
            has_cdp: true,
            has_bidi: true,
            has_webdriver: true,
            has_axtree: true,
            has_screencast: true,
            has_webrtc_headful: true,
            has_extensions: true,
            has_media: true,
            has_webmcp: true,
            has_network_intercept: true,
            has_pdf: true,
            has_init_scripts: true,
        },
        EngineKind::BloodBrowser => EngineCaps {
            has_cdp: true,
            has_bidi: true,
            has_webdriver: true,
            has_axtree: true,
            has_screencast: true,
            has_webrtc_headful: false,
            has_extensions: false,
            has_media: false,
            has_webmcp: false,
            has_network_intercept: true,
            has_pdf: true,
            has_init_scripts: true,
        },
        EngineKind::Firefox => EngineCaps {
            has_cdp: false,
            has_bidi: true,
            has_webdriver: true,
            has_axtree: true,
            has_screencast: false,
            has_webrtc_headful: true,
            has_extensions: true,
            has_media: true,
            has_webmcp: false,
            has_network_intercept: true,
            has_pdf: true,
            has_init_scripts: true,
        },
        EngineKind::Lightpanda => EngineCaps {
            has_cdp: true,
            has_bidi: false,
            has_webdriver: false,
            has_axtree: true,
            has_screencast: false,
            has_webrtc_headful: false,
            has_extensions: false,
            has_media: false,
            has_webmcp: false,
            has_network_intercept: true,
            has_pdf: false,
            has_init_scripts: true,
        },
        EngineKind::Obscura => EngineCaps {
            has_cdp: true,
            has_bidi: false,
            has_webdriver: false,
            has_axtree: true,
            has_screencast: false,
            has_webrtc_headful: false,
            has_extensions: false,
            has_media: false,
            has_webmcp: false,
            has_network_intercept: false,
            has_pdf: false,
            has_init_scripts: false,
        },
    }
}

pub fn require_cap(kind: EngineKind, capability: &str, supported: bool) -> Result<(), VantaError> {
    if supported {
        Ok(())
    } else {
        Err(VantaError::unsupported(kind, capability))
    }
}
