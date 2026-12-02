//! 文件颜色标签：Explorer/Finder 式的视觉分类，只存本地偏好。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorTag {
    Red,
    Orange,
    Yellow,
    Green,
    Blue,
    Purple,
    Gray,
}

impl ColorTag {
    pub const ALL: [Self; 7] = [
        Self::Red,
        Self::Orange,
        Self::Yellow,
        Self::Green,
        Self::Blue,
        Self::Purple,
        Self::Gray,
    ];

    pub fn index(self) -> u8 {
        Self::ALL.iter().position(|c| *c == self).unwrap_or(0) as u8
    }

    pub fn from_index(index: u8) -> Option<Self> {
        Self::ALL.get(index as usize).copied()
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Red => "红色",
            Self::Orange => "橙色",
            Self::Yellow => "黄色",
            Self::Green => "绿色",
            Self::Blue => "蓝色",
            Self::Purple => "紫色",
            Self::Gray => "灰色",
        }
    }

    /// 0xRRGGBB（界面里再加不透明 alpha）。
    pub fn rgb(self) -> u32 {
        match self {
            Self::Red => 0xd9534f,
            Self::Orange => 0xe08a3c,
            Self::Yellow => 0xd6b13a,
            Self::Green => 0x4f9d5d,
            Self::Blue => 0x4a7fd0,
            Self::Purple => 0x8b6bb5,
            Self::Gray => 0x8a8a8a,
        }
    }
}

/// 颜色标签持久化键：路径大小写/斜杠归一，换目录/重启仍命中。
pub fn tag_key(path: &str) -> String {
    crate::file_transfer::path_key(std::path::Path::new(path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::prelude::v1::test;

    #[test]
    fn indexes_round_trip_and_labels_are_unique() {
        for (i, tag) in ColorTag::ALL.iter().enumerate() {
            assert_eq!(tag.index() as usize, i);
            assert_eq!(ColorTag::from_index(tag.index()), Some(*tag));
            assert!(!tag.label().is_empty());
        }
        assert_eq!(ColorTag::from_index(200), None);
        let mut labels: Vec<_> = ColorTag::ALL.iter().map(|t| t.label()).collect();
        labels.sort();
        labels.dedup();
        assert_eq!(labels.len(), ColorTag::ALL.len());
    }

    #[test]
    fn tag_keys_ignore_case_and_slash_direction() {
        assert_eq!(tag_key(r"C:\A\B.TXT"), tag_key(r"c:/a/b.txt"));
    }
}
