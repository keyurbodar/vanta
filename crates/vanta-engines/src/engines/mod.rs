pub(crate) mod blood_browser;
pub(crate) mod chrome;
pub(crate) mod firefox;
pub(crate) mod lightpanda;
pub(crate) mod obscura;

use vanta_proto::EngineKind;

pub(crate) const fn binary_names(engine: EngineKind) -> &'static [&'static str] {
    match engine {
        EngineKind::Chrome => &[
            "google-chrome-stable",
            "google-chrome",
            "chromium",
            "chromium-browser",
            "chrome",
        ],
        EngineKind::BloodBrowser => &["blood-browser"],
        EngineKind::Firefox => &["firefox", "firefox-esr"],
        EngineKind::Lightpanda => &["lightpanda"],
        EngineKind::Obscura => &["obscura"],
    }
}

pub(crate) const fn needs_profile(engine: EngineKind) -> bool {
    matches!(
        engine,
        EngineKind::Chrome | EngineKind::BloodBrowser | EngineKind::Firefox
    )
}

pub(crate) const fn reports_port(engine: EngineKind) -> bool {
    matches!(engine, EngineKind::Chrome | EngineKind::BloodBrowser)
}
