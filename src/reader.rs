//! Offline Reader state, TXT / EPUB pagination, AO3 fanfic scrolling and Reader-owned persistence[cite: 5].
//!
//! v0.17.1 adds chapter-aware EPUB page labels, persistent chapter-aware EPUB
//! bookmark labels and OPF-title Library rows while preserving the accepted TXT
//! Reader, FAT 8.3 persistence, per-book resume and staged loading architecture[cite: 5].
// rustmix-wave=epub-watchdog-memory-pressure-repair-ready

use std::{
    fs::{self, File},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    time::{Duration, UNIX_EPOCH},
};

use crate::{
    buttons::ButtonEvent,
    epub::{
        open_epub_on_worker, read_epub_ao3_on_worker, read_epub_title_on_worker, text_ao3_meta,
        EpubAo3Meta, EpubDocument, EpubTocEntry, EPUB_REFLOW_TEXT_LIMIT,
    },
};

/// SD-card library owned by the Reader subsystem[cite: 5].
pub const READER_BOOKS_DIRECTORY: &str = "/sdcard/RUSTMIX/BOOKS";
/// SD-card fanfiction library owned by the Reader subsystem.
pub const READER_FANFIC_DIRECTORY: &str = "/sdcard/RUSTMIX/BOOKS/FANFIC";
/// SD-card state directory owned by the Reader subsystem[cite: 5].
pub const READER_STATE_DIRECTORY: &str = "/sdcard/RUSTMIX/READER";
/// Persistent last-read state file[cite: 5].
pub const READER_STATE_FILE: &str = "STATE.TXT";
/// Persistent per-book last-position map[cite: 5].
pub const READER_POSITIONS_FILE: &str = "POSITS.TXT";
/// Legacy long-name per-book positions file accepted read-only for migration[cite: 5].
pub const LEGACY_READER_POSITIONS_FILE: &str = "POSITIONS.TXT";
/// Persistent recent-book list[cite: 5].
pub const READER_RECENT_FILE: &str = "RECENT.TXT";
/// Persistent bookmark list[cite: 5].
pub const READER_BOOKMARKS_FILE: &str = "MARKS.TXT";
/// Persistent Reader-specific preferences[cite: 5].
pub const READER_PREFS_FILE: &str = "PREFS.TXT";
/// SD-backed TXT anchor-cache directory[cite: 5].
pub const READER_CACHE_DIRECTORY: &str = "CACHE";
/// Number of text lines rendered on one portrait Reader page[cite: 5].
pub const READER_LINES_PER_PAGE: usize = 22;
/// Maximum wrapped characters per line for the current Reader body profile[cite: 5].
pub const READER_CHARS_PER_LINE: usize = 43;
/// Maximum wrapped characters per line for full-screen AO3 Lucida Sans (Inter) prose.
pub const FANFIC_CHARS_PER_LINE: usize = 46;
/// Nearby page cache retained in RAM while one book is open[cite: 5].
pub const READER_NEARBY_PAGE_CACHE: usize = 8;
/// Maximum bytes read while generating a single page[cite: 5].
pub const READER_PAGE_READ_BYTES: usize = 16 * 1024;
/// Maximum library rows retained for the embedded product UI[cite: 5].
pub const READER_LIBRARY_LIMIT: usize = 128;
/// Maximum per-book last-position records retained on removable storage[cite: 5].
pub const READER_POSITION_LIMIT: usize = 64;
/// Maximum recent-book records retained on removable storage[cite: 5].
pub const READER_RECENT_LIMIT: usize = 16;
/// Maximum bookmark records retained on removable storage[cite: 5].
pub const READER_BOOKMARK_LIMIT: usize = 128;
/// Maximum page anchors accepted from one SD-backed cache file[cite: 5].
pub const READER_CACHE_OFFSET_LIMIT: usize = 4096;
/// Persist an anchor-cache checkpoint after this many newly indexed pages[cite: 5].
pub const READER_CACHE_CHECKPOINT_PAGES: usize = 4;
/// Maximum pre-indexed EPUB page anchors retained for chapter-aware labels[cite: 5].
pub const READER_EPUB_PAGE_ANCHOR_LIMIT: usize = 4096;
/// Number of EPUB page anchors generated before briefly blocking the current
/// task. The pause lets the ESP-IDF idle task feed its watchdog while large
/// chapters are indexed for chapter-relative totals[cite: 5].
pub const READER_EPUB_INDEX_YIELD_EVERY_PAGES: usize = 4;
/// Cooperative pause used during bounded EPUB chapter pagination[cite: 5].
pub const READER_EPUB_INDEX_YIELD_MILLIS: u64 = 1;
/// Number of virtual lines scrolled per UP/DOWN button press in Fanfic mode.
pub const FANFIC_SCROLL_STEP: usize = 5;
/// Approximate number of virtual lines visible in the portrait Fanfic viewport.
pub const FANFIC_VIEWPORT_LINES: usize = 22;
/// Maximum virtual scroll lines in one Fanfic chapter. Prose lines are ranges
/// into one shared buffer, so this covers the whole bounded EPUB text.
pub const MAX_FANFIC_SCROLL_LINES: usize = 60_000;

const READER_PERSISTENCE_VERSION: &str = "1";
const READER_CACHE_VERSION: &str = "4";
const READER_PREFS_VERSION: &str = "1";
const CACHE_FNV_OFFSET: u64 = 0xcbf29ce484222325;
const CACHE_FNV_PRIME: u64 = 0x100000001b3;

/// One styled virtual line in the continuous AO3 Fanfic scroll stream.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Ao3ScrollLine {
    TopBanner,
    NavBar,
    ActionButtons,
    MetaBoxTop,
    MetaLabel(String, bool),
    MetaValue(String, bool),
    MetaStats(String),
    MetaBoxBottom,
    Blank,
    WorkTitle(String),
    WorkAuthor(String),
    SectionHeader(String),
    IndentedProse(String),
    ChapterHeading(String),
    /// Byte range in `ReaderSession::fanfic_text`.
    BodyProse {
        start: usize,
        end: usize,
        paragraph_end: bool,
    },
}

/// Reader-supported content types. TXT and bounded reflowable EPUB are active[cite: 5].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BookFormat {
    Text,
    Epub,
}

impl BookFormat {
    #[must_use]
    pub const fn badge(self) -> &'static str {
        match self {
            Self::Text => "TXT",
            Self::Epub => "EPUB",
        }
    }

    #[must_use]
    const fn marker(self) -> &'static str {
        match self {
            Self::Text => "txt",
            Self::Epub => "epub",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "txt" => Some(Self::Text),
            "epub" => Some(Self::Epub),
            _ => None,
        }
    }
}

/// One Reader library row[cite: 5].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReaderBook {
    pub path: String,
    pub title: String,
    pub format: BookFormat,
    pub size_bytes: u64,
    pub modified_seconds: u64,
    pub ao3: Option<EpubAo3Meta>,
}

/// Chapter-relative EPUB page presentation retained with bookmarks so MARKS.TXT
/// remains useful after restart and before the matching book is reopened[cite: 5].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReaderChapterPageLabel {
    pub chapter_number: usize,
    pub page_number: usize,
    pub page_count: usize,
}

impl ReaderChapterPageLabel {
    #[must_use]
    pub fn page_text(&self) -> String {
        format!("{}/{}", self.page_number, self.page_count)
    }
}

/// Stable logical reading position used by STATE.TXT, RECENT.TXT and
/// MARKS.TXT. TXT byte offsets remain valid independently of generated UI page
/// labels. EPUB reuses this byte-offset boundary against its flattened text buffer[cite: 5].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReaderLocation {
    pub path: String,
    pub title: String,
    pub format: BookFormat,
    pub size_bytes: u64,
    pub modified_seconds: u64,
    pub page_index: usize,
    pub byte_offset: u64,
    pub epub_chapter: Option<ReaderChapterPageLabel>,
}

impl ReaderLocation {
    #[must_use]
    pub fn as_book(&self) -> ReaderBook {
        ReaderBook {
            path: self.path.clone(),
            title: self.title.clone(),
            format: self.format,
            size_bytes: self.size_bytes,
            modified_seconds: self.modified_seconds,
            ao3: None,
        }
    }

    /// Match by file, not by size or date, so a work that was updated and copied
    /// again keeps its place. Offsets are clamped when the book opens.
    #[must_use]
    fn matches_book(&self, book: &ReaderBook) -> bool {
        self.path == book.path && self.format == book.format
    }

    #[must_use]
    fn same_position(&self, other: &Self) -> bool {
        self.path == other.path && self.byte_offset == other.byte_offset
    }
}

/// One list row rendered by Recent, Books, Fanfic, Files or Bookmarks[cite: 5].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReaderLibraryEntry {
    pub book: ReaderBook,
    pub location: Option<ReaderLocation>,
}

/// Reader Library tab model[cite: 5].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ReaderLibraryTab {
    #[default]
    Recent,
    Books,
    Fanfic,
    Files,
    Bookmarks,
}

impl ReaderLibraryTab {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Recent => "Recent",
            Self::Books => "Books",
            Self::Fanfic => "Fanfic",
            Self::Files => "Files",
            Self::Bookmarks => "Marks",
        }
    }

    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::Recent => Self::Books,
            Self::Books => Self::Fanfic,
            Self::Fanfic => Self::Files,
            Self::Files => Self::Bookmarks,
            Self::Bookmarks => Self::Recent,
        }
    }
}

/// Text decoding mode detected when a TXT book is opened[cite: 5].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TextEncoding {
    Utf8,
    Utf8Bom,
    Windows1252,
}

impl TextEncoding {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Utf8 => "UTF-8",
            Self::Utf8Bom => "UTF-8 BOM",
            Self::Windows1252 => "WIN-1252",
        }
    }
}

/// E-paper-friendly Reader page theme[cite: 5].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ReadingTheme {
    #[default]
    Classic,
    HighContrast,
}

impl ReadingTheme {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Classic => "Classic",
            Self::HighContrast => "High Contrast",
        }
    }

    #[must_use]
    pub const fn marker(self) -> &'static str {
        match self {
            Self::Classic => "classic",
            Self::HighContrast => "high-contrast",
        }
    }

    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::Classic => Self::HighContrast,
            Self::HighContrast => Self::Classic,
        }
    }

    #[must_use]
    pub const fn previous(self) -> Self {
        self.next()
    }

    fn parse(value: &str) -> Result<Self, String> {
        match value.trim().to_ascii_lowercase().as_str() {
            "classic" => Ok(Self::Classic),
            "high-contrast" | "high_contrast" => Ok(Self::HighContrast),
            other => Err(format!("unsupported theme value {other:?}")),
        }
    }
}

/// Reader-page orientation independent from the portrait system UI[cite: 5].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ReaderOrientation {
    #[default]
    Portrait,
    Landscape,
}

impl ReaderOrientation {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Portrait => "Portrait",
            Self::Landscape => "Landscape",
        }
    }

    #[must_use]
    pub const fn marker(self) -> &'static str {
        match self {
            Self::Portrait => "portrait",
            Self::Landscape => "landscape",
        }
    }

    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::Portrait => Self::Landscape,
            Self::Landscape => Self::Portrait,
        }
    }

    #[must_use]
    pub const fn previous(self) -> Self {
        self.next()
    }

    fn parse(value: &str) -> Result<Self, String> {
        match value.trim().to_ascii_lowercase().as_str() {
            "portrait" => Ok(Self::Portrait),
            "landscape" => Ok(Self::Landscape),
            other => Err(format!("unsupported orientation value {other:?}")),
        }
    }
}

/// Reader-specific book font size. This is intentionally independent from
/// `/sdcard/RUSTMIX/DISPLAY.TXT`[cite: 5].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum BookFontSize {
    Small,
    #[default]
    Medium,
    Large,
    XLarge,
}

impl BookFontSize {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Small => "Small",
            Self::Medium => "Medium",
            Self::Large => "Large",
            Self::XLarge => "XLarge",
        }
    }

    #[must_use]
    pub const fn marker(self) -> &'static str {
        match self {
            Self::Small => "small",
            Self::Medium => "medium",
            Self::Large => "large",
            Self::XLarge => "xlarge",
        }
    }

    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::Small => Self::Medium,
            Self::Medium => Self::Large,
            Self::Large => Self::XLarge,
            Self::XLarge => Self::Small,
        }
    }

    #[must_use]
    pub const fn previous(self) -> Self {
        match self {
            Self::Small => Self::XLarge,
            Self::Medium => Self::Small,
            Self::Large => Self::Medium,
            Self::XLarge => Self::Large,
        }
    }

    fn parse(value: &str) -> Result<Self, String> {
        match value.trim().to_ascii_lowercase().as_str() {
            "small" => Ok(Self::Small),
            "medium" => Ok(Self::Medium),
            "large" => Ok(Self::Large),
            "xlarge" | "extra-large" | "extra_large" => Ok(Self::XLarge),
            other => Err(format!("unsupported book_font_size value {other:?}")),
        }
    }
}

/// Reader-specific body font family[cite: 5].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum BookFont {
    Inter,
    AtkinsonHyperlegible,
    #[default]
    Serif,
    Literata,
}

impl BookFont {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Inter => "Inter",
            Self::AtkinsonHyperlegible => "Atkinson",
            Self::Serif => "Serif",
            Self::Literata => "Literata",
        }
    }

    #[must_use]
    pub const fn marker(self) -> &'static str {
        match self {
            Self::Inter => "inter",
            Self::AtkinsonHyperlegible => "atkinson-hyperlegible",
            Self::Serif => "serif",
            Self::Literata => "literata",
        }
    }

    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::Inter => Self::AtkinsonHyperlegible,
            Self::AtkinsonHyperlegible => Self::Serif,
            Self::Serif => Self::Literata,
            Self::Literata => Self::Inter,
        }
    }

    #[must_use]
    pub const fn previous(self) -> Self {
        match self {
            Self::Inter => Self::Literata,
            Self::AtkinsonHyperlegible => Self::Inter,
            Self::Serif => Self::AtkinsonHyperlegible,
            Self::Literata => Self::Serif,
        }
    }

    fn parse(value: &str) -> Result<Self, String> {
        match value.trim().to_ascii_lowercase().as_str() {
            "inter" => Ok(Self::Inter),
            "atkinson" | "atkinson-hyperlegible" | "atkinson_hyperlegible" => {
                Ok(Self::AtkinsonHyperlegible)
            }
            "serif" | "dejavu-serif" => Ok(Self::Serif),
            "literata" => Ok(Self::Literata),
            other => Err(format!("unsupported book_font value {other:?}")),
        }
    }
}

/// Reader paragraph alignment. Justified is the default e-book presentation[cite: 5].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ParagraphAlignment {
    #[default]
    Justified,
    Left,
    Center,
    Right,
}

impl ParagraphAlignment {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Justified => "Justified",
            Self::Left => "Left",
            Self::Center => "Center",
            Self::Right => "Right",
        }
    }

    #[must_use]
    pub const fn marker(self) -> &'static str {
        match self {
            Self::Justified => "justified",
            Self::Left => "left",
            Self::Center => "center",
            Self::Right => "right",
        }
    }

    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::Justified => Self::Left,
            Self::Left => Self::Center,
            Self::Center => Self::Right,
            Self::Right => Self::Justified,
        }
    }

    #[must_use]
    pub const fn previous(self) -> Self {
        match self {
            Self::Justified => Self::Right,
            Self::Left => Self::Justified,
            Self::Center => Self::Left,
            Self::Right => Self::Center,
        }
    }

    fn parse(value: &str) -> Result<Self, String> {
        match value.trim().to_ascii_lowercase().as_str() {
            "justified" | "justify" => Ok(Self::Justified),
            "left" => Ok(Self::Left),
            "center" | "centred" => Ok(Self::Center),
            "right" => Ok(Self::Right),
            other => Err(format!("unsupported paragraph_alignment value {other:?}")),
        }
    }
}

/// Layout dimensions affecting TXT pagination and cache fingerprints[cite: 5].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ReaderLayout {
    pub chars_per_line: usize,
    pub lines_per_page: usize,
    pub orientation: ReaderOrientation,
    pub font_size: BookFontSize,
    pub book_font: BookFont,
    pub paragraph_alignment: ParagraphAlignment,
}

/// Reader-owned preference file persisted as `/RUSTMIX/READER/PREFS.TXT`[cite: 5].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ReaderPreferences {
    pub theme: ReadingTheme,
    pub orientation: ReaderOrientation,
    pub font_size: BookFontSize,
    pub book_font: BookFont,
    pub paragraph_alignment: ParagraphAlignment,
    pub show_progress: bool,
}

impl Default for ReaderPreferences {
    fn default() -> Self {
        Self {
            theme: ReadingTheme::Classic,
            orientation: ReaderOrientation::Portrait,
            font_size: BookFontSize::Medium,
            book_font: BookFont::Serif,
            paragraph_alignment: ParagraphAlignment::Justified,
            show_progress: true,
        }
    }
}

impl ReaderPreferences {
    #[must_use]
    pub const fn layout(self) -> ReaderLayout {
        let (chars_per_line, lines_per_page) =
            match (self.orientation, self.font_size, self.book_font) {
                (
                    ReaderOrientation::Portrait,
                    BookFontSize::Small,
                    BookFont::Serif | BookFont::Literata,
                ) => (39, 25),
                (
                    ReaderOrientation::Portrait,
                    BookFontSize::Medium,
                    BookFont::Serif | BookFont::Literata,
                ) => (35, 22),
                (
                    ReaderOrientation::Portrait,
                    BookFontSize::Large,
                    BookFont::Serif | BookFont::Literata,
                ) => (30, 19),
                (
                    ReaderOrientation::Portrait,
                    BookFontSize::XLarge,
                    BookFont::Serif | BookFont::Literata,
                ) => (25, 16),
                (ReaderOrientation::Portrait, BookFontSize::Small, _) => (43, 25),
                (ReaderOrientation::Portrait, BookFontSize::Medium, _) => (38, 22),
                (ReaderOrientation::Portrait, BookFontSize::Large, _) => (33, 19),
                (ReaderOrientation::Portrait, BookFontSize::XLarge, _) => (27, 16),
                (
                    ReaderOrientation::Landscape,
                    BookFontSize::Small,
                    BookFont::Serif | BookFont::Literata,
                ) => (68, 13),
                (
                    ReaderOrientation::Landscape,
                    BookFontSize::Medium,
                    BookFont::Serif | BookFont::Literata,
                ) => (58, 11),
                (
                    ReaderOrientation::Landscape,
                    BookFontSize::Large,
                    BookFont::Serif | BookFont::Literata,
                ) => (49, 10),
                (
                    ReaderOrientation::Landscape,
                    BookFontSize::XLarge,
                    BookFont::Serif | BookFont::Literata,
                ) => (41, 8),
                (ReaderOrientation::Landscape, BookFontSize::Small, _) => (72, 13),
                (ReaderOrientation::Landscape, BookFontSize::Medium, _) => (64, 11),
                (ReaderOrientation::Landscape, BookFontSize::Large, _) => (55, 10),
                (ReaderOrientation::Landscape, BookFontSize::XLarge, _) => (45, 8),
            };
        ReaderLayout {
            chars_per_line,
            lines_per_page,
            orientation: self.orientation,
            font_size: self.font_size,
            book_font: self.book_font,
            paragraph_alignment: self.paragraph_alignment,
        }
    }

    #[must_use]
    pub fn serialized(self) -> String {
        let show_progress = if self.show_progress { "true" } else { "false" };
        format!(
            "version={}\ntheme={}\norientation={}\nfont_size={}\nbook_font={}\nparagraph_alignment={}\nshow_progress={}\n",
            READER_PREFS_VERSION,
            self.theme.marker(),
            self.orientation.marker(),
            self.font_size.marker(),
            self.book_font.marker(),
            self.paragraph_alignment.marker(),
            show_progress,
        )
    }

    fn parse(text: &str) -> Result<Self, String> {
        let mut prefs = Self::default();
        let mut version = None;
        for raw in text.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (key, value) = line
                .split_once('=')
                .ok_or_else(|| "Reader preference line must contain '='".to_string())?;
            match key.trim() {
                "version" => version = Some(value.trim().to_string()),
                "theme" => prefs.theme = ReadingTheme::parse(value)?,
                "orientation" => prefs.orientation = ReaderOrientation::parse(value)?,
                "font_size" => prefs.font_size = BookFontSize::parse(value)?,
                "book_font" => prefs.book_font = BookFont::parse(value)?,
                "paragraph_alignment" => {
                    prefs.paragraph_alignment = ParagraphAlignment::parse(value)?
                }
                "show_progress" => {
                    prefs.show_progress = match value.trim() {
                        "true" => true,
                        "false" => false,
                        _ => return Err("show_progress must be true or false".into()),
                    }
                }
                other => return Err(format!("unsupported Reader preference key {other:?}")),
            }
        }
        if version.as_deref() != Some(READER_PREFS_VERSION) {
            return Err("unsupported Reader preference version".into());
        }
        Ok(prefs)
    }
}

/// Coarse stages used by the e-paper loading screen[cite: 5].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReaderLoadingStage {
    OpeningFile,
    InspectingEpubArchive,
    ReadingEpubPackage,
    LoadingEpubSpine,
    DetectingEncoding,
    LoadingSavedPosition,
    UpdatingLayout,
    BuildingFirstPage,
    IndexingNearbyPages,
    Ready,
    UnsupportedEpub,
    Failed,
}

impl ReaderLoadingStage {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::OpeningFile => "Opening file",
            Self::InspectingEpubArchive => "Inspecting EPUB archive",
            Self::ReadingEpubPackage => "Reading EPUB package",
            Self::LoadingEpubSpine => "Loading EPUB spine",
            Self::DetectingEncoding => "Detecting text encoding",
            Self::LoadingSavedPosition => "Loading saved position",
            Self::UpdatingLayout => "Updating layout cache",
            Self::BuildingFirstPage => "Building first page",
            Self::IndexingNearbyPages => "Caching nearby pages",
            Self::Ready => "Ready",
            Self::UnsupportedEpub => "Unsupported EPUB",
            Self::Failed => "Unable to open book",
        }
    }

    #[must_use]
    pub const fn progress(self) -> u8 {
        match self {
            Self::OpeningFile => 10,
            Self::InspectingEpubArchive => 20,
            Self::ReadingEpubPackage => 32,
            Self::LoadingEpubSpine => 44,
            Self::DetectingEncoding => 25,
            Self::LoadingSavedPosition => 40,
            Self::UpdatingLayout => 45,
            Self::BuildingFirstPage => 55,
            Self::IndexingNearbyPages => 80,
            Self::Ready => 100,
            Self::UnsupportedEpub | Self::Failed => 100,
        }
    }
}

/// Pending staged book open retained while the loading screen is visible[cite: 5].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PendingReaderOpen {
    pub book: ReaderBook,
    pub stage: ReaderLoadingStage,
    pub encoding: Option<TextEncoding>,
    pub epub_document: Option<EpubDocument>,
    pub resume: Option<ReaderLocation>,
    pub message: String,
}

/// One wrapped Reader line[cite: 5].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReaderPageLine {
    pub text: String,
    pub paragraph_end: bool,
}

/// One cached portrait page and its byte anchor[cite: 5].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReaderCachedPage {
    pub page_index: usize,
    pub byte_offset: u64,
    pub next_byte_offset: u64,
    pub lines: Vec<ReaderPageLine>,
}

/// SD-backed page-anchor cache[cite: 5].
#[derive(Clone, Debug, Eq, PartialEq)]
struct ReaderAnchorCache {
    fingerprint: u64,
    base_page: usize,
    offsets: Vec<u64>,
    indexed_through: u64,
    complete: bool,
}

/// One EPUB chapter's layout-specific page anchors[cite: 5].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReaderEpubChapterPages {
    pub chapter_number: usize,
    pub text_offset: u64,
    pub text_end_offset: u64,
    pub page_offsets: Vec<u64>,
    /// False while only the chapter start is known.
    pub indexed: bool,
}

/// Active Reader session[cite: 5].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReaderSession {
    pub book: ReaderBook,
    pub encoding: TextEncoding,
    pub epub_document: Option<EpubDocument>,
    pub layout: ReaderLayout,
    pub current_page: usize,
    pub page_number_base: usize,
    pub page_offsets: Vec<u64>,
    pub indexed_through: u64,
    pub index_complete: bool,
    pub cache: Vec<ReaderCachedPage>,
    pub epub_chapter_pages: Vec<ReaderEpubChapterPages>,
    pub is_fanfic: bool,
    pub scroll_line: usize,
    pub ao3_scroll_lines: Vec<Ao3ScrollLine>,
    pub fanfic_text: String,
    pub current_chapter_idx: usize,
}

/// Where to land inside a newly loaded EPUB chapter.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ChapterPosition {
    FirstPage,
    LastPage,
    Offset(u64),
}

impl ReaderSession {
    #[must_use]
    pub fn current_absolute_page(&self) -> usize {
        self.page_number_base.saturating_add(self.current_page)
    }

    #[must_use]
    pub fn source_size_bytes(&self) -> u64 {
        self.epub_document
            .as_ref()
            .map_or(self.book.size_bytes, EpubDocument::text_size_bytes)
    }

    #[must_use]
    pub fn content_badge(&self) -> &'static str {
        self.book.format.badge()
    }

    #[must_use]
    pub fn toc_entries(&self) -> &[EpubTocEntry] {
        self.epub_document
            .as_ref()
            .map_or(&[], |document| document.toc.as_slice())
    }

    #[must_use]
    pub fn current_cached_page(&self) -> Option<&ReaderCachedPage> {
        let absolute = self.current_absolute_page();
        self.cache.iter().find(|page| page.page_index == absolute)
    }

    #[must_use]
    pub fn current_location(&self) -> ReaderLocation {
        if self.is_fanfic {
            let chapter_base_offset = self
                .page_offsets
                .get(self.current_chapter_idx)
                .copied()
                .unwrap_or(0);
            let total_lines = self.ao3_scroll_lines.len().max(1);
            let clamped_scroll = self.scroll_line.min(total_lines.saturating_sub(1));
            let chapter_number = self
                .epub_chapter_pages
                .get(self.current_chapter_idx)
                .map_or(self.current_chapter_idx + 1, |ch| ch.chapter_number);
            return ReaderLocation {
                path: self.book.path.clone(),
                title: self.book.title.clone(),
                format: self.book.format,
                size_bytes: self.book.size_bytes,
                modified_seconds: self.book.modified_seconds,
                page_index: clamped_scroll,
                byte_offset: chapter_base_offset.saturating_add(clamped_scroll as u64),
                epub_chapter: Some(ReaderChapterPageLabel {
                    chapter_number,
                    page_number: clamped_scroll + 1,
                    page_count: total_lines,
                }),
            };
        }

        let byte_offset = self
            .page_offsets
            .get(self.current_page)
            .copied()
            .or_else(|| self.current_cached_page().map(|page| page.byte_offset))
            .unwrap_or(0);
        ReaderLocation {
            path: self.book.path.clone(),
            title: self.book.title.clone(),
            format: self.book.format,
            size_bytes: self.book.size_bytes,
            modified_seconds: self.book.modified_seconds,
            page_index: self.current_absolute_page(),
            byte_offset,
            epub_chapter: self.epub_chapter_page_label_for_offset(byte_offset),
        }
    }

    #[must_use]
    pub fn progress_percent(&self) -> u8 {
        if self.is_fanfic {
            let total_lines = self.total_fanfic_virtual_lines().max(1);
            let current = self
                .scroll_line
                .saturating_add(FANFIC_VIEWPORT_LINES)
                .min(total_lines);
            return ((current * 100) / total_lines).min(100) as u8;
        }
        let source_size = self.source_size_bytes();
        if source_size == 0 {
            return 100;
        }
        let read_through = self
            .current_cached_page()
            .map(|page| page.next_byte_offset)
            .or_else(|| self.page_offsets.get(self.current_page).copied())
            .unwrap_or(0);
        ((read_through.saturating_mul(100) / source_size).min(100)) as u8
    }

    /// Share of the source with known page anchors, for diagnostics.
    #[must_use]
    pub fn indexed_percent(&self) -> u8 {
        let source_size = self.source_size_bytes().max(1);
        ((self.indexed_through.saturating_mul(100) / source_size).min(100)) as u8
    }

    #[must_use]
    pub fn fanfic_line_text(&self, start: usize, end: usize) -> &str {
        self.fanfic_text.get(start..end).unwrap_or("")
    }

    #[must_use]
    pub fn page_label(&self) -> String {
        if self.index_complete {
            format!(
                "{}/{}",
                self.current_absolute_page() + 1,
                self.page_number_base + self.page_offsets.len()
            )
        } else {
            format!("{}+", self.current_absolute_page() + 1)
        }
    }

    #[must_use]
    pub fn display_page_label(&self) -> String {
        if self.is_fanfic {
            let ch_num = self
                .epub_chapter_pages
                .get(self.current_chapter_idx)
                .map_or(self.current_chapter_idx + 1, |ch| ch.chapter_number);
            let total_ch = self.epub_chapter_pages.len().max(1);
            let pct = self.progress_percent();
            return format!(
                "CH {ch_num}/{total_ch}  LINE {} ({pct}%)",
                self.scroll_line + 1
            );
        }
        self.current_epub_chapter_page_label().map_or_else(
            || format!("PAGE {}", self.page_label()),
            |chapter| {
                format!(
                    "CH {}  PAGE {}",
                    chapter.chapter_number,
                    chapter.page_text()
                )
            },
        )
    }

    #[must_use]
    pub fn current_epub_chapter_page_label(&self) -> Option<ReaderChapterPageLabel> {
        let offset = self
            .page_offsets
            .get(self.current_page)
            .copied()
            .or_else(|| self.current_cached_page().map(|page| page.byte_offset))?;
        self.epub_chapter_page_label_for_offset(offset)
    }

    #[must_use]
    pub fn total_fanfic_virtual_lines(&self) -> usize {
        self.ao3_scroll_lines.len()
    }

    #[must_use]
    pub fn visible_fanfic_lines(&self, viewport_height_lines: usize) -> &[Ao3ScrollLine] {
        let start = self.scroll_line.min(self.ao3_scroll_lines.len());
        let end = (start + viewport_height_lines).min(self.ao3_scroll_lines.len());
        &self.ao3_scroll_lines[start..end]
    }

    #[must_use]
    pub fn epub_chapter_page_label_for_offset(
        &self,
        offset: u64,
    ) -> Option<ReaderChapterPageLabel> {
        let chapter = self.epub_chapter_pages.iter().find(|chapter| {
            offset >= chapter.text_offset
                && (offset < chapter.text_end_offset
                    || (offset == chapter.text_end_offset
                        && chapter.text_end_offset == self.source_size_bytes()))
        })?;
        if !chapter.indexed {
            return None;
        }
        let page_number = chapter
            .page_offsets
            .partition_point(|anchor| *anchor <= offset)
            .max(1);
        Some(ReaderChapterPageLabel {
            chapter_number: chapter.chapter_number,
            page_number,
            page_count: chapter.page_offsets.len().max(1),
        })
    }

    fn push_cached_page(&mut self, page: ReaderCachedPage) {
        if let Some(existing) = self
            .cache
            .iter_mut()
            .find(|cached| cached.page_index == page.page_index)
        {
            *existing = page;
            return;
        }
        self.cache.push(page);
        self.cache.sort_by_key(|page| page.page_index);
        while self.cache.len() > READER_NEARBY_PAGE_CACHE {
            let current = self.current_absolute_page();
            let remove = if current.saturating_sub(self.cache[0].page_index)
                > self
                    .cache
                    .last()
                    .map_or(0, |page| page.page_index.saturating_sub(current))
            {
                0
            } else {
                self.cache.len() - 1
            };
            self.cache.remove(remove);
        }
    }

    fn ensure_page_cached(&mut self, local_page_index: usize) -> Result<(), String> {
        let absolute = self.page_number_base.saturating_add(local_page_index);
        if self.cache.iter().any(|page| page.page_index == absolute) {
            return Ok(());
        }
        let offset = *self
            .page_offsets
            .get(local_page_index)
            .ok_or_else(|| "page anchor is not indexed yet".to_string())?;
        let page = read_reader_page(
            &self.book,
            self.encoding,
            self.layout,
            self.epub_document.as_ref(),
            offset,
            absolute,
        )?;
        self.push_cached_page(page);
        Ok(())
    }

    fn index_one_page(&mut self) -> Result<bool, String> {
        if self.index_complete {
            return Ok(false);
        }
        let absolute_page = self
            .page_number_base
            .saturating_add(self.page_offsets.len());
        let offset = self.indexed_through;
        let source_size = self.source_size_bytes();
        if offset >= source_size {
            self.index_complete = true;
            return Ok(false);
        }
        let page = read_reader_page(
            &self.book,
            self.encoding,
            self.layout,
            self.epub_document.as_ref(),
            offset,
            absolute_page,
        )?;
        if page.next_byte_offset <= offset {
            self.index_complete = true;
            return Ok(false);
        }
        self.page_offsets.push(offset);
        self.indexed_through = page.next_byte_offset;
        self.index_complete = self.indexed_through >= source_size;
        self.push_cached_page(page);
        Ok(true)
    }

    pub fn next_page(&mut self) -> Result<(), String> {
        let target = self.current_page.saturating_add(1);
        while target >= self.page_offsets.len() && !self.index_complete {
            self.index_one_page()?;
        }
        if target < self.page_offsets.len() {
            self.current_page = target;
            self.ensure_page_cached(target)?;
        } else if self.epub_document.is_some() {
            self.load_adjacent_epub_chapter(true)?;
        }
        Ok(())
    }

    pub fn previous_page(&mut self) -> Result<(), String> {
        if self.current_page > 0 {
            self.current_page -= 1;
            self.ensure_page_cached(self.current_page)?;
        } else if self.epub_document.is_some() {
            self.load_adjacent_epub_chapter(false)?;
        } else {
            self.prepend_previous_txt_page()?;
        }
        Ok(())
    }

    /// Move to the nearest readable chapter, or stay put at either end.
    fn load_adjacent_epub_chapter(&mut self, forward: bool) -> Result<(), String> {
        let current = self.current_chapter_idx;
        let readable = |index: &usize| {
            let chapter = &self.epub_chapter_pages[*index];
            chapter.text_end_offset > chapter.text_offset
        };
        let (target, position) = if forward {
            (
                (current + 1..self.epub_chapter_pages.len()).find(readable),
                ChapterPosition::FirstPage,
            )
        } else {
            ((0..current).rev().find(readable), ChapterPosition::LastPage)
        };
        target.map_or(Ok(()), |index| self.load_epub_chapter(index, position))
    }

    /// Paginate one EPUB chapter and make it the active page list.
    fn load_epub_chapter(
        &mut self,
        chapter_index: usize,
        position: ChapterPosition,
    ) -> Result<(), String> {
        let document = self
            .epub_document
            .as_ref()
            .ok_or_else(|| "EPUB document is unavailable".to_string())?;
        let chapter = self
            .epub_chapter_pages
            .get(chapter_index)
            .ok_or_else(|| "EPUB chapter is unavailable".to_string())?;
        let page_offsets = if chapter.indexed {
            chapter.page_offsets.clone()
        } else {
            index_epub_chapter(document, self.layout, chapter)?
        };
        let target = match position {
            ChapterPosition::FirstPage => 0,
            ChapterPosition::LastPage => page_offsets.len() - 1,
            ChapterPosition::Offset(offset) => page_offsets
                .partition_point(|anchor| *anchor <= offset)
                .saturating_sub(1),
        };
        let page = read_epub_page(document, self.layout, page_offsets[target], target)?;
        let chapter = &mut self.epub_chapter_pages[chapter_index];
        chapter.page_offsets = page_offsets.clone();
        chapter.indexed = true;
        self.current_chapter_idx = chapter_index;
        self.page_number_base = 0;
        self.page_offsets = page_offsets;
        self.current_page = target;
        self.indexed_through = self.source_size_bytes();
        self.index_complete = true;
        self.cache = vec![page];
        Ok(())
    }

    /// A TXT session can start at a saved offset with nothing indexed before
    /// it. Find the page that ends there so the reader can still go back.
    fn prepend_previous_txt_page(&mut self) -> Result<(), String> {
        let Some(offset) = self
            .page_offsets
            .first()
            .copied()
            .filter(|value| *value > 0)
        else {
            return Ok(());
        };
        let previous = previous_txt_page_offset(&self.book, self.encoding, self.layout, offset)?;
        self.page_offsets.insert(0, previous);
        self.page_number_base = if previous == 0 {
            0
        } else {
            self.page_number_base.saturating_sub(1)
        };
        self.current_page = 0;
        self.cache.clear();
        self.ensure_page_cached(0)
    }

    #[must_use]
    fn anchor_cache(&self) -> Option<ReaderAnchorCache> {
        if self.book.format != BookFormat::Text || self.is_fanfic {
            return None;
        }
        // Keep the indexed range consistent when a long book exceeds the limit,
        // otherwise reopening it would skip the pages in between.
        let overflow = self.page_offsets.get(READER_CACHE_OFFSET_LIMIT).copied();
        Some(ReaderAnchorCache {
            fingerprint: book_fingerprint(&self.book, self.layout),
            base_page: self.page_number_base,
            offsets: self
                .page_offsets
                .iter()
                .take(READER_CACHE_OFFSET_LIMIT)
                .copied()
                .collect(),
            indexed_through: overflow.unwrap_or(self.indexed_through),
            complete: self.index_complete && overflow.is_none(),
        })
    }

    /// Builds `ao3_scroll_lines` for ONLY the active chapter (`self.current_chapter_idx`).
    pub fn load_fanfic_chapter(&mut self, chapter_idx: usize, scroll_to_bottom: bool) {
        let Some(doc) = self.epub_document.as_ref() else {
            return;
        };
        if doc.chapters.is_empty() {
            return;
        }
        let idx = chapter_idx.min(doc.chapters.len() - 1);
        self.current_chapter_idx = idx;

        let ch = &doc.chapters[idx];
        let start = (ch.text_offset as usize).min(doc.text.len());
        let end = (ch.text_end_offset as usize).min(doc.text.len()).max(start);
        let chapter_slice = &doc.text[start..end];

        let is_first_chapter = idx == 0;
        let is_last_chapter = idx + 1 == doc.chapters.len();

        (self.ao3_scroll_lines, self.fanfic_text) = build_ao3_chapter_scroll_stream(
            &self.book.title,
            &doc.ao3,
            &ch.label,
            ch.number,
            doc.chapters.len(),
            chapter_slice,
            is_first_chapter,
            is_last_chapter,
        );

        if scroll_to_bottom {
            self.scroll_line = self
                .ao3_scroll_lines
                .len()
                .saturating_sub(FANFIC_VIEWPORT_LINES);
        } else {
            self.scroll_line = 0;
        }
        // Keep bookmark/resume byte_offset synced to the start of the active chapter
        self.current_page = idx.min(self.page_offsets.len().saturating_sub(1));
    }

    /// Restore a saved Fanfic line. Fanfic wrapping does not depend on preferences.
    fn restore_fanfic_line(&mut self, saved: &ReaderLocation) {
        let total = self.ao3_scroll_lines.len();
        let line = saved
            .epub_chapter
            .as_ref()
            .map_or(saved.page_index, |chapter| {
                chapter.page_number.saturating_sub(1)
            });
        self.scroll_line = line.min(total.saturating_sub(FANFIC_VIEWPORT_LINES));
    }
}

/// Reader Options action rows[cite: 5].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReaderOption {
    Bookmark,
    Bookmarks,
    TableOfContents,
    ReadingPreferences,
    ClearGhosting,
    GoToLibrary,
    GoHome,
}

impl ReaderOption {
    pub const ALL: [Self; 7] = [
        Self::Bookmark,
        Self::Bookmarks,
        Self::TableOfContents,
        Self::ReadingPreferences,
        Self::ClearGhosting,
        Self::GoToLibrary,
        Self::GoHome,
    ];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Bookmark => "Add / Remove Bookmark",
            Self::Bookmarks => "Bookmarks",
            Self::TableOfContents => "Table of Contents",
            Self::ReadingPreferences => "Reading Preferences",
            Self::ClearGhosting => "Clear Ghosting",
            Self::GoToLibrary => "Go to Library",
            Self::GoHome => "Go Home",
        }
    }

    #[must_use]
    pub const fn badge(self) -> &'static str {
        match self {
            Self::Bookmark => "TOGGLE",
            Self::Bookmarks => "LIST",
            Self::TableOfContents => "NONE",
            Self::ReadingPreferences => ">>>",
            Self::ClearGhosting => "RUN",
            Self::GoToLibrary | Self::GoHome => ">>>",
        }
    }
}

/// Reading Preferences editor rows[cite: 5].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReadingPreference {
    ReadingTheme,
    Orientation,
    BookFontSize,
    BookFont,
    ParagraphAlignment,
    ShowProgress,
}

impl ReadingPreference {
    pub const ALL: [Self; 6] = [
        Self::ReadingTheme,
        Self::Orientation,
        Self::BookFontSize,
        Self::BookFont,
        Self::ParagraphAlignment,
        Self::ShowProgress,
    ];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::ReadingTheme => "Reading Theme",
            Self::Orientation => "Orientation",
            Self::BookFontSize => "Book Font Size",
            Self::BookFont => "Book Font",
            Self::ParagraphAlignment => "Paragraph Alignment",
            Self::ShowProgress => "Show Progress",
        }
    }
}

/// Coarse background tick result[cite: 5].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReaderTickOutcome {
    None,
    LoadingStageChanged,
    FirstPageReady,
    BackgroundCacheAdvanced,
    Failed,
}

/// Non-fatal Reader persistence startup report[cite: 5].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ReaderPersistenceReport {
    pub state_loaded: bool,
    pub preferences_loaded: bool,
    pub position_count: usize,
    pub recent_count: usize,
    pub bookmark_count: usize,
    pub warning: Option<String>,
}

/// Hardware-independent Reader UI state[cite: 5].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReaderUiState {
    pub books_root: String,
    pub state_root: String,
    pub books: Vec<ReaderBook>,
    pub fanfics: Vec<ReaderBook>,
    pub positions: Vec<ReaderLocation>,
    pub recent: Vec<ReaderLocation>,
    pub bookmarks: Vec<ReaderLocation>,
    pub resume: Option<ReaderLocation>,
    pub preferences: ReaderPreferences,
    pub library_error: Option<String>,
    pub persistence_warning: Option<String>,
    pub library_tab: ReaderLibraryTab,
    pub library_selected: usize,
    pub bookmarks_selected: usize,
    pub toc_selected: usize,
    pub loading: Option<PendingReaderOpen>,
    pub session: Option<ReaderSession>,
    pub options_selected: usize,
    pub preferences_selected: usize,
    preferences_layout_dirty: bool,
    pub last_message: Option<String>,
    persistence_event: Option<String>,
    last_persistence_event: Option<String>,
    clear_ghost_requested: bool,
}

impl Default for ReaderUiState {
    fn default() -> Self {
        Self {
            books_root: READER_BOOKS_DIRECTORY.into(),
            state_root: READER_STATE_DIRECTORY.into(),
            books: Vec::new(),
            fanfics: Vec::new(),
            positions: Vec::new(),
            recent: Vec::new(),
            bookmarks: Vec::new(),
            resume: None,
            preferences: ReaderPreferences::default(),
            library_error: None,
            persistence_warning: None,
            library_tab: ReaderLibraryTab::default(),
            library_selected: 0,
            bookmarks_selected: 0,
            toc_selected: 0,
            loading: None,
            session: None,
            options_selected: 0,
            preferences_selected: 0,
            preferences_layout_dirty: false,
            last_message: None,
            persistence_event: None,
            last_persistence_event: None,
            clear_ghost_requested: false,
        }
    }
}

impl ReaderUiState {
    #[must_use]
    pub fn with_books_root(root: impl Into<String>) -> Self {
        Self {
            books_root: root.into(),
            ..Self::default()
        }
    }

    #[must_use]
    pub fn with_roots(books_root: impl Into<String>, state_root: impl Into<String>) -> Self {
        Self {
            books_root: books_root.into(),
            state_root: state_root.into(),
            ..Self::default()
        }
    }

    pub fn load_persistent_state(&mut self) -> ReaderPersistenceReport {
        let mut warnings = Vec::new();
        let preferences_loaded = match load_preferences(&self.preferences_path()) {
            Ok(Some(preferences)) => {
                self.preferences = preferences;
                true
            }
            Ok(None) => false,
            Err(error) => {
                warnings.push(format!("PREFS.TXT: {error}"));
                false
            }
        };
        self.resume = match load_location_record(&self.state_path()) {
            Ok(value) => value,
            Err(error) => {
                warnings.push(format!("STATE.TXT: {error}"));
                None
            }
        };
        self.positions = match self.load_positions_with_legacy_migration() {
            Ok(value) => value,
            Err(error) => {
                warnings.push(format!("POSITS.TXT: {error}"));
                Vec::new()
            }
        };
        self.recent = match load_location_list(&self.recent_path(), READER_RECENT_LIMIT) {
            Ok(value) => value,
            Err(error) => {
                warnings.push(format!("RECENT.TXT: {error}"));
                Vec::new()
            }
        };
        self.bookmarks = match load_location_list(&self.bookmarks_path(), READER_BOOKMARK_LIMIT) {
            Ok(value) => value,
            Err(error) => {
                warnings.push(format!("MARKS.TXT: {error}"));
                Vec::new()
            }
        };
        self.bookmarks_selected = self
            .bookmarks_selected
            .min(self.bookmarks.len().saturating_sub(1));
        let warning = if warnings.is_empty() {
            None
        } else {
            Some(warnings.join("; "))
        };
        self.persistence_warning = warning.clone();
        ReaderPersistenceReport {
            state_loaded: self.resume.is_some(),
            preferences_loaded,
            position_count: self.positions.len(),
            recent_count: self.recent.len(),
            bookmark_count: self.bookmarks.len(),
            warning,
        }
    }

    pub fn refresh_library(&mut self) {
        match scan_library(&self.books_root, &self.books, false) {
            Ok(books) => {
                self.books = books;
                self.library_error = None;
            }
            Err(error) => {
                self.books.clear();
                self.library_error = Some(error);
            }
        }
        let fanfic_path = Path::new(&self.books_root).join("FANFIC");
        self.fanfics = scan_library(&fanfic_path, &self.fanfics, true).unwrap_or_default();
        self.refresh_saved_titles();
        self.library_selected = 0;
    }

    /// Saved records keep the title from when they were written, which may still
    /// be a short file name.
    fn refresh_saved_titles(&mut self) {
        let saved = self
            .recent
            .iter_mut()
            .chain(self.positions.iter_mut())
            .chain(self.bookmarks.iter_mut())
            .chain(self.resume.iter_mut());
        for location in saved {
            let scanned = self
                .books
                .iter()
                .chain(self.fanfics.iter())
                .find(|book| book.path == location.path);
            if let Some(book) = scanned {
                location.title.clone_from(&book.title);
            }
        }
    }

    /// Enter the Library on Recent, or on Books while nothing has been read yet.
    pub fn open_library(&mut self) {
        self.refresh_library();
        self.library_tab = if self.recent.is_empty() {
            ReaderLibraryTab::Books
        } else {
            ReaderLibraryTab::Recent
        };
    }

    #[must_use]
    pub fn can_continue(&self) -> bool {
        self.session.is_some() || self.resume.is_some() || !self.recent.is_empty()
    }

    pub fn request_continue(&mut self) -> bool {
        let Some(location) = self.resume.clone().or_else(|| self.recent.first().cloned()) else {
            return false;
        };
        self.request_open_book(location.as_book(), Some(location));
        true
    }

    #[must_use]
    pub fn visible_entries(&self) -> Vec<ReaderLibraryEntry> {
        match self.library_tab {
            ReaderLibraryTab::Recent => self
                .recent
                .iter()
                .cloned()
                .map(|location| ReaderLibraryEntry {
                    book: location.as_book(),
                    location: Some(location),
                })
                .collect(),
            ReaderLibraryTab::Books | ReaderLibraryTab::Files => self
                .books
                .iter()
                .cloned()
                .map(|book| ReaderLibraryEntry {
                    location: self.saved_position_for_book(&book),
                    book,
                })
                .collect(),
            ReaderLibraryTab::Fanfic => self
                .fanfics
                .iter()
                .cloned()
                .map(|book| ReaderLibraryEntry {
                    location: self.saved_position_for_book(&book),
                    book,
                })
                .collect(),
            ReaderLibraryTab::Bookmarks => self
                .bookmarks
                .iter()
                .cloned()
                .map(|location| ReaderLibraryEntry {
                    book: location.as_book(),
                    location: Some(location),
                })
                .collect(),
        }
    }

    #[must_use]
    pub fn library_row_count(&self) -> usize {
        self.visible_entries().len().saturating_add(1)
    }

    pub fn apply_library_button(&mut self, event: ButtonEvent) -> bool {
        let count = self.library_row_count().max(1);
        match event {
            ButtonEvent::Up => {
                self.library_selected = self.library_selected.checked_sub(1).unwrap_or(count - 1);
                false
            }
            ButtonEvent::Down => {
                self.library_selected = (self.library_selected + 1) % count;
                false
            }
            ButtonEvent::Select if self.library_selected == 0 => {
                self.library_tab = self.library_tab.next();
                self.library_selected = 0;
                false
            }
            ButtonEvent::Select => self.request_open_visible(self.library_selected - 1),
        }
    }

    pub fn apply_bookmarks_button(&mut self, event: ButtonEvent) -> bool {
        if self.bookmarks.is_empty() {
            return false;
        }
        match event {
            ButtonEvent::Up => {
                self.bookmarks_selected = self
                    .bookmarks_selected
                    .checked_sub(1)
                    .unwrap_or(self.bookmarks.len() - 1);
                false
            }
            ButtonEvent::Down => {
                self.bookmarks_selected = (self.bookmarks_selected + 1) % self.bookmarks.len();
                false
            }
            ButtonEvent::Select => self.request_open_bookmark(self.bookmarks_selected),
        }
    }

    pub fn request_open_visible(&mut self, visible_index: usize) -> bool {
        let Some(entry) = self.visible_entries().get(visible_index).cloned() else {
            return false;
        };
        let resume = entry
            .location
            .or_else(|| self.saved_position_for_book(&entry.book))
            .or_else(|| {
                self.resume
                    .clone()
                    .filter(|location| location.matches_book(&entry.book))
            });
        self.request_open_book(entry.book, resume);
        true
    }

    #[must_use]
    fn saved_position_for_book(&self, book: &ReaderBook) -> Option<ReaderLocation> {
        self.positions
            .iter()
            .find(|location| location.matches_book(book))
            .cloned()
    }

    pub fn request_open_bookmark(&mut self, bookmark_index: usize) -> bool {
        let Some(location) = self.bookmarks.get(bookmark_index).cloned() else {
            return false;
        };
        self.request_open_book(location.as_book(), Some(location));
        true
    }

    fn request_open_book(&mut self, mut book: ReaderBook, resume: Option<ReaderLocation>) {
        self.release_active_session_for_open();
        // Saved records can describe an older copy of the file.
        if let Ok(metadata) = fs::metadata(&book.path) {
            book.size_bytes = metadata.len();
            book.modified_seconds = metadata
                .modified()
                .ok()
                .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |duration| duration.as_secs());
        }
        self.loading = Some(PendingReaderOpen {
            book,
            stage: ReaderLoadingStage::OpeningFile,
            encoding: None,
            epub_document: None,
            resume,
            message: "Preparing reader...".into(),
        });
    }

    fn release_active_session_for_open(&mut self) {
        if self.session.is_none() {
            return;
        }
        self.persist_current_session_best_effort();
        self.session = None;
        log::info!("rustmix-wave=reader-session-memory-release status=completed reason=book-open");
    }

    fn request_layout_rebuild(&mut self) -> bool {
        if self.session.is_none() {
            self.persist_preferences_best_effort();
            return false;
        }
        self.persist_current_session_best_effort();
        let Some(mut session) = self.session.take() else {
            return false;
        };
        let book = session.book.clone();
        let encoding = session.encoding;
        let resume = session.current_location();
        self.loading = Some(PendingReaderOpen {
            book,
            stage: ReaderLoadingStage::UpdatingLayout,
            encoding: Some(encoding),
            epub_document: session.epub_document.take(),
            resume: Some(resume),
            message: "Rebuilding the current page first...".into(),
        });
        log::info!(
            "rustmix-wave=reader-session-memory-release status=completed reason=layout-rebuild"
        );
        self.persist_preferences_best_effort();
        true
    }

    pub fn cancel_loading(&mut self) {
        self.loading = None;
        self.last_message = Some("Book opening cancelled".into());
    }

    #[must_use]
    pub fn loading_stage(&self) -> Option<ReaderLoadingStage> {
        self.loading.as_ref().map(|loading| loading.stage)
    }

    pub fn tick(&mut self) -> ReaderTickOutcome {
        if let Some(mut loading) = self.loading.take() {
            let outcome = match loading.stage {
                ReaderLoadingStage::OpeningFile => {
                    loading.stage = match loading.book.format {
                        BookFormat::Text => ReaderLoadingStage::DetectingEncoding,
                        BookFormat::Epub => ReaderLoadingStage::InspectingEpubArchive,
                    };
                    loading.message = loading.stage.label().into();
                    ReaderTickOutcome::LoadingStageChanged
                }
                ReaderLoadingStage::InspectingEpubArchive => {
                    match open_epub_on_worker(&loading.book.path) {
                        Ok(document) => {
                            loading.message = format!(
                                "{} spine items / {} TOC entries",
                                document.spine_count,
                                document.toc.len()
                            );
                            loading.epub_document = Some(document);
                            loading.stage = ReaderLoadingStage::ReadingEpubPackage;
                            ReaderTickOutcome::LoadingStageChanged
                        }
                        Err(error) => {
                            loading.stage = ReaderLoadingStage::Failed;
                            loading.message = error;
                            ReaderTickOutcome::Failed
                        }
                    }
                }
                ReaderLoadingStage::ReadingEpubPackage => {
                    loading.stage = ReaderLoadingStage::LoadingEpubSpine;
                    loading.message = "EPUB package and navigation ready".into();
                    ReaderTickOutcome::LoadingStageChanged
                }
                ReaderLoadingStage::LoadingEpubSpine => {
                    loading.stage = if loading.resume.is_some() {
                        ReaderLoadingStage::LoadingSavedPosition
                    } else {
                        ReaderLoadingStage::BuildingFirstPage
                    };
                    loading.message = "Reflowable EPUB text ready".into();
                    ReaderTickOutcome::LoadingStageChanged
                }
                ReaderLoadingStage::DetectingEncoding => {
                    match detect_txt_encoding(&loading.book.path) {
                        Ok(encoding) => {
                            loading.encoding = Some(encoding);
                            loading.stage = if loading.resume.is_some() {
                                ReaderLoadingStage::LoadingSavedPosition
                            } else {
                                ReaderLoadingStage::BuildingFirstPage
                            };
                            loading.message = format!("{} detected", encoding.label());
                            ReaderTickOutcome::LoadingStageChanged
                        }
                        Err(error) => {
                            loading.stage = ReaderLoadingStage::Failed;
                            loading.message = error;
                            ReaderTickOutcome::Failed
                        }
                    }
                }
                ReaderLoadingStage::LoadingSavedPosition => {
                    loading.stage = ReaderLoadingStage::BuildingFirstPage;
                    loading.message = "Resume anchor ready".into();
                    ReaderTickOutcome::LoadingStageChanged
                }
                ReaderLoadingStage::UpdatingLayout => {
                    loading.stage = ReaderLoadingStage::BuildingFirstPage;
                    loading.message = "Layout cache update ready".into();
                    ReaderTickOutcome::LoadingStageChanged
                }
                ReaderLoadingStage::BuildingFirstPage => {
                    let encoding = loading.encoding.unwrap_or(TextEncoding::Utf8);
                    let session = match loading.book.format {
                        BookFormat::Text => {
                            self.open_txt_session(&loading.book, encoding, loading.resume.as_ref())
                        }
                        BookFormat::Epub => loading
                            .epub_document
                            .take()
                            .ok_or_else(|| "EPUB document is not staged".to_string())
                            .and_then(|document| {
                                self.open_epub_session(
                                    &loading.book,
                                    document,
                                    loading.resume.as_ref(),
                                )
                            }),
                    };
                    match session {
                        Ok(session) => {
                            self.session = Some(session);
                            self.last_message =
                                Some("Saved position ready; caching continues lazily".into());
                            self.persist_current_session_best_effort();
                            ReaderTickOutcome::FirstPageReady
                        }
                        Err(error) => {
                            loading.stage = ReaderLoadingStage::Failed;
                            loading.message = error;
                            ReaderTickOutcome::Failed
                        }
                    }
                }
                ReaderLoadingStage::UnsupportedEpub | ReaderLoadingStage::Failed => {
                    self.loading = Some(loading);
                    return ReaderTickOutcome::None;
                }
                ReaderLoadingStage::IndexingNearbyPages | ReaderLoadingStage::Ready => {
                    ReaderTickOutcome::None
                }
            };
            if !matches!(outcome, ReaderTickOutcome::FirstPageReady) {
                self.loading = Some(loading);
            }
            return outcome;
        }

        let (outcome, checkpoint) = if let Some(session) = self.session.as_mut() {
            if session.cache.len() < READER_NEARBY_PAGE_CACHE && !session.index_complete {
                match session.index_one_page() {
                    Ok(true) => (
                        ReaderTickOutcome::BackgroundCacheAdvanced,
                        session.page_offsets.len() % READER_CACHE_CHECKPOINT_PAGES == 0
                            || session.index_complete,
                    ),
                    Ok(false) => (ReaderTickOutcome::None, session.index_complete),
                    Err(error) => {
                        self.last_message = Some(error);
                        return ReaderTickOutcome::Failed;
                    }
                }
            } else {
                (ReaderTickOutcome::None, false)
            }
        } else {
            (ReaderTickOutcome::None, false)
        };
        if checkpoint {
            self.persist_anchor_cache_best_effort();
        }
        outcome
    }

    pub fn previous_page(&mut self) {
        if let Some(session) = self.session.as_mut() {
            if session.is_fanfic {
                if session.scroll_line > 0 {
                    session.scroll_line = session.scroll_line.saturating_sub(FANFIC_SCROLL_STEP);
                } else if session.current_chapter_idx > 0 {
                    // At top of chapter -> turn back to the bottom of the previous chapter!
                    let prev_ch = session.current_chapter_idx - 1;
                    session.load_fanfic_chapter(prev_ch, true);
                }
                self.persist_current_session_best_effort();
                return;
            }
            if let Err(error) = session.previous_page() {
                self.last_message = Some(error);
                return;
            }
            self.persist_current_session_best_effort();
        }
    }

    pub fn next_page(&mut self) {
        if let Some(session) = self.session.as_mut() {
            if session.is_fanfic {
                let max_scroll = session
                    .ao3_scroll_lines
                    .len()
                    .saturating_sub(FANFIC_VIEWPORT_LINES);
                if session.scroll_line < max_scroll {
                    session.scroll_line =
                        (session.scroll_line + FANFIC_SCROLL_STEP).min(max_scroll);
                } else if let Some(doc) = session.epub_document.as_ref() {
                    // At bottom of chapter -> turn page to the top of the next chapter!
                    if session.current_chapter_idx + 1 < doc.chapters.len() {
                        let next_ch = session.current_chapter_idx + 1;
                        session.load_fanfic_chapter(next_ch, false);
                    }
                }
                self.persist_current_session_best_effort();
                return;
            }
            if let Err(error) = session.next_page() {
                self.last_message = Some(error);
                return;
            }
            self.persist_current_session_best_effort();
        }
    }

    pub fn cycle_option_previous(&mut self) {
        self.options_selected = self
            .options_selected
            .checked_sub(1)
            .unwrap_or(ReaderOption::ALL.len() - 1);
    }

    pub fn cycle_option_next(&mut self) {
        self.options_selected = (self.options_selected + 1) % ReaderOption::ALL.len();
    }

    #[must_use]
    pub fn selected_option(&self) -> ReaderOption {
        ReaderOption::ALL[self.options_selected]
    }

    #[must_use]
    pub fn bookmark_display_page(&self, bookmark: &ReaderLocation) -> usize {
        self.session
            .as_ref()
            .filter(|session| bookmark.matches_book(&session.book))
            .and_then(|session| {
                session
                    .page_offsets
                    .iter()
                    .enumerate()
                    .rev()
                    .find(|(_, offset)| **offset <= bookmark.byte_offset)
                    .map(|(index, _)| {
                        session
                            .page_number_base
                            .saturating_add(index)
                            .saturating_add(1)
                    })
            })
            .unwrap_or_else(|| bookmark.page_index.saturating_add(1))
    }

    #[must_use]
    pub fn bookmark_display_chapter_page(
        &self,
        bookmark: &ReaderLocation,
    ) -> Option<ReaderChapterPageLabel> {
        if bookmark.format != BookFormat::Epub {
            return None;
        }
        self.session
            .as_ref()
            .filter(|session| bookmark.matches_book(&session.book))
            .and_then(|session| session.epub_chapter_page_label_for_offset(bookmark.byte_offset))
            .or_else(|| bookmark.epub_chapter.clone())
    }

    #[must_use]
    pub fn has_structured_toc(&self) -> bool {
        self.session
            .as_ref()
            .is_some_and(|session| !session.toc_entries().is_empty())
    }

    #[must_use]
    pub fn toc_entries(&self) -> &[EpubTocEntry] {
        self.session
            .as_ref()
            .map_or(&[], ReaderSession::toc_entries)
    }

    pub fn apply_toc_button(&mut self, event: ButtonEvent) -> bool {
        let count = self.toc_entries().len();
        if count == 0 {
            return false;
        }
        match event {
            ButtonEvent::Up => {
                self.toc_selected = self.toc_selected.checked_sub(1).unwrap_or(count - 1);
                false
            }
            ButtonEvent::Down => {
                self.toc_selected = (self.toc_selected + 1) % count;
                false
            }
            ButtonEvent::Select => self.open_selected_toc_entry(),
        }
    }

    fn open_selected_toc_entry(&mut self) -> bool {
        let Some(session) = self.session.as_mut() else {
            return false;
        };
        let Some(entry) = session
            .epub_document
            .as_ref()
            .and_then(|document| document.toc.get(self.toc_selected))
            .cloned()
        else {
            return false;
        };
        if session.is_fanfic {
            let target_ch = session
                .page_offsets
                .partition_point(|anchor| *anchor <= entry.text_offset)
                .saturating_sub(1);
            session.load_fanfic_chapter(target_ch, false);
            self.last_message = Some(format!("TOC: {}", entry.label));
            self.persist_current_session_best_effort();
            return true;
        }
        let chapter = chapter_index_for_offset(&session.epub_chapter_pages, entry.text_offset);
        match session.load_epub_chapter(chapter, ChapterPosition::Offset(entry.text_offset)) {
            Ok(()) => {
                self.last_message = Some(format!("TOC: {}", entry.label));
                self.persist_current_session_best_effort();
                true
            }
            Err(error) => {
                self.last_message = Some(error);
                false
            }
        }
    }

    #[must_use]
    pub fn current_page_is_bookmarked(&self) -> bool {
        let Some(location) = self.session.as_ref().map(ReaderSession::current_location) else {
            return false;
        };
        self.bookmarks
            .iter()
            .any(|bookmark| bookmark.same_position(&location))
    }

    pub fn toggle_current_bookmark(&mut self) {
        let Some(location) = self.session.as_ref().map(ReaderSession::current_location) else {
            self.last_message = Some("Open a Reader page before adding a bookmark".into());
            return;
        };
        if let Some(index) = self
            .bookmarks
            .iter()
            .position(|bookmark| bookmark.same_position(&location))
        {
            self.bookmarks.remove(index);
            self.bookmarks_selected = self
                .bookmarks_selected
                .min(self.bookmarks.len().saturating_sub(1));
            self.last_message = Some("Bookmark removed".into());
        } else {
            self.bookmarks.insert(0, location);
            self.bookmarks.truncate(READER_BOOKMARK_LIMIT);
            self.bookmarks_selected = 0;
            self.last_message = Some("Bookmark saved".into());
        }
        self.persist_bookmarks_best_effort();
    }

    pub fn begin_preferences_edit(&mut self) {
        self.preferences_selected = 0;
        self.preferences_layout_dirty = false;
    }

    pub fn cycle_preference_previous(&mut self) {
        self.preferences_selected = self
            .preferences_selected
            .checked_sub(1)
            .unwrap_or(ReadingPreference::ALL.len() - 1);
    }

    pub fn cycle_preference_next(&mut self) {
        self.preferences_selected = (self.preferences_selected + 1) % ReadingPreference::ALL.len();
    }

    #[must_use]
    pub fn selected_preference(&self) -> ReadingPreference {
        ReadingPreference::ALL[self.preferences_selected]
    }

    #[must_use]
    pub fn activate_selected_preference(&mut self) -> bool {
        let layout_sensitive = match self.selected_preference() {
            ReadingPreference::ReadingTheme => {
                self.preferences.theme = self.preferences.theme.next();
                self.last_message =
                    Some(format!("Reading theme: {}", self.preferences.theme.label()));
                self.persist_preferences_best_effort();
                self.request_clear_ghosting();
                false
            }
            ReadingPreference::Orientation => {
                self.preferences.orientation = self.preferences.orientation.next();
                self.last_message = Some(format!(
                    "Orientation: {}",
                    self.preferences.orientation.label()
                ));
                true
            }
            ReadingPreference::BookFontSize => {
                self.preferences.font_size = self.preferences.font_size.next();
                self.last_message = Some(format!(
                    "Book font size: {}",
                    self.preferences.font_size.label()
                ));
                true
            }
            ReadingPreference::BookFont => {
                self.preferences.book_font = self.preferences.book_font.next();
                self.last_message =
                    Some(format!("Book font: {}", self.preferences.book_font.label()));
                true
            }
            ReadingPreference::ParagraphAlignment => {
                self.preferences.paragraph_alignment = self.preferences.paragraph_alignment.next();
                self.last_message = Some(format!(
                    "Paragraph alignment: {}",
                    self.preferences.paragraph_alignment.label()
                ));
                true
            }
            ReadingPreference::ShowProgress => {
                self.preferences.show_progress = !self.preferences.show_progress;
                self.last_message = Some(format!(
                    "Show progress: {}",
                    if self.preferences.show_progress {
                        "On"
                    } else {
                        "Off"
                    }
                ));
                self.persist_preferences_best_effort();
                false
            }
        };
        if layout_sensitive {
            self.request_layout_rebuild()
        } else {
            false
        }
    }

    pub fn finish_preferences_edit(&mut self) -> bool {
        self.preferences_layout_dirty = false;
        false
    }

    pub fn cycle_reading_theme(&mut self) {
        self.preferences.theme = self.preferences.theme.next();
        self.last_message = Some(format!("Reading theme: {}", self.preferences.theme.label()));
        self.persist_preferences_best_effort();
        self.request_clear_ghosting();
    }

    pub fn cycle_orientation(&mut self) -> bool {
        self.preferences.orientation = self.preferences.orientation.next();
        self.last_message = Some(format!(
            "Orientation: {}",
            self.preferences.orientation.label()
        ));
        self.request_layout_rebuild()
    }

    pub fn cycle_book_font_size(&mut self) -> bool {
        self.preferences.font_size = self.preferences.font_size.next();
        self.last_message = Some(format!(
            "Book font size: {}",
            self.preferences.font_size.label()
        ));
        self.request_layout_rebuild()
    }

    pub fn cycle_book_font(&mut self) -> bool {
        self.preferences.book_font = self.preferences.book_font.next();
        self.last_message = Some(format!("Book font: {}", self.preferences.book_font.label()));
        self.request_layout_rebuild()
    }

    pub fn toggle_show_progress(&mut self) {
        self.preferences.show_progress = !self.preferences.show_progress;
        self.last_message = Some(format!(
            "Show progress: {}",
            if self.preferences.show_progress {
                "On"
            } else {
                "Off"
            }
        ));
        self.persist_preferences_best_effort();
    }

    pub fn request_clear_ghosting(&mut self) {
        self.clear_ghost_requested = true;
        self.last_message = Some("Global ghost-clearing refresh requested".into());
    }

    #[must_use]
    pub fn take_clear_ghost_request(&mut self) -> bool {
        core::mem::take(&mut self.clear_ghost_requested)
    }

    #[must_use]
    pub fn take_persistence_event(&mut self) -> Option<String> {
        self.persistence_event.take()
    }

    #[must_use]
    fn state_path(&self) -> PathBuf {
        Path::new(&self.state_root).join(READER_STATE_FILE)
    }

    #[must_use]
    fn positions_path(&self) -> PathBuf {
        Path::new(&self.state_root).join(READER_POSITIONS_FILE)
    }

    #[must_use]
    fn legacy_positions_path(&self) -> PathBuf {
        Path::new(&self.state_root).join(LEGACY_READER_POSITIONS_FILE)
    }

    fn load_positions_with_legacy_migration(&mut self) -> Result<Vec<ReaderLocation>, String> {
        let positions = self.positions_path();
        let positions_backup = with_extension(&positions, "BAK");
        if positions.exists() || positions_backup.exists() {
            return load_location_list(&positions, READER_POSITION_LIMIT);
        }

        let legacy = self.legacy_positions_path();
        let legacy_backup = with_extension(&legacy, "BAK");
        if !legacy.exists() && !legacy_backup.exists() {
            return Ok(Vec::new());
        }

        let migrated = load_location_list(&legacy, READER_POSITION_LIMIT)?;
        if !migrated.is_empty() {
            if let Err(error) = atomic_replace_text(&positions, &serialize_location_list(&migrated))
            {
                self.persistence_warning = Some(format!(
                    "legacy POSITIONS.TXT loaded; POSITS.TXT migration deferred: {error}"
                ));
            }
        }
        Ok(migrated)
    }

    #[must_use]
    fn recent_path(&self) -> PathBuf {
        Path::new(&self.state_root).join(READER_RECENT_FILE)
    }

    #[must_use]
    fn bookmarks_path(&self) -> PathBuf {
        Path::new(&self.state_root).join(READER_BOOKMARKS_FILE)
    }

    #[must_use]
    fn preferences_path(&self) -> PathBuf {
        Path::new(&self.state_root).join(READER_PREFS_FILE)
    }

    #[must_use]
    fn cache_directory(&self) -> PathBuf {
        Path::new(&self.state_root).join(READER_CACHE_DIRECTORY)
    }

    #[must_use]
    fn cache_file_name_for(book: &ReaderBook, layout: ReaderLayout) -> String {
        format!("{:08X}.CCH", book_fingerprint(book, layout) as u32)
    }

    #[must_use]
    fn cache_path_for(&self, book: &ReaderBook, layout: ReaderLayout) -> PathBuf {
        self.cache_directory()
            .join(Self::cache_file_name_for(book, layout))
    }

    fn open_txt_session(
        &mut self,
        book: &ReaderBook,
        encoding: TextEncoding,
        requested: Option<&ReaderLocation>,
    ) -> Result<ReaderSession, String> {
        let layout = self.preferences.layout();
        let requested = requested.filter(|location| location.matches_book(book));
        if book.path.contains("FANFIC") || book.ao3.is_some() {
            return open_txt_fanfic_session(book, encoding, layout, requested);
        }
        let cached = match load_anchor_cache(&self.cache_path_for(book, layout), book, layout) {
            Ok(value) => value,
            Err(error) => {
                self.persistence_warning = Some(format!("TXT cache ignored: {error}"));
                None
            }
        };
        // Page numbers change with the layout, so resume by byte offset.
        let requested_offset = requested.map_or(0, |location| {
            location.byte_offset.min(book.size_bytes.saturating_sub(1))
        });
        let cached = cached.filter(|cache| {
            cache.offsets[0] <= requested_offset
                && (cache.complete || requested_offset <= cache.indexed_through)
        });
        let (page_number_base, page_offsets, current_page, indexed_through, index_complete) =
            if let Some(mut cache) = cached {
                if requested_offset == cache.indexed_through && !cache.complete {
                    cache.offsets.push(requested_offset);
                }
                let selected = cache
                    .offsets
                    .partition_point(|anchor| *anchor <= requested_offset)
                    .saturating_sub(1);
                (
                    cache.base_page,
                    cache.offsets,
                    selected,
                    cache.indexed_through,
                    cache.complete,
                )
            } else {
                let base = requested
                    .filter(|_| requested_offset > 0)
                    .map_or(0, |location| location.page_index);
                (base, vec![requested_offset], 0, requested_offset, false)
            };
        let offset = page_offsets[current_page];
        let absolute_page = page_number_base.saturating_add(current_page);
        let page = read_txt_page(book, encoding, layout, offset, absolute_page)?;
        let indexed_through = indexed_through.max(page.next_byte_offset);
        let index_complete = index_complete || indexed_through >= book.size_bytes;

        Ok(ReaderSession {
            book: book.clone(),
            encoding,
            epub_document: None,
            layout,
            current_page,
            page_number_base,
            page_offsets,
            indexed_through,
            index_complete,
            cache: vec![page],
            epub_chapter_pages: Vec::new(),
            is_fanfic: false,
            scroll_line: 0,
            ao3_scroll_lines: Vec::new(),
            fanfic_text: String::new(),
            current_chapter_idx: 0,
        })
    }

    fn open_epub_session(
        &mut self,
        book: &ReaderBook,
        mut document: EpubDocument,
        requested: Option<&ReaderLocation>,
    ) -> Result<ReaderSession, String> {
        let source_size = document.text_size_bytes();
        let layout = self.preferences.layout();
        let epub_chapter_pages = epub_chapter_starts(&document);
        if epub_chapter_pages.is_empty() {
            return Err("EPUB contains no readable chapters".into());
        }
        let requested = requested.filter(|location| location.matches_book(book));
        let requested_offset =
            requested.map_or(0, |location| location.byte_offset.min(source_size));

        let mut session_book = book.clone();
        if !document.title.trim().is_empty() {
            session_book.title = display_title(&document.title, &book.title);
        }
        let is_fanfic = session_book.path.contains("FANFIC") || book.ao3.is_some();
        // Only for Fanfic: a layout rebuild reopens this record, and AO3 data on
        // an ordinary book would turn it into a Fanfic session.
        if is_fanfic {
            document.ao3 = clean_ao3_meta(document.ao3);
            session_book.ao3 = Some(document.ao3.clone());
        }
        let by_offset = chapter_index_for_offset(&epub_chapter_pages, requested_offset);

        let mut session = ReaderSession {
            book: session_book,
            encoding: TextEncoding::Utf8,
            epub_document: Some(document),
            layout,
            current_page: 0,
            page_number_base: 0,
            // Fanfic keeps one anchor per chapter; books load real pages below.
            page_offsets: epub_chapter_pages
                .iter()
                .map(|chapter| chapter.text_offset)
                .collect(),
            indexed_through: source_size,
            index_complete: true,
            cache: Vec::new(),
            epub_chapter_pages,
            is_fanfic,
            scroll_line: 0,
            ao3_scroll_lines: Vec::new(),
            fanfic_text: String::new(),
            current_chapter_idx: 0,
        };
        if is_fanfic {
            // The saved offset is chapter start plus line, which can run past a
            // very short chapter, so prefer the saved chapter number.
            let chapter = requested
                .and_then(|location| location.epub_chapter.as_ref())
                .map(|saved| saved.chapter_number.saturating_sub(1))
                .filter(|index| *index < session.epub_chapter_pages.len())
                .unwrap_or(by_offset);
            session.load_fanfic_chapter(chapter, false);
            if let Some(saved) = requested {
                session.restore_fanfic_line(saved);
            }
        } else {
            session.load_epub_chapter(by_offset, ChapterPosition::Offset(requested_offset))?;
        }
        Ok(session)
    }

    fn persist_current_session_best_effort(&mut self) {
        let Some(location) = self.session.as_ref().map(ReaderSession::current_location) else {
            return;
        };
        self.resume = Some(location.clone());
        self.positions.retain(|entry| entry.path != location.path);
        self.positions.insert(0, location.clone());
        self.positions.truncate(READER_POSITION_LIMIT);
        self.recent.retain(|entry| entry.path != location.path);
        self.recent.insert(0, location);
        self.recent.truncate(READER_RECENT_LIMIT);
        let mut errors = Vec::new();
        if let Some(location) = self.resume.as_ref() {
            if let Err(error) =
                atomic_replace_text(&self.state_path(), &serialize_location(location))
            {
                errors.push(format!("STATE.TXT: {error}"));
            }
        }
        if let Err(error) = atomic_replace_text(
            &self.positions_path(),
            &serialize_location_list(&self.positions),
        ) {
            errors.push(format!("POSITS.TXT: {error}"));
        }
        if let Err(error) =
            atomic_replace_text(&self.recent_path(), &serialize_location_list(&self.recent))
        {
            errors.push(format!("RECENT.TXT: {error}"));
        }
        if let Err(error) = self.persist_anchor_cache() {
            errors.push(format!("CACHE: {error}"));
        }
        self.finish_persistence("state-positions-recent-cache", errors);
    }

    fn persist_bookmarks_best_effort(&mut self) {
        let mut errors = Vec::new();
        if let Err(error) = atomic_replace_text(
            &self.bookmarks_path(),
            &serialize_location_list(&self.bookmarks),
        ) {
            errors.push(format!("MARKS.TXT: {error}"));
        }
        self.finish_persistence("bookmarks", errors);
    }

    fn persist_anchor_cache_best_effort(&mut self) {
        let mut errors = Vec::new();
        if let Err(error) = self.persist_anchor_cache() {
            errors.push(format!("CACHE: {error}"));
        }
        self.finish_persistence("anchor-cache", errors);
    }

    fn persist_anchor_cache(&self) -> Result<(), String> {
        let Some(session) = self.session.as_ref() else {
            return Ok(());
        };
        let Some(cache) = session.anchor_cache() else {
            return Ok(());
        };
        atomic_replace_text(
            &self.cache_path_for(&session.book, session.layout),
            &serialize_anchor_cache(&cache),
        )
    }

    fn persist_preferences_best_effort(&mut self) {
        let mut errors = Vec::new();
        if let Err(error) =
            atomic_replace_text(&self.preferences_path(), &self.preferences.serialized())
        {
            errors.push(format!("PREFS.TXT: {error}"));
        }
        self.finish_persistence("preferences", errors);
    }

    fn finish_persistence(&mut self, scope: &str, errors: Vec<String>) {
        let event = if errors.is_empty() {
            format!("status=saved scope={scope}")
        } else {
            let warning = errors.join("; ");
            self.persistence_warning = Some(warning.clone());
            format!("status=degraded scope={scope} error={warning}")
        };
        if self.last_persistence_event.as_deref() != Some(event.as_str()) {
            self.last_persistence_event = Some(event.clone());
            self.persistence_event = Some(event);
        }
    }
}

/// Open a TXT fanfic as one continuous chapter.
fn open_txt_fanfic_session(
    book: &ReaderBook,
    encoding: TextEncoding,
    layout: ReaderLayout,
    requested: Option<&ReaderLocation>,
) -> Result<ReaderSession, String> {
    let mut bytes = Vec::new();
    File::open(&book.path)
        .and_then(|file| {
            file.take(EPUB_REFLOW_TEXT_LIMIT as u64)
                .read_to_end(&mut bytes)
        })
        .map_err(|error| format!("Open failed: {error}"))?;
    let raw: String = match encoding {
        TextEncoding::Windows1252 => bytes
            .iter()
            .map(|byte| decode_windows_1252(*byte))
            .collect(),
        TextEncoding::Utf8 | TextEncoding::Utf8Bom => String::from_utf8_lossy(&bytes).into_owned(),
    };
    drop(bytes);
    let meta = book
        .ao3
        .clone()
        .unwrap_or_else(|| clean_ao3_meta(text_ao3_meta(&raw)));
    // A TXT work has no chapters: render it as chapter 1 of 1 so the
    // header, meta box and closing notes all appear.
    let (ao3_scroll_lines, fanfic_text) =
        build_ao3_chapter_scroll_stream(&book.title, &meta, "", 1, 1, &raw, true, true);
    let mut session = ReaderSession {
        book: book.clone(),
        encoding,
        epub_document: None,
        layout,
        current_page: 0,
        page_number_base: 0,
        page_offsets: vec![0],
        indexed_through: book.size_bytes,
        index_complete: true,
        cache: Vec::new(),
        epub_chapter_pages: Vec::new(),
        is_fanfic: true,
        scroll_line: 0,
        ao3_scroll_lines,
        fanfic_text,
        current_chapter_idx: 0,
    };
    if let Some(saved) = requested {
        session.restore_fanfic_line(saved);
    }
    Ok(session)
}

/// Word-wrap story prose into `text`, adding one line range per wrapped line.
fn push_prose(lines: &mut Vec<Ao3ScrollLine>, text: &mut String, raw: &str, max_chars: usize) {
    for raw_line in raw.lines() {
        if lines.len() >= MAX_FANFIC_SCROLL_LINES {
            return;
        }
        if raw_line.trim().is_empty() {
            if lines.last() != Some(&Ao3ScrollLine::Blank) {
                lines.push(Ao3ScrollLine::Blank);
            }
            continue;
        }
        // Sanitized text is ASCII, so byte and character counts agree.
        let cleaned = sanitize_ascii_line(raw_line);
        let mut start = text.len();
        for word in cleaned.split_ascii_whitespace() {
            let mut word = word;
            loop {
                let used = text.len() - start;
                if used > 0 && used + 1 + word.len() > max_chars {
                    lines.push(Ao3ScrollLine::BodyProse {
                        start,
                        end: text.len(),
                        paragraph_end: false,
                    });
                    start = text.len();
                    continue;
                }
                if used > 0 {
                    text.push(' ');
                }
                // Only words longer than a whole line are split.
                let (head, tail) = word.split_at(word.len().min(max_chars));
                text.push_str(head);
                if tail.is_empty() {
                    break;
                }
                word = tail;
            }
        }
        if text.len() > start {
            lines.push(Ao3ScrollLine::BodyProse {
                start,
                end: text.len(),
                paragraph_end: true,
            });
        }
    }
}

/// Lightweight inline normalizer for smart quotes and dashes without Vec<(char, u64)> allocation.
fn sanitize_ascii_line(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{00AB}' | '\u{00BB}' => out.push('"'),
            '\u{2018}' | '\u{2019}' | '\u{201A}' => out.push('\''),
            '\u{2014}' => out.push_str("--"),
            '\u{2013}' => out.push('-'),
            '\u{2026}' => out.push_str("..."),
            '\u{00A0}' | '\t' => out.push(' '),
            'é' | 'è' | 'ê' | 'ë' | 'É' | 'È' | 'Ê' | 'Ë' => out.push('e'),
            'à' | 'á' | 'â' | 'ä' | 'À' | 'Á' | 'Â' | 'Ä' => out.push('a'),
            'ç' | 'Ç' => out.push('c'),
            'ï' | 'î' | 'í' | 'ì' | 'Ï' | 'Î' | 'Í' | 'Ì' => out.push('i'),
            'ô' | 'ö' | 'ó' | 'ò' | 'Ô' | 'Ö' | 'Ó' | 'Ò' => out.push('o'),
            'ù' | 'û' | 'ü' | 'ú' | 'Ù' | 'Û' | 'Ü' | 'Ú' => out.push('u'),
            'ñ' | 'Ñ' => out.push('n'),
            c if c.is_ascii_graphic() || c == ' ' => out.push(c),
            _ => {}
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn build_ao3_chapter_scroll_stream(
    title: &str,
    meta: &EpubAo3Meta,
    chapter_label: &str,
    chapter_num: usize,
    total_chapters: usize,
    chapter_text: &str,
    is_first_chapter: bool,
    is_last_chapter: bool,
) -> (Vec<Ao3ScrollLine>, String) {
    use Ao3ScrollLine::*;
    let mut s = Vec::new();
    let mut text = String::with_capacity(chapter_text.len());

    // 1. AO3 Header & Action Bar (Shown at the top of every chapter)
    s.push(TopBanner);
    s.push(NavBar);
    s.push(ActionButtons);
    s.push(MetaBoxTop);

    // 2. Strictly ONLY Rating:, Fandom:, and Character: in the Meta Box
    let fields = [
        ("Rating:", meta.rating_text.as_str()),
        ("Fandom:", meta.fandoms.as_str()),
        ("Character:", meta.characters.as_str()),
    ];
    for (label, val) in fields {
        s.push(MetaLabel(label.into(), false));
        for wrapped in wrap_plain_str(val, 48) {
            s.push(MetaValue(wrapped, false));
        }
    }
    s.push(MetaBoxBottom);
    s.push(Blank);

    // 3. Georgia Title & Author
    for t_line in wrap_plain_str(title, 26) {
        s.push(WorkTitle(t_line));
    }
    s.push(WorkAuthor(meta.author.clone()));
    s.push(Blank);

    // 4. Summary (Shown on Chapter 1 before the chapter heading)
    if is_first_chapter && !meta.summary.is_empty() {
        s.push(SectionHeader("Summary:".into()));
        push_prose(&mut s, &mut text, &meta.summary, FANFIC_CHARS_PER_LINE);
        s.push(Blank);
    }

    // 5. Chapter Heading + Current Chapter Prose
    let heading = if chapter_label.trim().is_empty() {
        format!("Chapter {chapter_num}/{total_chapters}")
    } else {
        format!("Ch {chapter_num}/{total_chapters}: {chapter_label}")
    };
    s.push(ChapterHeading(heading));
    s.push(Blank);
    push_prose(&mut s, &mut text, chapter_text, FANFIC_CHARS_PER_LINE);

    // 6. Notes: Placed at the bottom of the final chapter (or a next-chapter prompt on earlier chapters)
    s.push(Blank);
    if is_last_chapter {
        s.push(SectionHeader("Notes:".into()));
        let notes_content = if meta.notes.is_empty() {
            "End of work."
        } else {
            meta.notes.as_str()
        };
        push_prose(&mut s, &mut text, notes_content, FANFIC_CHARS_PER_LINE);
    } else {
        s.push(SectionHeader(format!(
            "--- End of Chapter {chapter_num} (Press DOWN for Chapter {}) ---",
            chapter_num + 1
        )));
    }
    s.push(Blank);

    (s, text)
}

fn wrap_plain_str(input: &str, max_chars: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    for word in input.split_whitespace() {
        if current.is_empty() {
            current.push_str(word);
        } else if current.chars().count() + 1 + word.chars().count() <= max_chars {
            current.push(' ');
            current.push_str(word);
        } else {
            out.push(current);
            current = word.to_string();
        }
    }
    if !current.is_empty() {
        out.push(current);
    }
    if out.is_empty() {
        out.push("-".into());
    }
    out
}

/// Scan one bounded Reader library[cite: 5].
pub fn scan_txt_library(root: impl AsRef<Path>) -> Result<Vec<ReaderBook>, String> {
    scan_library(root, &[], false)
}

/// Scan a folder, reusing titles of unchanged files from the previous scan.
fn scan_library(
    root: impl AsRef<Path>,
    known: &[ReaderBook],
    fanfic: bool,
) -> Result<Vec<ReaderBook>, String> {
    let root = root.as_ref();
    let mut books = Vec::new();
    let entries =
        fs::read_dir(root).map_err(|error| format!("Books folder unavailable: {error}"))?;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(format) = book_format_from_path(&path) else {
            continue;
        };
        let metadata = fs::metadata(&path).ok();
        let size_bytes = metadata.as_ref().map_or(0, |meta| meta.len());
        let modified_seconds = metadata
            .and_then(|meta| meta.modified().ok())
            .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |duration| duration.as_secs());
        let fallback_title = path
            .file_stem()
            .and_then(|value| value.to_str())
            .unwrap_or("Untitled book")
            .to_string();
        let path_text = path.to_string_lossy().into_owned();
        let unchanged = known.iter().find(|book| {
            book.path == path_text
                && book.size_bytes == size_bytes
                && book.modified_seconds == modified_seconds
        });
        let (title, ao3) = if let Some(book) = unchanged {
            (book.title.clone(), book.ao3.clone())
        } else {
            let (title, ao3) = read_book_details(&path, format, fanfic);
            (display_title(&title, &fallback_title), ao3)
        };
        books.push(ReaderBook {
            path: path_text,
            title,
            format,
            size_bytes,
            modified_seconds,
            ao3,
        });
        if books.len() >= READER_LIBRARY_LIMIT {
            break;
        }
    }
    books.sort_by(|left, right| left.title.to_lowercase().cmp(&right.title.to_lowercase()));
    Ok(books)
}

/// Scan the `/RUSTMIX/BOOKS/FANFIC` subfolder, reading each work's details but
/// not its story text.
pub fn scan_fanfic_library(root: impl AsRef<Path>) -> Result<Vec<ReaderBook>, String> {
    scan_library(root, &[], true)
}

/// Embedded title, and AO3 details for Fanfic. Both are blank if unreadable.
fn read_book_details(
    path: &Path,
    format: BookFormat,
    fanfic: bool,
) -> (String, Option<EpubAo3Meta>) {
    let details = match format {
        BookFormat::Text => {
            let head = read_txt_head(path);
            Ok((txt_title(&head).unwrap_or_default(), text_ao3_meta(&head)))
        }
        BookFormat::Epub if fanfic => read_epub_ao3_on_worker(path).map(|(title, mut meta)| {
            // Cards show only the start of the summary and no notes. Opening the
            // work reads both again.
            meta.summary = meta.summary.chars().take(400).collect();
            meta.notes.clear();
            (title, meta)
        }),
        BookFormat::Epub => {
            read_epub_title_on_worker(path).map(|title| (title, EpubAo3Meta::default()))
        }
    };
    let (title, meta) = details.unwrap_or_else(|error| {
        log::warn!(
            "rustmix-wave=reader-library-title status=fallback path={} error={error}",
            path.display()
        );
        Default::default()
    });
    (title, fanfic.then(|| clean_ao3_meta(meta)))
}

/// Keep only what the fonts can draw in the details shown on one line.
fn clean_ao3_meta(mut meta: EpubAo3Meta) -> EpubAo3Meta {
    let unknown = EpubAo3Meta::default();
    for (field, fallback) in [
        (&mut meta.author, &unknown.author),
        (&mut meta.rating_text, &unknown.rating_text),
        (&mut meta.fandoms, &unknown.fandoms),
        (&mut meta.characters, &unknown.characters),
        (&mut meta.warning_text, &unknown.warning_text),
        (&mut meta.relationships, &unknown.relationships),
        (&mut meta.additional_tags, &unknown.additional_tags),
        (&mut meta.summary, &unknown.summary),
    ] {
        // Fandoms are often "original name | English name".
        let clean = display_title(field, "");
        let clean = clean.trim_start_matches(['|', ' ', ',']);
        *field = if clean.is_empty() {
            fallback.clone()
        } else {
            clean.to_string()
        };
    }
    meta
}

/// Title in characters the fonts can draw, or `fallback` when nothing is left.
fn display_title(title: &str, fallback: &str) -> String {
    let clean = sanitize_ascii_line(title);
    let clean = clean.split_whitespace().collect::<Vec<_>>().join(" ");
    if clean.is_empty() {
        fallback.to_string()
    } else {
        clean
    }
}

/// First few KB of a TXT file, where details lines are.
fn read_txt_head(path: &Path) -> String {
    let mut bytes = Vec::new();
    if let Ok(file) = File::open(path) {
        let _ = file.take(4096).read_to_end(&mut bytes);
    }
    let text = String::from_utf8_lossy(&bytes);
    text.trim_start_matches('\u{FEFF}').to_string()
}

/// The `Title:` line that Project Gutenberg style TXT files start with.
fn txt_title(head: &str) -> Option<String> {
    head.lines()
        .find_map(|line| {
            let line = line.trim();
            line.get(..6)
                .filter(|label| label.eq_ignore_ascii_case("title:"))
                .map(|_| line[6..].trim().to_string())
        })
        .filter(|title| !title.is_empty())
}

#[must_use]
pub fn book_format_from_path(path: &Path) -> Option<BookFormat> {
    let extension = path.extension()?.to_str()?.to_ascii_lowercase();
    match extension.as_str() {
        "txt" => Some(BookFormat::Text),
        "epub" | "epu" => Some(BookFormat::Epub),
        _ => None,
    }
}

pub fn detect_txt_encoding(path: impl AsRef<Path>) -> Result<TextEncoding, String> {
    let mut file = File::open(path.as_ref()).map_err(|error| format!("Open failed: {error}"))?;
    let mut sample = vec![0_u8; 4096];
    let read = file
        .read(&mut sample)
        .map_err(|error| format!("Read failed: {error}"))?;
    sample.truncate(read);
    if sample.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return Ok(TextEncoding::Utf8Bom);
    }
    match std::str::from_utf8(&sample) {
        Ok(_) => Ok(TextEncoding::Utf8),
        Err(error) if error.error_len().is_none() => Ok(TextEncoding::Utf8),
        Err(_) => Ok(TextEncoding::Windows1252),
    }
}

fn read_reader_page(
    book: &ReaderBook,
    encoding: TextEncoding,
    layout: ReaderLayout,
    epub_document: Option<&EpubDocument>,
    byte_offset: u64,
    page_index: usize,
) -> Result<ReaderCachedPage, String> {
    match book.format {
        BookFormat::Text => read_txt_page(book, encoding, layout, byte_offset, page_index),
        BookFormat::Epub => read_epub_page(
            epub_document.ok_or_else(|| "EPUB document is unavailable".to_string())?,
            layout,
            byte_offset,
            page_index,
        ),
    }
}

fn epub_chapter_starts(document: &EpubDocument) -> Vec<ReaderEpubChapterPages> {
    document
        .chapters
        .iter()
        .map(|chapter| ReaderEpubChapterPages {
            chapter_number: chapter.number,
            text_offset: chapter.text_offset,
            text_end_offset: chapter.text_end_offset,
            page_offsets: vec![chapter.text_offset],
            indexed: false,
        })
        .collect()
}

fn chapter_index_for_offset(chapters: &[ReaderEpubChapterPages], offset: u64) -> usize {
    chapters
        .partition_point(|chapter| chapter.text_offset <= offset)
        .saturating_sub(1)
}

/// Find every page start in one chapter, pausing so the idle task can run.
fn index_epub_chapter(
    document: &EpubDocument,
    layout: ReaderLayout,
    chapter: &ReaderEpubChapterPages,
) -> Result<Vec<u64>, String> {
    let mut page_offsets = vec![chapter.text_offset];
    let mut offset = chapter.text_offset;
    while offset < chapter.text_end_offset {
        let page = read_epub_page_until(document, layout, offset, 0, chapter.text_end_offset)?;
        if page.next_byte_offset <= offset {
            return Err(format!(
                "EPUB chapter {} pagination did not advance",
                chapter.chapter_number
            ));
        }
        offset = page.next_byte_offset;
        if offset < chapter.text_end_offset {
            page_offsets.push(offset);
        }
        if page_offsets.len() % READER_EPUB_INDEX_YIELD_EVERY_PAGES == 0 {
            std::thread::sleep(Duration::from_millis(READER_EPUB_INDEX_YIELD_MILLIS));
        }
    }
    log::info!(
        "rustmix-wave=epub-chapter-index status=completed chapter={} pages={}",
        chapter.chapter_number,
        page_offsets.len()
    );
    Ok(page_offsets)
}

fn read_epub_page(
    document: &EpubDocument,
    layout: ReaderLayout,
    byte_offset: u64,
    page_index: usize,
) -> Result<ReaderCachedPage, String> {
    let chapter_end = document
        .chapter_for_offset(byte_offset)
        .map_or(document.text_size_bytes(), |chapter| {
            chapter.text_end_offset
        });
    read_epub_page_until(document, layout, byte_offset, page_index, chapter_end)
}

fn read_epub_page_until(
    document: &EpubDocument,
    layout: ReaderLayout,
    byte_offset: u64,
    page_index: usize,
    text_end_offset: u64,
) -> Result<ReaderCachedPage, String> {
    let start = usize::try_from(byte_offset)
        .map_err(|_| "EPUB byte offset exceeds platform range".to_string())?
        .min(document.text.len());
    let bounded_end = usize::try_from(text_end_offset)
        .map_err(|_| "EPUB chapter end exceeds platform range".to_string())?
        .min(document.text.len());
    let bytes = document.text.as_bytes();
    let start = next_utf8_boundary(bytes, start);
    // Decode little more than one page; widen only if that did not fill it.
    let mut window = layout.chars_per_line * layout.lines_per_page * 3 / 2 + 256;
    let (lines, consumed) = loop {
        let end = start.saturating_add(window).min(bounded_end);
        let end = previous_utf8_boundary(bytes, end).max(start);
        let decoded = decode_with_offsets(&bytes[start..end], TextEncoding::Utf8, start as u64);
        let (lines, consumed) = paginate_decoded(&normalize_decoded(&decoded), layout);
        if lines.len() >= layout.lines_per_page || end >= bounded_end {
            break (lines, consumed);
        }
        window = window.saturating_mul(2);
    };
    let next_byte_offset = consumed.max(start as u64).min(text_end_offset);
    Ok(ReaderCachedPage {
        page_index,
        byte_offset: start as u64,
        next_byte_offset,
        lines,
    })
}

fn next_utf8_boundary(bytes: &[u8], mut offset: usize) -> usize {
    while offset < bytes.len() && offset > 0 && bytes[offset] & 0xC0 == 0x80 {
        offset += 1;
    }
    offset.min(bytes.len())
}

fn previous_utf8_boundary(bytes: &[u8], mut offset: usize) -> usize {
    offset = offset.min(bytes.len());
    while offset > 0 && offset < bytes.len() && bytes[offset] & 0xC0 == 0x80 {
        offset -= 1;
    }
    offset
}

fn read_txt_page(
    book: &ReaderBook,
    encoding: TextEncoding,
    layout: ReaderLayout,
    byte_offset: u64,
    page_index: usize,
) -> Result<ReaderCachedPage, String> {
    let mut file = File::open(&book.path).map_err(|error| format!("Open failed: {error}"))?;
    file.seek(SeekFrom::Start(byte_offset))
        .map_err(|error| format!("Seek failed: {error}"))?;
    let mut bytes = vec![0_u8; READER_PAGE_READ_BYTES];
    let read = file
        .read(&mut bytes)
        .map_err(|error| format!("Read failed: {error}"))?;
    bytes.truncate(read);
    let skip_bom = byte_offset == 0 && bytes.starts_with(&[0xEF, 0xBB, 0xBF]);
    let base = byte_offset + if skip_bom { 3 } else { 0 };
    let decoded = decode_with_offsets(&bytes[if skip_bom { 3 } else { 0 }..], encoding, base);
    let normalized = normalize_decoded(&decoded);
    let (lines, consumed) = paginate_decoded(&normalized, layout);
    let next_byte_offset = consumed.max(base).min(book.size_bytes);
    Ok(ReaderCachedPage {
        page_index,
        byte_offset,
        next_byte_offset,
        lines,
    })
}

fn decode_with_offsets(bytes: &[u8], encoding: TextEncoding, base: u64) -> Vec<(char, u64)> {
    match encoding {
        TextEncoding::Windows1252 => bytes
            .iter()
            .enumerate()
            .map(|(index, byte)| (decode_windows_1252(*byte), base + index as u64 + 1))
            .collect(),
        TextEncoding::Utf8 | TextEncoding::Utf8Bom => {
            let mut decoded = Vec::with_capacity(bytes.len());
            let mut start = 0;
            while start < bytes.len() {
                let (valid, invalid) = match std::str::from_utf8(&bytes[start..]) {
                    Ok(_) => (bytes.len() - start, Some(0)),
                    Err(error) => (error.valid_up_to(), error.error_len()),
                };
                let text = std::str::from_utf8(&bytes[start..start + valid]).unwrap_or("");
                decoded.extend(text.char_indices().map(|(index, character)| {
                    let next = start + index + character.len_utf8();
                    (character, base + next as u64)
                }));
                start += valid;
                match invalid {
                    // A character cut off by the read window belongs to the next page.
                    None => break,
                    // Skip a damaged byte instead of ending the book there.
                    Some(length) if length > 0 => {
                        start += length;
                        decoded.push(('\u{FFFD}', base + start as u64));
                    }
                    Some(_) => {}
                }
            }
            decoded
        }
    }
}

fn normalize_decoded(decoded: &[(char, u64)]) -> Vec<(char, u64)> {
    let mut normalized = Vec::new();
    for (index, (character, next_offset)) in decoded.iter().copied().enumerate() {
        if character == '_' {
            let previous = index
                .checked_sub(1)
                .and_then(|value| decoded.get(value))
                .map(|value| value.0);
            let next = decoded.get(index + 1).map(|value| value.0);
            let word_internal =
                previous.is_some_and(is_word_character) && next.is_some_and(is_word_character);
            let repeated_separator = previous == Some('_') || next == Some('_');

            if !word_internal && !repeated_separator {
                continue;
            }
        }
        push_normalized_character(&mut normalized, character, next_offset);
    }
    normalized
}

fn push_normalized_character(output: &mut Vec<(char, u64)>, character: char, next_offset: u64) {
    let replacement: &str = match character {
        '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{00AB}' | '\u{00BB}' => "\"",
        '\u{2018}' | '\u{2019}' | '\u{201A}' => "'",
        '\u{2014}' => "--",
        '\u{2013}' => "-",
        '\u{2026}' => "...",
        '\u{00A0}' => " ",
        'é' | 'è' | 'ê' | 'ë' | 'É' | 'È' | 'Ê' | 'Ë' => "e",
        'à' | 'á' | 'â' | 'ä' | 'À' | 'Á' | 'Â' | 'Ä' => "a",
        'ç' | 'Ç' => "c",
        'ï' | 'î' | 'í' | 'ì' | 'Ï' | 'Î' | 'Í' | 'Ì' => "i",
        'ô' | 'ö' | 'ó' | 'ò' | 'Ô' | 'Ö' | 'Ó' | 'Ò' => "o",
        'ù' | 'û' | 'ü' | 'ú' | 'Ù' | 'Û' | 'Ü' | 'Ú' => "u",
        'ñ' | 'Ñ' => "n",
        value
            if value == '\n'
                || value == '\r'
                || value == '\t'
                || value.is_ascii_graphic()
                || value == ' ' =>
        {
            output.push((value, next_offset));
            return;
        }
        _ => "?",
    };
    for value in replacement.chars() {
        output.push((value, next_offset));
    }
}

fn is_word_character(character: char) -> bool {
    character.is_alphanumeric()
}

fn paginate_decoded(decoded: &[(char, u64)], layout: ReaderLayout) -> (Vec<ReaderPageLine>, u64) {
    let wrapped = wrap_decoded(decoded, layout.chars_per_line, layout.lines_per_page);
    let consumed = wrapped.last().map_or(0, |(_, end)| *end);
    (
        wrapped.into_iter().map(|(line, _)| line).collect(),
        consumed,
    )
}

/// Wrap at word boundaries, returning each line with the offset that follows it.
/// Only a word longer than a whole line is split.
fn wrap_decoded(
    decoded: &[(char, u64)],
    max_chars: usize,
    max_lines: usize,
) -> Vec<(ReaderPageLine, u64)> {
    let mut lines: Vec<(ReaderPageLine, u64)> = Vec::new();
    let mut line = String::new();
    let mut count = 0_usize;
    // Byte position of the last space in `line`, and the offset just after it.
    let mut last_space: Option<(usize, u64)> = None;
    let mut consumed = decoded
        .first()
        .map_or(0, |(_, offset)| offset.saturating_sub(1));
    for (character, next_offset) in decoded.iter().copied() {
        if character == '\r' {
            continue;
        }
        if character == '\n' {
            let text = core::mem::take(&mut line);
            lines.push((
                ReaderPageLine {
                    text,
                    paragraph_end: true,
                },
                next_offset,
            ));
            count = 0;
            last_space = None;
        } else if character.is_whitespace() || character.is_control() {
            if line.is_empty() || line.ends_with(' ') {
                // Leading and repeated spaces are dropped.
            } else if count >= max_chars {
                lines.push((
                    ReaderPageLine {
                        text: core::mem::take(&mut line),
                        paragraph_end: false,
                    },
                    next_offset,
                ));
                count = 0;
                last_space = None;
            } else {
                last_space = Some((line.len(), next_offset));
                line.push(' ');
                count += 1;
            }
        } else {
            if count >= max_chars {
                let (rest, end) = match last_space.take() {
                    Some((space, end)) => {
                        let rest = line.split_off(space + 1);
                        line.truncate(space);
                        (rest, end)
                    }
                    None => (String::new(), consumed),
                };
                lines.push((
                    ReaderPageLine {
                        text: core::mem::replace(&mut line, rest),
                        paragraph_end: false,
                    },
                    end,
                ));
                if lines.len() >= max_lines {
                    return lines;
                }
                count = line.chars().count();
            }
            line.push(character);
            count += 1;
        }
        consumed = next_offset;
        if lines.len() >= max_lines {
            return lines;
        }
    }
    if !line.is_empty() || lines.is_empty() {
        lines.push((
            ReaderPageLine {
                text: line,
                paragraph_end: true,
            },
            consumed,
        ));
    } else if let Some(last) = lines.last_mut() {
        last.1 = consumed;
    }
    lines
}

/// Find where the page ending at `offset` starts, by wrapping the text before it.
fn previous_txt_page_offset(
    book: &ReaderBook,
    encoding: TextEncoding,
    layout: ReaderLayout,
    offset: u64,
) -> Result<u64, String> {
    let window = (layout.chars_per_line * layout.lines_per_page * 6 + 512) as u64;
    let start = offset.saturating_sub(window);
    let mut file = File::open(&book.path).map_err(|error| format!("Open failed: {error}"))?;
    file.seek(SeekFrom::Start(start))
        .map_err(|error| format!("Seek failed: {error}"))?;
    let mut bytes = Vec::new();
    file.take(offset - start)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("Read failed: {error}"))?;
    // Begin at a paragraph, or failing that a word, so lines wrap as they do
    // when reading forward.
    let skip = if start == 0 {
        if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
            3
        } else {
            0
        }
    } else {
        let half = &bytes[..bytes.len() / 2];
        half.iter()
            .position(|byte| *byte == b'\n')
            .or_else(|| half.iter().position(|byte| *byte == b' '))
            .map_or_else(|| next_utf8_boundary(&bytes, 1), |index| index + 1)
    };
    let base = start + skip as u64;
    let decoded = decode_with_offsets(&bytes[skip..], encoding, base);
    let lines = wrap_decoded(
        &normalize_decoded(&decoded),
        layout.chars_per_line,
        usize::MAX,
    );
    let first = lines.len().saturating_sub(layout.lines_per_page);
    if first == 0 {
        return Ok(if start == 0 { 0 } else { base });
    }
    Ok(lines[first - 1].1.min(offset - 1))
}

fn decode_windows_1252(byte: u8) -> char {
    match byte {
        0x80 => '€',
        0x82 => '‚',
        0x83 => 'ƒ',
        0x84 => '„',
        0x85 => '…',
        0x86 => '†',
        0x87 => '‡',
        0x88 => 'ˆ',
        0x89 => '‰',
        0x8A => 'Š',
        0x8B => '‹',
        0x8C => 'Œ',
        0x8E => 'Ž',
        0x91 => '‘',
        0x92 => '’',
        0x93 => '“',
        0x94 => '”',
        0x95 => '•',
        0x96 => '–',
        0x97 => '—',
        0x98 => '˜',
        0x99 => '™',
        0x9A => 'š',
        0x9B => '›',
        0x9C => 'œ',
        0x9E => 'ž',
        0x9F => 'Ÿ',
        value => char::from(value),
    }
}

fn book_fingerprint(book: &ReaderBook, layout: ReaderLayout) -> u64 {
    let mut hash = CACHE_FNV_OFFSET;
    fn feed(hash: &mut u64, bytes: &[u8]) {
        for byte in bytes {
            *hash ^= u64::from(*byte);
            *hash = hash.wrapping_mul(CACHE_FNV_PRIME);
        }
    }
    feed(&mut hash, book.path.as_bytes());
    feed(&mut hash, &book.size_bytes.to_le_bytes());
    feed(&mut hash, &book.modified_seconds.to_le_bytes());
    feed(&mut hash, book.format.marker().as_bytes());
    feed(&mut hash, &layout.lines_per_page.to_le_bytes());
    feed(&mut hash, &layout.chars_per_line.to_le_bytes());
    feed(&mut hash, layout.orientation.marker().as_bytes());
    feed(&mut hash, layout.font_size.marker().as_bytes());
    feed(&mut hash, layout.book_font.marker().as_bytes());
    feed(&mut hash, layout.paragraph_alignment.marker().as_bytes());
    feed(&mut hash, READER_CACHE_VERSION.as_bytes());
    hash
}

fn serialize_location(location: &ReaderLocation) -> String {
    format!(
        "version={}\npath={}\ntitle={}\nformat={}\nsize={}\nmodified={}\npage={}\noffset={}\nchapter={}\nchapter_page={}\nchapter_pages={}\n",
        READER_PERSISTENCE_VERSION,
        escape_field(&location.path),
        escape_field(&location.title),
        location.format.marker(),
        location.size_bytes,
        location.modified_seconds,
        location.page_index,
        location.byte_offset,
        optional_usize(location.epub_chapter.as_ref().map(|chapter| chapter.chapter_number)),
        optional_usize(location.epub_chapter.as_ref().map(|chapter| chapter.page_number)),
        optional_usize(location.epub_chapter.as_ref().map(|chapter| chapter.page_count))
    )
}

fn parse_location_record(text: &str) -> Result<ReaderLocation, String> {
    let mut version = None;
    let mut path = None;
    let mut title = None;
    let mut format = None;
    let mut size = None;
    let mut modified = None;
    let mut page = None;
    let mut offset = None;
    let mut chapter = None;
    let mut chapter_page = None;
    let mut chapter_pages = None;
    for line in text.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        match key {
            "version" => version = Some(value),
            "path" => path = Some(unescape_field(value)?),
            "title" => title = Some(unescape_field(value)?),
            "format" => format = BookFormat::parse(value),
            "size" => size = value.parse().ok(),
            "modified" => modified = value.parse().ok(),
            "page" => page = value.parse().ok(),
            "offset" => offset = value.parse().ok(),
            "chapter" => chapter = parse_optional_usize(value),
            "chapter_page" => chapter_page = parse_optional_usize(value),
            "chapter_pages" => chapter_pages = parse_optional_usize(value),
            _ => {}
        }
    }
    if version != Some(READER_PERSISTENCE_VERSION) {
        return Err("unsupported persistence version".into());
    }
    Ok(ReaderLocation {
        path: path.ok_or_else(|| "missing path".to_string())?,
        title: title.ok_or_else(|| "missing title".to_string())?,
        format: format.ok_or_else(|| "missing format".to_string())?,
        size_bytes: size.ok_or_else(|| "missing size".to_string())?,
        modified_seconds: modified.unwrap_or(0),
        page_index: page.ok_or_else(|| "missing page".to_string())?,
        byte_offset: offset.ok_or_else(|| "missing offset".to_string())?,
        epub_chapter: chapter_page_label(chapter, chapter_page, chapter_pages),
    })
}

fn serialize_location_list(locations: &[ReaderLocation]) -> String {
    let mut output = format!("version={}\n", READER_PERSISTENCE_VERSION);
    for location in locations {
        output.push_str("entry=");
        output.push_str(&serialize_location_fields(location));
        output.push('\n');
    }
    output
}

fn serialize_location_fields(location: &ReaderLocation) -> String {
    [
        escape_field(&location.path),
        escape_field(&location.title),
        location.format.marker().into(),
        location.size_bytes.to_string(),
        location.modified_seconds.to_string(),
        location.page_index.to_string(),
        location.byte_offset.to_string(),
        optional_usize(
            location
                .epub_chapter
                .as_ref()
                .map(|chapter| chapter.chapter_number),
        ),
        optional_usize(
            location
                .epub_chapter
                .as_ref()
                .map(|chapter| chapter.page_number),
        ),
        optional_usize(
            location
                .epub_chapter
                .as_ref()
                .map(|chapter| chapter.page_count),
        ),
    ]
    .join("\t")
}

fn parse_location_fields(value: &str) -> Result<ReaderLocation, String> {
    let fields = split_escaped_tabs(value)?;
    if fields.len() != 7 && fields.len() != 10 {
        return Err("invalid location field count".into());
    }
    let epub_chapter = if fields.len() == 10 {
        chapter_page_label(
            parse_optional_usize(&fields[7]),
            parse_optional_usize(&fields[8]),
            parse_optional_usize(&fields[9]),
        )
    } else {
        None
    };
    Ok(ReaderLocation {
        path: fields[0].clone(),
        title: fields[1].clone(),
        format: BookFormat::parse(&fields[2]).ok_or_else(|| "invalid format".to_string())?,
        size_bytes: fields[3].parse().map_err(|_| "invalid size".to_string())?,
        modified_seconds: fields[4]
            .parse()
            .map_err(|_| "invalid modified time".to_string())?,
        page_index: fields[5].parse().map_err(|_| "invalid page".to_string())?,
        byte_offset: fields[6]
            .parse()
            .map_err(|_| "invalid offset".to_string())?,
        epub_chapter,
    })
}

fn optional_usize(value: Option<usize>) -> String {
    value.map_or_else(String::new, |value| value.to_string())
}

fn parse_optional_usize(value: &str) -> Option<usize> {
    if value.is_empty() {
        None
    } else {
        value.parse().ok()
    }
}

fn chapter_page_label(
    chapter_number: Option<usize>,
    page_number: Option<usize>,
    page_count: Option<usize>,
) -> Option<ReaderChapterPageLabel> {
    Some(ReaderChapterPageLabel {
        chapter_number: chapter_number?,
        page_number: page_number?,
        page_count: page_count?,
    })
}

fn parse_location_list(text: &str, limit: usize) -> Result<Vec<ReaderLocation>, String> {
    let mut version = None;
    let mut output = Vec::new();
    for line in text.lines() {
        if let Some(value) = line.strip_prefix("version=") {
            version = Some(value);
        } else if let Some(value) = line.strip_prefix("entry=") {
            if output.len() < limit {
                output.push(parse_location_fields(value)?);
            }
        }
    }
    if version != Some(READER_PERSISTENCE_VERSION) {
        return Err("unsupported persistence version".into());
    }
    Ok(output)
}

fn serialize_anchor_cache(cache: &ReaderAnchorCache) -> String {
    let mut output = format!(
        "version={}\nfingerprint={:016X}\nbase_page={}\nindexed_through={}\ncomplete={}\n",
        READER_CACHE_VERSION,
        cache.fingerprint,
        cache.base_page,
        cache.indexed_through,
        cache.complete
    );
    for offset in cache.offsets.iter().take(READER_CACHE_OFFSET_LIMIT) {
        output.push_str(&format!("offset={offset}\n"));
    }
    output
}

fn parse_anchor_cache(
    text: &str,
    book: &ReaderBook,
    layout: ReaderLayout,
) -> Result<ReaderAnchorCache, String> {
    let mut version = None;
    let mut fingerprint = None;
    let mut base_page = None;
    let mut indexed_through: Option<u64> = None;
    let mut complete = None;
    let mut offsets = Vec::new();
    for line in text.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        match key {
            "version" => version = Some(value),
            "fingerprint" => fingerprint = u64::from_str_radix(value, 16).ok(),
            "base_page" => base_page = value.parse().ok(),
            "indexed_through" => indexed_through = value.parse().ok(),
            "complete" => complete = value.parse().ok(),
            "offset" if offsets.len() < READER_CACHE_OFFSET_LIMIT => {
                offsets.push(
                    value
                        .parse()
                        .map_err(|_| "invalid cache offset".to_string())?,
                );
            }
            _ => {}
        }
    }
    if version != Some(READER_CACHE_VERSION) {
        return Err("unsupported cache version".into());
    }
    let fingerprint = fingerprint.ok_or_else(|| "missing cache fingerprint".to_string())?;
    if fingerprint != book_fingerprint(book, layout) {
        return Err("cache fingerprint mismatch".into());
    }
    if offsets.is_empty() {
        return Err("cache contains no offsets".into());
    }
    if offsets.windows(2).any(|pair| pair[0] >= pair[1]) {
        return Err("cache offsets are not strictly increasing".into());
    }
    if offsets.iter().any(|offset| *offset > book.size_bytes) {
        return Err("cache offset exceeds book size".into());
    }
    Ok(ReaderAnchorCache {
        fingerprint,
        base_page: base_page.ok_or_else(|| "missing base page".to_string())?,
        offsets,
        indexed_through: indexed_through
            .ok_or_else(|| "missing indexed offset".to_string())?
            .min(book.size_bytes),
        complete: complete.ok_or_else(|| "missing complete flag".to_string())?,
    })
}

fn load_preferences(path: &Path) -> Result<Option<ReaderPreferences>, String> {
    load_with_backup(path, ReaderPreferences::parse)
}

fn load_location_record(path: &Path) -> Result<Option<ReaderLocation>, String> {
    load_with_backup(path, parse_location_record)
}

fn load_location_list(path: &Path, limit: usize) -> Result<Vec<ReaderLocation>, String> {
    load_with_backup(path, |text| parse_location_list(text, limit))
        .map(|value| value.unwrap_or_default())
}

fn load_anchor_cache(
    path: &Path,
    book: &ReaderBook,
    layout: ReaderLayout,
) -> Result<Option<ReaderAnchorCache>, String> {
    load_with_backup(path, |text| parse_anchor_cache(text, book, layout))
}

fn load_with_backup<T>(
    path: &Path,
    parser: impl Fn(&str) -> Result<T, String>,
) -> Result<Option<T>, String> {
    let backup = with_extension(path, "BAK");
    let mut errors = Vec::new();
    for candidate in [path.to_path_buf(), backup] {
        if !candidate.exists() {
            continue;
        }
        match fs::read_to_string(&candidate) {
            Ok(text) => match parser(&text) {
                Ok(value) => return Ok(Some(value)),
                Err(error) => errors.push(format!("{}: {error}", candidate.display())),
            },
            Err(error) => errors.push(format!("{}: {error}", candidate.display())),
        }
    }
    if errors.is_empty() {
        Ok(None)
    } else {
        Err(errors.join("; "))
    }
}

fn is_fat83_safe_file_name(path: &Path) -> bool {
    let Some(file_name) = path.file_name().and_then(|value| value.to_str()) else {
        return false;
    };
    let Some((stem, extension)) = file_name.rsplit_once('.') else {
        return false;
    };
    !stem.is_empty()
        && stem.len() <= 8
        && !extension.is_empty()
        && extension.len() <= 3
        && stem
            .bytes()
            .chain(extension.bytes())
            .all(|value| value.is_ascii_alphanumeric() || value == b'_')
}

fn atomic_replace_text(path: &Path, text: &str) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| "state path has no parent".to_string())?;
    fs::create_dir_all(parent).map_err(|error| format!("create {}: {error}", parent.display()))?;
    let temp = with_extension(path, "TMP");
    let backup = with_extension(path, "BAK");
    for candidate in [path, temp.as_path(), backup.as_path()] {
        if !is_fat83_safe_file_name(candidate) {
            return Err(format!(
                "Reader state filename is not FAT 8.3 safe: {}",
                candidate.display()
            ));
        }
    }
    let _ = fs::remove_file(&temp);
    let _ = fs::remove_file(&backup);
    {
        let mut file =
            File::create(&temp).map_err(|error| format!("create {}: {error}", temp.display()))?;
        file.write_all(text.as_bytes())
            .map_err(|error| format!("write {}: {error}", temp.display()))?;
        file.sync_all()
            .map_err(|error| format!("sync {}: {error}", temp.display()))?;
    }
    if path.exists() {
        fs::rename(path, &backup).map_err(|error| format!("backup {}: {error}", path.display()))?;
    }
    if let Err(error) = fs::rename(&temp, path) {
        if backup.exists() {
            let _ = fs::rename(&backup, path);
        }
        return Err(format!("replace {}: {error}", path.display()));
    }
    let _ = fs::remove_file(&backup);
    Ok(())
}

fn with_extension(path: &Path, extension: &str) -> PathBuf {
    let mut output = path.to_path_buf();
    output.set_extension(extension);
    output
}

fn escape_field(value: &str) -> String {
    let mut output = String::new();
    for character in value.chars() {
        match character {
            '\\' => output.push_str("\\\\"),
            '\t' => output.push_str("\\t"),
            '\n' => output.push_str("\\n"),
            '\r' => output.push_str("\\r"),
            value => output.push(value),
        }
    }
    output
}

fn unescape_field(value: &str) -> Result<String, String> {
    let mut output = String::new();
    let mut escaped = false;
    for character in value.chars() {
        if escaped {
            match character {
                '\\' => output.push('\\'),
                't' => output.push('\t'),
                'n' => output.push('\n'),
                'r' => output.push('\r'),
                _ => return Err("invalid escape sequence".into()),
            }
            escaped = false;
        } else if character == '\\' {
            escaped = true;
        } else {
            output.push(character);
        }
    }
    if escaped {
        return Err("trailing escape sequence".into());
    }
    Ok(output)
}

fn split_escaped_tabs(value: &str) -> Result<Vec<String>, String> {
    let mut output = Vec::new();
    let mut current = String::new();
    let mut escaped = false;
    for character in value.chars() {
        if escaped {
            current.push('\\');
            current.push(character);
            escaped = false;
        } else if character == '\\' {
            escaped = true;
        } else if character == '\t' {
            output.push(unescape_field(&current)?);
            current.clear();
        } else {
            current.push(character);
        }
    }
    if escaped {
        return Err("trailing escape sequence".into());
    }
    output.push(unescape_field(&current)?);
    Ok(output)
}

#[cfg(test)]
mod ao3_stream_tests {
    use super::{build_ao3_chapter_scroll_stream, Ao3ScrollLine};
    use crate::epub::EpubAo3Meta;

    #[test]
    fn ao3_header_and_meta_appear_on_every_chapter_while_summary_only_on_first() {
        let meta = EpubAo3Meta {
            author: "Author".into(),
            rating_text: "Teen And Up".into(),
            fandoms: "Test Fandom".into(),
            characters: "Character A".into(),
            summary: "Work summary text.".into(),
            ..EpubAo3Meta::default()
        };
        let prose = "Chapter body line.";

        let (ch1, _) = build_ao3_chapter_scroll_stream(
            "Sample Fic",
            &meta,
            "Chapter 1",
            1,
            2,
            prose,
            true,
            false,
        );
        let (ch2, _) = build_ao3_chapter_scroll_stream(
            "Sample Fic",
            &meta,
            "Chapter 2",
            2,
            2,
            prose,
            false,
            true,
        );

        for stream in [&ch1, &ch2] {
            assert!(stream.contains(&Ao3ScrollLine::TopBanner));
            assert!(stream.contains(&Ao3ScrollLine::NavBar));
            assert!(stream.contains(&Ao3ScrollLine::ActionButtons));
            assert!(stream.contains(&Ao3ScrollLine::MetaBoxTop));
            assert!(stream.contains(&Ao3ScrollLine::WorkTitle("Sample Fic".into())));
            assert!(stream.contains(&Ao3ScrollLine::WorkAuthor("Author".into())));
        }
        assert!(ch1.contains(&Ao3ScrollLine::SectionHeader("Summary:".into())));
        assert!(!ch2.contains(&Ao3ScrollLine::SectionHeader("Summary:".into())));
    }
}

#[cfg(test)]
mod position_tests {
    use super::*;
    use crate::epub::{tests::stored_zip, EpubDocument};

    fn temp_root(name: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("rustmix-reader-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("BOOKS/FANFIC")).unwrap();
        root
    }

    fn reader(root: &Path) -> ReaderUiState {
        let mut reader = ReaderUiState::with_roots(
            root.join("BOOKS").to_string_lossy(),
            root.join("READER").to_string_lossy(),
        );
        reader.load_persistent_state();
        reader
    }

    fn prose(tag: &str, words: usize) -> String {
        (0..words)
            .map(|index| format!("{tag}{index}{}", if index % 60 == 59 { "\n" } else { " " }))
            .collect()
    }

    /// Chapters of 900, 3 and 700 words: long, shorter than a page, long.
    fn write_epub(path: &Path) {
        let chapters: Vec<String> = [("alpha", 900), ("beta", 3), ("gamma", 700)]
            .iter()
            .map(|(tag, words)| format!("<html><body><p>{}</p></body></html>", prose(tag, *words)))
            .collect();
        let bytes = stored_zip(&[
            ("META-INF/container.xml", "<container><rootfiles><rootfile full-path='book.opf'/></rootfiles></container>"),
            ("book.opf", "<package><metadata><dc:title>Paged</dc:title></metadata><manifest><item id='c1' href='c1.xhtml'/><item id='c2' href='c2.xhtml'/><item id='c3' href='c3.xhtml'/></manifest><spine><itemref idref='c1'/><itemref idref='c2'/><itemref idref='c3'/></spine></package>"),
            ("c1.xhtml", &chapters[0]),
            ("c2.xhtml", &chapters[1]),
            ("c3.xhtml", &chapters[2]),
        ]);
        fs::write(path, bytes).unwrap();
    }

    fn finish_loading(reader: &mut ReaderUiState) {
        for _ in 0..20 {
            if reader.loading.is_none() {
                break;
            }
            assert_ne!(reader.tick(), ReaderTickOutcome::Failed);
        }
        assert!(reader.session.is_some());
    }

    fn open(reader: &mut ReaderUiState, path: &Path, format: BookFormat) {
        let path = path.to_string_lossy().into_owned();
        let resume = reader
            .positions
            .iter()
            .find(|entry| entry.path == path)
            .cloned();
        let book = ReaderBook {
            path,
            title: "Paged".into(),
            format,
            size_bytes: 0,
            modified_seconds: 0,
            ao3: None,
        };
        reader.request_open_book(book, resume);
        finish_loading(reader);
    }

    fn session(reader: &ReaderUiState) -> &ReaderSession {
        reader.session.as_ref().unwrap()
    }

    fn page_text(reader: &ReaderUiState) -> String {
        let page = session(reader).current_cached_page().unwrap();
        let lines: Vec<&str> = page.lines.iter().map(|line| line.text.trim()).collect();
        lines.join(" ")
    }

    /// Page forward to the end, returning every page.
    fn read_through(reader: &mut ReaderUiState) -> Vec<String> {
        let mut pages = vec![page_text(reader)];
        for _ in 0..2000 {
            let before = session(reader).current_location();
            reader.next_page();
            if session(reader).current_location() == before {
                return pages;
            }
            pages.push(page_text(reader));
        }
        panic!("paging did not reach the end");
    }

    fn words(text: &str) -> Vec<String> {
        text.split_whitespace().map(str::to_owned).collect()
    }

    fn all_words() -> Vec<String> {
        words(&[prose("alpha", 900), prose("beta", 3), prose("gamma", 700)].join(" "))
    }

    #[test]
    fn library_opens_on_recent_once_something_was_read() {
        let root = temp_root("tab");
        assert_eq!(ReaderLibraryTab::default(), ReaderLibraryTab::Recent);
        let mut state = reader(&root);
        state.open_library();
        assert_eq!(state.library_tab, ReaderLibraryTab::Books);
        let path = root.join("BOOKS/A.TXT");
        fs::write(&path, prose("word", 50)).unwrap();
        open(&mut state, &path, BookFormat::Text);
        state.library_tab = ReaderLibraryTab::Files;
        state.open_library();
        assert_eq!(state.library_tab, ReaderLibraryTab::Recent);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn library_shows_real_titles_for_large_epubs_and_gutenberg_txt() {
        let root = temp_root("titles");
        let filler = "x".repeat(700 * 1024);
        let epub = stored_zip(&[
            ("filler.bin", &filler),
            ("META-INF/container.xml", "<container><rootfiles><rootfile full-path='OEBPS/book.opf'/></rootfiles></container>"),
            ("OEBPS/book.opf", "<package><metadata><dc:title>The Murder of Roger Ackroyd \u{2014} Poirot\u{2019}s Case</dc:title></metadata></package>"),
        ]);
        let title = "The Murder of Roger Ackroyd -- Poirot's Case";
        fs::write(root.join("BOOKS/MURDER~1.EPU"), &epub).unwrap();
        fs::write(root.join("BOOKS/FANFIC/FIC~1.EPU"), &epub).unwrap();
        fs::write(
            root.join("BOOKS/PRIDE~1.TXT"),
            "The Project Gutenberg eBook\r\n\r\nTitle: Pride and Prejudice\r\n",
        )
        .unwrap();
        fs::write(root.join("BOOKS/PLAIN.TXT"), "No header here.").unwrap();
        fs::write(root.join("BOOKS/BROKEN.EPU"), "not a zip").unwrap();
        let mut state = reader(&root);
        let path = state.books_root.clone();
        state.recent = vec![ReaderLocation {
            path: Path::new(&path)
                .join("MURDER~1.EPU")
                .to_string_lossy()
                .into_owned(),
            title: "MURDER~1".into(),
            format: BookFormat::Epub,
            size_bytes: 0,
            modified_seconds: 0,
            page_index: 0,
            byte_offset: 0,
            epub_chapter: None,
        }];
        // The second pass reuses the titles found by the first.
        for _ in 0..2 {
            state.refresh_library();
            let titles: Vec<&str> = state.books.iter().map(|book| book.title.as_str()).collect();
            assert_eq!(titles, ["BROKEN", "PLAIN", "Pride and Prejudice", title]);
            assert_eq!(state.fanfics[0].title, title);
            assert_eq!(state.recent[0].title, title);
        }
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn fanfic_cards_show_the_details_stored_in_each_work() {
        let root = temp_root("cards");
        let folder = root.join("BOOKS/FANFIC");
        let epub = stored_zip(&[
            ("META-INF/container.xml", "<container><rootfiles><rootfile full-path='content.opf'/></rootfiles></container>"),
            ("content.opf", "<package><metadata><dc:title>A Fic</dc:title><dc:creator opf:role='aut'>first_author</dc:creator><dc:creator>second</dc:creator><dc:subject>Fanworks</dc:subject><dc:description>&lt;p&gt;They meet.&lt;/p&gt;&lt;p&gt;Again.&lt;/p&gt;</dc:description></metadata><manifest><item id='p' href='A_split_000.xhtml'/><item id='c' href='A_split_001.xhtml'/></manifest><spine><itemref idref='p'/><itemref idref='c'/></spine></package>"),
            ("A_split_000.xhtml", "<html><body><h1>A Fic</h1><dl><dt>Rating:</dt><dd><a>Teen And Up Audiences</a></dd><dt>Archive Warning:</dt><dd><a>No Archive Warnings Apply</a></dd><dt>Category:</dt><dd><a>F/M</a></dd><dt>Fandom:</dt><dd><a>\u{546A}\u{8853} | Jujutsu Kaisen (Anime)</a></dd><dt>Relationship:</dt><dd><a>Gojo/Reader</a></dd><dt>Characters:</dt><dd><a>Gojo Satoru</a>, <a>Itadori Yuuji</a></dd><dt>Additional Tags:</dt><dd><a>Fluff</a>, <a>Slow Burn</a></dd><dt>Stats:</dt><dd>Published: 2023-02-01 Words: 12,345 Chapters: 3/3</dd></dl></body></html>"),
            ("A_split_001.xhtml", "<html><body><p>Story.</p></body></html>"),
        ]);
        fs::write(folder.join("A.EPU"), epub).unwrap();
        fs::write(
            folder.join("B.TXT"),
            "Title: B Fic\nAuthor: Someone\nFandom: Sherlock\n\nStory.",
        )
        .unwrap();
        fs::write(folder.join("C.TXT"), "Just a story.").unwrap();
        let mut state = reader(&root);
        for _ in 0..2 {
            state.refresh_library();
            let meta = |index: usize| state.fanfics[index].ao3.as_ref().unwrap();
            assert_eq!(state.fanfics[0].title, "A Fic");
            assert_eq!(meta(0).author, "first_author, second");
            assert_eq!(meta(0).rating_text, "Teen And Up Audiences");
            assert_eq!(meta(0).category_text, "F/M");
            assert_eq!(meta(0).fandoms, "Jujutsu Kaisen (Anime)");
            assert_eq!(meta(0).characters, "Gojo Satoru, Itadori Yuuji");
            assert_eq!(meta(0).additional_tags, "Fluff, Slow Burn");
            assert_eq!(meta(0).relationships, "Gojo/Reader");
            assert_eq!(meta(0).summary, "They meet. Again.");
            assert_eq!(meta(0).chapters, "3/3");
            assert_eq!(meta(0).words, "12,345");
            assert_eq!(state.fanfics[1].title, "B Fic");
            assert_eq!(meta(1).author, "Someone");
            assert_eq!(meta(1).fandoms, "Sherlock");
            assert_eq!(meta(2).author, "Unknown author");
            assert_eq!(meta(2).fandoms, "Not listed");
        }
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn epub_book_pages_through_every_word_and_back() {
        let root = temp_root("pages");
        let path = root.join("BOOKS/A.EPU");
        write_epub(&path);
        let mut state = reader(&root);
        open(&mut state, &path, BookFormat::Epub);
        let pages = read_through(&mut state);
        assert!(pages.len() > 10);
        assert_eq!(words(&pages.join(" ")), all_words());
        assert_eq!(session(&state).progress_percent(), 100);
        for expected in pages.iter().rev().skip(1) {
            state.previous_page();
            assert_eq!(&page_text(&state), expected);
        }
        assert!(session(&state).progress_percent() < 20);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn epub_book_reopens_on_every_page_after_restart() {
        let root = temp_root("resume");
        let path = root.join("BOOKS/A.EPU");
        write_epub(&path);
        let mut state = reader(&root);
        open(&mut state, &path, BookFormat::Epub);
        for _ in 0..12 {
            state.next_page();
            let (text, label) = (page_text(&state), session(&state).display_page_label());
            let mut restarted = reader(&root);
            assert!(restarted.request_continue());
            finish_loading(&mut restarted);
            assert_eq!(page_text(&restarted), text);
            assert_eq!(session(&restarted).display_page_label(), label);
        }
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn epub_toc_jump_can_page_back_into_the_previous_chapter() {
        let root = temp_root("toc");
        let path = root.join("BOOKS/A.EPU");
        write_epub(&path);
        let mut state = reader(&root);
        open(&mut state, &path, BookFormat::Epub);
        state.toc_selected = 2;
        assert!(state.open_selected_toc_entry());
        assert!(page_text(&state).starts_with("gamma0 "));
        state.previous_page();
        assert_eq!(page_text(&state), "beta0 beta1 beta2");
        state.previous_page();
        assert!(page_text(&state).ends_with("alpha899"));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn changing_the_font_keeps_a_book_a_book_and_its_place() {
        let root = temp_root("layout");
        let path = root.join("BOOKS/A.EPU");
        write_epub(&path);
        let mut state = reader(&root);
        open(&mut state, &path, BookFormat::Epub);
        for _ in 0..4 {
            state.next_page();
        }
        let first_word = words(&page_text(&state))[0].clone();
        state.preferences.font_size = BookFontSize::XLarge;
        assert!(state.request_layout_rebuild());
        finish_loading(&mut state);
        assert!(!session(&state).is_fanfic);
        assert!(words(&page_text(&state)).contains(&first_word));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn fanfic_reopens_on_every_line_after_restart() {
        let root = temp_root("fanfic");
        let path = root.join("BOOKS/FANFIC/A.EPU");
        write_epub(&path);
        let mut state = reader(&root);
        open(&mut state, &path, BookFormat::Epub);
        assert!(session(&state).is_fanfic);
        let mut chapters = std::collections::BTreeSet::new();
        for _ in 0..60 {
            state.next_page();
            let mut restarted = reader(&root);
            assert!(restarted.request_continue());
            finish_loading(&mut restarted);
            let (was, now) = (session(&state), session(&restarted));
            assert!(now.is_fanfic);
            assert_eq!(now.current_chapter_idx, was.current_chapter_idx);
            assert_eq!(now.scroll_line, was.scroll_line);
            chapters.insert(now.current_chapter_idx);
        }
        assert_eq!(chapters.len(), 3);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn long_fanfic_keeps_its_ending() {
        let root = temp_root("longfic");
        let path = root.join("BOOKS/FANFIC/A.TXT");
        fs::write(&path, format!("{}\nfinalword", prose("word", 40_000))).unwrap();
        let mut state = reader(&root);
        open(&mut state, &path, BookFormat::Text);
        let session = session(&state);
        assert!(session.ao3_scroll_lines.len() > 2500);
        assert!(session.fanfic_text.contains("finalword"));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn txt_book_reads_every_word_and_reopens_with_or_without_its_cache() {
        let root = temp_root("txt");
        let path = root.join("BOOKS/A.TXT");
        fs::write(&path, prose("word", 3000)).unwrap();
        let mut state = reader(&root);
        open(&mut state, &path, BookFormat::Text);
        for _ in 0..9 {
            state.next_page();
        }
        let text = page_text(&state);
        for drop_cache in [false, true] {
            if drop_cache {
                fs::remove_dir_all(root.join("READER").join("CACHE")).unwrap();
            }
            let mut restarted = reader(&root);
            assert!(restarted.request_continue());
            finish_loading(&mut restarted);
            assert_eq!(page_text(&restarted), text);
            // Back to the first word, then every word forward again.
            for _ in 0..40 {
                restarted.previous_page();
            }
            assert!(page_text(&restarted).starts_with("word0 "));
            assert_eq!(session(&restarted).current_absolute_page(), 0);
            let pages = read_through(&mut restarted);
            assert_eq!(words(&pages.join(" ")), words(&prose("word", 3000)));
            // Put the saved place back for the next round.
            open(&mut state, &path, BookFormat::Text);
            state.persist_current_session_best_effort();
            while page_text(&state) != text {
                state.previous_page();
            }
        }
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn replaced_file_keeps_its_place() {
        let root = temp_root("replaced");
        let path = root.join("BOOKS/A.TXT");
        fs::write(&path, prose("word", 3000)).unwrap();
        let mut state = reader(&root);
        open(&mut state, &path, BookFormat::Text);
        for _ in 0..5 {
            state.next_page();
        }
        let text = page_text(&state);
        fs::write(&path, prose("word", 3500)).unwrap();
        let mut restarted = reader(&root);
        assert!(restarted.request_continue());
        finish_loading(&mut restarted);
        assert_eq!(page_text(&restarted), text);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn damaged_utf8_does_not_end_the_book() {
        let bytes = b"one \xFF two \xC3\xA9 three \xC3";
        let decoded = decode_with_offsets(bytes, TextEncoding::Utf8, 10);
        let text: String = decoded.iter().map(|(character, _)| *character).collect();
        assert_eq!(text, "one \u{FFFD} two \u{e9} three ");
        assert_eq!(decoded.last().unwrap().1, 10 + bytes.len() as u64 - 1);
    }

    #[test]
    fn wrapping_splits_only_words_longer_than_a_line() {
        let text = "the quick brown fox abcdefghijklmnop end";
        let decoded = decode_with_offsets(text.as_bytes(), TextEncoding::Utf8, 0);
        let lines: Vec<String> = wrap_decoded(&decoded, 10, usize::MAX)
            .into_iter()
            .map(|(line, _)| line.text)
            .collect();
        assert_eq!(
            lines,
            ["the quick", "brown fox", "abcdefghij", "klmnop end"]
        );
    }

    #[test]
    fn epub_documents_with_a_huge_chapter_index_completely() {
        let text = prose("w", 60_000);
        let end = text.len() as u64;
        let document = EpubDocument {
            title: String::new(),
            ao3: EpubAo3Meta::default(),
            text,
            toc: Vec::new(),
            chapters: vec![crate::epub::EpubChapter {
                number: 1,
                label: String::new(),
                text_offset: 0,
                text_end_offset: end,
                spine_index: 0,
            }],
            spine_count: 1,
        };
        let starts = epub_chapter_starts(&document);
        let layout = ReaderPreferences::default().layout();
        let offsets = index_epub_chapter(&document, layout, &starts[0]).unwrap();
        assert!(offsets.windows(2).all(|pair| pair[0] < pair[1]));
        let last = read_epub_page(&document, layout, *offsets.last().unwrap(), 0).unwrap();
        assert_eq!(last.next_byte_offset, end);
    }
}
