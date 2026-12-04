use std::{
    collections::HashSet,
    io,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use globset::{GlobBuilder, GlobMatcher};
use unicode_segmentation::UnicodeSegmentation;

use crate::scan::{self, Kind, NodeId, ROOT, Scope, Tree};

#[derive(Clone, Copy)]
pub struct Row {
    pub id: NodeId,
    pub depth: usize,
}

#[derive(Default)]
pub struct Rows {
    pub items: Vec<Row>,
    pub cursor: usize,
    pub offset: usize,
}

impl Rows {
    fn selected(&self) -> Option<Row> {
        self.items.get(self.cursor).copied()
    }

    fn replace(&mut self, items: Vec<Row>, select: Option<NodeId>) {
        self.cursor = select
            .and_then(|id| items.iter().position(|row| row.id == id))
            .unwrap_or(0);
        self.items = items;
    }

    pub fn scroll_to_cursor(&mut self, height: usize) {
        if height > 0 {
            self.offset = self
                .offset
                .clamp((self.cursor + 1).saturating_sub(height), self.cursor);
        }
    }
}

enum Query<'a> {
    Text(&'a [u8]),
    Glob(Box<GlobMatcher>),
}

impl<'a> Query<'a> {
    fn parse(input: &'a str) -> Result<Self, globset::Error> {
        if let Some(glob) = input.strip_prefix("glob:") {
            let matcher = GlobBuilder::new(glob)
                .literal_separator(true)
                .build()?
                .compile_matcher();
            Ok(Self::Glob(Box::new(matcher)))
        } else {
            Ok(Self::Text(input.as_bytes()))
        }
    }

    fn matches(&self, path: &Path) -> bool {
        match self {
            Self::Glob(matcher) => matcher.is_match(path),
            Self::Text(text) => {
                text.is_empty()
                    || path
                        .as_os_str()
                        .as_bytes()
                        .windows(text.len())
                        .any(|part| part == *text)
            }
        }
    }
}

fn matching_branches(tree: &Tree, query: &Query<'_>) -> Vec<bool> {
    let mut visible = vec![false; tree.nodes.len()];
    let mut path = PathBuf::new();
    let mut stack = vec![(false, tree.nodes[ROOT].children.iter())];
    while let Some((matched, children)) = stack.last_mut() {
        if let Some(&id) = children.next() {
            let node = &tree.nodes[id];
            path.push(&node.name);
            let matched = *matched || query.matches(&path);
            visible[id] = matched;
            stack.push((matched, node.children.iter()));
        } else {
            stack.pop();
            path.pop();
        }
    }
    for id in (1..tree.nodes.len()).rev() {
        if visible[id] {
            visible[tree.nodes[id].parent] = true;
        }
    }
    visible
}

fn browser_rows(
    tree: &Tree,
    root: NodeId,
    apparent: bool,
    expanded: &HashSet<NodeId>,
    filter: Option<&[bool]>,
) -> Vec<Row> {
    let mut items = Vec::new();
    let mut pending = vec![Row { id: root, depth: 0 }];
    while let Some(row) = pending.pop() {
        if row.id != root {
            items.push(row);
            if filter.is_none() && !expanded.contains(&row.id) {
                continue;
            }
        }
        let start = pending.len();
        let children = tree.nodes[row.id].children.iter().copied();
        pending.extend(
            children
                .filter(|&child| filter.is_none_or(|keep| keep[child]))
                .map(|id| Row {
                    id,
                    depth: row.depth + 1,
                }),
        );
        // Stack order yields the biggest child first and breaks size ties by name.
        pending[start..].sort_unstable_by(|a, b| {
            node_bytes(tree, a.id, apparent)
                .cmp(&node_bytes(tree, b.id, apparent))
                .then_with(|| tree.nodes[b.id].name.cmp(&tree.nodes[a.id].name))
        });
    }
    items
}

pub fn node_bytes(tree: &Tree, id: NodeId, apparent: bool) -> u64 {
    let sizes = tree.nodes[id].sizes;
    if apparent {
        sizes.apparent
    } else {
        sizes.allocated
    }
}

enum ScanEvent {
    Progress(usize),
    Done(io::Result<Tree>),
}

struct Worker {
    latest: Arc<AtomicU64>,
    requests: mpsc::Sender<(u64, Scope)>,
    updates: mpsc::Receiver<(u64, ScanEvent)>,
}

impl Worker {
    fn new(root: PathBuf, cross_filesystems: bool) -> io::Result<Self> {
        let (requests, incoming) = mpsc::channel();
        let (outgoing, updates) = mpsc::channel();
        let latest = Arc::new(AtomicU64::new(0));
        let requested = Arc::clone(&latest);
        thread::Builder::new()
            .name("hog-scan".into())
            .spawn(move || {
                while let Ok((id, scope)) = incoming.recv() {
                    if requested.load(Ordering::Relaxed) != id {
                        continue;
                    }
                    let mut last_update = Instant::now();
                    let result = scan::scan(&root, scope, cross_filesystems, |entries| {
                        if requested.load(Ordering::Relaxed) != id {
                            return false;
                        }
                        if last_update.elapsed() >= Duration::from_millis(100) {
                            last_update = Instant::now();
                            return outgoing.send((id, ScanEvent::Progress(entries))).is_ok();
                        }
                        true
                    });
                    let result = match result {
                        Ok(Some(tree)) => Ok(tree),
                        Ok(None) => continue,
                        Err(error) => Err(error),
                    };
                    if outgoing.send((id, ScanEvent::Done(result))).is_err() {
                        break;
                    }
                }
            })?;
        Ok(Self {
            latest,
            requests,
            updates,
        })
    }

    fn request(&self, scope: Scope) -> bool {
        let id = self.latest.fetch_add(1, Ordering::Relaxed) + 1;
        self.requests.send((id, scope)).is_ok()
    }
}

#[derive(Default)]
struct Filter {
    text: String,
    editing: bool,
    error: Option<String>,
    visible: Vec<bool>,
    rows: Rows,
}

pub struct App {
    pub root: PathBuf,
    pub tree: Option<Tree>,
    pub focus: NodeId,
    pub expanded: HashSet<NodeId>,
    pub apparent: bool,
    pub scope: Scope,
    pub scope_menu: Option<usize>,
    pub scanning: Option<usize>,
    pub scan_error: Option<String>,
    browse: Rows,
    filter: Filter,
    worker: Worker,
}

impl App {
    pub fn new(
        root: PathBuf,
        scope: Scope,
        apparent: bool,
        cross_filesystems: bool,
    ) -> io::Result<Self> {
        let worker = Worker::new(root.clone(), cross_filesystems)?;
        let mut app = Self {
            root,
            tree: None,
            focus: ROOT,
            expanded: HashSet::new(),
            apparent,
            scope,
            scope_menu: None,
            scanning: None,
            scan_error: None,
            browse: Rows::default(),
            filter: Filter::default(),
            worker,
        };
        app.refresh();
        Ok(app)
    }

    fn refresh(&mut self) {
        self.scan_error = None;
        if self.worker.request(self.scope) {
            self.scanning = Some(0);
        } else {
            self.scanning = None;
            self.scan_error = Some("Scan worker stopped".into());
        }
    }

    pub fn update(&mut self) -> bool {
        let mut changed = false;
        while let Ok((id, update)) = self.worker.updates.try_recv() {
            if id != self.worker.latest.load(Ordering::Relaxed) {
                continue;
            }
            changed = true;
            match update {
                ScanEvent::Progress(entries) => self.scanning = Some(entries),
                ScanEvent::Done(result) => {
                    self.scanning = None;
                    match result {
                        Ok(tree) => self.replace_tree(tree),
                        Err(error) => self.scan_error = Some(error.to_string()),
                    }
                }
            }
        }
        changed
    }

    fn replace_tree(&mut self, tree: Tree) {
        let mut selection = None;
        let mut filtered_selection = None;
        if let Some(old) = &self.tree {
            selection = self
                .browse
                .selected()
                .and_then(|row| tree.find(&old.path(row.id)));
            filtered_selection = self
                .filter
                .rows
                .selected()
                .and_then(|row| tree.find(&old.path(row.id)));
            let current = old.path(self.focus);
            self.focus = current
                .ancestors()
                .find_map(|path| {
                    tree.find(path)
                        .filter(|&id| tree.nodes[id].kind == Kind::Directory)
                })
                .unwrap_or(ROOT);
            self.expanded = self
                .expanded
                .iter()
                .filter_map(|&id| tree.find(&old.path(id)))
                .collect();
        }
        self.tree = Some(tree);
        self.rebuild_browser(selection);
        self.rebuild_filter(filtered_selection);
    }

    fn rebuild_browser(&mut self, selection: Option<NodeId>) {
        if let Some(tree) = &self.tree {
            let rows = browser_rows(tree, self.focus, self.apparent, &self.expanded, None);
            self.browse.replace(rows, selection);
        }
    }

    fn rebuild_filter(&mut self, selection: Option<NodeId>) {
        self.filter.error = None;
        if !self.filtering() {
            self.filter.rows = Rows::default();
            self.filter.visible.clear();
        } else if let Some(tree) = &self.tree {
            match Query::parse(&self.filter.text) {
                Ok(query) => {
                    self.filter.visible = matching_branches(tree, &query);
                    self.sort_filter(selection);
                }
                Err(error) => {
                    self.filter.error = Some(error.to_string());
                    self.filter.rows = Rows::default();
                    self.filter.visible.clear();
                }
            }
        }
    }

    fn sort_filter(&mut self, selection: Option<NodeId>) {
        if let Some(tree) = &self.tree
            && !self.filter.visible.is_empty()
        {
            let rows = browser_rows(
                tree,
                ROOT,
                self.apparent,
                &self.expanded,
                Some(&self.filter.visible),
            );
            self.filter.rows.replace(rows, selection);
        }
    }

    pub fn filtering(&self) -> bool {
        !self.filter.text.is_empty()
    }

    pub fn filter_prompt(&self) -> Option<(&str, bool, Option<&str>)> {
        (self.filter.editing || self.filtering()).then_some((
            &self.filter.text,
            self.filter.editing,
            self.filter.error.as_deref(),
        ))
    }

    pub fn view_root(&self) -> NodeId {
        if self.filtering() { ROOT } else { self.focus }
    }

    pub fn rows(&self) -> &Rows {
        if self.filtering() {
            &self.filter.rows
        } else {
            &self.browse
        }
    }

    pub fn rows_mut(&mut self) -> &mut Rows {
        if self.filtering() {
            &mut self.filter.rows
        } else {
            &mut self.browse
        }
    }

    pub fn paste(&mut self, text: &str) {
        if self.filter.editing {
            self.filter
                .text
                .extend(text.chars().filter(|ch| !ch.is_control()));
            self.rebuild_filter(None);
        }
    }

    /// Returns false when the app should exit.
    pub fn key(&mut self, key: KeyEvent, page: usize) -> bool {
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return false;
        }
        if let Some(index) = self.scope_menu {
            match key.code {
                KeyCode::Esc | KeyCode::Char('g') => self.scope_menu = None,
                KeyCode::Up | KeyCode::Char('k') => self.scope_menu = Some(index.saturating_sub(1)),
                KeyCode::Down | KeyCode::Char('j') => {
                    self.scope_menu = Some((index + 1).min(Scope::ALL.len() - 1))
                }
                KeyCode::Enter => self.choose_scope(index),
                KeyCode::Char(number @ '1'..='4') => {
                    self.choose_scope((number as u8 - b'1') as usize)
                }
                KeyCode::Char('q') => return false,
                _ => {}
            }
            return true;
        }
        if key.code == KeyCode::Esc && (self.filter.editing || self.filtering()) {
            self.filter = Filter::default();
            return true;
        }
        if self.filter.editing {
            match key.code {
                KeyCode::Enter => self.filter.editing = false,
                KeyCode::Backspace => {
                    if let Some((index, _)) = self.filter.text.grapheme_indices(true).next_back() {
                        self.filter.text.truncate(index);
                        self.rebuild_filter(None);
                    }
                }
                KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.filter.text.clear();
                    self.rebuild_filter(None);
                }
                KeyCode::Char(ch)
                    if !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                {
                    self.filter.text.push(ch);
                    self.rebuild_filter(None);
                }
                _ => self.move_cursor(key.code, page),
            }
            return true;
        }
        match key.code {
            KeyCode::Char('q') => return false,
            KeyCode::Char('/') => self.filter.editing = true,
            KeyCode::Char('r') => self.refresh(),
            KeyCode::Char('g') => {
                self.scope_menu = Scope::ALL.iter().position(|&scope| scope == self.scope)
            }
            KeyCode::Char('a') => {
                self.apparent = !self.apparent;
                self.rebuild_browser(self.browse.selected().map(|row| row.id));
                self.sort_filter(self.filter.rows.selected().map(|row| row.id));
            }
            KeyCode::Enter => self.focus_selected(),
            KeyCode::Right | KeyCode::Char('l') => self.expand(),
            KeyCode::Left | KeyCode::Char('h') => self.collapse(),
            KeyCode::Backspace => self.up_directory(),
            KeyCode::Char('j') => self.move_cursor(KeyCode::Down, page),
            KeyCode::Char('k') => self.move_cursor(KeyCode::Up, page),
            _ => self.move_cursor(key.code, page),
        }
        true
    }

    fn choose_scope(&mut self, index: usize) {
        self.scope_menu = None;
        self.scope = Scope::ALL[index];
        self.refresh();
    }

    fn move_cursor(&mut self, key: KeyCode, page: usize) {
        let rows = self.rows_mut();
        let last = rows.items.len().saturating_sub(1);
        rows.cursor = match key {
            KeyCode::Up => rows.cursor.saturating_sub(1),
            KeyCode::Down => (rows.cursor + 1).min(last),
            KeyCode::PageUp => rows.cursor.saturating_sub(page),
            KeyCode::PageDown => rows.cursor.saturating_add(page).min(last),
            KeyCode::Home => 0,
            KeyCode::End => last,
            _ => rows.cursor,
        };
    }

    fn expand(&mut self) {
        if !self.filtering()
            && let Some(row) = self.browse.selected()
            && let Some(tree) = &self.tree
            && !tree.nodes[row.id].children.is_empty()
        {
            if self.expanded.insert(row.id) {
                self.rebuild_browser(Some(row.id));
            } else {
                self.move_cursor(KeyCode::Down, 1);
            }
        }
    }

    fn collapse(&mut self) {
        if !self.filtering()
            && let Some(row) = self.browse.selected()
            && let Some(tree) = &self.tree
        {
            if self.expanded.remove(&row.id) {
                self.rebuild_browser(Some(row.id));
            } else if tree.nodes[row.id].parent != self.focus {
                self.rebuild_browser(Some(tree.nodes[row.id].parent));
            } else {
                self.up_directory();
            }
        }
    }

    fn up_directory(&mut self) {
        if !self.filtering()
            && self.focus != ROOT
            && let Some(tree) = &self.tree
        {
            let previous = self.focus;
            self.focus = tree.nodes[previous].parent;
            self.rebuild_browser(Some(previous));
        }
    }

    fn focus_selected(&mut self) {
        if let Some(row) = self.rows().selected()
            && let Some(tree) = &self.tree
        {
            if tree.nodes[row.id].kind == Kind::Directory {
                self.focus = row.id;
                self.filter = Filter::default();
                self.rebuild_browser(None);
            } else if self.filtering() {
                self.focus = tree.nodes[row.id].parent;
                self.filter = Filter::default();
                self.rebuild_browser(Some(row.id));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn filters_include_ancestors_and_the_contents_of_matched_directories() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("archive/old")).unwrap();
        fs::write(root.join("archive/old/disk.iso"), "disk").unwrap();
        fs::write(root.join("archive/readme.txt"), "readme").unwrap();
        fs::write(root.join("elsewhere.txt"), "elsewhere").unwrap();
        let tree = scan::scan(root, Scope::All, false, |_| true)
            .unwrap()
            .unwrap();

        let visible = matching_branches(&tree, &Query::parse("glob:**/*.iso").unwrap());
        let rows = browser_rows(&tree, ROOT, true, &HashSet::new(), Some(&visible));
        let paths: Vec<_> = rows.iter().map(|row| tree.path(row.id)).collect();
        assert_eq!(
            paths,
            [
                PathBuf::from("archive"),
                PathBuf::from("archive/old"),
                PathBuf::from("archive/old/disk.iso"),
            ]
        );

        let visible = matching_branches(&tree, &Query::parse("glob:archive").unwrap());
        assert!(visible[tree.find(Path::new("archive/readme.txt")).unwrap()]);
        assert!(!visible[tree.find(Path::new("elsewhere.txt")).unwrap()]);
    }
}
