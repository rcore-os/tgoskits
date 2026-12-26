//! UTF-8 path slices, owned paths, and component iteration.

use alloc::{borrow::ToOwned, string::String, sync::Arc};
use core::{borrow::Borrow, fmt, ops::Deref};

use crate::{VfsError, VfsResult};

/// Name of the current directory component.
pub const DOT: &str = ".";
/// Name of the parent directory component.
pub const DOTDOT: &str = "..";

/// Maximum length in bytes of a single path component.
pub const MAX_NAME_LEN: usize = 255;

/// A single, ordinary directory entry name.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct ValidatedName<'a>(&'a str);

impl<'a> ValidatedName<'a> {
    /// Validates a name before it reaches a directory backend.
    pub fn parse(name: &'a str) -> VfsResult<Self> {
        let is_reserved = name == DOT || name == DOTDOT;
        if name.is_empty() || is_reserved || name.contains('/') || name.contains('\0') {
            return Err(VfsError::InvalidInput);
        }
        if name.len() > MAX_NAME_LEN {
            return Err(VfsError::NameTooLong);
        }
        Ok(Self(name))
    }

    /// Returns the validated name in its original spelling.
    pub const fn as_str(self) -> &'a str {
        self.0
    }
}

/// A single component of a [`Path`].
///
/// This corresponds to [`std::path::Component`](https://doc.rust-lang.org/std/path/enum.Component.html).
#[derive(Debug, PartialEq, Eq, Hash)]
pub enum Component<'a> {
    /// The root directory marker, `/`.
    RootDir,
    /// The current directory component, `.`.
    CurDir,
    /// The parent directory component, `..`.
    ParentDir,
    /// A non-special path component.
    Normal(
        /// The component's original text.
        &'a str,
    ),
}

impl<'a> Component<'a> {
    /// Returns the textual spelling of this component.
    pub fn as_str(&self) -> &'a str {
        match self {
            Component::RootDir => "/",
            Component::CurDir => ".",
            Component::ParentDir => "..",
            Component::Normal(s) => s,
        }
    }
}

/// An iterator over the [`Component`]s of a [`Path`].
///
/// This corresponds to [`std::path::Components`].
#[doc(hidden)]
pub struct Components<'a> {
    path: &'a str,
    at_start: bool,
}

impl<'a> Components<'a> {
    pub fn as_path(&self) -> &'a Path {
        Path::new(self.path)
    }

    fn parse_forward(&mut self, comp: &'a str) -> Option<Component<'a>> {
        let comp = match comp {
            "" => {
                if self.at_start {
                    Some(Component::RootDir)
                } else {
                    None
                }
            }
            "." => {
                if self.at_start {
                    Some(Component::CurDir)
                } else {
                    None
                }
            }
            ".." => Some(Component::ParentDir),
            _ => Some(Component::Normal(comp)),
        };
        self.at_start = false;
        comp
    }

    fn parse_backward(&mut self, comp: &'a str, no_rest: bool) -> Option<Component<'a>> {
        match comp {
            "" => {
                if self.at_start && no_rest {
                    Some(Component::RootDir)
                } else {
                    None
                }
            }
            "." => {
                if self.at_start && no_rest {
                    Some(Component::CurDir)
                } else {
                    None
                }
            }
            ".." => Some(Component::ParentDir),
            _ => Some(Component::Normal(comp)),
        }
    }
}

impl<'a> Iterator for Components<'a> {
    type Item = Component<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if self.path.is_empty() {
                return None;
            }
            let (comp, rest) = match self.path.find('/') {
                Some(index) => (&self.path[..index], &self.path[index + 1..]),
                None => (self.path, ""),
            };
            self.path = rest;
            if let Some(comp) = self.parse_forward(comp) {
                return Some(comp);
            }
        }
    }
}

impl<'a> DoubleEndedIterator for Components<'a> {
    fn next_back(&mut self) -> Option<Self::Item> {
        loop {
            if self.path.is_empty() {
                return None;
            }
            let (comp, rest) = match self.path.rfind('/') {
                Some(index) => (
                    &self.path[index + 1..],
                    &self.path[..(index + 1).min(self.path.len() - 1)],
                ),
                None => (self.path, ""),
            };
            self.path = rest;
            if let Some(comp) = self.parse_backward(comp, rest.is_empty()) {
                return Some(comp);
            }
        }
    }
}

/// A slice of path (akin to [`str`]).
///
/// Different from [`std::path::Path`](https://doc.rust-lang.org/std/path/struct.Path.html), this type is always
/// UTF-8 encoded.
#[derive(Debug, Hash, PartialEq, Eq, PartialOrd, Ord)]
pub struct Path {
    inner: str,
}

impl Path {
    /// Wraps a UTF-8 string slice as a borrowed path without allocating.
    pub fn new<S: AsRef<str> + ?Sized>(s: &S) -> &Path {
        unsafe { &*(s.as_ref() as *const str as *const Path) }
    }

    /// Returns the path as a borrowed UTF-8 string.
    pub fn as_str(&self) -> &str {
        &self.inner
    }

    /// Returns the UTF-8 bytes of the path.
    pub fn as_bytes(&self) -> &[u8] {
        self.inner.as_bytes()
    }

    /// Returns true if pathname has a trailing slash (other than the root
    /// path "/" itself). POSIX requires that such paths refer to a directory;
    /// callers should check `!loc.is_dir()` and return ENOTDIR. The trailing
    /// slash is stripped at the Components iterator layer (parse_forward
    /// drops empty trailing components), so this method preserves the
    /// otherwise-lost signal.
    pub fn has_trailing_slash(&self) -> bool {
        self.inner.len() > 1 && self.inner.ends_with('/')
    }

    /// Directory work left after iterating this path's components.
    pub fn directory_requirement(&self) -> PathDirectoryRequirement {
        let text = self.as_str().trim_end_matches('/');
        if text == "." || text.ends_with("/.") {
            PathDirectoryRequirement::Search
        } else if self.has_trailing_slash() {
            PathDirectoryRequirement::Directory
        } else {
            PathDirectoryRequirement::None
        }
    }

    /// Produces an iterator over the [`Components`] of the path.
    pub fn components(&self) -> Components<'_> {
        Components {
            path: &self.inner,
            at_start: true,
        }
    }

    /// Returns the final component of the `Path`, if there is one.
    pub fn file_name(&self) -> Option<&str> {
        self.components().next_back().and_then(|p| match p {
            Component::Normal(p) => Some(p),
            _ => None,
        })
    }

    /// Creates an owned [`PathBuf`] with path adjoined to `self`.
    pub fn join(&self, other: impl AsRef<Path>) -> PathBuf {
        let mut path = self.to_owned();
        path.push(other);
        path
    }

    /// Returns the `Path` without its final component, if there is one.
    pub fn parent(&self) -> Option<&Path> {
        let mut comps = self.components();
        let comp = comps.next_back();
        comp.and_then(move |p| match p {
            Component::Normal(_) | Component::CurDir | Component::ParentDir => {
                Some(comps.as_path())
            }
            _ => None,
        })
    }

    /// Returns `true` if the `Path` is absolute, i.e., if it is independent of
    /// the current directory.
    pub fn is_absolute(&self) -> bool {
        self.inner.starts_with('/')
    }

    /// Normalizes a path without performing I/O.
    pub fn normalize(&self) -> Option<PathBuf> {
        let mut ret = PathBuf::new();
        for component in self.components() {
            match component {
                Component::RootDir => {
                    ret.push("/");
                }
                Component::CurDir => {}
                Component::ParentDir => {
                    if !ret.pop() {
                        return None;
                    }
                }
                Component::Normal(c) => {
                    ret.push(c);
                }
            }
        }
        Some(ret)
    }
}

/// What an ending that was normalized by component iteration still requires.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum PathDirectoryRequirement {
    /// No extra work at the end of the component sequence.
    #[default]
    None,
    /// A trailing slash requires a directory.
    Directory,
    /// A final dot also requires searching that directory.
    Search,
}

impl fmt::Display for Path {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.inner.fmt(f)
    }
}

impl<'a> From<&'a str> for &'a Path {
    fn from(value: &'a str) -> Self {
        Path::new(value)
    }
}

impl ToOwned for Path {
    type Owned = PathBuf;

    fn to_owned(&self) -> Self::Owned {
        PathBuf {
            inner: self.inner.to_owned(),
        }
    }
}

impl From<&Path> for Arc<Path> {
    #[inline]
    fn from(v: &Path) -> Arc<Path> {
        let arc = Arc::<str>::from(&v.inner);
        unsafe { Arc::from_raw(Arc::into_raw(arc) as *const Path) }
    }
}

impl AsRef<str> for Path {
    #[inline]
    fn as_ref(&self) -> &str {
        &self.inner[..]
    }
}

impl AsRef<Path> for Path {
    #[inline]
    fn as_ref(&self) -> &Path {
        self
    }
}

macro_rules! impl_as_ref {
    ($($t:ty),+) => {
        $(impl AsRef<Path> for $t {
            fn as_ref(&self) -> &Path {
                Path::new(self)
            }
        })+
    };
}

impl_as_ref!(str, String);

/// An owned, mutable [`Path`] (akin to [`String`]).
///
/// Different from [`std::path::PathBuf`](https://doc.rust-lang.org/std/path/struct.PathBuf.html), this type is always
/// UTF-8 encoded.
#[derive(Debug, Default, Hash, PartialEq, Eq, PartialOrd, Ord)]
pub struct PathBuf {
    inner: String,
}

impl PathBuf {
    /// Creates an empty owned path.
    pub const fn new() -> Self {
        Self {
            inner: String::new(),
        }
    }

    /// Removes the final component and returns whether a parent path existed.
    ///
    /// Returns `false` when no parent path remains, such as for an empty path
    /// or a root path.
    pub fn pop(&mut self) -> bool {
        match self.parent().map(|p| p.as_str().len()) {
            Some(len) => {
                self.inner.truncate(len);
                true
            }
            None => false,
        }
    }

    /// Appends `path` to this buffer.
    ///
    /// An empty path is ignored, an absolute path replaces the current value,
    /// and a `/` separator is inserted when needed. Components are not
    /// normalized.
    pub fn push(&mut self, path: impl AsRef<Path>) {
        self._push(path.as_ref());
    }

    fn _push(&mut self, path: &Path) {
        if path.as_str().is_empty() {
            return;
        }
        if path.is_absolute() {
            self.inner.clear();
        } else if !self.inner.ends_with('/') {
            self.inner.push('/');
        }
        self.inner += path.as_str();
    }
}

impl<T: AsRef<Path>> FromIterator<T> for PathBuf {
    fn from_iter<I: IntoIterator<Item = T>>(iter: I) -> Self {
        let mut path = PathBuf::new();
        for item in iter {
            path.push(item);
        }
        path
    }
}

impl Borrow<Path> for PathBuf {
    fn borrow(&self) -> &Path {
        self
    }
}

impl Deref for PathBuf {
    type Target = Path;

    #[inline]
    fn deref(&self) -> &Path {
        Path::new(&self.inner)
    }
}

impl AsRef<str> for PathBuf {
    #[inline]
    fn as_ref(&self) -> &str {
        &self.inner[..]
    }
}

impl AsRef<Path> for PathBuf {
    #[inline]
    fn as_ref(&self) -> &Path {
        self
    }
}

impl From<String> for PathBuf {
    fn from(value: String) -> Self {
        Self { inner: value }
    }
}

impl From<&str> for PathBuf {
    fn from(value: &str) -> Self {
        Self {
            inner: value.to_owned(),
        }
    }
}

impl fmt::Display for PathBuf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.inner.fmt(f)
    }
}

#[cfg(test)]
mod test {
    use alloc::vec::Vec;

    use super::*;

    #[test]
    fn test_back_components() {
        for path in ["../fds/", "./fs", "fs", "../", "..", ".", "./."] {
            let path = Path::new(path);
            let forward: Vec<_> = path.components().collect();
            let mut backward: Vec<_> = path.components().rev().collect();
            backward.reverse();
            assert_eq!(forward, backward);
        }
    }

    #[test]
    fn test_file_name() {
        assert_eq!(Some("c"), Path::new("../a/b/c").file_name());
        assert_eq!(Some("b"), Path::new("a/b/.").file_name());
        assert_eq!(None, Path::new("a/..").file_name());
    }

    #[test]
    fn validated_name_rejects_invalid_components() {
        for name in ["", DOT, DOTDOT, "a/b", "a\0b"] {
            assert_eq!(ValidatedName::parse(name), Err(VfsError::InvalidInput));
        }
    }

    #[test]
    fn validated_name_rejects_overlong_component() {
        let name = "a".repeat(MAX_NAME_LEN + 1);

        assert_eq!(ValidatedName::parse(&name), Err(VfsError::NameTooLong));
    }

    #[test]
    fn validated_name_accepts_regular_component() {
        assert_eq!(
            ValidatedName::parse("file").map(ValidatedName::as_str),
            Ok("file")
        );
    }
}
