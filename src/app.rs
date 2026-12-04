use std::{
    collections::HashSet,
    io,
    ops::ControlFlow,
    os::unix::ffi::OsStrExt,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use globset::{GlobBuilder, GlobMatcher};
use unicode_segmentation::UnicodeSegmentation;

use crate::scan::{self, Change, Kind, NodeId, ROOT, Scope, Tree};

mod search;
use search::{Direction, Jump, Search, Walk};

const FILTER_DELAY: Duration = Duration::from_millis(160);
const MATCH_CHUNK: usize = 1024;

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

enum Query {
    Text(LiteralPattern),
    Glob(Box<GlobMatcher>),
}

struct LiteralPattern {
    text: String,
    full_path: bool,
}

impl LiteralPattern {
    fn new(text: String) -> Self {
        let full_path = text.contains('/');
        Self { text, full_path }
    }

    fn matches(&self, tree: &Tree, id: NodeId) -> bool {
        let path;
        let name = if self.full_path {
            path = tree.path(id);
            path.as_os_str()
        } else {
            &tree.nodes[id].name
        };
        contains_literal(name.as_bytes(), self.text.as_bytes())
    }
}

fn contains_literal(haystack: &[u8], needle: &[u8]) -> bool {
    needle.is_empty() || haystack.windows(needle.len()).any(|part| part == needle)
}

impl Query {
    fn parse(input: &str) -> Result<Self, globset::Error> {
        if let Some(glob) = input.strip_prefix("glob:") {
            let matcher = GlobBuilder::new(glob)
                .literal_separator(true)
                .build()?
                .compile_matcher();
            Ok(Self::Glob(Box::new(matcher)))
        } else {
            Ok(Self::Text(LiteralPattern::new(input.to_owned())))
        }
    }

    fn matches(&self, tree: &Tree, id: NodeId) -> bool {
        match self {
            Self::Glob(matcher) => matcher.is_match(tree.path(id)),
            Self::Text(pattern) => pattern.matches(tree, id),
        }
    }
}

#[derive(Default)]
struct Matches {
    subtree: Vec<bool>,
    visible: Vec<bool>,
}

impl Matches {
    fn extend(&mut self, tree: &Tree, query: &Query, end: usize) {
        let first = self.subtree.len().max(1);
        self.subtree.resize(end, false);
        self.visible.resize(end, false);
        for id in first..end {
            let parent = tree.nodes[id].parent;
            let matched = self.subtree[parent] || query.matches(tree, id);
            self.subtree[id] = matched;
            if matched {
                let mut node = id;
                while node != ROOT && !self.visible[node] {
                    self.visible[node] = true;
                    node = tree.nodes[node].parent;
                }
            }
        }
    }
}

enum Branches<'a> {
    Browse(&'a HashSet<NodeId>),
    Filtered {
        visible: &'a [bool],
        collapsed: &'a HashSet<NodeId>,
    },
}

impl Branches<'_> {
    fn is_open(&self, id: NodeId) -> bool {
        match self {
            Self::Browse(expanded) => expanded.contains(&id),
            Self::Filtered { collapsed, .. } => !collapsed.contains(&id),
        }
    }

    fn includes(&self, id: NodeId) -> bool {
        match self {
            Self::Browse(_) => true,
            Self::Filtered { visible, .. } => visible.get(id).copied().unwrap_or(false),
        }
    }
}

fn browser_rows(tree: &Tree, root: NodeId, apparent: bool, branches: Branches<'_>) -> Vec<Row> {
    let mut items = Vec::new();
    let mut pending = vec![Row { id: root, depth: 0 }];
    while let Some(row) = pending.pop() {
        if row.id != root {
            items.push(row);
            if !branches.is_open(row.id) {
                continue;
            }
        }
        let start = pending.len();
        let children = tree.nodes[row.id].children.iter().copied();
        pending.extend(
            children
                .filter(|&child| branches.includes(child))
                .map(|id| Row {
                    id,
                    depth: row.depth + 1,
                }),
        );
        // Stack order yields the biggest child first and breaks size ties by name.
        pending[start..].sort_unstable_by(|a, b| compare_nodes(tree, b.id, a.id, apparent));
    }
    items
}

fn compare_nodes(tree: &Tree, a: NodeId, b: NodeId, apparent: bool) -> std::cmp::Ordering {
    node_bytes(tree, b, apparent)
        .cmp(&node_bytes(tree, a, apparent))
        .then_with(|| tree.nodes[a].name.cmp(&tree.nodes[b].name))
}

pub fn node_bytes(tree: &Tree, id: NodeId, apparent: bool) -> u128 {
    let sizes = tree.nodes[id].sizes;
    if apparent {
        sizes.apparent
    } else {
        sizes.allocated
    }
}

enum ScanEvent {
    Batch(Vec<Change>),
    Done(io::Result<()>),
}

type Priority = Arc<Mutex<Option<(u64, PathBuf)>>>;

struct Worker {
    latest: Arc<AtomicU64>,
    priority: Priority,
    requests: mpsc::Sender<(u64, Scope)>,
    updates: mpsc::Receiver<(u64, ScanEvent)>,
}

impl Worker {
    fn new(root: PathBuf, cross_filesystems: bool) -> io::Result<Self> {
        let (requests, incoming) = mpsc::channel();
        let (outgoing, updates) = mpsc::sync_channel(2);
        let latest = Arc::new(AtomicU64::new(0));
        let requested = Arc::clone(&latest);
        let priority: Priority = Arc::default();
        let pending_priority = Arc::clone(&priority);
        thread::Builder::new()
            .name("hog-scan".into())
            .spawn(move || {
                while let Ok((id, scope)) = incoming.recv() {
                    if requested.load(Ordering::Relaxed) != id {
                        continue;
                    }
                    let mut last_update: Option<Instant> = None;
                    let result =
                        scan::scan(&root, scope, cross_filesystems, |changes, finished| {
                            if requested.load(Ordering::Relaxed) != id {
                                return ControlFlow::Break(());
                            }
                            let due = last_update
                                .is_none_or(|last| last.elapsed() >= Duration::from_millis(65));
                            if !changes.is_empty() && (finished || due || changes.len() >= 4096) {
                                last_update = Some(Instant::now());
                                let batch = ScanEvent::Batch(std::mem::take(changes));
                                if outgoing.send((id, batch)).is_err() {
                                    return ControlFlow::Break(());
                                }
                            }
                            let mut pending = pending_priority.lock().unwrap();
                            let priority = if pending.as_ref().is_some_and(|(scan, _)| *scan == id)
                            {
                                pending.take().map(|(_, path)| path)
                            } else {
                                None
                            };
                            ControlFlow::Continue(priority)
                        });
                    let result = match result {
                        Ok(true) => Ok(()),
                        Ok(false) => continue,
                        Err(error) => Err(error),
                    };
                    if outgoing.send((id, ScanEvent::Done(result))).is_err() {
                        break;
                    }
                }
            })?;
        Ok(Self {
            latest,
            priority,
            requests,
            updates,
        })
    }

    fn request(&self, scope: Scope, focus: PathBuf) -> bool {
        let id = self.latest.fetch_add(1, Ordering::Relaxed) + 1;
        self.prioritize(focus);
        self.requests.send((id, scope)).is_ok()
    }

    fn prioritize(&self, path: PathBuf) {
        let id = self.latest.load(Ordering::Relaxed);
        *self.priority.lock().unwrap() = Some((id, path));
    }
}

#[derive(Default)]
struct Filter {
    text: String,
    editing: bool,
    deadline: Option<Instant>,
    error: Option<String>,
    query: Option<Query>,
    matches: Matches,
    collapsed: HashSet<NodeId>,
    rows: Rows,
}

#[derive(Default)]
struct RestoreView {
    focus: Option<PathBuf>,
    selection: Option<PathBuf>,
    filtered_selection: Option<PathBuf>,
    expanded: Vec<PathBuf>,
    filtered_collapsed: Vec<PathBuf>,
}

fn restore_branches(tree: &Tree, paths: &mut Vec<PathBuf>, ids: &mut HashSet<NodeId>) {
    paths.retain(|path| {
        if let Some(id) = tree.find(path) {
            ids.insert(id);
            false
        } else {
            true
        }
    });
}

fn resolve(tree: &Tree, pending: &mut Option<PathBuf>) -> Option<NodeId> {
    let id = tree.find(pending.as_deref()?)?;
    *pending = None;
    Some(id)
}

pub struct App {
    pub root: PathBuf,
    pub tree: Option<Tree>,
    pub focus: NodeId,
    expanded: HashSet<NodeId>,
    pub apparent: bool,
    pub scope: Scope,
    pub scope_menu: Option<usize>,
    pub scanning: bool,
    pub scan_error: Option<String>,
    tree_generation: Option<u64>,
    restore: RestoreView,
    browse: Rows,
    filter: Filter,
    search: Search,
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
            scanning: false,
            scan_error: None,
            tree_generation: None,
            restore: RestoreView::default(),
            browse: Rows::default(),
            filter: Filter::default(),
            search: Search::default(),
            worker,
        };
        app.refresh();
        Ok(app)
    }

    fn refresh(&mut self) {
        self.scan_error = None;
        let focus = self
            .tree
            .as_ref()
            .map_or_else(PathBuf::new, |tree| tree.path(self.focus));
        if self.worker.request(self.scope, focus) {
            self.scanning = true;
        } else {
            self.scanning = false;
            self.scan_error = Some("Scan worker stopped".into());
        }
    }

    pub fn update(&mut self, now: Instant) -> bool {
        let mut changed = false;
        let mut tree_changed = false;
        for _ in 0..4 {
            let Ok((id, update)) = self.worker.updates.try_recv() else {
                break;
            };
            if id != self.worker.latest.load(Ordering::Relaxed) {
                continue;
            }
            changed = true;
            match update {
                ScanEvent::Batch(changes) => {
                    if self.tree_generation != Some(id) {
                        self.start_tree(id);
                    }
                    self.tree.as_mut().unwrap().apply(changes);
                    tree_changed = true;
                }
                ScanEvent::Done(result) => {
                    self.scanning = false;
                    if let Err(error) = result {
                        self.scan_error = Some(error.to_string());
                    }
                }
            }
        }
        if tree_changed {
            self.update_views();
        }
        changed |= self.update_filter(now);
        changed |= self.update_search();
        if !self.scanning && !self.filter_pending() {
            self.restore = RestoreView::default();
        }
        changed
    }

    fn start_tree(&mut self, generation: u64) {
        if let Some(old) = &self.tree {
            self.restore
                .focus
                .get_or_insert_with(|| old.path(self.focus));
            if self.restore.selection.is_none() {
                self.restore.selection = self.browse.selected().map(|row| old.path(row.id));
            }
            if self.restore.filtered_selection.is_none() {
                self.restore.filtered_selection =
                    self.filter.rows.selected().map(|row| old.path(row.id));
            }
            self.restore
                .expanded
                .extend(self.expanded.drain().map(|id| old.path(id)));
            self.restore
                .filtered_collapsed
                .extend(self.filter.collapsed.drain().map(|id| old.path(id)));
        }
        self.tree_generation = Some(generation);
        self.tree = Some(Tree::new(self.scope));
        self.focus = ROOT;
        self.browse = Rows::default();
        self.filter.rows = Rows::default();
        self.filter.matches = Matches::default();
        self.search.job = self
            .search
            .job
            .take()
            .map(|job| Jump::Waiting(job.direction()));
        self.search.no_match = false;
    }

    fn update_views(&mut self) {
        let tree = self.tree.as_ref().unwrap();
        if let Some(path) = &self.restore.focus {
            self.focus = path
                .ancestors()
                .find_map(|parent| {
                    tree.find(parent)
                        .filter(|&id| tree.nodes[id].kind == Kind::Directory)
                })
                .unwrap_or(ROOT);
            if tree.path(self.focus) == *path {
                self.restore.focus = None;
            }
        }
        restore_branches(tree, &mut self.restore.expanded, &mut self.expanded);
        restore_branches(
            tree,
            &mut self.restore.filtered_collapsed,
            &mut self.filter.collapsed,
        );
        let selection = resolve(tree, &mut self.restore.selection)
            .or_else(|| self.browse.selected().map(|row| row.id));
        self.rebuild_browser(selection);
    }

    pub fn scanned_entries(&self) -> usize {
        self.tree
            .as_ref()
            .filter(|_| self.live_tree())
            .map_or(0, |tree| tree.nodes.len().saturating_sub(1))
    }

    pub fn live_tree(&self) -> bool {
        self.scanning && self.tree_generation == Some(self.worker.latest.load(Ordering::Relaxed))
    }

    fn rebuild_browser(&mut self, selection: Option<NodeId>) {
        if let Some(tree) = &self.tree {
            let rows = browser_rows(
                tree,
                self.focus,
                self.apparent,
                Branches::Browse(&self.expanded),
            );
            self.browse.replace(rows, selection);
        }
    }

    fn filter_edited(&mut self, now: Instant) {
        if !self.filtering() {
            self.clear_filter();
            self.filter.editing = true;
            return;
        }
        self.restore.filtered_selection = None;
        self.filter.error = None;
        self.filter.query = None;
        self.filter.deadline = Some(now + FILTER_DELAY);
    }

    fn clear_filter(&mut self) {
        self.filter = Filter::default();
        self.restore.filtered_selection = None;
        self.restore.filtered_collapsed.clear();
    }

    fn update_filter(&mut self, now: Instant) -> bool {
        let mut changed = false;
        if let Some(deadline) = self.filter.deadline {
            if now < deadline {
                return false;
            }
            self.filter.deadline = None;
            self.filter.rows = Rows::default();
            self.filter.matches = Matches::default();
            changed = true;
            match Query::parse(&self.filter.text) {
                Ok(query) => self.filter.query = Some(query),
                Err(error) => self.filter.error = Some(error.to_string()),
            }
        }

        if let (Some(tree), Some(query)) = (&self.tree, &self.filter.query)
            && self.filter.matches.visible.len() < tree.nodes.len()
        {
            let stop_at = Instant::now() + Duration::from_millis(6);
            loop {
                let end = (self.filter.matches.visible.len() + MATCH_CHUNK).min(tree.nodes.len());
                self.filter.matches.extend(tree, query, end);
                if end == tree.nodes.len() {
                    let selection = resolve(tree, &mut self.restore.filtered_selection)
                        .or_else(|| self.filter.rows.selected().map(|row| row.id));
                    self.sort_filter(selection);
                    changed = true;
                    break;
                }
                if Instant::now() >= stop_at {
                    break;
                }
            }
        }
        changed
    }

    fn filter_has_unmatched_nodes(&self) -> bool {
        self.filter.query.is_some()
            && self
                .tree
                .as_ref()
                .is_some_and(|tree| self.filter.matches.visible.len() < tree.nodes.len())
    }

    pub fn filter_pending(&self) -> bool {
        self.filter.deadline.is_some() || self.filter_has_unmatched_nodes()
    }

    pub fn filter_poll_timeout(&self, now: Instant) -> Option<Duration> {
        if let Some(deadline) = self.filter.deadline {
            Some(deadline.saturating_duration_since(now))
        } else {
            self.filter_has_unmatched_nodes().then_some(Duration::ZERO)
        }
    }

    fn sort_filter(&mut self, selection: Option<NodeId>) {
        if let Some(tree) = &self.tree
            && !self.filter.matches.visible.is_empty()
        {
            let rows = browser_rows(tree, ROOT, self.apparent, self.branches());
            self.filter.rows.replace(rows, selection);
        }
    }

    pub fn filtering(&self) -> bool {
        !self.filter.text.is_empty()
    }

    fn branches(&self) -> Branches<'_> {
        if self.filtering() {
            Branches::Filtered {
                visible: &self.filter.matches.visible,
                collapsed: &self.filter.collapsed,
            }
        } else {
            Branches::Browse(&self.expanded)
        }
    }

    pub fn branch_open(&self, id: NodeId) -> Option<bool> {
        let tree = self.tree.as_ref()?;
        let node = &tree.nodes[id];
        let branches = self.branches();
        (node.loading() || node.children.iter().any(|&child| branches.includes(child)))
            .then(|| branches.is_open(id))
    }

    pub fn filter_prompt(&self) -> Option<(&str, bool, Option<&str>)> {
        (self.filter.editing || self.filtering()).then_some((
            &self.filter.text,
            self.filter.editing,
            self.filter.error.as_deref(),
        ))
    }

    pub fn search_prompt(&self) -> Option<&str> {
        self.search.input.as_deref()
    }

    pub fn search_pattern(&self) -> Option<&str> {
        self.search.pattern.as_deref()
    }

    pub fn search_status(&self) -> Option<&'static str> {
        if self.search.job.is_some() {
            Some("Searching…")
        } else {
            self.search.no_match.then_some("No search matches")
        }
    }

    pub fn search_ready(&self) -> bool {
        self.search.job.is_some() && self.tree.is_some() && !self.filter_pending()
    }

    fn update_search(&mut self) -> bool {
        if !self.search_ready() {
            if !self.scanning && self.tree.is_none() && self.search.job.take().is_some() {
                self.search.no_match = true;
                return true;
            }
            return false;
        }
        let tree = self.tree.as_ref().unwrap();
        let job = self.search.job.take().unwrap();
        let branches = self.branches();
        let root = self.view_root();
        let mut walk = match job {
            Jump::Walking(walk) if walk.root() == root => walk,
            job => Walk::new(
                tree,
                root,
                self.rows().selected().map(|row| row.id),
                job.direction(),
                self.apparent,
                &branches,
            ),
        };
        let stop_at = Instant::now() + Duration::from_millis(6);
        loop {
            let Some(id) = walk.step(tree, self.apparent, &branches) else {
                self.search.no_match = true;
                return true;
            };
            if self.search.matches(&tree.nodes[id]) {
                self.reveal_match(id);
                return true;
            }
            if Instant::now() >= stop_at {
                self.search.job = Some(Jump::Walking(walk));
                return false;
            }
        }
    }

    fn reveal_match(&mut self, id: NodeId) {
        let filtered = self.filtering();
        let root = self.view_root();
        let tree = self.tree.as_ref().unwrap();
        let parent = tree.nodes[id].parent;
        let mut ancestor = parent;
        let mut opened = false;
        while ancestor != root {
            opened |= if filtered {
                self.filter.collapsed.remove(&ancestor)
            } else {
                self.expanded.insert(ancestor)
            };
            ancestor = tree.nodes[ancestor].parent;
        }
        if filtered {
            self.restore.filtered_selection = None;
        } else {
            self.restore.focus = None;
            self.restore.selection = None;
        }
        if opened {
            self.prioritize(parent);
            if filtered {
                self.sort_filter(Some(id));
            } else {
                self.rebuild_browser(Some(id));
            }
        } else {
            let rows = self.rows_mut();
            if let Some(cursor) = rows.items.iter().position(|row| row.id == id) {
                rows.cursor = cursor;
            }
        }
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

    pub fn paste(&mut self, text: &str, now: Instant) {
        if let Some(input) = &mut self.search.input {
            input.extend(text.chars().filter(|ch| !ch.is_control()));
        } else if self.filter.editing {
            let previous_len = self.filter.text.len();
            self.filter
                .text
                .extend(text.chars().filter(|ch| !ch.is_control()));
            if self.filter.text.len() != previous_len {
                self.filter_edited(now);
            }
        }
    }

    /// Returns false when the app should exit.
    pub fn key(&mut self, key: KeyEvent, page: usize, now: Instant) -> bool {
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
        if !matches!(key.code, KeyCode::Char('n' | 'p')) {
            self.search.job = None;
            self.search.no_match = false;
        }
        if let Some(input) = &mut self.search.input {
            match key.code {
                KeyCode::Esc => self.search.input = None,
                KeyCode::Enter => self.search.submit(),
                _ => {
                    if !edit_pattern(input, key) {
                        self.navigate_prompt(key.code, page);
                    }
                }
            }
            return true;
        }
        if self.filter.editing {
            match key.code {
                KeyCode::Esc => self.clear_filter(),
                KeyCode::Enter => {
                    self.filter.editing = false;
                    if self.filter.deadline.is_some() {
                        self.filter.deadline = Some(now);
                    }
                }
                _ => {
                    if edit_pattern(&mut self.filter.text, key) {
                        self.filter_edited(now);
                    } else {
                        self.navigate_prompt(key.code, page);
                    }
                }
            }
            return true;
        }
        match key.code {
            KeyCode::Char('q') => return false,
            KeyCode::Esc if self.search.pattern.is_some() => self.search = Search::default(),
            KeyCode::Esc if self.filtering() => self.clear_filter(),
            KeyCode::Char('f') => self.filter.editing = true,
            KeyCode::Char('/') => self.search.edit(),
            KeyCode::Char('n') => self.search.jump(Direction::Next),
            KeyCode::Char('p') => self.search.jump(Direction::Previous),
            KeyCode::Char('r') => self.refresh(),
            KeyCode::Char('g') => {
                self.scope_menu = Scope::ALL.iter().position(|&scope| scope == self.scope)
            }
            KeyCode::Char('a') => {
                self.apparent = !self.apparent;
                self.rebuild_browser(self.browse.selected().map(|row| row.id));
                if !self.filter_pending() {
                    self.sort_filter(self.filter.rows.selected().map(|row| row.id));
                }
            }
            KeyCode::Enter if !self.filter_pending() => self.focus_selected(),
            KeyCode::Right | KeyCode::Char('l') => self.expand(),
            KeyCode::Left | KeyCode::Char('h') => self.collapse(),
            KeyCode::Backspace => self.up_directory(),
            KeyCode::Char('j') => self.move_cursor(KeyCode::Down, page),
            KeyCode::Char('k') => self.move_cursor(KeyCode::Up, page),
            _ => self.move_cursor(key.code, page),
        }
        true
    }

    fn navigate_prompt(&mut self, key: KeyCode, page: usize) {
        match key {
            KeyCode::Right => self.expand(),
            KeyCode::Left => self.collapse(),
            _ => self.move_cursor(key, page),
        }
    }

    fn choose_scope(&mut self, index: usize) {
        self.scope_menu = None;
        self.scope = Scope::ALL[index];
        self.refresh();
    }

    fn move_cursor(&mut self, key: KeyCode, page: usize) {
        if !matches!(
            key,
            KeyCode::Up
                | KeyCode::Down
                | KeyCode::PageUp
                | KeyCode::PageDown
                | KeyCode::Home
                | KeyCode::End
        ) {
            return;
        }
        if self.filtering() {
            self.restore.filtered_selection = None;
        } else {
            self.restore.selection = None;
        }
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
        if self.filtering() {
            self.expand_filtered();
            return;
        }
        if let Some(row) = self.browse.selected()
            && let Some(tree) = &self.tree
            && (tree.nodes[row.id].loading() || !tree.nodes[row.id].children.is_empty())
        {
            let has_children = !tree.nodes[row.id].children.is_empty();
            self.restore.focus = None;
            self.restore.selection = None;
            self.prioritize(row.id);
            if self.expanded.insert(row.id) {
                self.rebuild_browser(Some(row.id));
            } else if has_children {
                self.move_cursor(KeyCode::Down, 1);
            }
        }
    }

    fn collapse(&mut self) {
        if self.filtering() {
            self.collapse_filtered();
            return;
        }
        if let Some(row) = self.browse.selected()
            && let Some(tree) = &self.tree
        {
            self.restore.focus = None;
            self.restore.selection = None;
            if self.expanded.remove(&row.id) {
                self.prioritize(self.focus);
                self.rebuild_browser(Some(row.id));
            } else if tree.nodes[row.id].parent != self.focus {
                self.rebuild_browser(Some(tree.nodes[row.id].parent));
            } else {
                self.up_directory();
            }
        }
    }

    fn expand_filtered(&mut self) {
        if let Some(row) = self.filter.rows.selected()
            && let Some(open) = self.branch_open(row.id)
        {
            self.prioritize(row.id);
            if open {
                if self
                    .filter
                    .rows
                    .items
                    .get(self.filter.rows.cursor + 1)
                    .is_some_and(|next| next.depth > row.depth)
                {
                    self.move_cursor(KeyCode::Down, 1);
                }
            } else {
                self.filter.collapsed.remove(&row.id);
                self.restore.filtered_selection = None;
                self.sort_filter(Some(row.id));
            }
        }
    }

    fn collapse_filtered(&mut self) {
        if let Some(row) = self.filter.rows.selected()
            && let Some(tree) = &self.tree
        {
            self.restore.filtered_selection = None;
            if self.branch_open(row.id) == Some(true) {
                self.filter.collapsed.insert(row.id);
                self.prioritize(ROOT);
                self.sort_filter(Some(row.id));
            } else if tree.nodes[row.id].parent != ROOT {
                let parent = tree.nodes[row.id].parent;
                if let Some(index) = self.filter.rows.items[..self.filter.rows.cursor]
                    .iter()
                    .rposition(|candidate| candidate.id == parent)
                {
                    self.filter.rows.cursor = index;
                }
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
            self.restore.focus = None;
            self.restore.selection = None;
            self.prioritize(self.focus);
            self.rebuild_browser(Some(previous));
        }
    }

    fn focus_selected(&mut self) {
        if let Some(row) = self.rows().selected()
            && let Some(tree) = &self.tree
        {
            if tree.nodes[row.id].kind == Kind::Directory {
                self.focus = row.id;
                self.clear_filter();
                self.restore.focus = None;
                self.restore.selection = None;
                self.prioritize(self.focus);
                self.rebuild_browser(None);
            } else if self.filtering() {
                self.focus = tree.nodes[row.id].parent;
                self.clear_filter();
                self.restore.focus = None;
                self.restore.selection = None;
                self.prioritize(self.focus);
                self.rebuild_browser(Some(row.id));
            }
        }
    }

    fn prioritize(&self, id: NodeId) {
        if self.scanning
            && let Some(tree) = &self.tree
        {
            self.worker.prioritize(tree.path(id));
        }
    }
}

fn edit_pattern(text: &mut String, key: KeyEvent) -> bool {
    match key.code {
        KeyCode::Backspace => {
            if let Some((index, _)) = text.grapheme_indices(true).next_back() {
                text.truncate(index);
                return true;
            }
            false
        }
        KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            text.clear();
            true
        }
        KeyCode::Char(ch)
            if !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
        {
            text.push(ch);
            true
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, path::Path};

    use super::*;

    fn filter_app() -> (tempfile::TempDir, App) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut tree = Tree::new(Scope::All);
        tree.apply([
            Change::Entry {
                parent: ROOT,
                name: "".into(),
                kind: Kind::Directory,
                sizes: Default::default(),
                shared: false,
            },
            Change::Entry {
                parent: ROOT,
                name: "archive.tar".into(),
                kind: Kind::File,
                sizes: Default::default(),
                shared: false,
            },
            Change::Entry {
                parent: ROOT,
                name: "readme.txt".into(),
                kind: Kind::File,
                sizes: Default::default(),
                shared: false,
            },
        ]);
        let mut app = App::new(root.to_owned(), Scope::All, false, false).unwrap();
        app.tree = Some(tree);
        app.rebuild_browser(None);
        (dir, app)
    }

    fn press(app: &mut App, code: KeyCode, now: Instant) {
        assert!(app.key(KeyEvent::new(code, KeyModifiers::NONE), 10, now));
    }

    #[test]
    fn typing_and_pasting_apply_only_the_query_after_the_last_edit() {
        let (_dir, mut app) = filter_app();
        let start = Instant::now();
        press(&mut app, KeyCode::Char('f'), start);
        press(&mut app, KeyCode::Char('a'), start);
        let paste = start + Duration::from_millis(80);
        app.paste("rchive", paste);
        assert_eq!(app.filter_poll_timeout(paste), Some(FILTER_DELAY));
        assert!(!app.update_filter(start + FILTER_DELAY));
        assert!(app.rows().items.is_empty());

        let due = paste + FILTER_DELAY;
        assert!(app.update_filter(due));
        assert!(!app.filter_pending());
        assert_eq!(app.rows().items.len(), 1);
        let tree = app.tree.as_ref().unwrap();
        assert_eq!(
            tree.path(app.rows().selected().unwrap().id),
            Path::new("archive.tar")
        );
        assert!(!app.update_filter(due));
    }

    #[test]
    fn enter_submits_immediately_and_escape_discards_the_pending_query() {
        let (_dir, mut app) = filter_app();
        let now = Instant::now();
        press(&mut app, KeyCode::Char('f'), now);
        app.paste("archive", now);
        press(&mut app, KeyCode::Enter, now);
        assert_eq!(app.filter_poll_timeout(now), Some(Duration::ZERO));
        assert!(app.update_filter(now));
        assert_eq!(app.rows().items.len(), 1);

        press(&mut app, KeyCode::Char('f'), now);
        app.paste("no-match", now);
        assert_eq!(app.rows().items.len(), 1);
        press(&mut app, KeyCode::Esc, now);
        assert!(!app.update_filter(now + FILTER_DELAY));
        assert!(!app.filter_pending());
        assert_eq!(app.rows().items.len(), 2);
    }

    #[test]
    fn filtered_arrows_hide_matches_and_leave_the_regular_tree_open() {
        let (_dir, mut app) = filter_app();
        let tree = app.tree.as_mut().unwrap();
        let media = tree.nodes.len();
        tree.apply([
            Change::Entry {
                parent: ROOT,
                name: "media".into(),
                kind: Kind::Directory,
                sizes: Default::default(),
                shared: false,
            },
            Change::Entry {
                parent: media,
                name: "disk.iso".into(),
                kind: Kind::File,
                sizes: Default::default(),
                shared: false,
            },
            Change::Entry {
                parent: media,
                name: "notes.txt".into(),
                kind: Kind::File,
                sizes: Default::default(),
                shared: false,
            },
            Change::DirectoryRead(media),
        ]);
        app.rebuild_browser(Some(media));
        let now = Instant::now();
        press(&mut app, KeyCode::Right, now);
        assert_eq!(app.rows().items.len(), 5);

        press(&mut app, KeyCode::Char('f'), now);
        app.paste("glob:**/*.iso", now);
        assert!(app.update_filter(now + FILTER_DELAY));
        assert_eq!(app.rows().items.len(), 2);
        assert_eq!(app.branch_open(media), Some(true));
        press(&mut app, KeyCode::Right, now);
        assert_eq!(app.rows().selected().unwrap().id, media + 1);
        press(&mut app, KeyCode::Left, now);
        assert_eq!(app.rows().selected().unwrap().id, media);
        press(&mut app, KeyCode::Left, now);
        assert_eq!(app.branch_open(media), Some(false));
        assert_eq!(app.rows().items.len(), 1);

        let refinement = now + FILTER_DELAY;
        app.paste("*", refinement);
        press(&mut app, KeyCode::Right, refinement);
        assert_eq!(app.rows().items.len(), 2);
        press(&mut app, KeyCode::Left, refinement);
        assert!(app.update_filter(refinement + FILTER_DELAY));
        assert_eq!(app.rows().items.len(), 1);
        press(&mut app, KeyCode::Right, refinement + FILTER_DELAY);
        assert_eq!(app.rows().items.len(), 2);

        press(&mut app, KeyCode::Left, refinement + FILTER_DELAY);
        press(&mut app, KeyCode::Esc, refinement + FILTER_DELAY);
        assert_eq!(app.branch_open(media), Some(true));
        assert_eq!(app.rows().items.len(), 5);
    }

    #[test]
    fn filters_include_ancestors_and_the_contents_of_matched_directories() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("archive/old")).unwrap();
        fs::write(root.join("archive/old/disk.iso"), "disk").unwrap();
        fs::write(root.join("archive/readme.txt"), "readme").unwrap();
        fs::write(root.join("elsewhere.txt"), "elsewhere").unwrap();
        let query = Query::parse("glob:**/*.iso").unwrap();
        let mut tree = Tree::new(Scope::All);
        let mut matches = Matches::default();
        let mut saw_empty_result = false;
        assert!(
            scan::scan(root, Scope::All, false, |changes, _| {
                tree.apply(changes.drain(..));
                matches.extend(&tree, &query, tree.nodes.len());
                saw_empty_result |= !matches.visible.iter().any(|&visible| visible);
                ControlFlow::Continue(None)
            })
            .unwrap()
        );
        assert!(saw_empty_result);
        let rows = browser_rows(
            &tree,
            ROOT,
            true,
            Branches::Filtered {
                visible: &matches.visible,
                collapsed: &HashSet::new(),
            },
        );
        let paths: Vec<_> = rows.iter().map(|row| tree.path(row.id)).collect();
        assert_eq!(
            paths,
            [
                PathBuf::from("archive"),
                PathBuf::from("archive/old"),
                PathBuf::from("archive/old/disk.iso"),
            ]
        );

        let mut matches = Matches::default();
        matches.extend(
            &tree,
            &Query::parse("glob:archive").unwrap(),
            tree.nodes.len(),
        );
        assert!(matches.visible[tree.find(Path::new("archive/readme.txt")).unwrap()]);
        assert!(!matches.visible[tree.find(Path::new("elsewhere.txt")).unwrap()]);
    }

    #[test]
    fn search_wraps_in_the_filtered_view_and_reopens_matching_branches() {
        let (dir, mut app) = filter_app();
        for path in [
            "a/disk-1.iso",
            "a/disk-ignored.txt",
            "b/disk-2.iso",
            "b/music.iso",
        ] {
            let path = dir.path().join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let length = if path.ends_with("disk-1.iso") {
                32 * 1024
            } else {
                4
            };
            fs::write(path, vec![b'x'; length]).unwrap();
        }
        let mut tree = Tree::new(Scope::All);
        assert!(
            scan::scan(dir.path(), Scope::All, false, |changes, _| {
                tree.apply(changes.drain(..));
                ControlFlow::Continue(None)
            })
            .unwrap()
        );
        let folder = tree.find(Path::new("b")).unwrap();
        app.tree = Some(tree);
        app.rebuild_browser(None);
        let now = Instant::now();

        press(&mut app, KeyCode::Char('f'), now);
        app.paste("glob:**/*.iso", now);
        press(&mut app, KeyCode::Enter, now);
        assert!(app.update_filter(now));
        assert_eq!(app.search_pattern(), None);

        press(&mut app, KeyCode::Char('/'), now);
        app.paste("disk", now);
        press(&mut app, KeyCode::Enter, now);
        assert!(app.update_search());
        let selected_path = |app: &App| {
            app.tree
                .as_ref()
                .unwrap()
                .path(app.rows().selected().unwrap().id)
        };
        assert_eq!(selected_path(&app), Path::new("a/disk-1.iso"));
        press(&mut app, KeyCode::Char('j'), now);
        assert_eq!(selected_path(&app), Path::new("b"));
        press(&mut app, KeyCode::Char('h'), now);
        assert_eq!(app.branch_open(folder), Some(false));

        for (key, expected) in [
            ('n', "b/disk-2.iso"),
            ('n', "a/disk-1.iso"),
            ('p', "b/disk-2.iso"),
            ('p', "a/disk-1.iso"),
        ] {
            press(&mut app, KeyCode::Char(key), now);
            assert!(app.update_search());
            assert_eq!(selected_path(&app), Path::new(expected));
        }
        assert_eq!(app.branch_open(folder), Some(true));
        assert_eq!(
            app.filter_prompt().map(|(text, _, _)| text),
            Some("glob:**/*.iso")
        );
        assert_eq!(app.search_pattern(), Some("disk"));

        press(&mut app, KeyCode::Esc, now);
        assert_eq!(app.search_pattern(), None);
        assert!(app.filtering());
    }

    #[test]
    fn search_treats_glob_syntax_as_literal_text() {
        let (_dir, mut app) = filter_app();
        app.tree.as_mut().unwrap().apply([Change::Entry {
            parent: ROOT,
            name: "glob:[.txt".into(),
            kind: Kind::File,
            sizes: Default::default(),
            shared: false,
        }]);
        app.rebuild_browser(None);
        let now = Instant::now();
        press(&mut app, KeyCode::Char('/'), now);
        app.paste("archive", now);
        assert_eq!(app.search_pattern(), None);
        press(&mut app, KeyCode::Enter, now);
        assert!(app.update_search());
        assert_eq!(app.search_pattern(), Some("archive"));
        assert_eq!(app.rows().items.len(), 3);

        press(&mut app, KeyCode::Char('/'), now);
        assert_eq!(app.search_prompt(), Some(""));
        app.paste("glob:[", now);
        press(&mut app, KeyCode::Esc, now);
        assert!(app.search_prompt().is_none());
        assert_eq!(app.search_pattern(), Some("archive"));

        press(&mut app, KeyCode::Char('/'), now);
        app.paste("glob:[", now);
        press(&mut app, KeyCode::Enter, now);
        assert!(app.update_search());
        assert_eq!(app.search_pattern(), Some("glob:["));
        let tree = app.tree.as_ref().unwrap();
        assert_eq!(
            tree.path(app.rows().selected().unwrap().id),
            Path::new("glob:[.txt")
        );
    }

    #[test]
    fn a_trailing_slash_jumps_between_exact_directory_names() {
        let (dir, mut app) = filter_app();
        let root = dir.path();
        for parent in ["first/target", "second/target", "first/target-cache"] {
            fs::create_dir_all(root.join(parent)).unwrap();
            fs::write(root.join(parent).join("artifact"), "data").unwrap();
        }
        fs::write(root.join("target"), "a regular file").unwrap();

        let mut tree = Tree::new(Scope::All);
        assert!(
            scan::scan(root, Scope::All, false, |changes, _| {
                tree.apply(changes.drain(..));
                ControlFlow::Continue(None)
            })
            .unwrap()
        );
        let first = tree.find(Path::new("first")).unwrap();
        app.tree = Some(tree);
        app.rebuild_browser(Some(first));

        let now = Instant::now();
        press(&mut app, KeyCode::Char('/'), now);
        app.paste("target/", now);
        for (key, expected) in [
            (KeyCode::Enter, "first/target"),
            (KeyCode::Char('n'), "second/target"),
            (KeyCode::Char('n'), "first/target"),
            (KeyCode::Char('p'), "second/target"),
        ] {
            press(&mut app, key, now);
            assert!(app.update_search());
            let tree = app.tree.as_ref().unwrap();
            assert_eq!(
                tree.path(app.rows().selected().unwrap().id),
                Path::new(expected)
            );
        }

        press(&mut app, KeyCode::Char('/'), now);
        app.paste("first/target", now);
        press(&mut app, KeyCode::Enter, now);
        assert!(app.update_search());
        assert_eq!(app.search_status(), Some("No search matches"));
    }
}
