//! Colmenis addition (not part of upstream block/buzz): channel files.
//!
//! Each channel has a file tree. An entry is a file (a media blob named by
//! its SHA-256) or an explicit folder, addressed by an absolute path. Folders
//! are also implicit in the paths of the entries below them. The relay keeps
//! one live entry per `(channel, path)`; a rename, move or delete leaves a
//! tombstone.
//!
//! This module holds the rules every surface shares and that need no I/O:
//! path validation, the permission matrix, the channel file settings and the
//! index states that the knowledge service reports.

use std::fmt;
use std::str::FromStr;

use unicode_normalization::UnicodeNormalization;

/// Longest path, in bytes, after NFC normalization.
pub const MAX_PATH_BYTES: usize = 512;

/// Longest path segment (and file name), in bytes.
pub const MAX_SEGMENT_BYTES: usize = 255;

/// The root folder. It is never an entry.
pub const ROOT: &str = "/";

/// Why a path was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathError {
    /// Empty, relative, or the root where an entry path is required.
    NotAbsolute,
    /// Longer than [`MAX_PATH_BYTES`].
    TooLong,
    /// An empty segment: a doubled or trailing `/`.
    EmptySegment,
    /// A `.` or `..` segment.
    DotSegment,
    /// A segment longer than [`MAX_SEGMENT_BYTES`].
    SegmentTooLong,
    /// A control character.
    ControlCharacter,
}

impl fmt::Display for PathError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotAbsolute => "path must be absolute and name an entry below /",
            Self::TooLong => "path is longer than 512 bytes",
            Self::EmptySegment => "path has an empty segment",
            Self::DotSegment => "path has a . or .. segment",
            Self::SegmentTooLong => "path segment is longer than 255 bytes",
            Self::ControlCharacter => "path has a control character",
        })
    }
}

impl std::error::Error for PathError {}

/// Normalize and validate the path of an entry: absolute, `/`-separated,
/// NFC, at most [`MAX_PATH_BYTES`] bytes, segments of at most
/// [`MAX_SEGMENT_BYTES`] bytes, no empty, `.` or `..` segment, no control
/// character. The root itself is not an entry path. Paths compare
/// case-sensitively, byte for byte, after normalization.
pub fn normalize_path(raw: &str) -> Result<String, PathError> {
    let path: String = raw.nfc().collect();
    if path == ROOT {
        return Err(PathError::NotAbsolute);
    }
    check_absolute(&path)?;
    Ok(path)
}

/// Normalize a folder prefix for a listing: the root, or an entry path.
pub fn normalize_prefix(raw: &str) -> Result<String, PathError> {
    let path: String = raw.nfc().collect();
    if path == ROOT {
        return Ok(path);
    }
    check_absolute(&path)?;
    Ok(path)
}

fn check_absolute(path: &str) -> Result<(), PathError> {
    let Some(rest) = path.strip_prefix('/') else {
        return Err(PathError::NotAbsolute);
    };
    if path.len() > MAX_PATH_BYTES {
        return Err(PathError::TooLong);
    }
    if path.chars().any(char::is_control) {
        return Err(PathError::ControlCharacter);
    }
    for segment in rest.split('/') {
        if segment.is_empty() {
            return Err(PathError::EmptySegment);
        }
        if segment == "." || segment == ".." {
            return Err(PathError::DotSegment);
        }
        if segment.len() > MAX_SEGMENT_BYTES {
            return Err(PathError::SegmentTooLong);
        }
    }
    Ok(())
}

/// The last segment of a valid entry path.
pub fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// Whether a display name is acceptable: 1 to [`MAX_SEGMENT_BYTES`] bytes,
/// no `/` and no control character.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_SEGMENT_BYTES
        && !name.contains('/')
        && !name.chars().any(char::is_control)
}

/// The proper ancestors of a valid entry path, nearest last, without the
/// root: `/a/b/c` gives `/a` and `/a/b`.
pub fn ancestors(path: &str) -> Vec<&str> {
    path.match_indices('/')
        .map(|(index, _)| index)
        .filter(|index| *index > 0)
        .map(|index| &path[..index])
        .collect()
}

/// Whether `path` is `folder` or lies below it. Every path lies below the
/// root.
pub fn is_within(path: &str, folder: &str) -> bool {
    folder == ROOT
        || path == folder
        || path
            .strip_prefix(folder)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// The path `path` takes when the subtree at `from` moves to `to`; `None`
/// when `path` is not within `from`.
pub fn rebase(path: &str, from: &str, to: &str) -> Option<String> {
    if path == from {
        return Some(to.to_owned());
    }
    let rest = path.strip_prefix(from)?;
    rest.starts_with('/').then(|| format!("{to}{rest}"))
}

/// The `d` tag of a channel file event: `<channel_id>:<path>`.
pub fn event_d_tag(channel_id: &uuid::Uuid, path: &str) -> String {
    format!("{channel_id}:{path}")
}

/// Who may change a channel's files besides its owners and admins
/// (the `files_write` channel setting).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FilesWrite {
    /// Members too (the default).
    #[default]
    Members,
    /// Owners and admins only.
    Admins,
}

impl FilesWrite {
    /// The wire and database value.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Members => "members",
            Self::Admins => "admins",
        }
    }
}

impl FromStr for FilesWrite {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "members" => Ok(Self::Members),
            "admins" => Ok(Self::Admins),
            other => Err(format!(
                "files_write must be members or admins, not {other:?}"
            )),
        }
    }
}

/// A channel's file settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FileSettings {
    /// Who besides owners and admins may change files.
    pub files_write: FilesWrite,
    /// Whether the channel's files are indexed for its agents. Off by default.
    pub knowledge: bool,
}

/// What an entry's indexing has reached. `Off` while the channel's
/// knowledge is off; the other states come from the knowledge service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexState {
    /// Knowledge is off for the channel, or the entry is a folder.
    Off,
    /// Waiting to be indexed.
    Pending,
    /// Being indexed.
    Indexing,
    /// Searchable.
    Indexed,
    /// Indexing failed; see the reason.
    Failed,
    /// Larger than the service indexes.
    TooLarge,
    /// A type the service does not extract.
    Unsupported,
}

impl IndexState {
    /// The wire and database value.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Pending => "pending",
            Self::Indexing => "indexing",
            Self::Indexed => "indexed",
            Self::Failed => "failed",
            Self::TooLarge => "too_large",
            Self::Unsupported => "unsupported",
        }
    }

    /// Whether the knowledge service may report this state. `off` is the
    /// relay's own.
    pub fn reportable(self) -> bool {
        self != Self::Off
    }
}

impl FromStr for IndexState {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Ok(match value {
            "off" => Self::Off,
            "pending" => Self::Pending,
            "indexing" => Self::Indexing,
            "indexed" => Self::Indexed,
            "failed" => Self::Failed,
            "too_large" => Self::TooLarge,
            "unsupported" => Self::Unsupported,
            other => return Err(format!("unknown index state {other:?}")),
        })
    }
}

/// What a caller asks to do with a channel's files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileAction {
    /// List, read settings, download.
    Read,
    /// Upload, create a folder, rename, move.
    Write,
    /// Delete entries; `own` when the caller uploaded every one of them.
    Delete {
        /// The caller uploaded every entry the delete removes.
        own: bool,
    },
    /// Change the channel's file settings, knowledge included.
    Configure,
}

/// The answer to a file request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileAccess {
    /// Go ahead.
    Allowed,
    /// The caller may see the channel's files but not do this (403).
    Forbidden,
    /// The caller is not an active member of the channel (404): a
    /// non-member learns nothing, not even that the channel exists.
    NotFound,
}

/// The file permission matrix (channel knowledge ADR, D84).
///
/// `role` is the caller's active channel role (`owner`, `admin`, `member`,
/// `guest`, `bot`), `None` for a non-member. Community and organization
/// admins get no access by role alone; they join the channel. An agent
/// (`agent`, or the channel role `bot`) reads files only through search, so
/// every request from one is forbidden in v1. A guest only reads. A member
/// writes when `files_write` is `members` and deletes only its own entries.
pub fn file_access(
    role: Option<&str>,
    agent: bool,
    files_write: FilesWrite,
    action: FileAction,
) -> FileAccess {
    let Some(role) = role else {
        return FileAccess::NotFound;
    };
    if agent || role == "bot" {
        return FileAccess::Forbidden;
    }
    let admin = role == "owner" || role == "admin";
    let member_writes = role == "member" && files_write == FilesWrite::Members;
    let allowed = match action {
        FileAction::Read => matches!(role, "owner" | "admin" | "member" | "guest"),
        FileAction::Write => admin || member_writes,
        FileAction::Delete { own } => admin || (member_writes && own),
        FileAction::Configure => admin,
    };
    if allowed {
        FileAccess::Allowed
    } else {
        FileAccess::Forbidden
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_paths_normalize_to_nfc() {
        assert_eq!(normalize_path("/a/b.pdf").unwrap(), "/a/b.pdf");
        // "e" + combining acute accent becomes the precomposed character.
        assert_eq!(normalize_path("/cafe\u{301}").unwrap(), "/caf\u{e9}");
        assert_eq!(
            normalize_path("/Contratos/ACME.pdf").unwrap(),
            "/Contratos/ACME.pdf"
        );
        assert_eq!(normalize_prefix("/").unwrap(), "/");
        assert_eq!(normalize_prefix("/a").unwrap(), "/a");
    }

    #[test]
    fn invalid_paths_are_refused() {
        for (raw, error) in [
            ("", PathError::NotAbsolute),
            ("/", PathError::NotAbsolute),
            ("a/b", PathError::NotAbsolute),
            ("/a//b", PathError::EmptySegment),
            ("/a/", PathError::EmptySegment),
            ("/a/./b", PathError::DotSegment),
            ("/a/..", PathError::DotSegment),
            ("/a\u{0}b", PathError::ControlCharacter),
            ("/a\nb", PathError::ControlCharacter),
            ("/a\u{7f}", PathError::ControlCharacter),
        ] {
            assert_eq!(normalize_path(raw), Err(error), "{raw:?}");
        }
        let segment = "x".repeat(MAX_SEGMENT_BYTES);
        assert!(normalize_path(&format!("/{segment}")).is_ok());
        assert_eq!(
            normalize_path(&format!("/{segment}x")),
            Err(PathError::SegmentTooLong)
        );
        let longest = format!("/{segment}/{segment}");
        assert_eq!(longest.len(), MAX_PATH_BYTES);
        assert!(normalize_path(&longest).is_ok());
        let long = format!("/{segment}/{}/y", "x".repeat(MAX_SEGMENT_BYTES - 1));
        assert_eq!(long.len(), MAX_PATH_BYTES + 1);
        assert_eq!(normalize_path(&long), Err(PathError::TooLong));
        assert_eq!(normalize_prefix("a"), Err(PathError::NotAbsolute));
    }

    #[test]
    fn path_helpers() {
        assert_eq!(file_name("/a/b/c.txt"), "c.txt");
        assert_eq!(file_name("/a"), "a");
        assert_eq!(ancestors("/a/b/c"), vec!["/a", "/a/b"]);
        assert!(ancestors("/a").is_empty());
        assert!(is_within("/a/b", "/a"));
        assert!(is_within("/a", "/a"));
        assert!(is_within("/a", "/"));
        assert!(!is_within("/ab", "/a"));
        assert_eq!(rebase("/a/b/c", "/a/b", "/x").as_deref(), Some("/x/c"));
        assert_eq!(rebase("/a/b", "/a/b", "/x").as_deref(), Some("/x"));
        assert_eq!(rebase("/a/bc", "/a/b", "/x"), None);
        assert!(valid_name("Acme contract.pdf"));
        assert!(!valid_name(""));
        assert!(!valid_name("a/b"));
        assert!(!valid_name("a\tb"));
        let channel = uuid::Uuid::nil();
        assert_eq!(
            event_d_tag(&channel, "/a"),
            "00000000-0000-0000-0000-000000000000:/a"
        );
    }

    #[test]
    fn settings_and_states_round_trip() {
        assert_eq!(FileSettings::default().files_write, FilesWrite::Members);
        assert!(!FileSettings::default().knowledge);
        for value in [FilesWrite::Members, FilesWrite::Admins] {
            assert_eq!(value.as_str().parse::<FilesWrite>(), Ok(value));
        }
        assert!("owners".parse::<FilesWrite>().is_err());
        for state in [
            IndexState::Off,
            IndexState::Pending,
            IndexState::Indexing,
            IndexState::Indexed,
            IndexState::Failed,
            IndexState::TooLarge,
            IndexState::Unsupported,
        ] {
            assert_eq!(state.as_str().parse::<IndexState>(), Ok(state));
            assert_eq!(state.reportable(), state != IndexState::Off);
        }
        assert!("done".parse::<IndexState>().is_err());
    }

    /// D84, row by row.
    #[test]
    fn permission_matrix() {
        use FileAccess::{Allowed, Forbidden, NotFound};
        let members = FilesWrite::Members;
        let admins = FilesWrite::Admins;
        let own = FileAction::Delete { own: true };
        let others = FileAction::Delete { own: false };
        for role in ["owner", "admin"] {
            for setting in [members, admins] {
                for action in [FileAction::Read, FileAction::Write, own, others] {
                    assert_eq!(file_access(Some(role), false, setting, action), Allowed);
                }
                assert_eq!(
                    file_access(Some(role), false, setting, FileAction::Configure),
                    Allowed
                );
            }
        }
        let member = Some("member");
        assert_eq!(
            file_access(member, false, members, FileAction::Read),
            Allowed
        );
        assert_eq!(
            file_access(member, false, members, FileAction::Write),
            Allowed
        );
        assert_eq!(file_access(member, false, members, own), Allowed);
        assert_eq!(file_access(member, false, members, others), Forbidden);
        assert_eq!(
            file_access(member, false, admins, FileAction::Read),
            Allowed
        );
        assert_eq!(
            file_access(member, false, admins, FileAction::Write),
            Forbidden
        );
        assert_eq!(file_access(member, false, admins, own), Forbidden);
        assert_eq!(
            file_access(member, false, members, FileAction::Configure),
            Forbidden
        );
        let guest = Some("guest");
        assert_eq!(
            file_access(guest, false, members, FileAction::Read),
            Allowed
        );
        for action in [FileAction::Write, own, FileAction::Configure] {
            assert_eq!(file_access(guest, false, members, action), Forbidden);
        }
        // Agents read only through search in v1.
        for action in [FileAction::Read, FileAction::Write, own] {
            assert_eq!(file_access(Some("bot"), false, members, action), Forbidden);
            assert_eq!(file_access(member, true, members, action), Forbidden);
            assert_eq!(file_access(Some("owner"), true, members, action), Forbidden);
        }
        // A non-member learns nothing.
        for action in [FileAction::Read, FileAction::Write, FileAction::Configure] {
            assert_eq!(file_access(None, false, members, action), NotFound);
            assert_eq!(file_access(None, true, members, action), NotFound);
        }
    }
}
