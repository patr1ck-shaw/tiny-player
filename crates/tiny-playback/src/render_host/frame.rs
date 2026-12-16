use super::{
    DmaBufVideoFrame, FrameColor, PooledBytes, RawVideoChromaSite, RawVideoFormat, RawVideoPlanes,
    RawVideoRange, VulkanDecodeDevice, VulkanVideoFrame,
};
use crate::{dovi::DoviFrameMetadata, ffmpeg_dovi::FfmpegDoviMetadata};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RenderSize {
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct PlaybackSessionId(pub u64);

impl PlaybackSessionId {
    pub fn next(self) -> Self {
        Self(self.0.wrapping_add(1).max(1))
    }
}

#[derive(Clone, Debug)]
pub struct DecodedFrame {
    pub size: RenderSize,
    pub pts: Option<FramePts>,
    pub key_frame: bool,
    pub pixels: FramePixels,
}

impl DecodedFrame {
    /// Rough retained-memory estimate used by queue admission. Owned buffers
    /// report their actual allocation; GPU-backed frames report the nominal
    /// plane size because their surfaces live in VRAM (or shared system RAM).
    pub fn byte_len(&self) -> usize {
        match &self.pixels {
            FramePixels::Bgra8(bytes) => bytes.len(),
            FramePixels::RawVideo(frame) => frame.plane_byte_len(),
            FramePixels::VulkanVideo(frame) => frame.format.frame_byte_len(self.size),
            FramePixels::DmaBufVideo(frame) => frame.format.frame_byte_len(self.size),
        }
    }
}

impl RawVideoFrame {
    fn plane_byte_len(&self) -> usize {
        match &self.planes {
            RawVideoPlanes::Owned(planes) => planes.iter().fold(0usize, |total, plane| {
                total.saturating_add(plane.data.capacity())
            }),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct FramePts {
    pub nsecs: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FramePixels {
    Bgra8(PooledBytes),
    RawVideo(RawVideoFrame),
    VulkanVideo(VulkanVideoFrame),
    DmaBufVideo(DmaBufVideoFrame),
}

impl FramePixels {
    pub fn uses_vulkan(&self) -> bool {
        matches!(self, Self::VulkanVideo(_) | Self::DmaBufVideo(_))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawVideoFrame {
    pub format: RawVideoFormat,
    pub color: FrameColor,
    pub range: RawVideoRange,
    pub chroma_site: RawVideoChromaSite,
    pub metadata: Option<FrameDynamicMetadata>,
    pub planes: RawVideoPlanes,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FrameDynamicMetadata {
    pub dolby_vision: Option<DoviFrameMetadata>,
    pub(crate) ffmpeg_dovi: Option<FfmpegDoviMetadata>,
}

#[allow(dead_code)]
fn _assert_vulkan_device_is_reexported(_: &VulkanDecodeDevice) {}
