use std::{
    collections::{HashMap, HashSet},
    ffi::{OsStr, OsString},
    fs::{self, Metadata},
    io,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
    process::Command,
};

use clap::ValueEnum;
use ignore::WalkBuilder;

pub type NodeId = usize;
pub const ROOT: NodeId = 0;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, ValueEnum)]
pub enum Scope {
    /// All files, including hidden and ignored paths.
    #[default]
    All,
    /// Filesystem walk with Git ignore rules.
    Ignore,
    /// Tracked and non-ignored untracked worktree paths.
    Git,
    /// Tracked worktree paths only.
    Tracked,
}

impl Scope {
    pub const ALL: [Self; 4] = [Self::All, Self::Ignore, Self::Git, Self::Tracked];

    pub fn label(self) -> &'static str {
        match self {
            Self::All => "All files",
            Self::Ignore => "Respect ignore rules",
            Self::Git => "Git worktree",
            Self::Tracked => "Git tracked",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    Directory,
    File,
    Symlink,
    Other,
    Boundary,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Sizes {
    pub allocated: u64,
    pub apparent: u64,
}

pub struct Node {
    pub name: OsString,
    pub parent: NodeId,
    pub children: Vec<NodeId>,
    pub kind: Kind,
    pub sizes: Sizes,
    pub shared: bool,
}

pub struct Tree {
    pub scope: Scope,
    pub nodes: Vec<Node>,
    pub issues: usize,
    pub first_issue: Option<String>,
    pub boundaries: usize,
}

impl Tree {
    pub fn path(&self, mut id: NodeId) -> PathBuf {
        let mut parts = Vec::new();
        while id != ROOT {
            parts.push(&self.nodes[id].name);
            id = self.nodes[id].parent;
        }
        parts.into_iter().rev().collect()
    }

    pub fn find(&self, path: &Path) -> Option<NodeId> {
        let mut id = ROOT;
        for part in path {
            id = *self.nodes[id]
                .children
                .iter()
                .find(|&&child| self.nodes[child].name == part)?;
        }
        Some(id)
    }

    fn issue(&mut self, error: impl std::fmt::Display) {
        self.issues += 1;
        if self.first_issue.is_none() {
            self.first_issue = Some(error.to_string());
        }
    }

    fn add(&mut self, parent: NodeId, name: &OsStr, kind: Kind) -> NodeId {
        let id = self.nodes.len();
        self.nodes.push(Node {
            name: name.to_owned(),
            parent,
            children: Vec::new(),
            kind,
            sizes: Sizes::default(),
            shared: false,
        });
        if id != ROOT {
            self.nodes[parent].children.push(id);
        }
        if kind == Kind::Boundary {
            self.boundaries += 1;
        }
        id
    }

    fn finish(&mut self, keep_going: &mut impl FnMut(usize) -> bool) -> bool {
        // Parents are always inserted before their children.
        for id in (1..self.nodes.len()).rev() {
            if id % 4096 == 0 && !keep_going(self.nodes.len()) {
                return false;
            }
            let node = &self.nodes[id];
            let (parent, sizes) = (node.parent, node.sizes);
            let total = &mut self.nodes[parent].sizes;
            total.allocated = total.allocated.saturating_add(sizes.allocated);
            total.apparent = total.apparent.saturating_add(sizes.apparent);
        }
        keep_going(self.nodes.len())
    }
}

pub fn scan(
    root: &Path,
    scope: Scope,
    cross_filesystems: bool,
    mut keep_going: impl FnMut(usize) -> bool,
) -> io::Result<Option<Tree>> {
    let metadata = fs::symlink_metadata(root)?;
    if !metadata.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotADirectory,
            "Scan root must be a directory",
        ));
    }
    let mut scan = Scanner {
        tree: Tree {
            scope,
            nodes: Vec::new(),
            issues: 0,
            first_issue: None,
            boundaries: 0,
        },
        device: (!cross_filesystems).then(|| metadata.dev()),
        inodes: HashSet::new(),
    };
    scan.tree.add(ROOT, OsStr::new(""), Kind::Directory);
    let complete = match scope {
        Scope::Git | Scope::Tracked => scan.git(root, &mut keep_going)?,
        Scope::All | Scope::Ignore => {
            scan.measure(ROOT, &metadata);
            scan.walk(root, &mut keep_going)
        }
    };
    Ok((complete && scan.tree.finish(&mut keep_going)).then_some(scan.tree))
}

struct Scanner {
    tree: Tree,
    device: Option<u64>,
    inodes: HashSet<(u64, u64)>,
}

impl Scanner {
    fn kind(&self, metadata: &Metadata) -> Kind {
        if self.device.is_some_and(|device| metadata.dev() != device) {
            Kind::Boundary
        } else if metadata.is_dir() {
            Kind::Directory
        } else if metadata.is_symlink() {
            Kind::Symlink
        } else if metadata.is_file() {
            Kind::File
        } else {
            Kind::Other
        }
    }

    fn measure(&mut self, id: NodeId, metadata: &Metadata) {
        let node = &mut self.tree.nodes[id];
        if node.kind == Kind::Boundary {
            return;
        }
        if !metadata.is_dir()
            && metadata.nlink() > 1
            && !self.inodes.insert((metadata.dev(), metadata.ino()))
        {
            node.shared = true;
            return;
        }
        node.sizes = Sizes {
            allocated: metadata.blocks().saturating_mul(512),
            apparent: metadata.len(),
        };
    }

    fn walk(&mut self, root: &Path, keep_going: &mut impl FnMut(usize) -> bool) -> bool {
        let respect_ignore = self.tree.scope == Scope::Ignore;
        let mut walker = WalkBuilder::new(root);
        walker
            .standard_filters(false)
            .parents(respect_ignore)
            .git_ignore(respect_ignore)
            .git_exclude(respect_ignore)
            .git_global(respect_ignore)
            .require_git(respect_ignore && root.ancestors().any(|path| path.join(".git").exists()))
            .same_file_system(self.device.is_some())
            .sort_by_file_name(OsStr::cmp);

        let mut parents = vec![ROOT];
        for entry in walker.build() {
            if !keep_going(self.tree.nodes.len()) {
                return false;
            }
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    self.walk_issue(&error);
                    continue;
                }
            };
            if let Some(error) = entry.error() {
                self.walk_issue(error);
            }
            if entry.depth() == 0 {
                continue;
            }
            parents.truncate(entry.depth());
            if parents.len() != entry.depth() {
                continue;
            }
            let metadata = match entry.metadata() {
                Ok(metadata) => metadata,
                Err(error) => {
                    self.walk_issue(&error);
                    continue;
                }
            };
            let kind = self.kind(&metadata);
            let id = self
                .tree
                .add(parents[entry.depth() - 1], entry.file_name(), kind);
            self.measure(id, &metadata);
            if kind == Kind::Directory {
                parents.push(id);
            }
        }
        true
    }

    fn walk_issue(&mut self, error: &ignore::Error) {
        if !error
            .io_error()
            .is_some_and(|error| error.kind() == io::ErrorKind::NotFound)
        {
            self.tree.issue(error);
        }
    }

    fn git(&mut self, root: &Path, keep_going: &mut impl FnMut(usize) -> bool) -> io::Result<bool> {
        let mut git = Command::new("git");
        git.current_dir(root).args(["ls-files", "-z", "--cached"]);
        if self.tree.scope == Scope::Git {
            git.args(["--others", "--exclude-standard"]);
        }
        let output = git.output().map_err(|error| {
            io::Error::new(error.kind(), format!("Could not run git ls-files: {error}"))
        })?;
        if !output.status.success() {
            return Err(io::Error::other(
                String::from_utf8_lossy(&output.stderr).trim().to_owned(),
            ));
        }
        if !keep_going(0) {
            return Ok(false);
        }
        let mut paths: Vec<_> = output
            .stdout
            .split(|&byte| byte == 0)
            .filter(|path| !path.is_empty())
            .map(|path| Path::new(OsStr::from_bytes(path)))
            .collect();
        paths.sort_unstable();
        paths.dedup();
        let mut dirs = HashMap::from([(PathBuf::new(), Some(ROOT))]);
        let mut paths = paths.into_iter().peekable();
        while let Some(path) = paths.next() {
            if !keep_going(self.tree.nodes.len()) {
                return Ok(false);
            }
            let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
                continue;
            };
            let Some(parent) = self.git_parent(root, parent, &mut dirs) else {
                continue;
            };
            if let Some(metadata) = self.git_metadata(root, path) {
                // A directory from ls-files is a boundary, such as a submodule.
                let kind = if metadata.is_dir() {
                    // A tracked file replaced by a directory can also have untracked children.
                    if paths.peek().is_some_and(|next| next.starts_with(path)) {
                        continue;
                    }
                    Kind::Boundary
                } else {
                    self.kind(&metadata)
                };
                let id = self.tree.add(parent, name, kind);
                self.measure(id, &metadata);
            }
        }
        Ok(true)
    }

    fn git_parent(
        &mut self,
        root: &Path,
        path: &Path,
        dirs: &mut HashMap<PathBuf, Option<NodeId>>,
    ) -> Option<NodeId> {
        let mut unknown = Vec::new();
        let mut ancestor = path;
        let mut id = loop {
            if let Some(&id) = dirs.get(ancestor) {
                break id;
            }
            unknown.push(ancestor);
            ancestor = ancestor.parent()?;
        };
        for dir in unknown.into_iter().rev() {
            id = id.and_then(|parent| {
                let metadata = self.git_metadata(root, dir)?;
                let kind = self.kind(&metadata);
                match kind {
                    Kind::Directory => Some(self.tree.add(parent, dir.file_name()?, kind)),
                    Kind::Boundary => {
                        self.tree.add(parent, dir.file_name()?, kind);
                        None
                    }
                    // A tracked directory path may have been replaced by a symlink.
                    _ => None,
                }
            });
            dirs.insert(dir.to_owned(), id);
        }
        id
    }

    fn git_metadata(&mut self, root: &Path, path: &Path) -> Option<Metadata> {
        match fs::symlink_metadata(root.join(path)) {
            Ok(metadata) => Some(metadata),
            Err(error) => {
                if error.kind() != io::ErrorKind::NotFound {
                    self.tree.issue(format_args!("{}: {error}", path.display()));
                }
                None
            }
        }
    }
}

#[cfg(test)]
mod tests;
