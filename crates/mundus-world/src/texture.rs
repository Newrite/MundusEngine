use std::ops::Range;

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TextureAsset {
    pub id: String,
    pub format: TextureFormat,
    pub key: String,
    pub width: u32,
    pub height: u32,
}

/// Semantic encoding used by both the cooker and the GPU upload.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TextureFormat {
    BaseColorSrgb,
    NormalXy,
    MetallicRoughness,
}

impl TextureFormat {
    pub fn bytes_per_texel(self) -> u32 {
        match self {
            Self::NormalXy => 2,
            Self::BaseColorSrgb | Self::MetallicRoughness => 4,
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Self::NormalXy => ".rg8",
            Self::BaseColorSrgb | Self::MetallicRoughness => ".rgba8",
        }
    }
}

impl TextureAsset {
    pub fn layout(&self) -> Option<TextureLayout> {
        TextureLayout::with_format(self.width, self.height, self.format)
    }
}

/// A tight chain from the original image down to one texel.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TextureLayout {
    format: TextureFormat,
    width: u32,
    height: u32,
    mip_count: u32,
    byte_len: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MipTail {
    pub format: TextureFormat,
    pub width: u32,
    pub height: u32,
    pub mip_count: u32,
    pub range: Range<u64>,
}

impl TextureLayout {
    pub fn new(width: u32, height: u32) -> Option<Self> {
        Self::with_format(width, height, TextureFormat::BaseColorSrgb)
    }

    pub fn with_format(width: u32, height: u32, format: TextureFormat) -> Option<Self> {
        if width == 0 || height == 0 {
            return None;
        }
        let mip_count = u32::BITS - width.max(height).leading_zeros();
        let mut layout = Self {
            format,
            width,
            height,
            mip_count,
            byte_len: 0,
        };
        layout.byte_len = layout.prefix_len(mip_count)?;
        Some(layout)
    }

    pub fn mip_count(self) -> u32 {
        self.mip_count
    }

    pub fn byte_len(self) -> u64 {
        self.byte_len
    }

    pub fn tail(self, first_mip: u32) -> Option<MipTail> {
        if first_mip >= self.mip_count {
            return None;
        }
        let (width, height) = self.dimensions(first_mip);
        Some(MipTail {
            format: self.format,
            width,
            height,
            mip_count: self.mip_count - first_mip,
            range: self.prefix_len(first_mip)?..self.byte_len,
        })
    }

    fn dimensions(self, mip: u32) -> (u32, u32) {
        ((self.width >> mip).max(1), (self.height >> mip).max(1))
    }

    fn prefix_len(self, mip_count: u32) -> Option<u64> {
        (0..mip_count).try_fold(0u64, |total, mip| {
            let (width, height) = self.dimensions(mip);
            let bytes = (u64::from(width) * u64::from(height))
                .checked_mul(u64::from(self.format.bytes_per_texel()))?;
            total.checked_add(bytes)
        })
    }
}
