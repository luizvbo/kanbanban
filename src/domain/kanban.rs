use anyhow::{Context, Result};
use ratatui::style::Color;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use tempfile::NamedTempFile;

pub(crate) fn fingerprint_bytes(bytes: &[u8]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut hasher);
    hasher.finish()
}

/// Represents a label attached to a card.
/// Tags can have an optional color. if None, the app looks up
/// the color in the global `known_tags` list.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Tag {
    pub name: String,
    pub color: Option<String>,
}

impl Tag {
    // Helper to parse string to Color
    pub fn parse_color_string(s: &str) -> Color {
        if s.eq_ignore_ascii_case("orange") {
            return Color::Rgb(255, 165, 0);
        }
        Color::from_str(s).unwrap_or(Color::White)
    }
}

/// The fundamental unit of the Kanban board.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Card {
    pub title: String,
    #[serde(default)]
    pub description: String,
    pub category: Option<String>,
    #[serde(default)]
    pub tags: Vec<Tag>,
    pub due_date: Option<String>,
}

impl Card {
    /// Returns true when the card matches the lowercase filter `query_lower`.
    /// Checks the title, category, and tag names. This is the single source of
    /// truth shared by the app logic and the UI so filtering can never desync
    /// between what is rendered and what actions operate on.
    pub fn matches_query(&self, query_lower: &str) -> bool {
        self.title.to_lowercase().contains(query_lower)
            || self
                .category
                .as_ref()
                .is_some_and(|cat| cat.to_lowercase().contains(query_lower))
            || self
                .tags
                .iter()
                .any(|t| t.name.to_lowercase().contains(query_lower))
    }
}

/// A vertical list containing cards.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Column {
    pub title: String,
    pub cards: Vec<Card>,
    /// UI-only state: tracks vertical scrolling within this column
    /// ignored during YAML serialization.
    #[serde(skip)]
    pub scroll_offset: usize,
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Project {
    pub name: String,
    pub columns: Vec<Column>,
}

/// Root structure for YAML persistence.
#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct KanbanData {
    #[serde(default)]
    pub projects: Vec<Project>,
    /// Global registry of tags and their colors to ensure
    /// consistency across the whole board.
    #[serde(default)]
    pub known_tags: Vec<Tag>,
    #[serde(default)]
    pub known_categories: Vec<Tag>,
}

impl Default for KanbanData {
    fn default() -> Self {
        Self {
            known_tags: vec![
                Tag {
                    name: "Bug".into(),
                    color: Some("Red".into()),
                },
                Tag {
                    name: "Feature".into(),
                    color: Some("Green".into()),
                },
            ],
            known_categories: vec![Tag {
                name: "General".into(),
                color: Some("Blue".into()),
            }],
            projects: vec![Project {
                name: "Default Board".to_string(),
                columns: vec![
                    Column {
                        title: "To Do".into(),
                        cards: vec![Card {
                            title: "Welcome".into(),
                            description:
                                "Press `v` to view details.\nPress `o` to open in external editor."
                                    .into(),
                            category: Some("General".into()),
                            tags: vec![Tag {
                                name: "Bug".into(),
                                color: None,
                            }],
                            due_date: None,
                        }],
                        scroll_offset: 0,
                    },
                    Column {
                        title: "In Progress".into(),
                        cards: vec![],
                        scroll_offset: 0,
                    },
                    Column {
                        title: "Done".into(),
                        cards: vec![],
                        scroll_offset: 0,
                    },
                ],
            }],
        }
    }
}

impl KanbanData {
    pub fn load(path: &PathBuf) -> Result<Self> {
        Self::load_with_fingerprint(path).map(|(data, _fingerprint)| data)
    }

    pub(crate) fn load_with_fingerprint(path: &PathBuf) -> Result<(Self, Option<u64>)> {
        if !path.exists() {
            return Ok((Self::default(), None));
        }
        let bytes = fs::read(path).context("Failed to read data file")?;
        let fingerprint = Some(fingerprint_bytes(&bytes));
        let content = std::str::from_utf8(&bytes).context("Data file is not valid UTF-8")?;
        if content.trim().is_empty() {
            return Ok((Self::default(), fingerprint));
        }
        let mut data = serde_yaml::from_str::<KanbanData>(content)
            .with_context(|| format!("Failed to parse data file {:?}", path))?;

        // The UI only supports one project. Reject extra projects instead of
        // hiding them; an empty/missing list still gets the starter board.
        if data.projects.len() > 1 {
            anyhow::bail!("Multiple projects are not supported");
        }
        if data.projects.is_empty() {
            data.projects = Self::default().projects;
        }
        Ok((data, fingerprint))
    }

    pub fn save(&self, path: &PathBuf) -> Result<()> {
        self.save_with_fingerprint(path).map(|_fingerprint| ())
    }

    pub(crate) fn save_with_fingerprint(&self, path: &PathBuf) -> Result<u64> {
        let content = serde_yaml::to_string(self).context("Failed to serialize data")?;
        let fingerprint = fingerprint_bytes(content.as_bytes());
        // Write to a unique temp file in the same directory, then atomically
        // rename it over the target. NamedTempFile never follows a pre-existing
        // symlink and starts owner-only on Unix.
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let existing_permissions = fs::metadata(path).ok().map(|m| m.permissions());
        let mut tmp =
            NamedTempFile::new_in(parent).context("Failed to create temporary data file")?;
        tmp.write_all(content.as_bytes())
            .context("Failed to write data file")?;
        if let Some(permissions) = existing_permissions {
            tmp.as_file()
                .set_permissions(permissions)
                .context("Failed to preserve data file permissions")?;
        }
        tmp.as_file()
            .sync_all()
            .context("Failed to flush data file")?;
        tmp.persist(path).context("Failed to finalize data file")?;
        // The rename itself also needs flushing on Unix, otherwise a crash can
        // still lose the directory entry even though the file was fsynced.
        #[cfg(unix)]
        if let Ok(dir) = fs::File::open(parent) {
            let _ = dir.sync_all();
        }
        Ok(fingerprint)
    }

    /// Resolves a tag's color using a hierarchy:
    /// 1. Use specific color on the card's tag if present.
    /// 2. Use color from global `known_tags` if names match.
    /// 3. Fallback to White.
    pub fn get_tag_color(&self, tag: &Tag) -> Color {
        // 1. Check if card tag has specific color override
        if let Some(c) = &tag.color {
            return Tag::parse_color_string(c);
        }
        // 2. Check global known_tags
        if let Some(global) = self.known_tags.iter().find(|t| t.name == tag.name)
            && let Some(c) = &global.color
        {
            return Tag::parse_color_string(c);
        }
        // 3. Fallback
        Color::White
    }

    pub fn get_category_color(&self, category_name: &str) -> Color {
        if let Some(cat) = self
            .known_categories
            .iter()
            .find(|c| c.name == category_name)
            && let Some(c) = &cat.color
        {
            return Tag::parse_color_string(c);
        }
        Color::White
    }

    /// Returns a color from a predefined distinct palette based on index.
    pub fn get_next_color(index: usize) -> String {
        let palette = [
            "Red",
            "Green",
            "Blue",
            "Yellow",
            "Magenta",
            "Cyan",
            "LightRed",
            "LightGreen",
            "LightBlue",
            "LightYellow",
            "LightMagenta",
            "LightCyan",
            "Orange",
            "Gray",
            "DarkGray",
        ];
        palette[index % palette.len()].to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::Color;

    #[test]
    fn test_color_parsing() {
        assert_eq!(Tag::parse_color_string("Red"), Color::Red);
        assert_eq!(Tag::parse_color_string("red"), Color::Red);
        assert_eq!(Tag::parse_color_string("#ff0000"), Color::Rgb(255, 0, 0));
        assert_eq!(Tag::parse_color_string("unknown_color"), Color::White); // Fallback
    }

    #[test]
    fn test_tag_color_resolution() {
        let mut data = KanbanData::default();

        // 1. Setup Global Tag
        data.known_tags.push(Tag {
            name: "GlobalTag".into(),
            color: Some("Blue".into()),
        });

        // Case A: Tag has specific color (override)
        let local_tag = Tag {
            name: "GlobalTag".into(),
            color: Some("Red".into()),
        };
        assert_eq!(data.get_tag_color(&local_tag), Color::Red);

        // Case B: Tag has no color, should use Global
        let local_tag_inherit = Tag {
            name: "GlobalTag".into(),
            color: None,
        };
        assert_eq!(data.get_tag_color(&local_tag_inherit), Color::Blue);

        // Case C: Tag unknown, fallback to White
        let unknown_tag = Tag {
            name: "Mystery".into(),
            color: None,
        };
        assert_eq!(data.get_tag_color(&unknown_tag), Color::White);
    }

    #[test]
    fn test_save_and_load_fingerprints_match_exact_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kbb.yaml");
        let data = KanbanData::default();

        let save_fingerprint = data.save_with_fingerprint(&path).unwrap();
        let bytes = fs::read(&path).unwrap();
        assert_eq!(save_fingerprint, fingerprint_bytes(&bytes));

        let (loaded, load_fingerprint) = KanbanData::load_with_fingerprint(&path).unwrap();
        assert_eq!(load_fingerprint, Some(fingerprint_bytes(&bytes)));
        assert_eq!(loaded.projects[0].name, data.projects[0].name);
    }

    #[test]
    fn test_default_data_integrity() {
        let data = KanbanData::default();
        assert!(!data.projects.is_empty());
        assert!(!data.projects[0].columns.is_empty());
        assert!(!data.known_tags.is_empty());
    }
}
