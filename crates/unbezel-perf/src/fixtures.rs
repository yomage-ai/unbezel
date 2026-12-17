//! Standard 27" 4K Windows + 14.2" macOS + Android Pocket engine fixture for performance gates.

use unbezel_core::{Alignment, DeskEngine, EngineConfig, EngineInput, PlacedDevice, SpaceLayout};
use unbezel_proto::{
    DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, DisplaySpec, Edge, Platform,
};

pub fn build_standard_engine() -> DeskEngine {
    let win = DeviceInfo::new(
        DeviceId::new("win"),
        "Win Workstation 27 4K",
        Platform::Windows,
        DeviceRole::Control,
        DisplaySpec::from_diagonal_inches(3840, 2160, 27.0, 1.5),
        DeviceCapabilities::desktop_full(),
    );
    let mac = DeviceInfo::new(
        DeviceId::new("mac"),
        "MacBook Pro 14",
        Platform::MacOs,
        DeviceRole::Control,
        DisplaySpec::from_diagonal_inches(3024, 1964, 14.2, 2.0),
        DeviceCapabilities::desktop_full(),
    );
    let phone = DeviceInfo::new(
        DeviceId::new("phone"),
        "Android Pocket",
        Platform::Android,
        DeviceRole::Pocket,
        DisplaySpec::from_diagonal_inches(1080, 2400, 6.4, 3.0),
        DeviceCapabilities::mobile_pocket(),
    );

    let mut layout = SpaceLayout::new();
    layout
        .add_device(PlacedDevice::new(win, 0.0, 0.0))
        .expect("add win");
    layout
        .place_relative(mac, &DeviceId::new("win"), Edge::Right, Alignment::End)
        .expect("place mac");
    layout
        .place_relative(
            phone,
            &DeviceId::new("win"),
            Edge::Bottom,
            Alignment::Center,
        )
        .expect("place phone");

    let mut engine = DeskEngine::new(DeviceId::new("win"), layout, EngineConfig::default())
        .expect("create engine");
    engine.handle(EngineInput::PeerConnected {
        device: DeviceId::new("mac"),
        now_ms: 0,
    });
    engine.handle(EngineInput::PeerConnected {
        device: DeviceId::new("phone"),
        now_ms: 0,
    });
    engine.handle(EngineInput::SetForegroundApp {
        device: DeviceId::new("mac"),
        app_name: Some("Ghostty".to_owned()),
    });
    engine
}
