use mirajazz::{
    device::DeviceQuery,
    types::{HidDeviceInfo, ImageFormat, ImageMirroring, ImageMode, ImageRotation},
};

pub const DEVICE_NAMESPACE: &str = "m2";

pub const ROW_COUNT: usize = 3;
pub const COL_COUNT: usize = 5;
pub const KEY_COUNT: usize = ROW_COUNT * COL_COUNT;
pub const ENCODER_COUNT: usize = 0;

pub const MIRABOX_293_VID: u16 = 0x5500;
pub const MIRABOX_293_PID: u16 = 0x1001;

pub const STREAM_DOCK_293_QUERY: DeviceQuery =
    DeviceQuery::new(0xFFA0, 1, MIRABOX_293_VID, MIRABOX_293_PID);

pub const QUERIES: [DeviceQuery; 1] = [STREAM_DOCK_293_QUERY];

#[derive(Debug, Clone)]
pub enum Kind {
    StreamDock293V2,
}

impl Kind {
    pub fn from_vid_pid(vid: u16, pid: u16) -> Option<Self> {
        match (vid, pid) {
            (MIRABOX_293_VID, MIRABOX_293_PID) => Some(Self::StreamDock293V2),
            _ => None,
        }
    }

    pub fn human_name(&self) -> String {
        match self {
            Self::StreamDock293V2 => "Mirabox StreamDock 293V2".to_string(),
        }
    }

    pub fn image_format(&self) -> ImageFormat {
        // Mirabox 293 / 293V2 physical panel is mounted 180° rotated relative to upright UI images
        let rotation = match std::env::var("STREAMDOCK293_ROTATE").as_deref() {
            Ok("0") => ImageRotation::Rot0,
            Ok("90") => ImageRotation::Rot90,
            Ok("270") => ImageRotation::Rot270,
            _ => ImageRotation::Rot180,
        };
        ImageFormat {
            mode: ImageMode::JPEG,
            size: (100, 100),
            rotation,
            mirror: ImageMirroring::None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct CandidateDevice {
    pub id: String,
    pub dev: HidDeviceInfo,
    pub kind: Kind,
}
