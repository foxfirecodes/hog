use std::{
    collections::{BTreeMap, HashMap},
    ffi::{OsStr, OsString},
    fs::{self, Metadata, ReadDir},
    io,
    ops::{ControlFlow, Range},
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};

use clap::ValueEnum;
use ignore::{IncrementalIgnore, WalkBuilder};

pub type NodeId = usize;
pub const ROOT: NodeId = 0;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, ValueEnum)]
pub enum Scope {
    /// All files, including hidden and ignored paths.
    #[default]
    All,
    /// Filesystem walk with Git ignore rules.
    Ignore,
    /// Tracked and non-ignored untracked files in the working tree.
    Git,
    /// Only tracked files in the working tree.
    Tracked,
}

impl Scope {
    pub const ALL: [Self; 4] = [Self::All, Self::Ignore, Self::Git, Self::Tracked];

    pub fn label(self) -> &'static str {
        match self {
            Self::All => "All files",
            Self::Ignore => "Respect ignore rules",
            Self::Git => "Git working tree",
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
    pub allocated: u128,
    pub apparent: u128,
}

impl Sizes {
    fn measured(metadata: &Metadata) -> Self {
        Self {
            allocated: u128::from(metadata.blocks()) * 512,
            apparent: metadata.len().into(),
        }
    }
}

pub struct Node {
    pub name: OsString,
    pub parent: NodeId,
    pub children: Vec<NodeId>,
    pub kind: Kind,
    pub sizes: Sizes,
    pub shared: bool,
    unread_dirs: usize,
}

impl Node {
    pub fn loading(&self) -> bool {
        self.unread_dirs != 0
    }
}

pub enum Change {
    Entry {
        parent: NodeId,
        name: OsString,
        kind: Kind,
        sizes: Sizes,
        shared: bool,
    },
    DirectoryRead(NodeId),
    Shared(NodeId),
    Issue(String),
}

pub struct Tree {
    pub scope: Scope,
    pub nodes: Vec<Node>,
    pub issues: usize,
    pub first_issue: Option<String>,
    pub boundaries: usize,
}

impl Tree {
    pub fn new(scope: Scope) -> Self {
        Self {
            scope,
            nodes: Vec::new(),
            issues: 0,
            first_issue: None,
            boundaries: 0,
        }
    }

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

    pub fn apply(&mut self, changes: impl IntoIterator<Item = Change>) {
        for change in changes {
            match change {
                Change::Entry {
                    parent,
                    name,
                    kind,
                    sizes,
                    shared,
                } => {
                    let id = self.nodes.len();
                    self.nodes.push(Node {
                        name,
                        parent,
                        kind,
                        shared,
                        children: Vec::new(),
                        sizes: Sizes::default(),
                        unread_dirs: 0,
                    });
                    if id != ROOT {
                        self.nodes[parent].children.push(id);
                    }
                    self.boundaries += usize::from(kind == Kind::Boundary);
                    self.update_ancestors(id, |node| {
                        node.sizes.allocated += sizes.allocated;
                        node.sizes.apparent += sizes.apparent;
                        node.unread_dirs += usize::from(kind == Kind::Directory);
                    });
                }
                Change::DirectoryRead(id) => {
                    self.update_ancestors(id, |node| node.unread_dirs -= 1)
                }
                Change::Shared(id) => {
                    let sizes = self.nodes[id].sizes;
                    self.nodes[id].shared = true;
                    self.update_ancestors(id, |node| {
                        node.sizes.allocated -= sizes.allocated;
                        node.sizes.apparent -= sizes.apparent;
                    });
                }
                Change::Issue(issue) => {
                    self.issues += 1;
                    self.first_issue.get_or_insert(issue);
                }
            }
        }
    }

    fn update_ancestors(&mut self, mut id: NodeId, mut update: impl FnMut(&mut Node)) {
        loop {
            let node = &mut self.nodes[id];
            update(node);
            if id == ROOT {
                break;
            }
            id = node.parent;
        }
    }
}

const SCAN_CHUNK: usize = 128;

pub fn scan(
    root: &Path,
    scope: Scope,
    cross_filesystems: bool,
    mut checkpoint: impl FnMut(&mut Vec<Change>, bool) -> ControlFlow<(), Option<PathBuf>>,
) -> io::Result<bool> {
    let metadata = fs::symlink_metadata(root)?;
    if !metadata.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotADirectory,
            "Scan root must be a directory",
        ));
    }
    let git = match scope {
        Scope::Git | Scope::Tracked => Some(git_paths(root, scope)?),
        Scope::All | Scope::Ignore => None,
    };
    let mut paths: Vec<_> = git
        .as_deref()
        .unwrap_or_default()
        .split(|&byte| byte == 0)
        .filter(|path| !path.is_empty())
        .map(|path| Path::new(OsStr::from_bytes(path)))
        .collect();
    paths.sort_unstable();
    paths.dedup();

    let ignore = (scope == Scope::Ignore).then(|| {
        WalkBuilder::new(root)
            .standard_filters(false)
            .parents(true)
            .git_ignore(true)
            .git_exclude(true)
            .git_global(true)
            .require_git(root.ancestors().any(|path| path.join(".git").exists()))
            .build_matchers()
            .pop()
            .expect("the scan root has an ignore matcher")
    });
    let mut scanner = Scanner {
        root,
        device: (!cross_filesystems).then(|| metadata.dev()),
        paths: &paths,
        ignore,
        inodes: HashMap::new(),
        next_id: 1,
        changes: vec![Change::Entry {
            parent: ROOT,
            name: OsString::new(),
            kind: Kind::Directory,
            sizes: if git.is_some() {
                Sizes::default()
            } else {
                Sizes::measured(&metadata)
            },
            shared: false,
        }],
        queue: Queue::default(),
    };
    scanner.queue.push(Job {
        id: ROOT,
        relative: PathBuf::new(),
        depth: 0,
        children: if git.is_some() {
            Children::Git(0..paths.len())
        } else {
            Children::Unopened
        },
    });

    loop {
        let finished = scanner.queue.background.is_empty() && scanner.queue.preferred.is_empty();
        match checkpoint(&mut scanner.changes, finished) {
            ControlFlow::Break(()) => return Ok(false),
            ControlFlow::Continue(Some(priority)) => scanner.queue.prioritize(priority),
            ControlFlow::Continue(None) => {}
        }
        let Some(mut job) = scanner.queue.pop() else {
            return Ok(true);
        };
        if scanner.read_chunk(&mut job) {
            scanner.changes.push(Change::DirectoryRead(job.id));
        } else {
            scanner.queue.push(job);
        }
    }
}

enum Children {
    Unopened,
    Files(ReadDir),
    Git(Range<usize>),
}

struct Job {
    id: NodeId,
    relative: PathBuf,
    depth: usize,
    children: Children,
}

#[derive(Default)]
struct Queue {
    background: BTreeMap<(usize, NodeId), Job>,
    preferred: BTreeMap<(usize, NodeId), Job>,
    priority: PathBuf,
}

impl Queue {
    fn push(&mut self, job: Job) {
        let queue =
            if !self.priority.as_os_str().is_empty() && job.relative.starts_with(&self.priority) {
                &mut self.preferred
            } else {
                &mut self.background
            };
        queue.insert((job.depth, job.id), job);
    }

    fn pop(&mut self) -> Option<Job> {
        self.preferred
            .pop_first()
            .or_else(|| self.background.pop_first())
            .map(|(_, job)| job)
    }

    fn prioritize(&mut self, path: PathBuf) {
        if self.priority == path {
            return;
        }
        self.background.append(&mut self.preferred);
        if !path.as_os_str().is_empty() {
            self.preferred.extend(
                self.background
                    .extract_if(.., |_, job| job.relative.starts_with(&path)),
            );
        }
        self.priority = path;
    }
}

struct Scanner<'a> {
    root: &'a Path,
    device: Option<u64>,
    paths: &'a [&'a Path],
    ignore: Option<IncrementalIgnore>,
    inodes: HashMap<(u64, u64), (PathBuf, NodeId)>,
    next_id: NodeId,
    changes: Vec<Change>,
    queue: Queue,
}

impl Scanner<'_> {
    fn read_chunk(&mut self, job: &mut Job) -> bool {
        if matches!(job.children, Children::Unopened) {
            let absolute = self.root.join(&job.relative);
            // A directory can be replaced while it waits in the scan queue.
            let Some(metadata) = self.metadata(&absolute) else {
                return true;
            };
            if self.kind(&metadata) != Kind::Directory {
                return true;
            }
            match fs::read_dir(&absolute) {
                Ok(entries) => job.children = Children::Files(entries),
                Err(error) => {
                    self.io_issue(&absolute, error);
                    return true;
                }
            }
        }

        let deadline = Instant::now() + Duration::from_millis(12);
        for index in 0..SCAN_CHUNK {
            if index > 0 && Instant::now() >= deadline {
                return false;
            }
            match &mut job.children {
                Children::Files(entries) => {
                    let Some(entry) = entries.next() else {
                        return true;
                    };
                    let entry = match entry {
                        Ok(entry) => entry,
                        Err(error) => {
                            self.io_issue(&job.relative, error);
                            continue;
                        }
                    };
                    let name = entry.file_name();
                    let relative = job.relative.join(&name);
                    let metadata = match entry.metadata() {
                        Ok(metadata) => metadata,
                        Err(error) => {
                            self.io_issue(&relative, error);
                            continue;
                        }
                    };
                    if let Some(ignore) = &mut self.ignore {
                        let (matched, error) =
                            ignore.matched_with_errors(&relative, metadata.is_dir());
                        if let Some(error) = error {
                            self.changes.push(Change::Issue(error.to_string()));
                        }
                        if matched.is_ignore() {
                            continue;
                        }
                    }
                    self.add(job.id, job.depth, relative, name, metadata, None);
                }
                Children::Git(range) => {
                    let Some(first) = range.next() else {
                        return true;
                    };
                    let listed = self.paths[first];
                    let name = listed
                        .strip_prefix(&job.relative)
                        .expect("Git children share their parent")
                        .iter()
                        .next()
                        .expect("a Git child has a name")
                        .to_owned();
                    let relative = job.relative.join(&name);
                    // Paths sort by components, so all descendants occupy one contiguous range.
                    let remaining = &self.paths[range.clone()];
                    let end = if remaining
                        .first()
                        .is_some_and(|path| path.starts_with(&relative))
                    {
                        range.start + remaining.partition_point(|path| path.starts_with(&relative))
                    } else {
                        range.start
                    };
                    let direct = listed == relative;
                    let descendants = (first + usize::from(direct))..end;
                    range.start = end;
                    if let Some(metadata) = self.metadata(&self.root.join(&relative))
                        && (direct || metadata.is_dir())
                    {
                        self.add(
                            job.id,
                            job.depth,
                            relative,
                            name,
                            metadata,
                            Some(descendants),
                        );
                    }
                }
                Children::Unopened => unreachable!(),
            }
        }
        false
    }

    fn add(
        &mut self,
        parent: NodeId,
        depth: usize,
        relative: PathBuf,
        name: OsString,
        metadata: Metadata,
        git_descendants: Option<Range<usize>>,
    ) {
        let mut kind = self.kind(&metadata);
        if kind == Kind::Directory && git_descendants.as_ref().is_some_and(Range::is_empty) {
            kind = Kind::Boundary;
        }
        let id = self.next_id;
        self.next_id += 1;
        let shared = kind != Kind::Boundary
            && !metadata.is_dir()
            && metadata.nlink() > 1
            && self.shared_link(&relative, &metadata, id);
        let sizes = if shared
            || kind == Kind::Boundary
            || (kind == Kind::Directory && git_descendants.is_some())
        {
            Sizes::default()
        } else {
            Sizes::measured(&metadata)
        };
        self.changes.push(Change::Entry {
            parent,
            name,
            kind,
            sizes,
            shared,
        });
        if kind == Kind::Directory {
            self.queue.push(Job {
                id,
                relative,
                depth: depth + 1,
                children: git_descendants.map_or(Children::Unopened, Children::Git),
            });
        }
    }

    fn shared_link(&mut self, path: &Path, metadata: &Metadata, id: NodeId) -> bool {
        use std::collections::hash_map::Entry;
        match self.inodes.entry((metadata.dev(), metadata.ino())) {
            Entry::Vacant(entry) => {
                entry.insert((path.to_owned(), id));
            }
            Entry::Occupied(mut entry) => {
                let (first, old_id) = entry.get();
                if first.as_path() < path {
                    return true;
                }
                // Keep final directory totals independent of which branch the user opened first.
                self.changes.push(Change::Shared(*old_id));
                entry.insert((path.to_owned(), id));
            }
        }
        false
    }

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

    fn metadata(&mut self, path: &Path) -> Option<Metadata> {
        match fs::symlink_metadata(path) {
            Ok(metadata) => Some(metadata),
            Err(error) => {
                self.io_issue(path, error);
                None
            }
        }
    }

    fn io_issue(&mut self, path: &Path, error: io::Error) {
        if error.kind() != io::ErrorKind::NotFound {
            self.changes
                .push(Change::Issue(format!("{}: {error}", path.display())));
        }
    }
}

fn git_paths(root: &Path, scope: Scope) -> io::Result<Vec<u8>> {
    let mut git = Command::new("git");
    git.current_dir(root).args(["ls-files", "-z", "--cached"]);
    if scope == Scope::Git {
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
    Ok(output.stdout)
}

#[cfg(test)]
mod tests;
